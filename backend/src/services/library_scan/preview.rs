//! Offline organisation dry run for administrators (Q169).
//!
//! Lists a movie or TV library through storage and reads its catalogue through the entity layer
//! from a read-only database connection, then applies the same pattern selection, target
//! formatting and movie year guard as placement. It never probes, matches, creates folders,
//! cleans up, writes records or moves anything, and it starts no application service.
use super::*;
use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, Library, LibraryWhereInput, Movie, MovieWhereInput,
    NamingPattern, Show, ShowWhereInput,
};
use crate::services::library_storage::{
    LocalStorage, SmbCredentials, SmbStorage, Storage, StorageLocation,
};
use crate::services::sources::encryption::CredentialEncryption;
use crate::services::subtitles::sidecar;
use crate::services::{SourcesServiceConfig, network_servers};
use serde::Serialize;

#[derive(Serialize)]
pub struct Report {
    library: String,
    pattern: String,
    scanning: bool,
    last_scan: Option<String>,
    rows: Vec<Row>,
}

/// One video. Only `Move` rows propose a change; `estimate` is a filename guess for a video
/// without a current match and never a destination.
#[derive(Serialize)]
struct Row {
    source: String,
    status: &'static str,
    target: Option<String>,
    estimate: Option<String>,
    notes: Vec<String>,
    subtitles: Vec<(String, String)>,
}

fn eq(value: &str) -> Option<StringFilter> {
    Some(StringFilter {
        eq: Some(value.to_owned()),
        ..Default::default()
    })
}

/// The catalogue as SQLite opens it read-only: any write through this handle fails in the engine.
pub(super) async fn open_read_only(database: &Path) -> Result<Database> {
    let path = database.canonicalize()?;
    let path = path.to_str().context("Database path must be UTF-8")?;
    anyhow::ensure!(
        !path.contains(['?', '#', '%']),
        "Unsupported character in database path"
    );
    Ok(Database::connect_sqlite(format!("sqlite://{path}?mode=ro")).await?)
}

/// Only for a local operator who already controls the database and its encryption key.
/// Require explicit, unambiguous library names. Never start application services.
pub async fn report(database: &Path, names: &[String]) -> Result<Vec<Report>> {
    anyhow::ensure!(!names.is_empty(), "Specify at least one library name");
    let db = open_read_only(database).await?;
    let mut reports = Vec::new();
    for name in names {
        let libraries = Library::query(db.pool())
            .filter(LibraryWhereInput {
                name: eq(name),
                ..Default::default()
            })
            .fetch_all()
            .await?;
        let [library] = libraries.as_slice() else {
            anyhow::bail!("Expected one library named {name}")
        };
        let location = StorageLocation::parse(&library.path)?;
        let storage = storage(&db, &location).await?;
        reports.push(
            preview(&db, library, storage.as_ref())
                .await
                .with_context(|| format!("Previewing {name}"))?,
        );
    }
    Ok(reports)
}

/// Storage for the library from its saved sign-in. Nothing here writes; the preview only lists.
async fn storage(db: &Database, location: &StorageLocation) -> Result<Box<dyn Storage>> {
    let StorageLocation::Smb(smb) = location else {
        return Ok(Box::new(LocalStorage));
    };
    let server = network_servers::find_server(db, &smb.host, smb.port)
        .await?
        .context("No saved SMB server")?;
    let password = if server.password.is_empty() {
        String::new()
    } else {
        let config = SourcesServiceConfig::from_env()?;
        CredentialEncryption::from_base64_key(
            config.credential_key().context("Missing credential key")?,
        )?
        .reveal(&server.password)?
    };
    Ok(Box::new(SmbStorage::new(
        smb.share_root(),
        SmbCredentials {
            username: server.username.unwrap_or_default(),
            password,
        },
    )))
}

async fn facts(
    db: &Database,
    library: &Library,
    kind: &str,
) -> Result<HashMap<String, TargetFacts>> {
    let mut result = HashMap::new();
    if kind == "movies" {
        for movie in Movie::query(db.pool())
            .filter(MovieWhereInput {
                library_id: eq(&library.id),
                ..Default::default()
            })
            .fetch_all()
            .await?
        {
            result.insert(
                movie.id,
                TargetFacts::Movie {
                    title: movie.title,
                    year: movie.year,
                },
            );
        }
    } else {
        let shows: HashMap<_, _> = Show::query(db.pool())
            .filter(ShowWhereInput {
                library_id: eq(&library.id),
                ..Default::default()
            })
            .fetch_all()
            .await?
            .into_iter()
            .map(|s| (s.id, (s.name, s.year)))
            .collect();
        let ids = shows.keys().cloned().collect::<Vec<_>>();
        for e in LibraryScanService::episodes_for_shows(db, &ids).await? {
            if let Some((name, year)) = shows.get(&e.show_id) {
                result.insert(
                    e.id,
                    TargetFacts::Episode {
                        show_name: name.clone(),
                        show_year: *year,
                        season: e.season,
                        episode: e.episode,
                        title: e.title,
                    },
                );
            }
        }
    }
    Ok(result)
}

/// The report for one library, listed through `storage`.
pub(super) async fn preview(
    db: &Database,
    library: &Library,
    storage: &dyn Storage,
) -> Result<Report> {
    let kind = LibraryScanService::normalize_library_type(&library.library_type);
    anyhow::ensure!(
        matches!(kind.as_str(), "movies" | "tv"),
        "Only movie and TV libraries are supported"
    );
    let markers = AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: eq(&move_library::marker_key(&library.id)),
            ..Default::default()
        })
        .fetch_all()
        .await?;
    anyhow::ensure!(markers.is_empty(), "Library relocation in progress");
    let pattern = if library.naming_pattern.trim().is_empty() {
        let defaults = NamingPattern::query(db.pool())
            .fetch_all()
            .await?
            .into_iter()
            .filter(|p| p.is_default && p.library_type == kind)
            .map(|p| (p.pattern, p.is_system, p.created_at))
            .collect();
        LibraryScanService::default_pattern(&kind, defaults)?
    } else {
        library.naming_pattern.clone()
    };
    validate_relative_library_path(Path::new(&pattern))?;
    let root = StorageLocation::parse(&library.path)?.root_path();
    // The scan's own pruning: the library trash is not library media (see discover_media_files).
    let prune: WalkFilter = Arc::new(|e| e.depth == 1 && e.name == LIBRARY_TRASH_DIR);
    let options = WalkOptions {
        with_metadata: true,
        prune: Some(prune),
        ..Default::default()
    };
    let mut walk = storage.walk(&root, options, CancellationToken::new());
    let mut occupied = HashMap::new();
    let mut videos = Vec::new();
    let mut subtitles = Vec::new();
    let extensions = LibraryScanService::extensions_for_library(&kind);
    while let Some(entry) = walk.entries.recv().await {
        // An unreadable folder makes the inventory incomplete: fail rather than under-report.
        let entry = entry?;
        if entry.depth == 0 {
            continue;
        }
        let path = entry
            .path
            .relative_to(&root)
            .context("Entry outside library")?;
        occupied.insert(path.to_lowercase(), entry.kind);
        if entry.kind != EntryKind::File {
            continue;
        }
        if is_reported_media_name(&path, extensions) {
            videos.push(discovered_media_file(entry.path, entry.meta, &root));
        } else if sidecar::is_sidecar_extension(&entry.path.extension().unwrap_or_default()) {
            subtitles.push(entry.path.into_string());
        }
    }
    walk.task.await?;
    let index = sidecar::VideoIndex::new(videos.iter().map(|v| &v.absolute_path));
    let mut companions: HashMap<String, Vec<_>> = HashMap::new();
    for (video, file) in sidecar::assign(&index, &subtitles) {
        companions.entry(video).or_default().push(file);
    }
    let facts = facts(db, library, &kind).await?;
    let mut files = HashMap::new();
    for file in MediaFile::query(db.pool())
        .filter(MediaFileWhereInput {
            library_id: eq(&library.id),
            ..Default::default()
        })
        .fetch_all()
        .await?
    {
        anyhow::ensure!(
            files.insert(file.path.clone(), file).is_none(),
            "Duplicate catalogue path"
        );
    }
    let mut rows = Vec::new();
    for v in videos {
        let file = files.remove(&v.absolute_path);
        let mut row = plan(&v, file.as_ref(), &facts, &kind, &pattern);
        if row.status == "Move"
            && let Some(subs) = companions.remove(&v.absolute_path)
        {
            row.subtitles = subtitle_targets(
                &root,
                &row.source,
                row.target.as_deref().unwrap_or_default(),
                &subs,
            )?;
        }
        rows.push(row);
    }
    // Catalogue records the walk did not find: gone from storage, or kept under a path outside
    // this library (a stale record from before a relocation). Neither can be moved.
    for file in files.into_values() {
        if !is_reported_media_name(&file.path, extensions) {
            continue;
        }
        let row = match StoragePath::new(file.path.clone()).relative_to(&root) {
            Some(relative) => Row::new(relative, "Missing"),
            None => {
                let mut row = Row::new(file.path, "Stale");
                row.notes
                    .push("Catalogue path is outside this library".into());
                row
            }
        };
        rows.push(row);
    }
    conflicts(&mut rows, &occupied);
    review_names(&mut rows, &occupied);
    rows.sort_by(|a, b| a.source.cmp(&b.source));
    Ok(Report {
        library: library.name.clone(),
        pattern,
        scanning: library.scanning,
        last_scan: library.last_scanned_at.clone(),
        rows,
    })
}

impl Row {
    fn new(source: String, status: &'static str) -> Self {
        Self {
            source,
            status,
            target: None,
            estimate: None,
            notes: vec![],
            subtitles: vec![],
        }
    }
}

/// The target placement would compute (`organize_unchanged_matched_files`), relative to the root.
fn render(facts: &TargetFacts, pattern: &str, path: &str) -> Result<String> {
    let p = Path::new(path);
    let target = facts.relative_path(
        pattern,
        p.file_name()
            .and_then(|s| s.to_str())
            .context("No filename")?,
        p.extension().and_then(|s| s.to_str()).unwrap_or("mkv"),
    )?;
    validate_relative_library_path(&target)?;
    Ok(target.to_string_lossy().into_owned())
}

// A hint must never enter the set of real destinations.
fn hint(kind: &str, path: &str) -> Option<TargetFacts> {
    if kind == "movies" {
        let m = LibraryScanService::parse_movie_hint(path);
        Some(TargetFacts::Movie {
            title: m.title?,
            year: m.year,
        })
    } else {
        let e = LibraryScanService::parse_episode_hint(path);
        let mut show_name = e.show_name?;
        if let Some(year) = e.year
            && let Some(title) = show_name.strip_suffix(&format!(" {year}"))
            && !title.is_empty()
        {
            show_name = title.to_owned();
        }
        Some(TargetFacts::Episode {
            show_name,
            show_year: e.year,
            season: e.season?,
            episode: e.episode?,
            title: Some("[episode title]".into()),
        })
    }
}

fn plan(
    v: &DiscoveredMediaFile,
    file: Option<&MediaFile>,
    facts: &HashMap<String, TargetFacts>,
    kind: &str,
    pattern: &str,
) -> Row {
    let source = v
        .relative_path
        .clone()
        .unwrap_or_else(|| v.absolute_path.clone());
    let mut row = Row::new(source, "Unindexed");
    let id = file.and_then(|f| {
        if kind == "movies" {
            f.movie_id.as_ref()
        } else {
            f.episode_id.as_ref()
        }
    });
    let (Some(file), Some(id)) = (file, id) else {
        if file.is_some() {
            row.status = "Unmatched"
        }
        if let Some(h) = hint(kind, &row.source) {
            let mut template = pattern.to_owned();
            if matches!(h, TargetFacts::Movie { year: None, .. }) && pattern.contains("{year}") {
                template = pattern.replace("{year}", "[year]");
                row.notes
                    .push("No reliable movie year in the filename".into());
            }
            row.estimate = render(&h, &template, &row.source).ok();
        }
        return row;
    };
    let Some(fact) = facts.get(id) else {
        row.status = "Missing match";
        return row;
    };
    // Placement re-reads a file that changed since it was recorded before trusting its match.
    if LibraryScanService::media_file_version_changed(
        file.size,
        file.file_modified_at.as_deref(),
        v.size,
        v.modified_at.as_deref(),
    ) {
        row.status = "Changed";
        return row;
    }
    let target = match render(fact, pattern, &row.source) {
        Ok(path) => path,
        Err(e) => {
            row.status = "Blocked";
            row.notes.push(e.to_string());
            return row;
        }
    };
    row.status = if target == row.source {
        "Unchanged"
    } else {
        "Move"
    };
    // Same year guard as placement, with the confidence it applies to an unchanged file (none).
    if row.status == "Move"
        && file.match_type.as_deref() != Some(MANUAL_MATCH_TYPE)
        && let TargetFacts::Movie { title, year } = fact
        && LibraryScanService::movie_year_conflict(&v.absolute_path, title, *year, 0.0).is_some()
    {
        row.status = "Blocked";
        row.notes
            .push("Movie year differs from the filename".into());
    }
    row.target = Some(target);
    row
}

fn subtitle_targets(
    root: &StoragePath,
    source: &str,
    target: &str,
    files: &[sidecar::SidecarFile],
) -> Result<Vec<(String, String)>> {
    let name = |s: &str| {
        Path::new(s)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let names = sidecar::carry_names(
        sidecar::file_stem(&name(source)),
        sidecar::file_stem(&name(target)),
        files,
    );
    let mut pairs = Vec::new();
    for (file, name) in files.iter().zip(names) {
        let from = StoragePath::new(&file.path)
            .relative_to(root)
            .context("Subtitle outside library")?;
        let to = Path::new(target).with_file_name(name);
        validate_relative_library_path(&to)?;
        if Path::new(&from) != to {
            if file.bitmap {
                pairs.push((
                    Path::new(&from)
                        .with_extension("sub")
                        .to_string_lossy()
                        .into_owned(),
                    to.with_extension("sub").to_string_lossy().into_owned(),
                ))
            }
            pairs.push((from, to.to_string_lossy().into_owned()));
        }
    }
    Ok(pairs)
}

/// Keep filename-only warnings separate from the actual move set.
fn review_names(rows: &mut [Row], occupied: &HashMap<String, EntryKind>) {
    static MULTI: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)s[0-9]{1,2}e[0-9]{1,3}(?:[ ._-]*e[0-9]{1,3}|-[0-9]{2,3}\b)")
            .expect("valid multi-episode pattern")
    });
    let mut guesses = HashMap::new();
    for name in rows.iter().filter_map(|r| r.estimate.as_ref()) {
        *guesses.entry(name.to_lowercase()).or_insert(0) += 1;
    }
    for r in rows {
        if LibraryScanService::sample_or_extras_directory(&r.source).is_some()
            || LibraryScanService::file_name_has_sample_token(&r.source)
        {
            r.notes.push("Possible sample, trailer or extra".into());
        }
        if MULTI.is_match(&r.source) {
            r.notes
                .push("Check for multiple episodes in one file".into());
        }
        if let Some(estimate) = &r.estimate {
            let key = estimate.to_lowercase();
            if guesses[&key] > 1 {
                r.notes
                    .push("Multiple files have this filename estimate".into());
            }
            if key != r.source.to_lowercase() && occupied.contains_key(&key) {
                r.notes.push("The estimated path already exists".into());
            }
        }
        if let Some(path) = r.estimate.as_ref().or(r.target.as_ref()) {
            if path.contains("()") || path.contains("Episode_ episode ") {
                r.notes.push("Missing year or episode title".into());
            }
            if path
                .split('/')
                .any(|part| part.len() > 255 || part.starts_with('.') || part.ends_with([' ', '.']))
            {
                r.notes
                    .push("Check hidden, long or trailing filename characters".into());
            }
        }
    }
}

/// Reserve every destination a `Move` row would take, its subtitles included, against each other
/// and against what storage already holds (case-insensitively, as SMB and most desktops compare).
fn conflicts(rows: &mut [Row], occupied: &HashMap<String, EntryKind>) {
    let mut counts = HashMap::new();
    let mut parents = HashSet::new();
    for r in rows.iter().filter(|r| r.status == "Move") {
        for dest in r.target.iter().chain(r.subtitles.iter().map(|p| &p.1)) {
            *counts.entry(dest.to_lowercase()).or_insert(0) += 1;
            parents.extend(
                Path::new(dest)
                    .ancestors()
                    .skip(1)
                    .map(|p| p.to_string_lossy().to_lowercase()),
            );
        }
    }
    for r in rows.iter_mut().filter(|r| r.status == "Move") {
        for dest in r.target.iter().chain(r.subtitles.iter().map(|p| &p.1)) {
            let key = dest.to_lowercase();
            if counts[&key] > 1 {
                r.notes.push(format!("Multiple files would use {dest}"))
            }
            if occupied.contains_key(&key) {
                r.notes
                    .push(format!("Already exists or differs only by case: {dest}"))
            }
            if parents.contains(&key)
                || Path::new(&key).ancestors().skip(1).any(|p| {
                    counts.contains_key(p.to_string_lossy().as_ref())
                        || occupied
                            .get(p.to_string_lossy().as_ref())
                            .is_some_and(|k| *k != EntryKind::Directory)
                })
            {
                r.notes.push(format!("File and folder conflict: {dest}"));
            }
        }
        if !r.notes.is_empty() {
            r.status = "Conflict"
        }
    }
}

#[cfg(test)]
#[path = "preview_tests.rs"]
mod tests;
