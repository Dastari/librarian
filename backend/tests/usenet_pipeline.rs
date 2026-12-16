//! End-to-end Usenet acquisition (design.md Q172): Newznab search → NZB → NNTP → yEnc → PAR2
//! repair → unpack → the shared import → episode linkage → playback, with library organisation
//! off.
//!
//! Everything is local and synthetic: an NZBGeek-shaped Newznab API on a loopback port (its caps,
//! RSS and `t=get` responses follow NZBGeek's published Newznab shape), and the loopback mock
//! news server the worker's unit tests use. No real indexer, news server, credential or media.

mod common;
#[path = "../src/services/usenet/mock_server.rs"]
mod mock_news;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::{GqlClient, TestApp, TestAppOptions};
use librarian::services::usenet::{par2, yenc};
use mock_news::MockNewsServer;
use serde_json::{Value, json};

const SETTLE: Duration = Duration::from_secs(90);
const API_KEY: &str = "fixture-newznab-key";
const NEWS_USER: &str = "fixture-news-user";
const NEWS_PASSWORD: &str = "fixture-news-password";

// ---------------------------------------------------------------------------
// An NZBGeek-compatible Newznab API
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct NzbRelease {
    id: String,
    title: String,
    nzb: Vec<u8>,
    season: i32,
    episode: i32,
    /// Optional explicit `<link>` to test destination-policy / origin refusal.
    link_override: Option<String>,
}

#[derive(Default)]
struct NewznabState {
    releases: parking_lot::Mutex<Vec<NzbRelease>>,
    nzb_fetches: parking_lot::Mutex<usize>,
    base: parking_lot::Mutex<String>,
}

struct MockNewznab {
    base_url: String,
    state: Arc<NewznabState>,
}

impl MockNewznab {
    async fn start() -> Self {
        let state = Arc::new(NewznabState::default());
        let router = axum::Router::new()
            .route("/api", get(newznab_api))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        *state.base.lock() = base_url.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { base_url, state }
    }

    fn add(&self, release: NzbRelease) {
        self.state.releases.lock().push(release);
    }

    fn nzb_fetches(&self) -> usize {
        *self.state.nzb_fetches.lock()
    }
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn newznab_api(
    State(state): State<Arc<NewznabState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let xml = |body: String| ([("content-type", "application/rss+xml")], body).into_response();
    if params.get("apikey").map(String::as_str) != Some(API_KEY) {
        return xml(r#"<?xml version="1.0" encoding="UTF-8"?><error code="100" description="Incorrect user credentials"/>"#.into());
    }
    let base = state.base.lock().clone();
    match params.get("t").map(String::as_str) {
        Some("caps") => xml(r#"<?xml version="1.0" encoding="UTF-8"?>
<caps>
  <server version="1.0" title="Fixture Geek" strapline="fixture" email="fixture@example.invalid" url="https://fixture.invalid/" image=""/>
  <limits max="100" default="100"/>
  <retention days="4000"/>
  <registration available="no" open="no"/>
  <searching>
    <search available="yes" supportedParams="q"/>
    <tv-search available="yes" supportedParams="q,rid,tvdbid,season,ep"/>
    <movie-search available="yes" supportedParams="q,imdbid"/>
    <audio-search available="no" supportedParams=""/>
  </searching>
  <categories>
    <category id="2000" name="Movies"><subcat id="2040" name="HD"/></category>
    <category id="5000" name="TV"><subcat id="5040" name="HD"/></category>
  </categories>
</caps>"#.into()),
        Some("tvsearch") | Some("search") => {
            let items: String = state
                .releases
                .lock()
                .iter()
                .map(|release| {
                    let link = release.link_override.clone().unwrap_or_else(|| {
                        format!("{base}/api?t=get&id={}&apikey={API_KEY}", release.id)
                    });
                    format!(
                        r#"<item>
  <title>{title}</title>
  <guid isPermaLink="true">https://fixture.invalid/geekseek.php?guid={id}</guid>
  <link>{link}</link>
  <comments>https://fixture.invalid/geekseek.php?guid={id}</comments>
  <pubDate>{date}</pubDate>
  <category>TV &gt; HD</category>
  <description>{title}</description>
  <enclosure url="{link}" length="{size}" type="application/x-nzb"/>
  <newznab:attr name="category" value="5000"/>
  <newznab:attr name="category" value="5040"/>
  <newznab:attr name="size" value="{size}"/>
  <newznab:attr name="guid" value="{id}"/>
  <newznab:attr name="season" value="S{season:02}"/>
  <newznab:attr name="episode" value="E{episode:02}"/>
  <newznab:attr name="grabs" value="12"/>
</item>"#,
                        title = escape(&release.title),
                        id = release.id,
                        link = escape(&link),
                        date = (chrono::Utc::now() - chrono::Duration::hours(3)).to_rfc2822(),
                        size = release.nzb.len() * 40,
                        season = release.season,
                        episode = release.episode,
                    )
                })
                .collect();
            xml(format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
<channel>
  <title>Fixture Geek</title>
  <newznab:response offset="0" total="{}"/>
  {items}
</channel>
</rss>"#,
                state.releases.lock().len()
            ))
        }
        Some("get") => {
            *state.nzb_fetches.lock() += 1;
            let id = params.get("id").cloned().unwrap_or_default();
            match state.releases.lock().iter().find(|release| release.id == id) {
                Some(release) => (
                    [
                        ("content-type", "application/x-nzb"),
                        ("content-disposition", "attachment; filename=\"release.nzb\""),
                    ],
                    release.nzb.clone(),
                )
                    .into_response(),
                None => xml(r#"<error code="300" description="No such item"/>"#.into()),
            }
        }
        _ => xml(r#"<error code="202" description="No such function"/>"#.into()),
    }
}

// ---------------------------------------------------------------------------
// Posting synthetic releases
// ---------------------------------------------------------------------------

fn filler(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect()
}

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// Post `data` as `name`; returns the NZB `<file>` element and the article ids.
async fn post(
    server: &MockNewsServer,
    name: &str,
    data: &[u8],
    segment: usize,
) -> (String, Vec<String>) {
    let chunks: Vec<&[u8]> = data.chunks(segment).collect();
    let total = chunks.len() as u32;
    let mut ids = Vec::new();
    let mut xml = format!(
        "<file poster=\"fixture &lt;fixture@example.invalid&gt;\" date=\"1765000000\" \
         subject=\"[1/1] - &quot;{}&quot; yEnc (1/{total})\">\
         <groups><group>alt.binaries.fixture</group></groups><segments>",
        escape(name)
    );
    for (index, chunk) in chunks.iter().enumerate() {
        let id = format!(
            "{}.{index}.{}@fixture.invalid",
            name.replace(['/', ' ', '\\'], "_"),
            uuid::Uuid::new_v4().simple()
        );
        let article = yenc::encode_article(
            name,
            data.len() as u64,
            Some((index as u32 + 1, total, (index * segment) as u64)),
            chunk,
        );
        server.add_article(&id, article).await;
        xml.push_str(&format!(
            "<segment bytes=\"{}\" number=\"{}\">{id}</segment>",
            chunk.len(),
            index + 1
        ));
        ids.push(id);
    }
    xml.push_str("</segments></file>");
    (xml, ids)
}

fn nzb(files: &[String]) -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"iso-8859-1\" ?>\n\
         <!DOCTYPE nzb PUBLIC \"-//newzBin//DTD NZB 1.1//EN\" \"http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd\">\n\
         <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"><head><meta type=\"category\">TV &gt; HD</meta></head>{}</nzb>",
        files.join("")
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// App helpers
// ---------------------------------------------------------------------------

struct World {
    user_id: String,
    library_id: String,
    library_path: String,
    source_id: String,
}

async fn world(app: &TestApp, admin: &mut GqlClient, indexer: &MockNewznab) -> World {
    let user_id = admin.user_id.clone().expect("admin id");
    let library_path = app.path("media/tv");
    std::fs::create_dir_all(&library_path).unwrap();
    let library_path = library_path.to_string_lossy().to_string();
    let library = admin
        .query(
            r#"mutation C($input: CreateLibraryInput!) {
                 createLibrary(input: $input) { success error library { id } }
               }"#,
            json!({ "input": {
                "userId": user_id, "name": "TV", "path": library_path,
                "libraryType": "tv", "autoScan": false,
                // Organisation off: the import still places and links the file (Q172).
                "autoOrganize": false,
                "namingPattern": "", "scanIntervalMinutes": 60,
                "watchForChanges": false, "scanning": false
            }}),
        )
        .await;
    assert_eq!(library["createLibrary"]["success"], true, "{library}");
    let library_id = library["createLibrary"]["library"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let source = admin
        .query(
            r#"mutation C($input: CreateSourceInput!) {
                 createSource(input: $input) { success error source { id } }
               }"#,
            json!({ "input": {
                "name": "Fixture Geek",
                "sourceType": "usenet_indexer",
                "definitionId": "newznab",
                "enabled": true,
                "priority": 1,
                "mediaTypes": "tv,movies",
                "siteUrl": indexer.base_url,
                "supportsSearch": true,
                "supportsTvSearch": true,
                "supportsMovieSearch": true,
                "supportsMusicSearch": false,
                "supportsBookSearch": false,
                "credentials": format!("{{\"ApiKey\":\"{API_KEY}\"}}"),
                "errorCount": 0
            }}),
        )
        .await;
    assert_eq!(source["createSource"]["success"], true, "{source}");
    let source_id = source["createSource"]["source"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // The indexer is checked on its own, separately from any news server.
    admin
        .wait_until(
            SETTLE,
            "the Newznab source to load and answer",
            "mutation T($id: String!) { testSource(id: $id) { success error } }",
            json!({ "id": source_id }),
            |data| data["testSource"]["success"] == json!(true),
        )
        .await;
    World {
        user_id,
        library_id,
        library_path,
        source_id,
    }
}

async fn create_news_server(
    admin: &mut GqlClient,
    user_id: &str,
    port: u16,
    password: Option<&str>,
) -> String {
    let created = admin
        .query(
            r#"mutation C($input: CreateUsenetServerInput!) {
                 createUsenetServer(input: $input) { success error usenetServer { id } }
               }"#,
            json!({ "input": {
                "userId": user_id, "name": "Fixture News", "host": "127.0.0.1",
                "port": port, "useSsl": false, "username": NEWS_USER,
                "encryptedPassword": password, "connections": 4, "priority": 0,
                "enabled": true, "errorCount": 0
            }}),
        )
        .await;
    assert_eq!(created["createUsenetServer"]["success"], true, "{created}");
    created["createUsenetServer"]["usenetServer"]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn test_news_server(admin: &mut GqlClient, id: &str) -> Value {
    admin
        .query(
            "mutation T($id: String!) { testUsenetServer(id: $id) { success error elapsedMs } }",
            json!({ "id": id }),
        )
        .await["testUsenetServer"]
        .clone()
}

async fn create_show(admin: &mut GqlClient, world: &World, name: &str) -> String {
    let created = admin
        .query(
            r#"mutation C($input: CreateShowInput!) {
                 createShow(input: $input) { success error show { id } }
               }"#,
            json!({ "input": {
                "userId": world.user_id, "libraryId": world.library_id, "name": name,
                "genres": [], "autoDownload": true, "autoDownloadMode": "WANTED"
            }}),
        )
        .await;
    assert_eq!(created["createShow"]["success"], true, "{created}");
    created["createShow"]["show"]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn create_episode(admin: &mut GqlClient, show: &str, episode: i32, title: &str) -> String {
    let created = admin
        .query(
            r#"mutation C($input: CreateEpisodeInput!) {
                 createEpisode(input: $input) { success error episode { id } }
               }"#,
            json!({ "input": {
                "showId": show, "season": 1, "episode": episode, "title": title,
                "airDate": (chrono::Utc::now() - chrono::Duration::days(1))
                    .format("%Y-%m-%d").to_string(),
                "wanted": true
            }}),
        )
        .await;
    assert_eq!(created["createEpisode"]["success"], true, "{created}");
    created["createEpisode"]["episode"]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

const OUTCOME_FIELDS: &str = "success error queued searched outcome retryScheduled detail \
    blockers { area level title detail fixPath fixLabel }";

async fn search_missing(admin: &mut GqlClient, show: &str) -> Value {
    admin
        .query(
            &format!(
                "mutation S($id: String!) {{ searchMissing(input: {{ showId: $id }}) \
                 {{ {OUTCOME_FIELDS} }} }}"
            ),
            json!({ "id": show }),
        )
        .await["searchMissing"]
        .clone()
}

async fn readiness(admin: &mut GqlClient, show: &str) -> Value {
    admin
        .query(
            "query R($id: String!) { acquisitionReadiness(input: { showId: $id }) { \
               ready usableSources checks { area level title detail fixPath } } }",
            json!({ "id": show }),
        )
        .await["acquisitionReadiness"]
        .clone()
}

fn checks_in<'a>(report: &'a Value, area: &str) -> Vec<&'a Value> {
    report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .filter(|check| check["area"] == area)
        .collect()
}

const DOWNLOAD_FIELDS: &str = "id nzbName nzbUrl state progress errorMessage postProcessStatus \
    downloadPath indexerId sourceUrl sourceGuid episodeId showId libraryId completedAt";

async fn downloads(admin: &mut GqlClient) -> Vec<Value> {
    let data = admin
        .query(
            &format!("query {{ usenetDownloads {{ edges {{ node {{ {DOWNLOAD_FIELDS} }} }} }} }}"),
            json!({}),
        )
        .await;
    data["usenetDownloads"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| edge["node"].clone())
        .collect()
}

async fn wait_for_download(admin: &mut GqlClient, name: &str, state: &str) -> Value {
    let data = admin
        .wait_until(
            SETTLE,
            &format!("the Usenet download '{name}' to be {state}"),
            &format!(
                "query D($name: String!) {{ usenetDownloads(where: {{ nzbName: {{ eq: $name }} }}) \
                 {{ edges {{ node {{ {DOWNLOAD_FIELDS} }} }} }} }}"
            ),
            json!({ "name": name }),
            |data| {
                let node = &data["usenetDownloads"]["edges"][0]["node"];
                node["state"] == state || node["state"] == "failed"
            },
        )
        .await;
    let node = data["usenetDownloads"]["edges"][0]["node"].clone();
    assert_eq!(node["state"], state, "{node}");
    node
}

async fn episode(admin: &mut GqlClient, id: &str) -> Value {
    admin
        .query(
            "query E($id: String!) { episode(id: $id) { id wanted mediaFileId } }",
            json!({ "id": id }),
        )
        .await["episode"]
        .clone()
}

async fn start_app() -> TestApp {
    TestApp::start_with(TestAppOptions {
        // The torrent service owns the download folder Usenet jobs are written under.
        with_torrent: true,
        with_auto_download: true,
        ..Default::default()
    })
    .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn an_nzb_is_fetched_repaired_unpacked_imported_linked_and_playable() {
    common::run_app_test(|| async {
        let news = MockNewsServer::start(Some(NEWS_USER), Some(NEWS_PASSWORD)).await;
        let indexer = MockNewznab::start().await;

        // A zipped episode with a PAR2 set; one article is lost, so it must be repaired.
        let video = filler(7, 64 * 1024);
        let archive = zip_of(&[("Geek.Show.S01E01.1080p.WEB-DL.x264-GRP.mkv", &video)]);
        let archive_name = "geek.show.s01e01.1080p-grp.zip";
        let (archive_xml, archive_ids) = post(&news, archive_name, &archive, 9_000).await;
        let index = par2::create(&[(archive_name, &archive)], 4096, 0);
        let volume = par2::create(&[(archive_name, &archive)], 4096, 8);
        let (index_xml, _) =
            post(&news, "geek.show.s01e01.1080p-grp.par2", &index, 32 * 1024).await;
        let (volume_xml, _) = post(
            &news,
            "geek.show.s01e01.1080p-grp.vol00+08.par2",
            &volume,
            32 * 1024,
        )
        .await;
        news.remove_article(&archive_ids[2]).await;
        let title = "Geek Show S01E01 1080p WEB-DL x264-GRP";
        indexer.add(NzbRelease {
            id: "a1b2c3d4".into(),
            title: title.into(),
            nzb: nzb(&[archive_xml, index_xml, volume_xml]),
            season: 1,
            episode: 1,
            link_override: None,
        });

        let app = start_app().await;
        let mut admin = app.admin_client().await;
        let world = world(&app, &mut admin, &indexer).await;
        let show = create_show(&mut admin, &world, "Geek Show").await;
        let pilot = create_episode(&mut admin, &show, 1, "Pilot").await;

        // Without a news server the Usenet indexer can search but nothing can be downloaded.
        let report = readiness(&mut admin, &show).await;
        assert_eq!(report["ready"], false, "{report}");
        assert_eq!(report["usableSources"], 0, "{report}");
        assert_eq!(
            checks_in(&report, "NEWS_SERVER")[0]["level"],
            "BLOCKED",
            "{report}"
        );
        assert_eq!(
            search_missing(&mut admin, &show).await["outcome"],
            "BLOCKED"
        );
        assert_eq!(indexer.nzb_fetches(), 0);

        // The news server is checked on its own.
        let server =
            create_news_server(&mut admin, &world.user_id, news.port, Some(NEWS_PASSWORD)).await;
        let tested = test_news_server(&mut admin, &server).await;
        assert_eq!(tested["success"], true, "{tested}");
        let report = readiness(&mut admin, &show).await;
        assert_eq!(report["usableSources"], 1, "{report}");
        assert_eq!(
            checks_in(&report, "NEWS_SERVER")[0]["level"],
            "READY",
            "{report}"
        );
        // The password never comes back through the API.
        let servers = admin
            .post(
                "query { usenetServers { edges { node { id encryptedPassword } } } }",
                json!({}),
            )
            .await;
        assert!(
            !servers.errors().is_empty(),
            "encryptedPassword must not be readable"
        );

        let result = search_missing(&mut admin, &show).await;
        assert_eq!(result["queued"], 1, "{result}");
        assert_eq!(result["outcome"], "QUEUED", "{result}");

        let download = wait_for_download(&mut admin, title, "completed").await;
        assert_eq!(download["postProcessStatus"], "completed", "{download}");
        // Where it came from, with no API key anywhere.
        assert_eq!(download["indexerId"], world.source_id);
        assert_eq!(download["episodeId"], pilot);
        assert_eq!(
            download["sourceUrl"],
            "https://fixture.invalid/geekseek.php?guid=a1b2c3d4"
        );
        assert!(!download.to_string().contains(API_KEY), "{download}");
        assert!(!download.to_string().contains(NEWS_PASSWORD), "{download}");
        // The spent job folder is removed; the library copy stays.
        let job = download["downloadPath"].as_str().unwrap();
        assert!(
            !std::path::Path::new(job).exists(),
            "job folder {job} should be gone"
        );

        let linked = episode(&mut admin, &pilot).await;
        assert_eq!(linked["wanted"], false, "{linked}");
        let file_id = linked["mediaFileId"]
            .as_str()
            .expect("linked file")
            .to_string();
        let file = admin
            .query(
                "query M($id: String!) { mediaFile(id: $id) { path libraryId episodeId } }",
                json!({ "id": file_id }),
            )
            .await["mediaFile"]
            .clone();
        let placed = std::path::Path::new(&world.library_path)
            .join("Geek Show/Season 01/Geek Show - S01E01 - Pilot.mkv");
        assert_eq!(file["path"], placed.to_string_lossy().as_ref(), "{file}");
        assert_eq!(file["libraryId"], world.library_id);
        assert_eq!(std::fs::read(&placed).unwrap(), video);

        // Provenance: the file is recorded as coming from this Usenet download.
        let pending = admin
            .query(
                "query P($id: String!) { pendingFileMatches(where: { sourceId: { eq: $id } }) \
                 { edges { node { sourceType sourceId episodeId copiedAt } } } }",
                json!({ "id": download["id"] }),
            )
            .await;
        let rows = pending["pendingFileMatches"]["edges"].as_array().unwrap();
        assert!(!rows.is_empty(), "{pending}");
        assert!(
            rows.iter().all(|row| row["node"]["sourceType"] == "usenet"),
            "{pending}"
        );
        assert!(
            rows.iter()
                .any(|row| row["node"]["episodeId"] == pilot && !row["node"]["copiedAt"].is_null()),
            "{pending}"
        );

        // And it plays.
        let response = reqwest::Client::new()
            .get(format!("{}/api/media/{file_id}/stream", app.base_url))
            .header(
                "Cookie",
                format!(
                    "{}={}",
                    common::ACCESS_COOKIE,
                    admin.cookies.get(common::ACCESS_COOKIE).unwrap()
                ),
            )
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        assert_eq!(response.bytes().await.unwrap().to_vec(), video);

        // A second search does not grab or import it again.
        let again = search_missing(&mut admin, &show).await;
        assert_eq!(again["queued"], 0, "{again}");
        assert_eq!(downloads(&mut admin).await.len(), 1);

        app.shutdown().await;
        news.stop();
    });
}

#[test]
fn bad_sign_ins_damaged_archives_and_hostile_nzbs_fail_with_their_reasons() {
    common::run_app_test(|| async {
        let news = MockNewsServer::start(Some(NEWS_USER), Some(NEWS_PASSWORD)).await;
        let indexer = MockNewznab::start().await;

        // S01E01: an archive whose stored entry is corrupt, and no PAR2 to repair it.
        let mut archive = zip_of(&[("Broken.Show.S01E01.1080p.mkv", &filler(3, 64 * 1024))]);
        let middle = archive.len() / 2;
        archive[middle] ^= 0xFF;
        let (archive_xml, _) = post(&news, "broken.show.s01e01.zip", &archive, 16_000).await;
        indexer.add(NzbRelease {
            id: "damaged1".into(),
            title: "Broken Show S01E01 1080p WEB-DL x264-GRP".into(),
            nzb: nzb(&[archive_xml]),
            season: 1,
            episode: 1,
            link_override: None,
        });
        // S01E02: an NZB that names a file outside its folder.
        let (hostile_xml, _) = post(&news, "../../../escape.mkv", &filler(4, 4096), 4096).await;
        indexer.add(NzbRelease {
            id: "hostile2".into(),
            title: "Broken Show S01E02 1080p WEB-DL x264-GRP".into(),
            nzb: nzb(&[hostile_xml]),
            season: 1,
            episode: 2,
            link_override: None,
        });
        // S01E03: a safe NZB whose ZIP archive contains a Zip Slip traversal entry.
        let zip_slip = zip_of(&[("../../zip-escape.mkv", &filler(5, 8192))]);
        let (zip_slip_xml, _) = post(&news, "broken.show.s01e03.zip", &zip_slip, 8192).await;
        indexer.add(NzbRelease {
            id: "zipslip3".into(),
            title: "Broken Show S01E03 1080p WEB-DL x264-GRP".into(),
            nzb: nzb(&[zip_slip_xml]),
            season: 1,
            episode: 3,
            link_override: None,
        });
        // S01E04: an NZB link pointing off the indexer's origin (different local port).
        indexer.add(NzbRelease {
            id: "offsite4".into(),
            title: "Broken Show S01E04 1080p WEB-DL x264-GRP".into(),
            nzb: nzb(&[]),
            season: 1,
            episode: 4,
            link_override: Some("http://127.0.0.1:9/api?t=get&id=offsite4".into()),
        });

        let app = start_app().await;
        let mut admin = app.admin_client().await;
        let world = world(&app, &mut admin, &indexer).await;
        let show = create_show(&mut admin, &world, "Broken Show").await;
        let first = create_episode(&mut admin, &show, 1, "One").await;
        create_episode(&mut admin, &show, 2, "Two").await;
        let third = create_episode(&mut admin, &show, 3, "Three").await;
        create_episode(&mut admin, &show, 4, "Four").await;

        // A missing news server password fails testUsenetServer and blocks readiness while the
        // indexer itself still tests healthy independently.
        let server = create_news_server(&mut admin, &world.user_id, news.port, None).await;
        let missing = test_news_server(&mut admin, &server).await;
        assert_eq!(missing["success"], false, "{missing}");
        assert!(
            missing["error"]
                .as_str()
                .unwrap()
                .contains("has no saved password"),
            "{missing}"
        );
        let indexer_ok = admin
            .query(
                "mutation T($id: String!) { testSource(id: $id) { success error } }",
                json!({ "id": world.source_id }),
            )
            .await["testSource"]
            .clone();
        assert_eq!(indexer_ok["success"], true, "{indexer_ok}");
        let report = readiness(&mut admin, &show).await;
        assert_eq!(
            checks_in(&report, "NEWS_SERVER")[0]["level"],
            "BLOCKED",
            "{report}"
        );

        // A wrong password: the news server test fails on its own and says why.
        let set_wrong = admin
            .query(
                "mutation U($id: String!, $input: UpdateUsenetServerInput!) { \
                 updateUsenetServer(id: $id, input: $input) { success error } }",
                json!({ "id": server, "input": { "encryptedPassword": "wrong" } }),
            )
            .await;
        assert_eq!(
            set_wrong["updateUsenetServer"]["success"], true,
            "{set_wrong}"
        );
        let tested = test_news_server(&mut admin, &server).await;
        assert_eq!(tested["success"], false, "{tested}");
        assert!(
            tested["error"]
                .as_str()
                .unwrap()
                .contains("refused the sign-in"),
            "{tested}"
        );
        assert!(!tested.to_string().contains("wrong\""), "{tested}");
        let report = readiness(&mut admin, &show).await;
        assert!(
            checks_in(&report, "NEWS_SERVER")
                .iter()
                .any(|check| check["title"]
                    .as_str()
                    .unwrap()
                    .contains("failed its last check")),
            "{report}"
        );

        // Fixed: the right password is saved (encrypted by the write transform).
        let fixed = admin
            .query(
                "mutation U($id: String!, $input: UpdateUsenetServerInput!) { \
                 updateUsenetServer(id: $id, input: $input) { success error } }",
                json!({ "id": server, "input": { "encryptedPassword": NEWS_PASSWORD } }),
            )
            .await;
        assert_eq!(fixed["updateUsenetServer"]["success"], true, "{fixed}");
        assert_eq!(test_news_server(&mut admin, &server).await["success"], true);

        let result = search_missing(&mut admin, &show).await;
        assert_eq!(
            result["queued"], 2,
            "only the two valid NZBs (damaged zip + zip-slip zip) are queued; hostile NZB and off-origin link are refused: {result}"
        );

        let broken = wait_for_download(
            &mut admin,
            "Broken Show S01E01 1080p WEB-DL x264-GRP",
            "failed",
        )
        .await;
        let reason = broken["errorMessage"].as_str().unwrap();
        assert!(reason.contains("Extraction failed"), "{broken}");
        assert_eq!(
            episode(&mut admin, &first).await["mediaFileId"],
            Value::Null
        );

        let zip_slip_dl = wait_for_download(
            &mut admin,
            "Broken Show S01E03 1080p WEB-DL x264-GRP",
            "failed",
        )
        .await;
        let zip_reason = zip_slip_dl["errorMessage"].as_str().unwrap();
        assert!(zip_reason.contains("Extraction failed"), "{zip_slip_dl}");
        assert_eq!(
            episode(&mut admin, &third).await["mediaFileId"],
            Value::Null
        );
        // The hostile NZB and off-origin link never became downloads, and nothing escaped.
        let all = downloads(&mut admin).await;
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(!app.path("escape.mkv").exists());
        assert!(!app.path("zip-escape.mkv").exists());
        // The failed releases are blocklisted so the next search tries another.
        let blocked = admin
            .query(
                "query { releaseBlocklists { edges { node { guid reason } } } }",
                json!({}),
            )
            .await;
        assert!(
            blocked.to_string().contains("geekseek.php?guid=damaged1"),
            "{blocked}"
        );
        assert!(
            blocked.to_string().contains("geekseek.php?guid=zipslip3"),
            "{blocked}"
        );

        app.shutdown().await;
        news.stop();
    });
}

#[test]
fn protocol_routing_and_independent_indexer_and_news_server_validation() {
    common::run_app_test(|| async {
        let news = MockNewsServer::start(Some(NEWS_USER), Some(NEWS_PASSWORD)).await;
        let nzb_indexer = MockNewznab::start().await;
        let torrent_indexer = common::mock_indexer::MockIndexer::start().await;

        // Mixed show: higher-res NZB on NZBGeek + lower-res torrent on Torznab.
        let nzb_video = filler(11, 32 * 1024);
        let (nzb_xml, _) = post(&news, "Mixed.Show.S01E01.1080p.mkv", &nzb_video, 16_000).await;
        nzb_indexer.add(NzbRelease {
            id: "mixed1".into(),
            title: "Mixed Show S01E01 1080p WEB-DL x264-NZB".into(),
            nzb: nzb(&[nzb_xml]),
            season: 1,
            episode: 1,
            link_override: None,
        });
        let torrent_release = torrent_indexer
            .add_release(
                "Mixed Show S01E01 720p WEB-DL x264-TOR",
                "Mixed.Show.S01E01.720p.mkv",
                32 * 1024,
            )
            .await;

        // Usenet-only show: only exists on NZBGeek.
        let nzb_only_video = filler(12, 32 * 1024);
        let (only_xml, _) = post(
            &news,
            "Usenet.Only.S01E01.1080p.mkv",
            &nzb_only_video,
            16_000,
        )
        .await;
        nzb_indexer.add(NzbRelease {
            id: "only1".into(),
            title: "Usenet Only S01E01 1080p WEB-DL x264-NZB".into(),
            nzb: nzb(&[only_xml]),
            season: 1,
            episode: 1,
            link_override: None,
        });

        let app = start_app().await;
        let mut admin = app.admin_client().await;
        let user_id = admin.user_id.clone().expect("admin id");
        let library_path = app.path("media/tv-mixed");
        std::fs::create_dir_all(&library_path).unwrap();
        let library = admin
            .query(
                r#"mutation C($input: CreateLibraryInput!) {
                     createLibrary(input: $input) { success error library { id } }
                   }"#,
                json!({ "input": {
                    "userId": user_id, "name": "TV Mixed",
                    "path": library_path.to_string_lossy(),
                    "libraryType": "tv", "autoScan": false, "autoOrganize": false,
                    "namingPattern": "", "scanIntervalMinutes": 60,
                    "watchForChanges": false, "scanning": false
                }}),
            )
            .await;
        assert_eq!(library["createLibrary"]["success"], true, "{library}");
        let library_id = library["createLibrary"]["library"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 1. Independent validation: bad Newznab API key fails testSource while a healthy news
        // server still passes testUsenetServer.
        let bad_nzb_source = admin
            .query(
                r#"mutation C($input: CreateSourceInput!) {
                     createSource(input: $input) { success error source { id } }
                   }"#,
                json!({ "input": {
                    "name": "Fixture Geek", "sourceType": "usenet_indexer",
                    "definitionId": "newznab", "enabled": true, "priority": 1,
                    "mediaTypes": "tv,movies", "siteUrl": nzb_indexer.base_url,
                    "supportsSearch": true, "supportsTvSearch": true,
                    "supportsMovieSearch": true, "supportsMusicSearch": false,
                    "supportsBookSearch": false,
                    "credentials": "{\"ApiKey\":\"bad-key\"}", "errorCount": 0
                }}),
            )
            .await;
        assert_eq!(
            bad_nzb_source["createSource"]["success"], true,
            "{bad_nzb_source}"
        );
        let nzb_source_id = bad_nzb_source["createSource"]["source"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let server_id =
            create_news_server(&mut admin, &user_id, news.port, Some(NEWS_PASSWORD)).await;
        assert_eq!(
            test_news_server(&mut admin, &server_id).await["success"],
            true
        );
        let bad_source_test = admin
            .wait_until(
                SETTLE,
                "bad Newznab API key to be rejected",
                "mutation T($id: String!) { testSource(id: $id) { success error } }",
                json!({ "id": nzb_source_id }),
                |data| data["testSource"]["success"] == json!(false),
            )
            .await;
        assert_eq!(bad_source_test["testSource"]["success"], false);

        // Fix the Newznab API key, disable the news server, and add a Torznab torrent source.
        let fix_key = admin
            .query(
                r#"mutation U($id: String!, $input: UpdateSourceInput!) {
                     updateSource(id: $id, input: $input) { success error }
                   }"#,
                json!({
                    "id": nzb_source_id,
                    "input": { "credentials": format!("{{\"ApiKey\":\"{API_KEY}\"}}") }
                }),
            )
            .await;
        assert_eq!(fix_key["updateSource"]["success"], true, "{fix_key}");
        admin
            .wait_until(
                SETTLE,
                "fixed Newznab source to succeed",
                "mutation T($id: String!) { testSource(id: $id) { success error } }",
                json!({ "id": nzb_source_id }),
                |data| data["testSource"]["success"] == json!(true),
            )
            .await;
        let disable_news = admin
            .query(
                r#"mutation U($id: String!, $input: UpdateUsenetServerInput!) {
                     updateUsenetServer(id: $id, input: $input) { success error }
                   }"#,
                json!({ "id": server_id, "input": { "enabled": false } }),
            )
            .await;
        assert_eq!(
            disable_news["updateUsenetServer"]["success"], true,
            "{disable_news}"
        );

        let tor_source = admin
            .query(
                r#"mutation C($input: CreateSourceInput!) {
                     createSource(input: $input) { success error source { id } }
                   }"#,
                json!({ "input": {
                    "name": "Fixture Torznab", "sourceType": "torrent_indexer",
                    "definitionId": "torznab", "enabled": true, "priority": 2,
                    "mediaTypes": "tv,movies", "siteUrl": torrent_indexer.base_url,
                    "supportsSearch": true, "supportsTvSearch": true,
                    "supportsMovieSearch": true, "supportsMusicSearch": false,
                    "supportsBookSearch": false,
                    "credentials": format!("{{\"ApiKey\":\"{}\"}}", torrent_indexer.api_key),
                    "errorCount": 0
                }}),
            )
            .await;
        assert_eq!(tor_source["createSource"]["success"], true, "{tor_source}");
        let tor_source_id = tor_source["createSource"]["source"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        admin
            .wait_until(
                SETTLE,
                "Torznab source to load and answer",
                "mutation T($id: String!) { testSource(id: $id) { success error } }",
                json!({ "id": tor_source_id }),
                |data| data["testSource"]["success"] == json!(true),
            )
            .await;

        let world = World {
            user_id: user_id.clone(),
            library_id,
            library_path: library_path.to_string_lossy().to_string(),
            source_id: nzb_source_id,
        };
        let mixed_show = create_show(&mut admin, &world, "Mixed Show").await;
        create_episode(&mut admin, &mixed_show, 1, "Pilot").await;

        // 2. With no enabled news server, readiness warns on NEWS_SERVER without blocking torrents,
        // and searchMissing routes Mixed Show to the torrent client (not NZBGeek).
        let report = readiness(&mut admin, &mixed_show).await;
        assert_eq!(report["ready"], true, "{report}");
        assert_eq!(report["usableSources"], 1, "{report}");
        assert_eq!(
            checks_in(&report, "NEWS_SERVER")[0]["level"],
            "WARNING",
            "{report}"
        );

        let mixed_result = search_missing(&mut admin, &mixed_show).await;
        assert_eq!(mixed_result["outcome"], "QUEUED", "{mixed_result}");
        assert_eq!(mixed_result["queued"], 1, "{mixed_result}");
        assert_eq!(
            nzb_indexer.nzb_fetches(),
            0,
            "no NZB fetched when news server is off"
        );
        assert!(downloads(&mut admin).await.is_empty());
        let torrents = admin
            .query(
                "query { torrents { edges { node { infoHash name } } } }",
                json!({}),
            )
            .await;
        assert!(
            torrents
                .to_string()
                .to_ascii_lowercase()
                .contains(&torrent_release.info_hash.to_ascii_lowercase()),
            "expected torrent release to be routed to torrent client: {torrents}"
        );

        // 3. Re-enable the news server: now readiness reports both sources usable and Usenet Only
        // routes to the Usenet worker and imports cleanly.
        let enable_news = admin
            .query(
                r#"mutation U($id: String!, $input: UpdateUsenetServerInput!) {
                     updateUsenetServer(id: $id, input: $input) { success error }
                   }"#,
                json!({ "id": server_id, "input": { "enabled": true } }),
            )
            .await;
        assert_eq!(
            enable_news["updateUsenetServer"]["success"], true,
            "{enable_news}"
        );
        let usenet_show = create_show(&mut admin, &world, "Usenet Only").await;
        let usenet_ep = create_episode(&mut admin, &usenet_show, 1, "Pilot").await;
        let report = readiness(&mut admin, &usenet_show).await;
        assert_eq!(report["usableSources"], 2, "{report}");
        assert_eq!(
            checks_in(&report, "NEWS_SERVER")[0]["level"],
            "READY",
            "{report}"
        );

        let usenet_result = search_missing(&mut admin, &usenet_show).await;
        assert_eq!(usenet_result["outcome"], "QUEUED", "{usenet_result}");
        wait_for_download(
            &mut admin,
            "Usenet Only S01E01 1080p WEB-DL x264-NZB",
            "completed",
        )
        .await;
        assert!(!episode(&mut admin, &usenet_ep).await["mediaFileId"].is_null());

        app.shutdown().await;
        news.stop();
        torrent_indexer.shutdown().await;
    });
}
