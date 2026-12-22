//! Episodes the scanner must not guess at (#72, design.md Q170): equally good shows, names that
//! only resemble a show, and provider shows the library already has. Each is held for review,
//! with its candidates, instead of being linked, imported or organised; a correction or a retry
//! then settles it without adding a second title. Provider calls go to a local stand-in.

use super::*;
use crate::graphql::entities::{LibraryScanIssue, LibraryScanIssueWhereInput};
use crate::services::metadata::tvmaze::TvMazeClient;
use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    routing::get,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// ---- Ranking and holds, without a database -------------------------------------------------

fn episode(id: &str, title: &str, name: &str, score: f64, name_score: f64) -> MatchCandidate {
    MatchCandidate {
        target_type: "Episode".into(),
        target_id: id.into(),
        target_name: Some(name.into()),
        score,
        title_id: Some(title.into()),
        name_score: Some(name_score),
        ..Default::default()
    }
}

#[test]
fn equal_candidates_rank_the_same_whatever_order_the_catalogue_returned() {
    let rows = vec![
        episode("e-2005", "who-2005", "Doctor Who (2005) S01E01", 1.0, 1.0),
        episode("e-1963", "who-1963", "Doctor Who (1963) S01E01", 1.0, 1.0),
        episode("e-bear", "bear", "The Bear S01E01", 0.69, 0.765),
    ];
    let mut reversed = rows.clone();
    reversed.reverse();
    let order = |c: Vec<MatchCandidate>| {
        LibraryScanService::sort_and_trim_candidates(c, 10)
            .into_iter()
            .map(|c| c.target_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(order(rows), ["e-1963", "e-2005", "e-bear"]);
    assert_eq!(order(reversed), ["e-1963", "e-2005", "e-bear"]);
}

#[test]
fn two_shows_fitting_equally_hold_the_file_and_one_show_never_does() {
    let hold = |c: &[MatchCandidate]| LibraryScanService::review_hold(c);
    // Two titles called the same, and a file that names neither year.
    let tie = [
        episode("a", "who-1963", "Doctor Who (1963) S01E01", 1.0, 1.0),
        episode("b", "who-2005", "Doctor Who (2005) S01E01", 1.0, 1.0),
    ];
    assert_eq!(hold(&tie), Some(MatchHold::Ambiguous));
    // Preference for a wanted episode ranked the weaker name first: still a guess.
    let preferred = [
        episode("a", "other", "Doctor Who 2 S01E01", 1.0, 0.95),
        episode("b", "who", "Doctor Who S01E01", 0.92, 1.0),
    ];
    assert_eq!(hold(&preferred), Some(MatchHold::Ambiguous));
    // A year in the file name, or the exact title over the one without its year, decides.
    let year = [
        episode("a", "who-2005", "Doctor Who (2005) S01E01", 1.0, 1.05),
        episode("b", "who-1963", "Doctor Who (1963) S01E01", 1.0, 1.0),
    ];
    assert_eq!(hold(&year), None);
    let exact = [
        episode("a", "who", "Doctor Who S01E01", 1.0, 1.0),
        episode("b", "who-2005", "Doctor Who 2005 S01E01", 0.98, 0.98),
    ];
    assert_eq!(hold(&exact), None);
    // One show listed twice for the episode (or a multi-episode file) is one title.
    let one_show = [
        episode("a", "fallout", "Fallout S01E04", 1.0, 1.0),
        episode("b", "fallout", "Fallout S01E04", 1.0, 1.0),
    ];
    assert_eq!(hold(&one_show), None);
    // Movies carry no title to compare: unchanged.
    let movies = [
        MatchCandidate {
            target_type: "Movie".into(),
            target_id: "m1".into(),
            score: 0.9,
            ..Default::default()
        },
        MatchCandidate {
            target_type: "Movie".into(),
            target_id: "m2".into(),
            score: 0.9,
            ..Default::default()
        },
    ];
    assert_eq!(hold(&movies), None);
    assert_eq!(LibraryScanService::unlinked_hold(&movies), None);
}

#[test]
fn a_name_that_only_resembles_a_show_never_links_and_is_held_when_close() {
    let named = |file: &str, show: &str| {
        let hint = LibraryScanService::parse_episode_hint(file);
        LibraryScanService::show_title_is_named(
            &LibraryScanService::normalize_for_match(hint.show_name.as_deref().unwrap()),
            show,
        )
    };
    assert!(named("/tv/The.Boys.S01E01.mkv", "The Boys"));
    assert!(named("/tv/Fallout.Special.S01E03.mkv", "Fallout"));
    assert!(named("/tv/Doctor.Who.S01E01.mkv", "Doctor Who (2005)"));
    assert!(named("/tv/Law.and.Order.S01E01.mkv", "Law & Order"));
    assert!(named("/tv/Law & Order - S01E01.mkv", "Law & Order"));
    assert!(named(
        "/tv/Star.Trek.Discovery.S01E01.mkv",
        "Star Trek: Discovery"
    ));
    assert!(named("/tv/Bobs.Burgers.S01E01.mkv", "Bob's Burgers"));
    assert!(!named("/tv/The.Boys.S01E01.mkv", "The Bear"));
    assert!(!named("/tv/The.Walking.Dead.S01E01.mkv", "The Wire"));
    // Before this, both of these scored above the 0.70 link threshold on resemblance alone.
    let resemblance =
        LibraryScanService::score_episode_show_candidate("the boys", "The Bear", None, None);
    assert!(resemblance >= AUTO_LINK_MIN_SCORE, "{resemblance}");

    let close = [episode("a", "bear", "The Bear S01E01", 0.69, resemblance)];
    assert_eq!(LibraryScanService::review_hold(&close), None);
    assert_eq!(
        LibraryScanService::unlinked_hold(&close),
        Some(MatchHold::LowConfidence)
    );
    let far = [episode("a", "sev", "Severance S01E01", 0.5, 0.55)];
    assert_eq!(LibraryScanService::unlinked_hold(&far), None);
}

// ---- A TVmaze stand-in -----------------------------------------------------------------------

#[derive(Clone, Default)]
struct Tvmaze {
    fail: Arc<AtomicBool>,
    searches: Arc<AtomicUsize>,
    show_lookups: Arc<AtomicUsize>,
    episode_lookups: Arc<AtomicUsize>,
}

struct ProviderShow {
    id: u32,
    name: &'static str,
    year: i32,
    episodes: &'static [(u32, u32)],
}

const PROVIDER_SHOWS: &[ProviderShow] = &[
    ProviderShow {
        id: 4,
        name: "Crisis",
        year: 2017,
        episodes: &[
            (1, 1),
            (1, 2),
            (1, 3),
            (1, 4),
            (1, 5),
            (1, 6),
            (1, 7),
            (1, 8),
            (1, 9),
            (1, 10),
        ],
    },
    ProviderShow {
        id: 3,
        name: "Crisis",
        year: 2014,
        episodes: &[
            (1, 1),
            (1, 2),
            (1, 3),
            (1, 4),
            (1, 5),
            (1, 6),
            (1, 7),
            (1, 8),
            (1, 9),
            (1, 10),
            (1, 11),
            (1, 12),
            (1, 13),
        ],
    },
    ProviderShow {
        id: 1,
        name: "Severance",
        year: 2022,
        episodes: &[(1, 1), (1, 2), (1, 3)],
    },
    ProviderShow {
        id: 2,
        name: "The Boys",
        year: 2019,
        episodes: &[(1, 1), (1, 2)],
    },
];

fn provider_show(id: u32) -> Option<serde_json::Value> {
    let show = PROVIDER_SHOWS.iter().find(|show| show.id == id)?;
    Some(serde_json::json!({
        "id": show.id, "name": show.name, "type": "Scripted", "language": "English", "genres": [],
        "status": "Running", "premiered": format!("{}-02-18", show.year),
    }))
}

impl Tvmaze {
    async fn start(&self) -> String {
        async fn search(
            State(state): State<Tvmaze>,
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<serde_json::Value>, StatusCode> {
            state.searches.fetch_add(1, Ordering::SeqCst);
            if state.fail.load(Ordering::SeqCst) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            let q = query.get("q").cloned().unwrap_or_default().to_lowercase();
            Ok(Json(serde_json::Value::Array(
                PROVIDER_SHOWS
                    .iter()
                    .filter(|show| show.name.to_lowercase() == q)
                    .filter_map(|show| provider_show(show.id))
                    .map(|show| serde_json::json!({ "score": 0.9, "show": show }))
                    .collect(),
            )))
        }
        async fn show(
            State(state): State<Tvmaze>,
            UrlPath(id): UrlPath<u32>,
        ) -> Result<Json<serde_json::Value>, StatusCode> {
            state.show_lookups.fetch_add(1, Ordering::SeqCst);
            provider_show(id).map(Json).ok_or(StatusCode::NOT_FOUND)
        }
        async fn episodes(
            State(state): State<Tvmaze>,
            UrlPath(id): UrlPath<u32>,
        ) -> Result<Json<serde_json::Value>, StatusCode> {
            state.episode_lookups.fetch_add(1, Ordering::SeqCst);
            let show = PROVIDER_SHOWS
                .iter()
                .find(|show| show.id == id)
                .ok_or(StatusCode::NOT_FOUND)?;
            Ok(Json(serde_json::Value::Array(
                show.episodes
                    .iter()
                    .map(|(season, number)| {
                        serde_json::json!({
                            "id": id * 1000 + season * 100 + number,
                            "name": if id==3 && *number==13 {"World's Best Dad".to_string()}else{format!("Episode {number}")},
                            "season": season, "number": number, "type": "regular",
                            "airdate": format!("{}-03-{number:02}", show.year),
                        })
                    })
                    .collect(),
            )))
        }
        async fn empty() -> Json<serde_json::Value> {
            Json(serde_json::json!([]))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/search/shows", get(search))
            .route("/shows/{id}", get(show))
            .route("/shows/{id}/episodes", get(episodes))
            .route("/shows/{id}/seasons", get(empty))
            .route("/shows/{id}/images", get(empty))
            .with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }
}

/// A harness whose TV provider is the local stand-in, so no test can reach TVmaze.
async fn tv_harness(auto_organize: bool) -> anyhow::Result<(Harness, Tvmaze)> {
    let h = Harness::new("tv", TV_DEFAULT_NAMING_PATTERN, auto_organize).await?;
    let provider = Tvmaze::default();
    let url = provider.start().await;
    *h.scanner.test_tvmaze.lock().unwrap() = Some(Arc::new(TvMazeClient::with_test_url(url)));
    Ok((h, provider))
}

#[test]
fn series_match_scopes_preview_rolls_back_stale_batches_and_undoes_folder_rule()
-> anyhow::Result<()> {
    on_big_stack("series-match", series_match_case)
}

async fn series_match_case() -> anyhow::Result<()> {
    use serde_json::json;
    let (h, _) = tv_harness(true).await?;
    let show = h.show("Sample", Some(2020)).await?;
    let first = h.episode(&show, 1, 1, "One").await?;
    h.episode(&show, 1, 2, "Two").await?;
    let path = h.write("Sample/Season 01/S01E01.mkv", b"one");
    let file = h.known_file(&path, None, None).await?;
    let sibling = h
        .known_file(&h.write("Sample/S01E02.mkv", b"two"), None, None)
        .await?;
    h.known_file(&h.write("Sample Extra/S01E02.mkv", b"three"), None, None)
        .await?;
    let member = AuthUser {
        user_id: h.library.user_id.clone(),
        email: None,
        role: Some("member".into()),
    };
    let stranger = AuthUser {
        user_id: Uuid::new_v4().to_string(),
        ..member.clone()
    };
    let query = r#"query Review($file:String!, $show:String!){
      searchMatchSeries(fileId:$file, query:"sample", online:false){hits{showId}}
      previewSeriesMatch(fileId:$file,showId:$show){folderRevision rows{fileId revision episodeId} episodes{episodeId revision}}
    }"#;
    let vars = json!({"file":file.id,"show":show.id});
    assert!(
        h.scanner
            .execute_graphql(&stranger, query, vars.clone())
            .await
            .is_err()
    );
    let data = h
        .scanner
        .execute_graphql(&member, query, vars.clone())
        .await?;
    assert_eq!(data["searchMatchSeries"]["hits"][0]["showId"], show.id);
    let preview = &data["previewSeriesMatch"];
    let mut rows = preview["rows"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["episodeId"], first.id);
    for (i, row) in rows.iter_mut().enumerate() {
        row["episodeRevision"] = preview["episodes"][i]["revision"].clone();
    }
    let apply = r#"mutation Apply($file:String!, $show:String!, $rows:[SeriesMatchSelection!]!, $rule:String){
      applySeriesMatch(fileId:$file,showId:$show,rows:$rows,rememberFolderRevision:$rule){success error}
    }"#;
    assert!(preview["folderRevision"].is_string());
    let args = json!({"file":file.id,"show":show.id,"rows":rows,"rule":preview["folderRevision"]});
    for stale in [true, false] {
        let mut changed = args.clone();
        if stale {
            changed["rows"][1]["revision"] = json!("expired");
        } else {
            changed["rule"] = json!("expired");
        }
        let result = h.scanner.execute_graphql(&member, apply, changed).await?;
        assert_eq!(result["applySeriesMatch"][0]["success"], false, "{result}");
        assert_eq!(result["applySeriesMatch"][1]["success"], false);
        assert!(h.media_file_at(&path).await?.episode_id.is_none());
    }
    let result = h
        .scanner
        .execute_graphql(&member, apply, args.clone())
        .await?;
    assert_eq!(result["applySeriesMatch"][0]["success"], true, "{result}");
    assert_eq!(result["applySeriesMatch"][1]["success"], true);
    assert_eq!(h.media_file_at(&path).await?.episode_id, Some(first.id));
    assert_eq!(
        h.scanner.execute_graphql(&member, apply, args).await?["applySeriesMatch"][0]["success"],
        false
    );
    let review =
        r#"query($id:String!){matchReview(libraryId:$id){history{batchId} rules{showId}}}"#;
    let info = h
        .scanner
        .execute_graphql(&member, review, json!({"id":h.library.id}))
        .await?;
    let history = info["matchReview"]["history"].as_array().unwrap();
    assert_eq!(history.len(), 3);
    assert!(
        history
            .iter()
            .all(|d| d["batchId"] == history[0]["batchId"])
    );
    assert_eq!(info["matchReview"]["rules"][0]["showId"], show.id);
    h.scanner
        .execute_graphql(
            &member,
            r#"mutation($id:String!,$batch:String!){undoMatches(libraryId:$id,batchId:$batch)}"#,
            json!({"id":h.library.id,"batch":history[0]["batchId"]}),
        )
        .await?;
    let info = h
        .scanner
        .execute_graphql(&member, review, json!({"id":h.library.id}))
        .await?;
    assert!(info["matchReview"]["rules"][0]["showId"].is_null());
    assert!(h.media_file_at(&path).await?.episode_id.is_none());
    assert!(
        MediaFile::get(h.database.pool().pool(), &sibling.id)
            .await?
            .unwrap()
            .episode_id
            .is_none()
    );
    assert!(path.exists());
    h.stop().await
}

async fn shows(h: &Harness) -> anyhow::Result<Vec<Show>> {
    Ok(Show::query(h.database.pool().pool())
        .fetch_all()
        .await?
        .into_iter()
        .filter(|show| show.library_id == h.library.id)
        .collect())
}

async fn issues(h: &Harness, code: &str) -> anyhow::Result<Vec<LibraryScanIssue>> {
    Ok(LibraryScanIssue::query(h.database.pool().pool())
        .filter(LibraryScanIssueWhereInput {
            library_id: Some(StringFilter {
                eq: Some(h.library.id.clone()),
                ..Default::default()
            }),
            issue_code: Some(StringFilter {
                eq: Some(code.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await?)
}

fn auto_match(file: &MediaFile) -> MatchRequest {
    MatchRequest {
        media_file_id: file.id.clone(),
        methods: vec![MatchMethod::Filename, MatchMethod::Metadata],
        auto_match: true,
        candidate_limit: 10,
        wanted_policy: MatchWantedPolicy::PreferWanted,
        ..Default::default()
    }
}

async fn linked_count(h: &Harness) -> anyhow::Result<usize> {
    Ok(h.media_files()
        .await?
        .iter()
        .filter(|f| f.episode_id.is_some())
        .count())
}

/// The run's counters against what is actually linked in the catalogue: `discovered` is every
/// file in the library, `matched` every persisted link (unchanged linked files still count as
/// matched on a rescan), and `unmatched` every file still unlinked.
async fn assert_counters_match_links(h: &Harness, run: &LibraryScanRun) -> anyhow::Result<()> {
    let files = h.media_files().await?;
    let linked = files.iter().filter(|f| f.episode_id.is_some()).count();
    assert_eq!(run.discovered_count as usize, files.len(), "{run:?}");
    assert_eq!(run.matched_count as usize, linked, "{run:?}");
    assert_eq!(
        run.unmatched_count as usize,
        files.len() - linked,
        "{run:?}"
    );
    Ok(())
}

// ---- Scans ------------------------------------------------------------------------------------

#[test]
fn an_ambiguous_episode_is_held_then_corrected_without_a_second_title() -> anyhow::Result<()> {
    on_big_stack("match-review-ambiguous", ambiguous_case)
}

async fn ambiguous_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(true).await?;
    let classic = h.show("Doctor Who", Some(1963)).await?;
    let revival = h.show("Doctor Who", Some(2005)).await?;
    h.episode(&classic, 1, 1, "An Unearthly Child").await?;
    h.episode(&classic, 1, 2, "The Cave of Skulls").await?;
    let rose = h.episode(&revival, 1, 1, "Rose").await?;
    let end_of_world = h.episode(&revival, 1, 2, "The End of the World").await?;
    let fallout = h.show("Fallout", Some(2024)).await?;
    let ghouls = h.episode(&fallout, 1, 4, "The Ghouls").await?;
    h.episode(&fallout, 1, 5, "The Past").await?;

    let held_path = h.write("incoming/Doctor.Who.S01E01.mkv", b"who");
    // A year in the name picks the remake; two episodes in one file are not an ambiguity.
    let dated = h.write("incoming/Doctor.Who.2005.S01E02.mkv", b"end");
    let double = h.write("incoming/Fallout.S01E04E05.mkv", b"double");

    let run = h.scan().await?;
    assert_eq!(run.status, "COMPLETED_WITH_ISSUES", "{run:?}");
    assert_eq!(run.matched_count, 2);
    assert_eq!(run.unmatched_count, 1);
    assert_counters_match_links(&h, &run).await?;
    let linked: HashMap<String, Option<String>> = h
        .media_files()
        .await?
        .into_iter()
        .map(|f| (f.original_name.unwrap_or_default(), f.episode_id))
        .collect();
    assert_eq!(
        linked["Doctor.Who.2005.S01E02.mkv"],
        Some(end_of_world.id.clone())
    );
    assert_eq!(linked["Fallout.S01E04E05.mkv"], Some(ghouls.id.clone()));
    assert_eq!(linked["Doctor.Who.S01E01.mkv"], None);
    // Held: still where it was (organisation is on and moved the others), nothing imported.
    assert!(held_path.exists());
    assert!(!dated.exists() && !double.exists());
    assert_eq!(shows(&h).await?.len(), 3);
    assert_eq!(provider.searches.load(Ordering::SeqCst), 0);

    let open = issues(&h, "MATCH_AMBIGUOUS").await?;
    assert_eq!(open.len(), 1);
    let issue = &open[0];
    let held = h.media_file_at(&held_path).await?;
    assert_eq!(issue.media_file_id.as_deref(), Some(held.id.as_str()));
    assert!(issue.resolved_at.is_none());
    assert!(
        issue.message.contains("Doctor Who (1963) S01E01"),
        "{}",
        issue.message
    );
    assert!(
        issue.message.contains("Doctor Who (2005) S01E01"),
        "{}",
        issue.message
    );
    let details: serde_json::Value =
        serde_json::from_str(issue.details_json.as_deref().unwrap_or("{}"))?;
    let titles = details["candidates"]
        .as_array()
        .context("candidates")?
        .iter()
        .map(|c| c["titleId"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(titles, [classic.id.clone(), revival.id.clone()]);

    // A retry asks again and gets the same answer, in the same order, without linking.
    let retry = h.scanner.match_media_file(auto_match(&held)).await?;
    assert!(!retry.success);
    assert_eq!(retry.hold, Some(MatchHold::Ambiguous));
    assert_eq!(
        retry
            .candidates
            .iter()
            .map(|c| c.title_id.clone().unwrap_or_default())
            .collect::<Vec<_>>(),
        titles
    );
    assert_eq!(h.media_file_at(&held_path).await?.episode_id, None);

    // Scanning again counts the same issue once more, rather than opening another.
    let again = h.scan().await?;
    assert_counters_match_links(&h, &again).await?;
    let open = issues(&h, "MATCH_AMBIGUOUS").await?;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].occurrence_count, 2);
    assert_eq!(shows(&h).await?.len(), 3);

    // The person's choice links it and closes the issue.
    let chosen = h
        .scanner
        .match_media_file(MatchRequest {
            media_file_id: held.id.clone(),
            episode_id: Some(rose.id.clone()),
            ..Default::default()
        })
        .await?;
    assert!(chosen.success);
    let corrected = MediaFile::get(h.database.pool().pool(), &held.id)
        .await?
        .context("held file vanished")?;
    assert_eq!(corrected.episode_id, Some(rose.id.clone()));
    assert_eq!(corrected.match_type.as_deref(), Some("manual"));
    let closed = issues(&h, "MATCH_AMBIGUOUS").await?;
    assert_eq!(closed.len(), 1);
    assert!(closed[0].resolved_at.is_some());
    assert!(
        closed[0]
            .resolution
            .as_deref()
            .is_some_and(|r| r.starts_with(LINKED_AFTER_REVIEW))
    );
    // Automatic matching never undoes the choice, and a later scan raises nothing new.
    let rerun = h.scanner.match_media_file(auto_match(&corrected)).await?;
    assert_ne!(rerun.matched_id.as_deref(), Some(end_of_world.id.as_str()));
    assert_eq!(linked_count(&h).await?, 3);
    let last = h.scan().await?;
    assert_counters_match_links(&h, &last).await?;
    assert_eq!(last.unmatched_count, 0);
    assert!(
        issues(&h, "MATCH_AMBIGUOUS")
            .await?
            .iter()
            .all(|i| i.resolved_at.is_some())
    );
    assert_eq!(
        MediaFile::get(h.database.pool().pool(), &held.id)
            .await?
            .context("held file vanished")?
            .episode_id,
        Some(rose.id)
    );
    assert_eq!(shows(&h).await?.len(), 3);
    h.stop().await
}

#[test]
fn a_resembling_name_is_left_to_the_provider_and_held_when_it_places_it_nowhere()
-> anyhow::Result<()> {
    on_big_stack("match-review-low-confidence", low_confidence_case)
}

async fn low_confidence_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(false).await?;
    let bear = h.show("The Bear", Some(2022)).await?;
    let bear_ep1 = h.episode(&bear, 1, 1, "System").await?;
    // The provider knows "The Boys"; nobody knows "The Beer".
    h.write("The.Boys.S01E01.mkv", b"boys");
    let beer = h.write("The.Beer.S01E01.mkv", b"beer");

    let run = h.scan().await?;
    assert_counters_match_links(&h, &run).await?;
    assert_eq!((run.matched_count, run.unmatched_count), (1, 1), "{run:?}");
    let all = shows(&h).await?;
    assert_eq!(all.len(), 2);
    let boys = all
        .iter()
        .find(|show| show.name == "The Boys")
        .context("The Boys was imported")?;
    assert_eq!(boys.tvmaze_id, Some(2));
    let boys_file = h.media_file_at(&h.root.join("The.Boys.S01E01.mkv")).await?;
    let boys_episode = Episode::get(
        h.database.pool().pool(),
        boys_file
            .episode_id
            .as_ref()
            .context("The Boys file linked")?,
    )
    .await?
    .context("linked episode")?;
    assert_eq!(boys_episode.show_id, boys.id);
    // "The Beer" resembles "The Bear" but is not linked to it.
    let beer_file = h.media_file_at(&beer).await?;
    assert_eq!(beer_file.episode_id, None);
    let held = issues(&h, "MATCH_LOW_CONFIDENCE").await?;
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0].media_file_id.as_deref(),
        Some(beer_file.id.as_str())
    );
    assert!(
        held[0].message.contains("The Bear (2022) S01E01"),
        "{}",
        held[0].message
    );
    assert!(issues(&h, "MATCH_AMBIGUOUS").await?.is_empty());
    assert_eq!(provider.searches.load(Ordering::SeqCst), 2);
    // Correcting a low-confidence file links it and closes its review issue.
    let corrected = h
        .scanner
        .match_media_file(MatchRequest {
            media_file_id: beer_file.id.clone(),
            episode_id: Some(bear_ep1.id.clone()),
            ..Default::default()
        })
        .await?;
    assert!(corrected.success);
    let closed = issues(&h, "MATCH_LOW_CONFIDENCE").await?;
    assert_eq!(closed.len(), 1);
    assert!(closed[0].resolved_at.is_some());
    assert!(
        closed[0]
            .resolution
            .as_deref()
            .is_some_and(|r| r.starts_with(LINKED_AFTER_REVIEW))
    );
    h.stop().await
}

#[test]
fn missing_hints_and_missing_episodes_remain_distinct_on_retry() -> anyhow::Result<()> {
    on_big_stack("match-misses", || async {
        let (h, _) = tv_harness(false).await?;
        h.write("Unknown.mkv", b"unknown");
        h.write("Severance.S01E99.mkv", b"absent");
        for attempt in 1..=2 {
            let run = h.scan().await?;
            assert_counters_match_links(&h, &run).await?;
            assert_eq!((run.matched_count, run.unmatched_count), (0, 2));
            for code in ["MATCH_MISSING_HINT", "MATCH_MISSING_EPISODE"] {
                let rows = issues(&h, code).await?;
                assert_eq!(rows.len(), 1, "{code}");
                assert_eq!(rows[0].occurrence_count, attempt);
                assert_eq!(rows[0].scan_run_id, run.id);
                assert!(rows[0].media_file_id.is_some());
            }
        }
        h.stop().await
    })
}

#[test]
fn a_provider_outage_imports_nothing_and_the_next_scan_links_without_duplicates()
-> anyhow::Result<()> {
    on_big_stack("match-review-provider", provider_case)
}

async fn provider_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(false).await?;
    h.write("Severance.S01E01.mkv", b"one");
    h.write("Severance/Season 01/Severance - S01E02.mkv", b"two");

    provider.fail.store(true, Ordering::SeqCst);
    let failed = h.scan().await?;
    assert_eq!(failed.status, "COMPLETED_WITH_ISSUES", "{failed:?}");
    assert_counters_match_links(&h, &failed).await?;
    assert_eq!((failed.matched_count, failed.unmatched_count), (0, 2));
    assert!(shows(&h).await?.is_empty());
    // One show, one request: the rest of the show's files wait for the next scan.
    assert_eq!(provider.searches.load(Ordering::SeqCst), 1);
    let failures = issues(&h, "PROVIDER_REQUEST_FAILED").await?;
    assert_eq!(failures.len(), 2);
    assert!(
        failures
            .iter()
            .all(|issue| issue.media_file_id.is_some() && !issue.message.contains("Severance"))
    );
    assert_ne!(failures[0].media_file_id, failures[1].media_file_id);
    assert!(issues(&h, "MATCH_LOW_CONFIDENCE").await?.is_empty());

    provider.fail.store(false, Ordering::SeqCst);
    let recovered = h.scan().await?;
    assert_counters_match_links(&h, &recovered).await?;
    assert_eq!((recovered.matched_count, recovered.unmatched_count), (2, 0));
    let imported = shows(&h).await?;
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].tvmaze_id, Some(1));
    // The group shared one search and one import.
    assert_eq!(provider.searches.load(Ordering::SeqCst), 2);
    assert_eq!(provider.show_lookups.load(Ordering::SeqCst), 1);

    // The import refreshed the cached candidates: a new file of the show links locally.
    let third = h.write("Severance.S01E03.mkv", b"three");
    let third_file = h.known_file(&third, None, None).await?;
    let warm = h.scanner.match_media_file(auto_match(&third_file)).await?;
    assert!(warm.success, "{warm:?}");
    // A retry of an import for a show the library has reuses it.
    let unknown = h.write("Severance.S01E09.mkv", b"nine");
    let unknown_file = h.known_file(&unknown, None, None).await?;
    let library = h.scanner.get_library(&h.library.id).await?;
    let user = h.scanner.system_auth_user(Some(&library.user_id)).await?;
    for _ in 0..2 {
        let retry = h
            .scanner
            .try_provider_create_and_match_episode(
                &library,
                &user,
                &unknown_file.id,
                &unknown_file.path,
                &unknown_file.path,
                &mut None,
            )
            .await?;
        let retry = retry.context("missing episode must explain why the retry failed")?;
        assert!(!retry.success && retry.matched_id.is_none() && retry.hold.is_none());
        assert_eq!(
            retry.reason.as_deref(),
            Some("The selected series has no matching episode.")
        );
        assert!(h.media_file_at(&unknown).await?.episode_id.is_none());
    }
    assert_eq!(shows(&h).await?.len(), 1);
    h.stop().await
}

#[test]
fn a_cache_warmed_before_an_import_sees_the_imported_episodes() -> anyhow::Result<()> {
    on_big_stack("match-review-cache", cache_case)
}

async fn cache_case() -> anyhow::Result<()> {
    let (h, _provider) = tv_harness(false).await?;
    let first = h.write("Severance.S01E01.mkv", b"one");
    let second = h.write("Severance.S01E02.mkv", b"two");
    let first = h.known_file(&first, None, None).await?;
    let second = h.known_file(&second, None, None).await?;
    // Loads the (empty) candidate rows into the cache.
    assert!(
        !h.scanner
            .match_media_file(auto_match(&first))
            .await?
            .success
    );
    let library = h.scanner.get_library(&h.library.id).await?;
    let user = h.scanner.system_auth_user(Some(&library.user_id)).await?;
    let imported = h
        .scanner
        .try_provider_create_and_match_episode(
            &library,
            &user,
            &first.id,
            &first.path,
            &first.path,
            &mut None,
        )
        .await?
        .context("imported and linked")?;
    assert!(imported.success);
    let local = h.scanner.match_media_file(auto_match(&second)).await?;
    assert!(local.success, "{local:?}");
    h.stop().await
}

#[test]
fn a_provider_show_the_library_has_under_no_provider_entry_is_held_not_imported()
-> anyhow::Result<()> {
    on_big_stack("match-review-duplicate-title", duplicate_title_case)
}

async fn duplicate_title_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(true).await?;
    // Added by hand, so without a TVmaze id, and without the file's episode yet.
    let local = h.show("Severance", None).await?;
    h.episode(&local, 1, 2, "Half Loop").await?;
    let path = h.write("Severance.S01E01.mkv", b"one");

    let run = h.scan().await?;
    assert_counters_match_links(&h, &run).await?;
    assert_eq!((run.matched_count, run.unmatched_count), (0, 1));
    assert_eq!(shows(&h).await?.len(), 1);
    assert_eq!(provider.show_lookups.load(Ordering::SeqCst), 0);
    assert!(path.exists());
    let held = issues(&h, "MATCH_AMBIGUOUS").await?;
    assert_eq!(held.len(), 1);
    assert!(
        held[0].message.contains("already in the library"),
        "{}",
        held[0].message
    );
    h.stop().await
}

#[test]
fn a_large_catalogue_of_similar_shows_links_every_file_to_its_own_show() -> anyhow::Result<()> {
    on_big_stack("match-review-large", large_case)
}

async fn large_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(false).await?;
    // 40 filler shows of 50 episodes each, and two shows one of which is named inside the other.
    for n in 0..40 {
        let show = h
            .show(&format!("Filler Show {n:02}"), Some(2000 + n))
            .await?;
        for e in 1..=50 {
            h.episode(&show, 1, e, "Filler").await?;
        }
    }
    let trek = h.show("Star Trek", Some(1966)).await?;
    let discovery = h.show("Star Trek: Discovery", Some(2017)).await?;
    let mut expected = HashMap::new();
    for season in 1..=3 {
        for e in 1..=20 {
            let classic = h.episode(&trek, season, e, "Classic").await?;
            let disco = h.episode(&discovery, season, e, "Discovery").await?;
            let a = format!("Star Trek/Season {season:02}/Star.Trek.S{season:02}E{e:02}.mkv");
            let b = format!("Star.Trek.Discovery.S{season:02}E{e:02}.mkv");
            h.write(&a, a.as_bytes());
            h.write(&b, b.as_bytes());
            expected.insert(a, classic.id);
            expected.insert(b, disco.id);
        }
    }

    let run = h.scan().await?;
    assert_eq!(run.discovered_count, 120);
    assert_counters_match_links(&h, &run).await?;
    assert_eq!((run.matched_count, run.unmatched_count), (120, 0));
    let files = h.media_files().await?;
    for file in &files {
        let relative = Path::new(&file.path)
            .strip_prefix(&h.root)?
            .to_string_lossy()
            .replace('\\', "/");
        assert_eq!(
            file.episode_id.as_ref(),
            Some(&expected[&relative]),
            "{relative}"
        );
    }
    // A partial walk includes one repeated ID, but excludes 18 other linked files.
    let subset = files
        .iter()
        .take(102)
        .chain(files.first())
        .map(|f| f.id.clone())
        .collect();
    assert_eq!(
        h.scanner
            .persisted_match_count(&h.library.id, subset)
            .await?,
        102
    );
    assert_eq!(shows(&h).await?.len(), 42);
    assert_eq!(provider.searches.load(Ordering::SeqCst), 0);
    h.stop().await
}

#[test]
fn crisis_group_validates_coverage_before_import() -> anyhow::Result<()> {
    on_big_stack("crisis-coverage", crisis_case)
}

async fn crisis_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(false).await?;
    h.write("Crisis/Season 1/Crisis.S01E01.mkv", b"one");
    h.write(
        "Crisis/Season 1/Crisis.S01E13.World's.Best.Dad.mkv",
        b"thirteen",
    );
    let run = h.scan().await?;
    assert_counters_match_links(&h, &run).await?;
    assert_eq!(run.matched_count, 2, "{run:?}");
    assert_eq!(provider.searches.load(Ordering::SeqCst), 1);
    let imported = shows(&h).await?;
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].tvmaze_id, Some(3));
    h.stop().await
}

#[test]
fn tied_and_missing_episodes_never_import_a_show() -> anyhow::Result<()> {
    on_big_stack("crisis-tie", tie_case)
}

async fn tie_case() -> anyhow::Result<()> {
    let (h, provider) = tv_harness(false).await?;
    h.write("Crisis.S01E01.mkv", b"one");
    h.write("Severance.S01E99.mkv", b"missing");
    for _ in 0..2 {
        let run = h.scan().await?;
        assert_counters_match_links(&h, &run).await?;
        assert_eq!((run.matched_count, run.unmatched_count), (0, 2));
        assert_eq!(issues(&h, "MATCH_AMBIGUOUS").await?.len(), 1);
        assert_eq!(issues(&h, "MATCH_MISSING_EPISODE").await?.len(), 1);
        assert!(shows(&h).await?.is_empty());
        assert_eq!(provider.show_lookups.load(Ordering::SeqCst), 0);
    }
    h.stop().await
}

// ---- Copies, films and shows still being made ------------------------------------------------

#[test]
fn a_second_copy_is_held_instead_of_taking_the_episode_back_and_forth() -> anyhow::Result<()> {
    on_big_stack("match-review-copy", copy_case)
}

async fn copy_case() -> anyhow::Result<()> {
    let (h, _) = tv_harness(false).await?;
    let show = h.show("Severance", Some(2022)).await?;
    let pilot = h.episode(&show, 1, 1, "Good News About Hell").await?;
    h.write("one/Severance.S01E01.720p.mkv", b"small");
    h.write("two/Severance.S01E01.1080p.mkv", b"larger");

    let first = h.scan().await?;
    assert_eq!((first.matched_count, first.unmatched_count), (1, 1));
    let holder = |files: Vec<MediaFile>| {
        files
            .into_iter()
            .filter(|file| file.episode_id.as_deref() == Some(pilot.id.as_str()))
            .map(|file| file.id)
            .collect::<Vec<_>>()
    };
    let linked = holder(h.media_files().await?);
    assert_eq!(linked.len(), 1);
    // The next scan finds things as it left them.
    let again = h.scan().await?;
    assert_counters_match_links(&h, &again).await?;
    assert_eq!(holder(h.media_files().await?), linked);
    let held = issues(&h, "MATCH_DUPLICATE_COPY").await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].occurrence_count, 2);

    // Unmatching the first and choosing the other copy closes the issue.
    let other = held[0].media_file_id.clone().context("held file")?;
    h.scanner.unmatch_media_file(&linked[0]).await?;
    h.scanner
        .match_media_file(MatchRequest {
            media_file_id: other.clone(),
            episode_id: Some(pilot.id.clone()),
            ..Default::default()
        })
        .await?;
    assert_eq!(holder(h.media_files().await?), [other]);
    assert!(
        issues(&h, "MATCH_DUPLICATE_COPY").await?[0]
            .resolved_at
            .is_some()
    );
    h.stop().await
}

#[test]
fn a_film_takes_its_place_back_from_a_file_that_does_not_name_it() -> anyhow::Result<()> {
    on_big_stack("match-review-film", film_case)
}

async fn film_case() -> anyhow::Result<()> {
    let h = Harness::new("movies", "{title} ({year})/{title} ({year}).{ext}", false).await?;
    let film = h.movie("Dune", 2021).await?;
    let wrong = h
        .known_file(&h.write("Ted.2012.DVDRip.avi", b"ted"), None, None)
        .await?;
    let system = AuthUser::system_admin();
    h.scanner
        .link_movie(&system, &wrong.id, &h.library.id, &film.id, "auto", None)
        .await?;
    let right = h
        .known_file(&h.write("Dune.2021.1080p.mkv", b"dune"), None, None)
        .await?;
    let copy = h
        .known_file(&h.write("Dune (2021).mkv", b"again"), None, None)
        .await?;

    let result = h.scanner.match_media_file(auto_match(&right)).await?;
    assert_eq!(result.matched_id.as_deref(), Some(film.id.as_str()));
    let result = h.scanner.match_media_file(auto_match(&copy)).await?;
    assert_eq!(result.hold, Some(MatchHold::DuplicateCopy), "{result:?}");
    let linked: Vec<_> = h
        .media_files()
        .await?
        .into_iter()
        .filter(|file| file.movie_id.is_some())
        .map(|file| file.id)
        .collect();
    assert_eq!(linked, [right.id]);
    // The displaced file is no longer that film, and nothing guesses at what it is instead.
    let result = h.scanner.match_media_file(auto_match(&wrong)).await?;
    assert!(!result.success, "{result:?}");
    h.stop().await
}

#[test]
fn a_show_still_being_made_gains_episodes_without_enrolling_or_overwriting() -> anyhow::Result<()> {
    on_big_stack("match-review-refresh", refresh_case)
}

async fn refresh_case() -> anyhow::Result<()> {
    use crate::graphql::entities::{Episode, UpdateEpisodeInput, UpdateShowInput};
    let (h, provider) = tv_harness(false).await?;
    let pool = h.database.pool().clone();
    let show = h.show("Severance", Some(2022)).await?;
    Show::update_by_id(
        &pool,
        &show.id,
        UpdateShowInput {
            tvmaze_id: Some(Some(1)),
            status: Some(Some("Running".into())),
            ..Default::default()
        },
    )
    .await?;
    let announced = h.episode(&show, 1, 1, "TBA").await?;
    let named = h.episode(&show, 1, 2, "My own name").await?;
    Episode::update_by_id(
        &pool,
        &named.id,
        UpdateEpisodeInput {
            locked_fields: Some(Some(vec!["title".into()])),
            ..Default::default()
        },
    )
    .await?;

    let metadata = h.scanner.metadata_service().await?;
    assert_eq!(metadata.refresh_airing_shows(10).await?, 1);
    let mut episodes = Episode::query(pool.pool()).fetch_all().await?;
    episodes.sort_by_key(|episode| episode.episode);
    let summary: Vec<_> = episodes
        .iter()
        .map(|e| (e.episode, e.title.as_deref().unwrap_or(""), e.wanted))
        .collect();
    assert_eq!(
        summary,
        [
            (1, "Episode 1", announced.wanted),
            (2, "My own name", named.wanted),
            (3, "Episode 3", false),
        ]
    );
    assert_eq!(episodes[0].air_date.as_deref(), Some("2022-03-01"));
    // Read a moment ago, so it is not asked for again.
    assert_eq!(metadata.refresh_airing_shows(10).await?, 0);
    assert_eq!(provider.episode_lookups.load(Ordering::SeqCst), 1);
    h.stop().await
}
