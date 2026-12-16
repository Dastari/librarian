//! End-to-end acquisition recovery (#59) and scheduled premiere verification (#60).
//!
//! Exercises both **Torrent** (`MockIndexer`) and **Usenet / NZB** (`MockNewznab` +
//! `MockNewsServer`) against the real service stack with a controllable UTC clock, real
//! restarts, real synthetic FFmpeg videos, and zero external services or live credentials:
//!
//! - **#59 (Acquisition recovery)**:
//!   - unavailable releases -> filtered/unacceptable candidates -> corrupt downloads (broken
//!     `.torrent`, corrupt ZIP archive, unrepairable NZB) -> persisted failure reasons & bounded
//!     retries across restart -> blocklist & eligible alternative retry -> eventual success;
//!   - concurrent limits (`max_concurrent_grabs`), persisted clock-aware `hourly_search_budget`
//!     (surviving restart and replenishing when the clock advances), and cancellation
//!     (`cancelUsenetDownload`, `deleteTorrent`, unmonitoring / pass `CancellationToken`);
//!   - duplicate active job & duplicate import prevention across restart;
//!   - ambiguous import surfacing for manual review (`postProcessStatus = "needs_review"`,
//!     `PendingFileMatch` with ambiguity reason, open `import_review` notification, no silent
//!     mis-import, no duplicate grab).
//! - **#60 (Scheduled premieres from enrolment through playback)**:
//!   - synthetic two-episode premiere series + untouched unrelated existing show;
//!   - controllable clock exercising non-UTC air stamps (negative & positive offsets crossing UTC
//!     midnight), date-only records, grace period, late availability, backoff retries, corrupt
//!     first release then good releases, real FFmpeg playback streaming over `/api/media/...`,
//!     and real restart asserting zero duplicate grabs or imports — for both Torrent and NZB.

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use common::mock_indexer::{MockIndexer, PayloadFile};
use common::{ACCESS_COOKIE, GqlClient, TestApp, TestAppOptions};
use librarian::jobs::auto_download::{self, HuntScope};
use librarian::jobs::auto_recovery::{Clock, RetryStateMap};
use librarian::jobs::auto_trail::Trigger;
use librarian::jobs::download_monitor;
use librarian::services::usenet::mock_server::MockNewsServer;
use librarian::services::usenet::yenc;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const SETTLE: Duration = Duration::from_secs(90);
const NEWZNAB_API_KEY: &str = "synthetic-newznab-key";
const NEWS_USER: &str = "synthetic-news-user";
const NEWS_PASSWORD: &str = "synthetic-news-pass";

// ---------------------------------------------------------------------------
// Controllable test clock
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TestClock {
    current: Arc<RwLock<DateTime<Utc>>>,
}

impl TestClock {
    fn at(rfc3339: &str) -> Self {
        let instant = DateTime::parse_from_rfc3339(rfc3339)
            .expect("valid test timestamp")
            .with_timezone(&Utc);
        Self {
            current: Arc::new(RwLock::new(instant)),
        }
    }

    fn now(&self) -> DateTime<Utc> {
        *self.current.read().expect("clock lock")
    }

    fn set(&self, rfc3339: &str) {
        let instant = DateTime::parse_from_rfc3339(rfc3339)
            .expect("valid test timestamp")
            .with_timezone(&Utc);
        *self.current.write().expect("clock lock") = instant;
    }

    fn advance(&self, delta: ChronoDuration) {
        let mut guard = self.current.write().expect("clock lock");
        *guard += delta;
    }

    fn as_clock(&self) -> Clock {
        let current = Arc::clone(&self.current);
        Clock::from_fn(move || *current.read().expect("clock lock"))
    }
}

// ---------------------------------------------------------------------------
// Synthetic real playable video helper (fast 2s H.264/AAC MKV)
// ---------------------------------------------------------------------------

fn synthetic_video(dir: &Path, name: &str, freq_hz: u32) -> Vec<u8> {
    let path = dir.join(name);
    let binary = std::env::var("LIBRARIAN_ACCEPTANCE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    let output = Command::new(binary)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=10",
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={freq_hz}:sample_rate=44100"),
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "48k",
            path.to_str().expect("video path"),
        ])
        .output()
        .expect("ffmpeg must be available for synthetic playable media");
    assert!(
        output.status.success(),
        "ffmpeg failed for {name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(&path).expect("read generated video")
}

// ---------------------------------------------------------------------------
// Local mock Newznab indexer (synthetic NZB fixtures, loopback only)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct NzbFixture {
    id: String,
    guid: String,
    title: String,
    size: u64,
    category: u32,
    nzb: Vec<u8>,
}

#[derive(Default)]
struct NewznabState {
    releases: Vec<NzbFixture>,
    search_queries: Vec<String>,
    nzb_fetches: usize,
}

struct MockNewznab {
    base_url: String,
    api_url: String,
    state: Arc<Mutex<NewznabState>>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockNewznab {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(NewznabState::default()));
        let app = Router::new()
            .route("/api", get(newznab_api))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock newznab");
        let addr = listener.local_addr().expect("newznab addr");
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            api_url: format!("http://127.0.0.1:{}/api", addr.port()),
            state,
            shutdown: Some(tx),
        }
    }

    fn add(&self, release: NzbFixture) {
        self.state
            .lock()
            .expect("newznab lock")
            .releases
            .push(release);
    }

    fn clear(&self) {
        self.state.lock().expect("newznab lock").releases.clear();
    }

    fn searches_matching(&self, needle: &str) -> usize {
        self.state
            .lock()
            .expect("newznab lock")
            .search_queries
            .iter()
            .filter(|q| {
                q.to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
            })
            .count()
    }

    fn total_searches(&self) -> usize {
        self.state
            .lock()
            .expect("newznab lock")
            .search_queries
            .len()
    }
}

impl Drop for MockNewznab {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn newznab_api(
    State(state): State<Arc<Mutex<NewznabState>>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let kind = params.get("t").map(String::as_str).unwrap_or("");
    if kind == "caps" {
        return (
            [("content-type", "application/xml")],
            r#"<?xml version="1.0" encoding="UTF-8"?>
<caps>
  <searching>
    <search available="yes" supportedParams="q"/>
    <tv-search available="yes" supportedParams="q,season,ep"/>
  </searching>
  <categories>
    <category id="5000" name="TV"/>
  </categories>
</caps>"#
                .to_string(),
        )
            .into_response();
    }
    if params.get("apikey").map(String::as_str) != Some(NEWZNAB_API_KEY) {
        return (
            StatusCode::OK,
            [("content-type", "application/xml")],
            r#"<?xml version="1.0"?><error code="100" description="Incorrect user credentials"/>"#,
        )
            .into_response();
    }
    if kind == "get" {
        let id = params.get("id").map(String::as_str).unwrap_or("");
        let mut guard = state.lock().expect("newznab lock");
        guard.nzb_fetches += 1;
        return match guard.releases.iter().find(|r| r.id == id) {
            Some(release) => {
                ([("content-type", "application/x-nzb")], release.nzb.clone()).into_response()
            }
            None => (StatusCode::NOT_FOUND, "missing nzb").into_response(),
        };
    }

    let q = params.get("q").cloned().unwrap_or_default();
    let season = params.get("season").cloned();
    let ep = params.get("ep").cloned();
    let mut guard = state.lock().expect("newznab lock");
    guard.search_queries.push(format!(
        "{q} s={} e={}",
        season.as_deref().unwrap_or(""),
        ep.as_deref().unwrap_or("")
    ));
    let terms: Vec<String> = q
        .split_whitespace()
        .map(|part| part.to_ascii_lowercase())
        .collect();
    let mut items = String::new();
    for release in &guard.releases {
        let hay = release.title.to_ascii_lowercase();
        let ok = terms.iter().all(|term| hay.contains(term));
        if !ok {
            continue;
        }
        let link = format!(
            "http://{host}/api?t=get&amp;id={id}&amp;apikey={NEWZNAB_API_KEY}",
            host = params
                .get("_host")
                .map(String::as_str)
                .unwrap_or("127.0.0.1"),
            id = xml_escape(&release.id)
        );
        // Note: `link` is overwritten with the actual mock base URL by the caller via `guid`/`id`
        // below; use relative-free full URL stored in the release's `nzb` endpoint.
        let _ = link;
        items.push_str(&format!(
            r#"<item>
  <title>{title}</title>
  <guid isPermaLink="false">{guid}</guid>
  <link>{api}?t=get&amp;id={id}&amp;apikey={NEWZNAB_API_KEY}</link>
  <pubDate>Tue, 10 Nov 2026 02:00:00 +0000</pubDate>
  <enclosure url="{api}?t=get&amp;id={id}&amp;apikey={NEWZNAB_API_KEY}" length="{size}" type="application/x-nzb"/>
  <newznab:attr name="category" value="{cat}"/>
  <newznab:attr name="size" value="{size}"/>
</item>"#,
            title = xml_escape(&release.title),
            guid = xml_escape(&release.guid),
            api = xml_escape(&release.guid_api_base()),
            id = xml_escape(&release.id),
            size = release.size,
            cat = release.category,
        ));
    }
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
<channel>{items}</channel></rss>"#
    );
    ([("content-type", "application/xml")], body).into_response()
}

impl NzbFixture {
    fn guid_api_base(&self) -> String {
        // Store the mock server's API URL as a prefix in `guid` (`http://127.0.0.1:PORT/details/<id>`).
        let url = url::Url::parse(&self.guid).expect("fixture guid url");
        format!(
            "{}://{}:{}/api",
            url.scheme(),
            url.host_str().expect("host"),
            url.port().expect("port")
        )
    }
}

async fn post_nzb_file(server: &MockNewsServer, tag: &str, name: &str, data: &[u8]) -> String {
    let part_size = 32 * 1024usize;
    let total = data.len() as u64;
    let mut segments = String::new();
    let chunks: Vec<&[u8]> = data.chunks(part_size).collect();
    let count = chunks.len();
    for (index, chunk) in chunks.into_iter().enumerate() {
        let number = index + 1;
        let begin = (index * part_size) as u64 + 1;
        let end = begin + chunk.len() as u64 - 1;
        let id = format!("{tag}.{number}@fixture.invalid");
        let article = if count == 1 {
            yenc::encode_single(name, chunk)
        } else {
            yenc::encode_part(name, chunk, number as u32, count as u32, begin, end, total)
        };
        server.put(id.clone(), article).await;
        segments.push_str(&format!(
            r#"<segment bytes="{}" number="{number}">{id}</segment>"#,
            chunk.len()
        ));
    }
    format!(
        r#"<file poster="fixture@invalid" date="1794276000" subject="fixture &quot;{name}&quot; (1/{count})"><groups><group>alt.binaries.test</group></groups><segments>{segments}</segments></file>"#
    )
}

fn build_nzb(files: &[String]) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">{}</nzb>"#,
        files.join("\n")
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Shared GraphQL / app helpers
// ---------------------------------------------------------------------------

async fn set_setting(admin: &mut GqlClient, key: &str, value: &str, category: &str) {
    let existing = admin
        .query(
            "query S($key: String!) { appSettings(where: { key: { eq: $key } }) { edges { node { id } } } }",
            json!({ "key": key }),
        )
        .await;
    let id = existing["appSettings"]["edges"]
        .as_array()
        .and_then(|edges| edges.first())
        .and_then(|edge| edge["node"]["id"].as_str())
        .map(str::to_string);
    if let Some(id) = id {
        let res = admin
            .query(
                "mutation U($id: String!, $input: UpdateAppSettingInput!) { updateAppSetting(id: $id, input: $input) { success error } }",
                json!({ "id": id, "input": { "value": value } }),
            )
            .await;
        assert_eq!(res["updateAppSetting"]["success"], true, "{res}");
    } else {
        let res = admin
            .query(
                "mutation C($input: CreateAppSettingInput!) { createAppSetting(input: $input) { success error } }",
                json!({ "input": { "key": key, "value": value, "category": category } }),
            )
            .await;
        assert_eq!(res["createAppSetting"]["success"], true, "{res}");
    }
}

async fn create_tv_library(
    app: &TestApp,
    admin: &mut GqlClient,
    name: &str,
    sub: &str,
) -> (String, String) {
    let path = app.path(&format!("media/{sub}"));
    std::fs::create_dir_all(&path).expect("library dir");
    let path_str = path.to_string_lossy().to_string();
    let owner = admin.user_id.clone().expect("admin user id");
    let created = admin
        .query(
            "mutation L($input: CreateLibraryInput!) { createLibrary(input: $input) { success error library { id } } }",
            json!({ "input": {
                "userId": owner,
                "name": name,
                "path": path_str,
                "libraryType": "tv",
                "autoScan": false,
                "autoOrganize": false,
                "namingPattern": "{show}/Season {season:02}/{show} - S{season:02}E{episode:02} - {title}.{ext}",
                "scanIntervalMinutes": 60,
                "watchForChanges": false,
                "scanning": false,
            }}),
        )
        .await;
    assert_eq!(created["createLibrary"]["success"], true, "{created}");
    (
        created["createLibrary"]["library"]["id"]
            .as_str()
            .expect("library id")
            .to_string(),
        path_str,
    )
}

async fn create_profile(admin: &mut GqlClient, name: &str, overrides: Value) -> String {
    let mut input = json!({
        "name": name,
        "isDefault": false,
        "isBuiltin": false,
        "allowSeasonPacks": false,
        "allowedResolutions": ["1080p"],
        "preferredResolutions": ["1080p"],
        "allowedSources": [],
        "preferredSources": [],
        "allowedCodecs": [],
        "preferredCodecs": [],
        "allowedAudio": [],
        "preferredAudio": [],
        "allowedHdr": [],
        "preferredHdr": [],
        "allowedAudioFormats": [],
        "preferredAudioFormats": [],
        "requiredKeywords": [],
        "forbiddenKeywords": [],
        "preferredKeywords": [],
        "allowUpgrades": false,
        "requireSeeds": false,
        "preferFreeleech": false,
    });
    for (k, v) in overrides.as_object().expect("overrides object") {
        input[k] = v.clone();
    }
    let created = admin
        .query(
            "mutation P($input: CreateQualityProfileInput!) { createQualityProfile(input: $input) { success error qualityProfile { id } } }",
            json!({ "input": input }),
        )
        .await;
    assert_eq!(
        created["createQualityProfile"]["success"], true,
        "{created}"
    );
    created["createQualityProfile"]["qualityProfile"]["id"]
        .as_str()
        .expect("profile id")
        .to_string()
}

async fn add_torznab_source(admin: &mut GqlClient, indexer: &MockIndexer) -> String {
    let created = admin
        .query(
            "mutation S($input: CreateSourceInput!) { createSource(input: $input) { success error source { id } } }",
            json!({ "input": {
                "name": "Synthetic Torznab",
                "definitionId": "torznab",
                "sourceType": "TORRENT_INDEXER",
                "enabled": true,
                "priority": 1,
                "siteUrl": indexer.base_url,
                "apiUrl": indexer.api_url,
                "supportsSearch": true,
                "supportsTvSearch": true,
                "supportsMovieSearch": true,
                "supportsMusicSearch": false,
                "supportsBookSearch": false,
                "supportsRss": false,
                "credentials": [
                    { "key": "ApiKey", "value": indexer.api_key },
                    { "key": "ApiUrl", "value": indexer.api_url }
                ]
            }}),
        )
        .await;
    assert_eq!(created["createSource"]["success"], true, "{created}");
    created["createSource"]["source"]["id"]
        .as_str()
        .expect("source id")
        .to_string()
}

async fn add_newznab_source(admin: &mut GqlClient, indexer: &MockNewznab) -> String {
    let created = admin
        .query(
            "mutation S($input: CreateSourceInput!) { createSource(input: $input) { success error source { id } } }",
            json!({ "input": {
                "name": "Synthetic Newznab",
                "definitionId": "newznab",
                "sourceType": "USENET_INDEXER",
                "enabled": true,
                "priority": 1,
                "siteUrl": indexer.base_url,
                "apiUrl": indexer.api_url,
                "supportsSearch": true,
                "supportsTvSearch": true,
                "supportsMovieSearch": false,
                "supportsMusicSearch": false,
                "supportsBookSearch": false,
                "supportsRss": false,
                "credentials": [
                    { "key": "ApiKey", "value": NEWZNAB_API_KEY },
                    { "key": "ApiUrl", "value": indexer.api_url }
                ]
            }}),
        )
        .await;
    assert_eq!(created["createSource"]["success"], true, "{created}");
    created["createSource"]["source"]["id"]
        .as_str()
        .expect("source id")
        .to_string()
}

async fn add_news_server(admin: &mut GqlClient, port: u16) -> String {
    let created = admin
        .query(
            "mutation U($input: CreateUsenetServerInput!) { createUsenetServer(input: $input) { success error usenetServer { id } } }",
            json!({ "input": {
                "name": "Synthetic NNTP",
                "host": "127.0.0.1",
                "port": port,
                "useSsl": false,
                "username": NEWS_USER,
                "encryptedPassword": NEWS_PASSWORD,
                "connections": 2,
                "priority": 1,
                "enabled": true,
                "errorCount": 0,
            }}),
        )
        .await;
    assert_eq!(created["createUsenetServer"]["success"], true, "{created}");
    created["createUsenetServer"]["usenetServer"]["id"]
        .as_str()
        .expect("server id")
        .to_string()
}

async fn create_show(
    admin: &mut GqlClient,
    library_id: &str,
    name: &str,
    mode: &str,
    profile_id: Option<&str>,
) -> String {
    let owner = admin.user_id.clone().expect("owner");
    let created = admin
        .query(
            "mutation S($input: CreateShowInput!) { createShow(input: $input) { success error show { id } } }",
            json!({ "input": {
                "libraryId": library_id,
                "userId": owner,
                "name": name,
                "genres": [],
                "autoDownload": mode != "NONE",
                "autoDownloadMode": mode,
                "qualityProfileId": profile_id,
            }}),
        )
        .await;
    assert_eq!(created["createShow"]["success"], true, "{created}");
    created["createShow"]["show"]["id"]
        .as_str()
        .expect("show id")
        .to_string()
}

async fn create_episode(
    admin: &mut GqlClient,
    show_id: &str,
    season: i32,
    episode: i32,
    title: &str,
    air_date: Option<&str>,
    air_stamp: Option<&str>,
    wanted: bool,
) -> String {
    let created = admin
        .query(
            "mutation E($input: CreateEpisodeInput!) { createEpisode(input: $input) { success error episode { id } } }",
            json!({ "input": {
                "showId": show_id,
                "season": season,
                "episode": episode,
                "title": title,
                "airDate": air_date,
                "airStamp": air_stamp,
                "wanted": wanted,
                "ignored": false,
            }}),
        )
        .await;
    assert_eq!(created["createEpisode"]["success"], true, "{created}");
    created["createEpisode"]["episode"]["id"]
        .as_str()
        .expect("episode id")
        .to_string()
}

async fn episode_row(admin: &mut GqlClient, id: &str) -> Value {
    admin
        .query(
            "query E($id: String!) { episode(id: $id) { id season episode title wanted mediaFileId } }",
            json!({ "id": id }),
        )
        .await["episode"]
        .clone()
}

async fn wait_for_torrent_post_process(admin: &mut GqlClient, info_hash: &str) -> Value {
    admin
        .wait_until(
            SETTLE,
            &format!("torrent {info_hash} post-process"),
            "query T($h: String!) { torrents(where: { infoHash: { eq: $h } }) { edges { node { id infoHash name state postProcessStatus postProcessError } } } }",
            json!({ "h": info_hash }),
            |data| {
                data["torrents"]["edges"]
                    .as_array()
                    .and_then(|edges| edges.first())
                    .is_some_and(|edge| !edge["node"]["postProcessStatus"].is_null())
            },
        )
        .await["torrents"]["edges"][0]["node"]
        .clone()
}

async fn wait_for_usenet_state(admin: &mut GqlClient, title: &str, expected_state: &str) -> Value {
    admin
        .wait_until(
            SETTLE,
            &format!("usenet '{title}' -> {expected_state}"),
            "query U { usenetDownloads { edges { node { id nzbName state postProcessStatus errorMessage retryCount downloadPath episodeId } } } }",
            json!({}),
            |data| {
                data["usenetDownloads"]["edges"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|edge| {
                        edge["node"]["nzbName"] == title
                            && edge["node"]["state"] == expected_state
                    })
            },
        )
        .await["usenetDownloads"]["edges"]
        .as_array()
        .expect("usenet edges")
        .iter()
        .find(|edge| {
            edge["node"]["nzbName"] == title && edge["node"]["state"] == expected_state
        })
        .expect("matching usenet row")["node"]
        .clone()
}

async fn verify_stream_playback(
    app: &TestApp,
    admin: &mut GqlClient,
    file_id: &str,
    expected: &[u8],
) {
    // Wait for ffprobe analysis to finish on the imported file.
    admin
        .wait_until(
            Duration::from_secs(30),
            &format!("ffprobe analysis for mediaFile {file_id}"),
            "query M($id: String!) { mediaFile(id: $id) { id analyzedAt videoCodec audioCodec duration } }",
            json!({ "id": file_id }),
            |data| data["mediaFile"]["analyzedAt"].is_string(),
        )
        .await;

    let response = reqwest::Client::new()
        .get(format!("{}/api/media/{file_id}/stream", app.base_url))
        .header(
            "Cookie",
            format!(
                "{ACCESS_COOKIE}={}",
                admin
                    .cookies
                    .get(ACCESS_COOKIE)
                    .expect("access cookie for playback")
            ),
        )
        .send()
        .await
        .expect("stream request");
    assert!(
        response.status().is_success(),
        "stream failed with {}",
        response.status()
    );
    let body = response.bytes().await.expect("stream body");
    assert_eq!(
        body.as_ref(),
        expected,
        "streamed video bytes must match imported media"
    );
}

async fn all_torrents(admin: &mut GqlClient) -> Vec<Value> {
    admin
        .query(
            "query { torrents { edges { node { id infoHash name state postProcessStatus postProcessError episodeId } } } }",
            json!({}),
        )
        .await["torrents"]["edges"]
        .as_array()
        .expect("torrent edges")
        .iter()
        .map(|edge| edge["node"].clone())
        .collect()
}

async fn all_usenet(admin: &mut GqlClient) -> Vec<Value> {
    admin
        .query(
            "query { usenetDownloads { edges { node { id nzbName state postProcessStatus errorMessage episodeId } } } }",
            json!({}),
        )
        .await["usenetDownloads"]["edges"]
        .as_array()
        .expect("usenet edges")
        .iter()
        .map(|edge| edge["node"].clone())
        .collect()
}

async fn all_media_files(admin: &mut GqlClient, library_id: &str) -> Vec<Value> {
    admin
        .query(
            "query M($lib: String!) { mediaFiles(where: { libraryId: { eq: $lib } }) { edges { node { id path episodeId } } } }",
            json!({ "lib": library_id }),
        )
        .await["mediaFiles"]["edges"]
        .as_array()
        .expect("media file edges")
        .iter()
        .map(|edge| edge["node"].clone())
        .collect()
}

async fn blocklist_entries(admin: &mut GqlClient) -> Vec<Value> {
    admin
        .query(
            "query { releaseBlocklists { edges { node { id infoHash guid title reason showId } } } }",
            json!({}),
        )
        .await["releaseBlocklists"]["edges"]
        .as_array()
        .expect("blocklist edges")
        .iter()
        .map(|edge| edge["node"].clone())
        .collect()
}

// ===========================================================================
// #59 Test 1: Torrent recovery — unavailable, filtered, broken grab, corrupt
// archive, alternative retry, eventual success, and bounded retries across restart
// ===========================================================================

#[test]
fn torrent_recovery_unavailable_filtered_corrupt_alternatives_and_bounded_retries_across_restart() {
    common::run_app_test(|| async {
        let clock = TestClock::at("2026-11-10T10:00:00Z");
        let media_tmp = tempfile::tempdir().expect("media tmp");
        let good_video = synthetic_video(media_tmp.path(), "recover_e01.mkv", 440);

        let indexer = MockIndexer::start().await;
        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            auto_download_clock: Some(clock.as_clock()),
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(&mut admin, "auto_download.enabled", "true", "auto_download").await;
        set_setting(
            &mut admin,
            "auto_download.max_retries_per_target",
            "2",
            "auto_download",
        )
        .await;

        let (library_id, _library_path) =
            create_tv_library(&app, &mut admin, "Recovery TV", "tv").await;
        add_torznab_source(&mut admin, &indexer).await;
        let profile = create_profile(
            &mut admin,
            "1080p Only",
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;
        let show = create_show(
            &mut admin,
            &library_id,
            "Phoenix Saga",
            "WANTED",
            Some(&profile),
        )
        .await;
        let ep1 = create_episode(
            &mut admin,
            &show,
            1,
            1,
            "Ashes",
            Some("2026-11-09"),
            Some("2026-11-09T00:00:00Z"),
            true,
        )
        .await;

        // 1. Unavailable release: nothing on indexer.
        let unavailable = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("unavailable pass");
        assert_eq!(unavailable.unavailable, 1);
        assert_eq!(unavailable.grabbed, 0);

        // 2. No acceptable candidates (720p rejected by 1080p profile).
        indexer
            .add_release(
                "Phoenix Saga S01E01 720p WEB-DL x264-LOW",
                "Phoenix.Saga.S01E01.720p.mkv",
                32 * 1024,
            )
            .await;
        let filtered = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("filtered pass");
        assert_eq!(filtered.filtered, 1);
        assert_eq!(filtered.grabbed, 0);

        // 3. Top-ranked release has corrupt .torrent bytes, #2 is a corrupt ZIP archive:
        //    in-pass fallback must blocklist the broken .torrent and grab #2!
        let broken_torrent_hash = "1111111111111111111111111111111111111111";
        indexer.add_broken_torrent_release(
            "Phoenix Saga S01E01 1080p WEB-DL x264-BROKENMETA",
            broken_torrent_hash,
            Some(b"not-valid-bencode".to_vec()),
            90,
        );
        let corrupt_zip = indexer
            .add_corrupt_zip_release(
                "Phoenix Saga S01E01 1080p WEB-DL x264-BADZIP",
                "Phoenix.Saga.S01E01.BADZIP",
                "Phoenix.Saga.S01E01.zip",
            )
            .await;
        indexer.amend_last(|r| r.seeders = 50);

        let fallback_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("fallback pass");
        assert_eq!(fallback_pass.failed, 1, "broken .torrent attempt recorded");
        assert_eq!(
            fallback_pass.grabbed, 1,
            "eligible alternative grabbed in the same pass"
        );
        let bl = blocklist_entries(&mut admin).await;
        assert!(
            bl.iter().any(|row| row["infoHash"] == broken_torrent_hash),
            "broken .torrent must be blocklisted: {bl:?}"
        );

        // Wait for the corrupt ZIP torrent to download and fail extraction.
        let bad_zip_row = wait_for_torrent_post_process(&mut admin, &corrupt_zip.info_hash).await;
        assert_eq!(
            bad_zip_row["postProcessStatus"], "failed",
            "corrupt archive must mark postProcessStatus = failed: {bad_zip_row}"
        );

        // Now add the eventual good release (lower seeders than the bad ones, so only picked
        // once the corrupt ZIP is blocklisted).
        let good_release = indexer
            .add_release_with_files(
                "Phoenix Saga S01E01 1080p WEB-DL x264-GOOD",
                None,
                &[PayloadFile::with_contents(
                    "Phoenix.Saga.S01E01.1080p.mkv",
                    good_video.clone(),
                )],
            )
            .await;
        indexer.amend_last(|r| r.seeders = 10);

        // Run retry sweep: blocklists corrupt ZIP, persists attempt 1, re-hunts and grabs GOOD.
        download_monitor::run_retry_sweep_at(&app.services, 15, 7, clock.now(), None)
            .await
            .expect("retry sweep");
        let bl = blocklist_entries(&mut admin).await;
        assert!(
            bl.iter()
                .any(|row| row["infoHash"] == corrupt_zip.info_hash),
            "corrupt ZIP release must be blocklisted: {bl:?}"
        );

        let good_row = wait_for_torrent_post_process(&mut admin, &good_release.info_hash).await;
        assert_eq!(good_row["postProcessStatus"], "completed", "{good_row}");
        let ep1_after = episode_row(&mut admin, &ep1).await;
        let file_id = ep1_after["mediaFileId"]
            .as_str()
            .expect("episode linked after recovery");
        verify_stream_playback(&app, &mut admin, file_id, &good_video).await;

        // 4. Bounded retries persisted across a REAL restart:
        //    Add episode 2 with two broken releases (max_retries_per_target = 2).
        let ep2 = create_episode(
            &mut admin,
            &show,
            1,
            2,
            "Embers",
            Some("2026-11-09"),
            Some("2026-11-09T00:00:00Z"),
            true,
        )
        .await;
        indexer.add_broken_torrent_release(
            "Phoenix Saga S01E02 1080p WEB-DL x264-BROKEN1",
            "2222222222222222222222222222222222222222",
            Some(b"bad1".to_vec()),
            80,
        );
        indexer.add_broken_torrent_release(
            "Phoenix Saga S01E02 1080p WEB-DL x264-BROKEN2",
            "3333333333333333333333333333333333333333",
            Some(b"bad2".to_vec()),
            70,
        );
        let ep2_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ep2.clone()),
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("ep2 failing pass");
        assert_eq!(ep2_pass.failed, 2);
        assert_eq!(ep2_pass.grabbed, 0);

        // Restart the real server and verify bounded retry exhaustion + reason persisted.
        let app = app
            .restart(TestAppOptions {
                with_auto_download: true,
                auto_download_clock: Some(clock.as_clock()),
                ..Default::default()
            })
            .await;
        let mut admin = app.login_admin().await;
        let retry_map = RetryStateMap::load(&app.db).await;
        let ep2_state = retry_map
            .get(&format!("episode:{ep2}"))
            .expect("retry state persisted across restart");
        assert_eq!(ep2_state.attempts, 2);
        assert!(ep2_state.exhausted);
        assert!(!ep2_state.last_reason.is_empty());

        // Even with a fresh release now present, an automatic pass must NOT retry exhausted ep2.
        let ep2_good = indexer
            .add_release_with_files(
                "Phoenix Saga S01E02 1080p WEB-DL x264-LATEGOOD",
                None,
                &[PayloadFile::with_contents(
                    "Phoenix.Saga.S01E02.1080p.mkv",
                    good_video.clone(),
                )],
            )
            .await;
        let searches_before = indexer.total_searches();
        let skipped = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ep2.clone()),
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("exhausted sweep");
        assert_eq!(
            skipped.searched, 0,
            "exhausted target must not be retried automatically"
        );
        assert_eq!(indexer.total_searches(), searches_before);

        // A manual search resets exhaustion and succeeds.
        let manual = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ep2.clone()),
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Manual,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("manual retry");
        assert_eq!(manual.grabbed, 1);
        let ep2_good_row = wait_for_torrent_post_process(&mut admin, &ep2_good.info_hash).await;
        assert_eq!(
            ep2_good_row["postProcessStatus"], "completed",
            "{ep2_good_row}"
        );

        app.shutdown().await;
        indexer.shutdown().await;
    });
}

// ===========================================================================
// #59 Test 2: NZB recovery (corrupt NZB -> blocklisted -> alternative ->
// success) and cancellation (cancelUsenetDownload survives restart)
// ===========================================================================

#[test]
fn nzb_recovery_corrupt_download_retries_alternative_and_cancellation() {
    common::run_app_test(|| async {
        let clock = TestClock::at("2026-11-10T10:00:00Z");
        let media_tmp = tempfile::tempdir().expect("media tmp");
        let good_video = synthetic_video(media_tmp.path(), "nzb_recover.mkv", 520);

        let news = MockNewsServer::start(Some(NEWS_USER), Some(NEWS_PASSWORD)).await;
        let indexer = MockNewznab::start().await;

        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            fast_auto_download: true,
            auto_download_clock: Some(clock.as_clock()),
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        // Start with auto_download disabled while we set up, then enable.
        let (library_id, _library_path) =
            create_tv_library(&app, &mut admin, "Usenet Recovery TV", "tv-nzb").await;
        add_newznab_source(&mut admin, &indexer).await;
        add_news_server(&mut admin, news.port).await;
        let profile = create_profile(
            &mut admin,
            "1080p NZB",
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;
        let show = create_show(
            &mut admin,
            &library_id,
            "Signal Drift",
            "WANTED",
            Some(&profile),
        )
        .await;
        let ep1 = create_episode(
            &mut admin,
            &show,
            1,
            1,
            "Static",
            Some("2026-11-09"),
            Some("2026-11-09T00:00:00Z"),
            true,
        )
        .await;

        // First NZB has missing articles and no PAR2 -> corrupt/unrepairable failure.
        let corrupt_title = "Signal Drift S01E01 1080p WEB-DL x264-CORRUPTNZB";
        let corrupt_nzb = build_nzb(&[
            r#"<file poster="fixture@invalid" date="1794276000" subject="fixture &quot;Signal.Drift.S01E01.mkv&quot; (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="16384" number="1">missing.article.1@fixture.invalid</segment></segments></file>"#.to_string(),
        ]);
        indexer.add(NzbFixture {
            id: "nzb-corrupt-1".into(),
            guid: format!("{}/details/nzb-corrupt-1", indexer.base_url),
            title: corrupt_title.into(),
            size: 500 * 1024 * 1024,
            category: 5000,
            nzb: corrupt_nzb,
        });

        // Trigger initial hunt: grabs corrupt NZB.
        let first = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ep1.clone()),
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Manual,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("first nzb hunt");
        assert_eq!(first.grabbed, 1);

        let failed_row = wait_for_usenet_state(&mut admin, corrupt_title, "failed").await;
        let reason = failed_row["errorMessage"]
            .as_str()
            .expect("persisted failure reason");
        assert!(
            reason.contains("missing") || reason.contains("damaged") || reason.contains("no files"),
            "unexpected failure reason: {reason}"
        );

        // Now an eligible alternative NZB becomes available and automation is enabled.
        let good_title = "Signal Drift S01E01 1080p WEB-DL x264-GOODNZB";
        let good_file_xml =
            post_nzb_file(&news, "good1", "Signal.Drift.S01E01.mkv", &good_video).await;
        indexer.add(NzbFixture {
            id: "nzb-good-1".into(),
            guid: format!("{}/details/nzb-good-1", indexer.base_url),
            title: good_title.into(),
            size: good_video.len() as u64,
            category: 5000,
            nzb: build_nzb(&[good_file_xml]),
        });
        set_setting(&mut admin, "auto_download.enabled", "true", "auto_download").await;

        // Run retry sweep: picks up failed Usenet download, persists attempt, re-hunts alternative!
        download_monitor::run_retry_sweep_at(&app.services, 15, 7, clock.now(), None)
            .await
            .expect("usenet retry sweep");
        let completed_row = wait_for_usenet_state(&mut admin, good_title, "completed").await;
        assert_eq!(
            completed_row["postProcessStatus"], "completed",
            "{completed_row}"
        );
        let ep1_after = episode_row(&mut admin, &ep1).await;
        let file_id = ep1_after["mediaFileId"].as_str().expect("linked ep1");
        verify_stream_playback(&app, &mut admin, file_id, &good_video).await;

        // Turn automation off before testing explicit cancellation + restart.
        set_setting(
            &mut admin,
            "auto_download.enabled",
            "false",
            "auto_download",
        )
        .await;

        // Episode 2: queue an NZB whose server is paused/unreachable so it stays queued/retrying,
        // then cancel it via `cancelUsenetDownload(id, blocklist: true)` and restart!
        let ep2 = create_episode(
            &mut admin,
            &show,
            1,
            2,
            "Silence",
            Some("2026-11-09"),
            Some("2026-11-09T00:00:00Z"),
            true,
        )
        .await;
        // Stop the news server temporarily so the download remains queued/retrying rather than
        // completing before we cancel it.
        let dead_port = common::free_port();
        // Disable reachable news server and add unreachable one.
        let servers = admin
            .query(
                "query { usenetServers { edges { node { id } } } }",
                json!({}),
            )
            .await;
        for edge in servers["usenetServers"]["edges"].as_array().unwrap() {
            let sid = edge["node"]["id"].as_str().unwrap();
            admin
                .query(
                    "mutation U($id: String!, $input: UpdateUsenetServerInput!) { updateUsenetServer(id: $id, input: $input) { success } }",
                    json!({ "id": sid, "input": { "enabled": false } }),
                )
                .await;
        }
        add_news_server(&mut admin, dead_port).await;

        let cancel_title = "Signal Drift S01E02 1080p WEB-DL x264-TOCANCEL";
        let cancel_guid = format!("{}/details/nzb-cancel-2", indexer.base_url);
        let cancel_file_xml =
            post_nzb_file(&news, "cancel2", "Signal.Drift.S01E02.mkv", &good_video).await;
        indexer.add(NzbFixture {
            id: "nzb-cancel-2".into(),
            guid: cancel_guid.clone(),
            title: cancel_title.into(),
            size: good_video.len() as u64,
            category: 5000,
            nzb: build_nzb(&[cancel_file_xml]),
        });
        let queued = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ep2.clone()),
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Manual,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("queue cancellable nzb");
        assert_eq!(queued.grabbed, 1);

        let dl = all_usenet(&mut admin)
            .await
            .into_iter()
            .find(|row| row["nzbName"] == cancel_title)
            .expect("queued usenet row");
        let dl_id = dl["id"].as_str().expect("dl id").to_string();

        let cancelled = admin
            .query(
                "mutation C($id: String!) { cancelUsenetDownload(id: $id, blocklist: true) { success error blocklisted } }",
                json!({ "id": dl_id }),
            )
            .await;
        assert_eq!(
            cancelled["cancelUsenetDownload"]["success"], true,
            "{cancelled}"
        );
        assert_eq!(
            cancelled["cancelUsenetDownload"]["blocklisted"], true,
            "{cancelled}"
        );

        let bl = blocklist_entries(&mut admin).await;
        assert!(
            bl.iter().any(|row| row["guid"] == cancel_guid),
            "cancelled release with blocklist=true must be blocklisted: {bl:?}"
        );

        // Restart the server and assert the cancelled download stays cancelled and is NOT imported.
        let app = app
            .restart(TestAppOptions {
                with_auto_download: true,
                fast_auto_download: true,
                auto_download_clock: Some(clock.as_clock()),
                ..Default::default()
            })
            .await;
        let mut admin = app.login_admin().await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let after_restart = all_usenet(&mut admin)
            .await
            .into_iter()
            .find(|row| row["id"] == dl_id)
            .expect("cancelled row persisted");
        assert_eq!(after_restart["state"], "cancelled", "{after_restart}");
        assert!(episode_row(&mut admin, &ep2).await["mediaFileId"].is_null());

        // Also verify pass cancellation token halts a hunt cleanly without searching/grabbing.
        let token = CancellationToken::new();
        token.cancel();
        let aborted = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            Some(&token),
        )
        .await
        .expect("cancelled pass");
        assert_eq!(aborted.searched, 0);
        assert_eq!(aborted.grabbed, 0);

        app.shutdown().await;
        news.stop();
    });
}

// ===========================================================================
// #59 Test 3: Concurrent grab limits, persisted hourly search budget across
// restart + clock advance, and ambiguous import manual review
// ===========================================================================

#[test]
fn concurrent_limits_search_budget_across_restart_and_ambiguous_import_review() {
    common::run_app_test(|| async {
        let clock = TestClock::at("2026-11-10T10:00:00Z");
        let indexer = MockIndexer::start().await;
        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            auto_download_clock: Some(clock.as_clock()),
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(&mut admin, "auto_download.enabled", "true", "auto_download").await;
        set_setting(
            &mut admin,
            "auto_download.max_concurrent_grabs",
            "1",
            "auto_download",
        )
        .await;
        set_setting(
            &mut admin,
            "auto_download.hourly_search_budget",
            "1",
            "auto_download",
        )
        .await;

        let (library_id, library_path) =
            create_tv_library(&app, &mut admin, "Limits Review TV", "tv-limits").await;
        add_torznab_source(&mut admin, &indexer).await;
        let profile = create_profile(
            &mut admin,
            "Any 1080p",
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;

        // 1. Hourly search budget = 1 persisted across restart + replenished on clock advance.
        let budget_show = create_show(
            &mut admin,
            &library_id,
            "Budget Chronicles",
            "WANTED",
            Some(&profile),
        )
        .await;
        create_episode(
            &mut admin,
            &budget_show,
            1,
            1,
            "One",
            Some("2026-11-01"),
            None,
            true,
        )
        .await;
        create_episode(
            &mut admin,
            &budget_show,
            1,
            2,
            "Two",
            Some("2026-11-01"),
            None,
            true,
        )
        .await;

        let pass1 = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(budget_show.clone()),
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("budget pass 1");
        assert_eq!(pass1.searched, 1, "only 1 search allowed by hourly budget");
        assert_eq!(pass1.budget_skipped, 1, "second target budget-skipped");

        // Restart 20 minutes later: budget must STILL be exhausted (persisted in app_settings).
        clock.advance(ChronoDuration::minutes(20));
        let app = app
            .restart(TestAppOptions {
                with_auto_download: true,
                auto_download_clock: Some(clock.as_clock()),
                ..Default::default()
            })
            .await;
        let mut admin = app.login_admin().await;
        let pass2 = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(budget_show.clone()),
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("budget pass 2 after restart");
        assert_eq!(
            pass2.searched, 0,
            "persisted hourly budget blocks post-restart burst"
        );
        assert_eq!(pass2.budget_skipped, 1);

        // Advance clock past 1 hour: budget replenishes!
        clock.advance(ChronoDuration::minutes(45));
        let pass3 = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(budget_show.clone()),
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("budget pass 3 replenished");
        assert_eq!(
            pass3.searched, 1,
            "second target searched once hourly budget replenished"
        );
        assert_eq!(pass3.budget_skipped, 0);

        // Raise hourly search budget so concurrent limit + ambiguous review tests run freely.
        set_setting(
            &mut admin,
            "auto_download.hourly_search_budget",
            "30",
            "auto_download",
        )
        .await;

        // 2. Concurrent grab limit = 1: two wanted episodes -> only 1 grabbed, 2nd capped!
        let cap_show = create_show(
            &mut admin,
            &library_id,
            "Cap Test Show",
            "WANTED",
            Some(&profile),
        )
        .await;
        create_episode(
            &mut admin,
            &cap_show,
            1,
            1,
            "Cap1",
            Some("2026-11-01"),
            None,
            true,
        )
        .await;
        create_episode(
            &mut admin,
            &cap_show,
            1,
            2,
            "Cap2",
            Some("2026-11-01"),
            None,
            true,
        )
        .await;
        let cap_r1 = indexer
            .add_release(
                "Cap Test Show S01E01 1080p WEB-DL x264-CAP",
                "Cap.Test.Show.S01E01.1080p.mkv",
                48 * 1024,
            )
            .await;
        indexer
            .add_release(
                "Cap Test Show S01E02 1080p WEB-DL x264-CAP",
                "Cap.Test.Show.S01E02.1080p.mkv",
                48 * 1024,
            )
            .await;
        let cap_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                show_id: Some(cap_show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("cap pass");
        assert_eq!(
            cap_pass.grabbed, 1,
            "max_concurrent_grabs = 1 allows only 1 grab"
        );
        assert_eq!(cap_pass.capped, 1, "second episode is capped");
        let _ = wait_for_torrent_post_process(&mut admin, &cap_r1.info_hash).await;

        // 3. Ambiguous import manual review:
        //    A release linked to an episode containing TWO competing video files both matching
        //    S01E01 must NOT silently guess one — it must surface `needs_review`, record
        //    `PendingFileMatch` with ambiguity reason, create an open `import_review` notification,
        //    import nothing, and prevent duplicate grabs on subsequent passes.
        set_setting(
            &mut admin,
            "auto_download.max_concurrent_grabs",
            "5",
            "auto_download",
        )
        .await;
        let ambig_show = create_show(
            &mut admin,
            &library_id,
            "Twin Cut Drama",
            "WANTED",
            Some(&profile),
        )
        .await;
        let ambig_ep = create_episode(
            &mut admin,
            &ambig_show,
            1,
            1,
            "Dual Cut",
            Some("2026-11-01"),
            None,
            true,
        )
        .await;
        let ambig_release = indexer
            .add_release_with_files(
                "Twin Cut Drama S01E01 1080p WEB-DL x264-DUAL",
                Some("Twin.Cut.Drama.S01E01.DUAL"),
                &[
                    PayloadFile::new("Twin.Cut.Drama.S01E01.Broadcast.mkv", 48 * 1024),
                    PayloadFile::new("Twin.Cut.Drama.S01E01.DirectorsCut.mkv", 48 * 1024),
                ],
            )
            .await;

        let ambig_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ambig_ep.clone()),
                show_id: Some(ambig_show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("ambiguous grab");
        assert_eq!(ambig_pass.grabbed, 1);

        let ambig_row = wait_for_torrent_post_process(&mut admin, &ambig_release.info_hash).await;
        assert_eq!(
            ambig_row["postProcessStatus"], "needs_review",
            "competing episode files must surface for manual review: {ambig_row}"
        );
        let ambig_err = ambig_row["postProcessError"].as_str().unwrap_or("");
        assert!(
            ambig_err.to_ascii_lowercase().contains("ambiguous"),
            "postProcessError should explain ambiguity: {ambig_err}"
        );

        // PendingFileMatch rows record needs_review & ambiguity reason.
        let pending = admin
            .query(
                "query P($h: String!) { pendingFileMatches(where: { sourceId: { eq: $h } }) { edges { node { sourcePath unmatchedReason verificationStatus copiedAt } } } }",
                json!({ "h": ambig_release.info_hash }),
            )
            .await;
        let pending_rows = pending["pendingFileMatches"]["edges"].as_array().unwrap();
        assert_eq!(
            pending_rows.len(),
            2,
            "both competing files recorded for review: {pending}"
        );
        assert!(
            pending_rows
                .iter()
                .all(|row| row["node"]["verificationStatus"] == "needs_review"
                    && row["node"]["copiedAt"].is_null()),
            "{pending}"
        );

        // Open `import_review` notification surfaced for the user.
        let notifications = admin
            .query(
                "query { notifications(where: { category: { eq: \"import_review\" } }) { edges { node { title message actionType resolvedAt } } } }",
                json!({}),
            )
            .await;
        let review_notifs = notifications["notifications"]["edges"].as_array().unwrap();
        assert!(
            !review_notifs.is_empty(),
            "expected import_review notification: {notifications}"
        );
        assert!(review_notifs[0]["node"]["resolvedAt"].is_null());

        // Episode remains unlinked and nothing from Twin Cut Drama was placed in library.
        assert!(episode_row(&mut admin, &ambig_ep).await["mediaFileId"].is_null());
        assert!(
            !Path::new(&library_path).join("Twin Cut Drama").exists(),
            "ambiguous files must not be silently copied into the library"
        );

        // A follow-up hunt must NOT duplicate-grab while review is pending!
        let dup_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope {
                episode_id: Some(ambig_ep.clone()),
                show_id: Some(ambig_show.clone()),
                ignore_backoff: true,
                ..Default::default()
            },
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("follow-up pass during review");
        assert_eq!(dup_pass.candidates_considered, 0);
        assert_eq!(dup_pass.grabbed, 0);

        app.shutdown().await;
        indexer.shutdown().await;
    });
}

// ===========================================================================
// #60 Test 4: Scheduled two-episode premiere from enrolment through playback
// and restart — TORRENT protocol
// ===========================================================================

#[test]
fn scheduled_two_episode_premiere_torrent_from_enrolment_through_playback_and_restart() {
    common::run_app_test(|| async {
        // Start before premiere night.
        let clock = TestClock::at("2026-11-08T23:30:00Z");
        let media_tmp = tempfile::tempdir().expect("premiere media tmp");
        let ep1_video = synthetic_video(media_tmp.path(), "starlight_e01.mkv", 440);
        let ep2_video = synthetic_video(media_tmp.path(), "starlight_e02.mkv", 660);

        let indexer = MockIndexer::start().await;
        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            auto_download_clock: Some(clock.as_clock()),
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(&mut admin, "auto_download.enabled", "true", "auto_download").await;
        set_setting(
            &mut admin,
            "auto_download.air_grace_minutes",
            "60",
            "auto_download",
        )
        .await;
        set_setting(
            &mut admin,
            "auto_download.air_retry_minutes",
            "60",
            "auto_download",
        )
        .await;

        let (library_id, library_path) =
            create_tv_library(&app, &mut admin, "Premiere Torrent TV", "tv-premiere-t").await;
        add_torznab_source(&mut admin, &indexer).await;
        let profile = create_profile(
            &mut admin,
            "Premiere 1080p",
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;

        // Existing unrelated show (autoDownloadMode = NONE): must stay completely untouched!
        let unrelated = create_show(
            &mut admin,
            &library_id,
            "Unrelated Classic",
            "NONE",
            Some(&profile),
        )
        .await;
        let unrelated_ep = create_episode(
            &mut admin,
            &unrelated,
            1,
            1,
            "Untouched Pilot",
            Some("2020-01-01"),
            None,
            false,
        )
        .await;

        // Enrol synthetic two-episode premiere show in ALL mode:
        // - S01E01 has a US Eastern air stamp crossing UTC midnight: 2026-11-08T21:00:00-05:00 = 2026-11-09T02:00:00Z (grace ends 03:00Z)
        // - S01E02 is a date-only record: airDate = "2026-11-09", airStamp = None -> 2026-11-09T00:00:00Z (grace ends 01:00Z)
        // - S01E03 airs next week with positive timezone offset (+11:00): stays upcoming throughout.
        let show = create_show(
            &mut admin,
            &library_id,
            "Starlight Premiere",
            "ALL",
            Some(&profile),
        )
        .await;
        let ep1 = create_episode(
            &mut admin,
            &show,
            1,
            1,
            "Ignition",
            Some("2026-11-08"),
            Some("2026-11-08T21:00:00-05:00"),
            false,
        )
        .await;
        let ep2 = create_episode(
            &mut admin,
            &show,
            1,
            2,
            "Orbit",
            Some("2026-11-09"),
            None,
            false,
        )
        .await;
        let ep3_future = create_episode(
            &mut admin,
            &show,
            1,
            3,
            "Next Week",
            Some("2026-11-16"),
            Some("2026-11-16T09:00:00+11:00"),
            false,
        )
        .await;

        // T0 = 2026-11-08T23:30:00Z: neither E01 (02:00Z) nor E02 (00:00Z) has aired yet!
        let before_air = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("before air pass");
        assert_eq!(before_air.candidates_considered, 0);
        assert_eq!(indexer.total_searches(), 0);

        // Manual searchMissing before air reports WAITING_FOR_RELEASE with upcoming = 3.
        let waiting = admin
            .query(
                "mutation S($input: SearchMissingInput!) { searchMissing(input: $input) { outcome upcoming queued retryScheduled } }",
                json!({ "input": { "showId": show } }),
            )
            .await["searchMissing"]
            .clone();
        assert_eq!(waiting["outcome"], "WAITING_FOR_RELEASE", "{waiting}");
        assert_eq!(waiting["upcoming"], 3, "{waiting}");
        assert_eq!(waiting["retryScheduled"], true, "{waiting}");

        // T1 = 2026-11-09T00:30:00Z: E02 (date-only 00:00Z) aired, but is INSIDE 60m grace!
        clock.set("2026-11-09T00:30:00Z");
        let in_grace = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("in grace pass");
        assert_eq!(
            in_grace.candidates_considered, 0,
            "E02 must wait out 60m grace"
        );

        // T2 = 2026-11-09T02:30:00Z: E02 is past grace (searchable), E01 aired at 02:00Z but is
        // still INSIDE 60m grace! Indexer has no releases yet (late availability).
        clock.set("2026-11-09T02:30:00Z");
        let late_e2 = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("late availability E02");
        assert_eq!(late_e2.searched, 1, "only E02 past grace");
        assert_eq!(late_e2.unavailable, 1);
        assert_eq!(indexer.searches_matching("S01E02"), 1);
        assert_eq!(
            indexer.searches_matching("S01E01"),
            0,
            "E01 still inside grace"
        );

        // T3 = 2026-11-09T03:05:00Z: E01's grace has now passed! E02 is still inside its 60m quick
        // retry backoff (last searched at 02:30Z -> next at 03:30Z).
        // Indexer now serves a CORRUPT ZIP for E01 (tests corrupt-then-success in premiere flow).
        clock.set("2026-11-09T03:05:00Z");
        let e1_corrupt = indexer
            .add_corrupt_zip_release(
                "Starlight Premiere S01E01 1080p WEB-DL x264-BAD",
                "Starlight.Premiere.S01E01.BAD",
                "Starlight.Premiere.S01E01.zip",
            )
            .await;
        let e1_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("E01 past grace pass");
        assert_eq!(
            e1_pass.searched, 1,
            "E01 searched while E02 waits on backoff"
        );
        assert_eq!(e1_pass.backoff_skipped, 1, "E02 backoff respected");
        assert_eq!(e1_pass.grabbed, 1);
        let e1_corrupt_row = wait_for_torrent_post_process(&mut admin, &e1_corrupt.info_hash).await;
        assert_eq!(
            e1_corrupt_row["postProcessStatus"], "failed",
            "{e1_corrupt_row}"
        );

        // T4 = 2026-11-09T03:35:00Z: Good releases for BOTH E01 and E02 arrive late!
        clock.set("2026-11-09T03:35:00Z");
        let e1_good = indexer
            .add_release_with_files(
                "Starlight Premiere S01E01 1080p WEB-DL x264-GOOD",
                None,
                &[PayloadFile::with_contents(
                    "Starlight.Premiere.S01E01.1080p.mkv",
                    ep1_video.clone(),
                )],
            )
            .await;
        let e2_good = indexer
            .add_release_with_files(
                "Starlight Premiere S01E02 1080p WEB-DL x264-GOOD",
                None,
                &[PayloadFile::with_contents(
                    "Starlight.Premiere.S01E02.1080p.mkv",
                    ep2_video.clone(),
                )],
            )
            .await;

        // Retry sweep recovers E01 (blocklists corrupt ZIP + grabs good E01).
        download_monitor::run_retry_sweep_at(&app.services, 15, 7, clock.now(), None)
            .await
            .expect("premiere retry sweep");
        // Air-time pass retries E02 (60m quick retry elapsed since 02:30Z -> grabs good E02).
        let e2_retry_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("E02 quick retry pass");
        assert_eq!(e2_retry_pass.grabbed, 1, "E02 grabbed on quick retry");

        let e1_done = wait_for_torrent_post_process(&mut admin, &e1_good.info_hash).await;
        let e2_done = wait_for_torrent_post_process(&mut admin, &e2_good.info_hash).await;
        assert_eq!(e1_done["postProcessStatus"], "completed", "{e1_done}");
        assert_eq!(e2_done["postProcessStatus"], "completed", "{e2_done}");

        // Verify both premiere episodes are linked and stream cleanly for playback!
        let ep1_after = episode_row(&mut admin, &ep1).await;
        let ep2_after = episode_row(&mut admin, &ep2).await;
        let f1 = ep1_after["mediaFileId"].as_str().expect("ep1 file id");
        let f2 = ep2_after["mediaFileId"].as_str().expect("ep2 file id");
        verify_stream_playback(&app, &mut admin, f1, &ep1_video).await;
        verify_stream_playback(&app, &mut admin, f2, &ep2_video).await;

        // Future episode 3 was NOT touched; unrelated show was NEVER searched or modified!
        assert!(episode_row(&mut admin, &ep3_future).await["mediaFileId"].is_null());
        assert_eq!(
            episode_row(&mut admin, &unrelated_ep).await["wanted"],
            false
        );
        assert!(episode_row(&mut admin, &unrelated_ep).await["mediaFileId"].is_null());
        assert_eq!(
            indexer.searches_matching("Unrelated Classic"),
            0,
            "unrelated show must never be searched"
        );

        let torrents_before_restart = all_torrents(&mut admin).await.len();
        let files_before_restart = all_media_files(&mut admin, &library_id).await.len();
        assert_eq!(files_before_restart, 2);

        // REAL RESTART: assert zero duplicate grabs and zero duplicate imports!
        let app = app
            .restart(TestAppOptions {
                with_auto_download: true,
                auto_download_clock: Some(clock.as_clock()),
                ..Default::default()
            })
            .await;
        let mut admin = app.login_admin().await;
        clock.advance(ChronoDuration::minutes(30));
        let post_restart_sweep = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("post-restart sweep");
        assert_eq!(post_restart_sweep.grabbed, 0);
        download_monitor::run_retry_sweep_at(&app.services, 15, 7, clock.now(), None)
            .await
            .expect("post-restart retry sweep");
        tokio::time::sleep(Duration::from_millis(800)).await;

        assert_eq!(
            all_torrents(&mut admin).await.len(),
            torrents_before_restart
        );
        assert_eq!(
            all_media_files(&mut admin, &library_id).await.len(),
            files_before_restart
        );
        assert!(
            !Path::new(&library_path).join("Unrelated Classic").exists(),
            "unrelated show directory must stay untouched"
        );

        app.shutdown().await;
        indexer.shutdown().await;
    });
}

// ===========================================================================
// #60 Test 5: Scheduled two-episode premiere from enrolment through playback
// and restart — USENET / NZB protocol
// ===========================================================================

#[test]
fn scheduled_two_episode_premiere_nzb_from_enrolment_through_playback_and_restart() {
    common::run_app_test(|| async {
        // Start before premiere night.
        let clock = TestClock::at("2026-11-08T13:00:00Z");
        let media_tmp = tempfile::tempdir().expect("nzb premiere media tmp");
        let ep1_video = synthetic_video(media_tmp.path(), "aurora_e01.mkv", 480);
        let ep2_video = synthetic_video(media_tmp.path(), "aurora_e02.mkv", 720);

        let news = MockNewsServer::start(Some(NEWS_USER), Some(NEWS_PASSWORD)).await;
        let indexer = MockNewznab::start().await;

        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            fast_auto_download: true,
            auto_download_clock: Some(clock.as_clock()),
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(&mut admin, "auto_download.enabled", "true", "auto_download").await;
        set_setting(
            &mut admin,
            "auto_download.air_grace_minutes",
            "60",
            "auto_download",
        )
        .await;
        set_setting(
            &mut admin,
            "auto_download.air_retry_minutes",
            "60",
            "auto_download",
        )
        .await;

        let (library_id, library_path) =
            create_tv_library(&app, &mut admin, "Premiere NZB TV", "tv-premiere-n").await;
        add_newznab_source(&mut admin, &indexer).await;
        add_news_server(&mut admin, news.port).await;
        let profile = create_profile(
            &mut admin,
            "Premiere NZB 1080p",
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;

        // Existing unrelated show must remain completely untouched.
        let unrelated = create_show(
            &mut admin,
            &library_id,
            "Bystander Show",
            "NONE",
            Some(&profile),
        )
        .await;
        let unrelated_ep = create_episode(
            &mut admin,
            &unrelated,
            1,
            1,
            "Leave Alone",
            Some("2022-05-01"),
            None,
            false,
        )
        .await;

        // Synthetic two-episode premiere:
        // - S01E01 has positive-offset AEDT air stamp crossing UTC midnight backwards:
        //   2026-11-09T00:30:00+11:00 = 2026-11-08T13:30:00Z (grace ends 14:30Z).
        // - S01E02 is a date-only record: airDate = "2026-11-09", airStamp = None
        //   -> 2026-11-09T00:00:00Z (grace ends 01:00Z).
        let show = create_show(
            &mut admin,
            &library_id,
            "Aurora Premiere",
            "ALL",
            Some(&profile),
        )
        .await;
        let ep1 = create_episode(
            &mut admin,
            &show,
            1,
            1,
            "Dawn",
            Some("2026-11-09"),
            Some("2026-11-09T00:30:00+11:00"),
            false,
        )
        .await;
        let ep2 = create_episode(
            &mut admin,
            &show,
            1,
            2,
            "Horizon",
            Some("2026-11-09"),
            None,
            false,
        )
        .await;

        // T0 = 2026-11-08T13:00:00Z: before E01 airs.
        let before = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("nzb before air");
        assert_eq!(before.candidates_considered, 0);
        assert_eq!(indexer.total_searches(), 0);

        // T1 = 2026-11-08T14:00:00Z: E01 aired at 13:30Z, still inside 60m grace.
        clock.set("2026-11-08T14:00:00Z");
        let in_grace = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("nzb in grace");
        assert_eq!(in_grace.candidates_considered, 0);

        // T2 = 2026-11-08T14:35:00Z: E01 past grace; indexer empty (late availability).
        clock.set("2026-11-08T14:35:00Z");
        let unavailable = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("nzb late availability");
        assert_eq!(unavailable.searched, 1);
        assert_eq!(unavailable.unavailable, 1);

        // T3 = 2026-11-08T15:40:00Z: Quick retry fires; first E01 NZB is corrupt (missing article).
        clock.set("2026-11-08T15:40:00Z");
        let bad_e1_title = "Aurora Premiere S01E01 1080p WEB-DL x264-CORRUPT";
        indexer.add(NzbFixture {
            id: "aurora-e1-bad".into(),
            guid: format!("{}/details/aurora-e1-bad", indexer.base_url),
            title: bad_e1_title.into(),
            size: 512 * 1024,
            category: 5000,
            nzb: build_nzb(&[
                r#"<file poster="fixture@invalid" date="1794276000" subject="fixture &quot;Aurora.Premiere.S01E01.mkv&quot; (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="16384" number="1">aurora.missing.1@fixture.invalid</segment></segments></file>"#.to_string(),
            ]),
        });
        let e1_bad_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("nzb e1 corrupt pass");
        assert_eq!(e1_bad_pass.grabbed, 1);
        let bad_dl = wait_for_usenet_state(&mut admin, bad_e1_title, "failed").await;
        assert!(bad_dl["errorMessage"].is_string());

        // T4 = 2026-11-09T01:05:00Z: E02 (date-only) is now past its 60m grace, AND good NZBs for
        // BOTH E01 and E02 are posted!
        clock.set("2026-11-09T01:05:00Z");
        let good_e1_title = "Aurora Premiere S01E01 1080p WEB-DL x264-GOOD";
        let good_e2_title = "Aurora Premiere S01E02 1080p WEB-DL x264-GOOD";
        let e1_xml =
            post_nzb_file(&news, "aurora-e1", "Aurora.Premiere.S01E01.mkv", &ep1_video).await;
        let e2_xml =
            post_nzb_file(&news, "aurora-e2", "Aurora.Premiere.S01E02.mkv", &ep2_video).await;
        indexer.add(NzbFixture {
            id: "aurora-e1-good".into(),
            guid: format!("{}/details/aurora-e1-good", indexer.base_url),
            title: good_e1_title.into(),
            size: ep1_video.len() as u64,
            category: 5000,
            nzb: build_nzb(&[e1_xml]),
        });
        indexer.add(NzbFixture {
            id: "aurora-e2-good".into(),
            guid: format!("{}/details/aurora-e2-good", indexer.base_url),
            title: good_e2_title.into(),
            size: ep2_video.len() as u64,
            category: 5000,
            nzb: build_nzb(&[e2_xml]),
        });

        // Retry sweep recovers E01; air-time pass grabs E02!
        download_monitor::run_retry_sweep_at(&app.services, 15, 7, clock.now(), None)
            .await
            .expect("nzb premiere retry sweep");
        let e2_pass = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::AirTime,
            true,
            clock.now(),
            None,
        )
        .await
        .expect("nzb e2 air-time pass");
        assert_eq!(e2_pass.grabbed, 1);

        let e1_done = wait_for_usenet_state(&mut admin, good_e1_title, "completed").await;
        let e2_done = wait_for_usenet_state(&mut admin, good_e2_title, "completed").await;
        assert_eq!(e1_done["postProcessStatus"], "completed", "{e1_done}");
        assert_eq!(e2_done["postProcessStatus"], "completed", "{e2_done}");

        let ep1_after = episode_row(&mut admin, &ep1).await;
        let ep2_after = episode_row(&mut admin, &ep2).await;
        let f1 = ep1_after["mediaFileId"].as_str().expect("ep1 nzb file");
        let f2 = ep2_after["mediaFileId"].as_str().expect("ep2 nzb file");
        verify_stream_playback(&app, &mut admin, f1, &ep1_video).await;
        verify_stream_playback(&app, &mut admin, f2, &ep2_video).await;

        // Unrelated show untouched & never searched.
        assert_eq!(
            episode_row(&mut admin, &unrelated_ep).await["wanted"],
            false
        );
        assert!(episode_row(&mut admin, &unrelated_ep).await["mediaFileId"].is_null());
        assert_eq!(indexer.searches_matching("Bystander Show"), 0);

        let usenet_before_restart = all_usenet(&mut admin).await.len();
        let files_before_restart = all_media_files(&mut admin, &library_id).await.len();
        assert_eq!(files_before_restart, 2);

        // REAL RESTART: assert zero duplicate active grabs and zero duplicate imports!
        let app = app
            .restart(TestAppOptions {
                with_auto_download: true,
                fast_auto_download: true,
                auto_download_clock: Some(clock.as_clock()),
                ..Default::default()
            })
            .await;
        let mut admin = app.login_admin().await;
        clock.advance(ChronoDuration::minutes(30));
        let post_restart = auto_download::run_pass_at(
            &app.services,
            &HuntScope::default(),
            Trigger::Sweep,
            false,
            clock.now(),
            None,
        )
        .await
        .expect("nzb post-restart sweep");
        assert_eq!(post_restart.grabbed, 0);
        download_monitor::run_retry_sweep_at(&app.services, 15, 7, clock.now(), None)
            .await
            .expect("nzb post-restart retry sweep");
        tokio::time::sleep(Duration::from_millis(800)).await;

        assert_eq!(all_usenet(&mut admin).await.len(), usenet_before_restart);
        assert_eq!(
            all_media_files(&mut admin, &library_id).await.len(),
            files_before_restart
        );
        assert!(
            !Path::new(&library_path).join("Bystander Show").exists(),
            "unrelated show directory must stay untouched"
        );

        app.shutdown().await;
        news.stop();
    });
}
