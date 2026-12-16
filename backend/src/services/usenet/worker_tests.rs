//! The Usenet worker against a loopback mock news server and an in-memory database (Q172).
//! Every release is synthetic; nothing reaches a real indexer, news server or library.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use graphql_orm::DbPool;

use super::mock_server::MockNewsServer;
use super::par2;
use super::worker::*;
use super::yenc;
use crate::db::Database;
use crate::graphql::entities::*;
use crate::services::library_scan::{SourceFileImport, SourceProcessSummary};

const USER: &str = "fixture-user";
const PASSWORD: &str = "fixture-pass";

#[derive(Default)]
struct RecordingImporter {
    calls: std::sync::Mutex<Vec<(String, Vec<SourceFileImport>)>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

#[async_trait]
impl UsenetImporter for RecordingImporter {
    async fn import(&self, id: &str, files: Vec<SourceFileImport>) -> SourceProcessSummary {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.calls
            .lock()
            .unwrap()
            .push((id.to_string(), files.clone()));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        SourceProcessSummary {
            success: true,
            files_processed: files.len() as i32,
            ..Default::default()
        }
    }
}

impl RecordingImporter {
    fn calls(&self) -> Vec<(String, Vec<SourceFileImport>)> {
        self.calls.lock().unwrap().clone()
    }
}

struct Fixture {
    db: Database,
    owner: User,
    importer: Arc<RecordingImporter>,
    folder: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let db = Database::new(DbPool::connect("sqlite::memory:").await.unwrap());
    crate::services::database::bootstrap_schema(&db)
        .await
        .unwrap();
    let db = crate::services::database::DatabaseService::new(db)
        .pool()
        .clone();
    let owner = crate::services::database::summary_tests::user(&db).await;
    Fixture {
        db,
        owner,
        importer: Arc::new(RecordingImporter::default()),
        folder: tempfile::tempdir().unwrap(),
    }
}

impl Fixture {
    fn worker(&self) -> UsenetWorker {
        UsenetWorker {
            db: self.db.clone(),
            reveal: Arc::new(|stored: &str| Ok(stored.to_string())),
            importer: self.importer.clone(),
            connect_timeout: Duration::from_secs(2),
            read_timeout: Duration::from_secs(5),
        }
    }

    async fn news_server(&self, port: u16, user: Option<&str>, password: Option<&str>) {
        UsenetServer::insert(
            &self.db,
            CreateUsenetServerInput {
                user_id: self.owner.id.clone(),
                name: format!("Mock {port}"),
                host: "127.0.0.1".into(),
                port: i32::from(port),
                use_ssl: false,
                username: user.map(str::to_string),
                encrypted_password: password.map(str::to_string),
                password_nonce: None,
                connections: 4,
                priority: i32::from(port),
                retention_days: None,
                enabled: true,
                last_error: None,
                error_count: 0,
                last_success_at: None,
            },
        )
        .await
        .unwrap();
    }

    fn job_dir(&self, name: &str) -> std::path::PathBuf {
        self.folder.path().join("usenet").join(name)
    }

    async fn queue(&self, name: &str, nzb: &str) -> UsenetDownload {
        UsenetDownload::insert(
            &self.db,
            CreateUsenetDownloadInput {
                user_id: self.owner.id.clone(),
                nzb_name: name.into(),
                nzb_hash: Some(format!("hash-{name}")),
                nzb_url: None,
                nzb_data: Some(nzb.to_string()),
                state: STATE_QUEUED.into(),
                progress: None,
                size_bytes: None,
                downloaded_bytes: None,
                download_speed: None,
                eta_seconds: None,
                error_message: None,
                retry_count: 0,
                download_path: Some(self.job_dir(name).to_string_lossy().to_string()),
                library_id: None,
                episode_id: None,
                movie_id: None,
                album_id: None,
                audiobook_id: None,
                indexer_id: None,
                show_id: None,
                season: None,
                track_id: None,
                chapter_id: None,
                source_url: None,
                source_guid: None,
                post_process_status: None,
                completed_at: None,
            },
        )
        .await
        .unwrap()
    }

    async fn row(&self, id: &str) -> UsenetDownload {
        UsenetDownload::get(self.db.pool(), &id.to_string())
            .await
            .unwrap()
            .unwrap()
    }
}

fn payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> (seed % 7)) as u8 ^ seed)
        .collect()
}

/// Post `data` as `name` in articles of `segment` bytes; returns the NZB `<file>` element and
/// the message ids in order.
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
        "<file poster=\"fixture\" date=\"1\" subject=\"&quot;{name}&quot; yEnc (1/{total})\">\
         <groups><group>alt.binaries.fixture</group></groups><segments>"
    );
    for (index, chunk) in chunks.iter().enumerate() {
        let id = format!("{}.{index}@fixture.invalid", name.replace(' ', "_"));
        // The article's own name is hostile on purpose: only the NZB's checked name is used.
        let article = yenc::encode_article(
            "../../escaped.bin",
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

fn nzb(files: &[String]) -> String {
    format!(
        "<?xml version=\"1.0\"?><nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\">{}</nzb>",
        files.join("")
    )
}

struct Release {
    nzb: String,
    video: Vec<u8>,
    video_ids: Vec<String>,
}

/// A video split over articles, with a PAR2 index and a recovery volume of `blocks` blocks.
async fn release(server: &MockNewsServer, name: &str, blocks: u32) -> Release {
    let video = payload(name.len() as u8, 40_000);
    let video_name = format!("{name}.mkv");
    let (video_xml, video_ids) = post(server, &video_name, &video, 7_000).await;
    let mut files = vec![video_xml];
    if blocks > 0 {
        let index = par2::create(&[(&video_name, &video)], 4096, 0);
        let volume = par2::create(&[(&video_name, &video)], 4096, blocks);
        files.push(
            post(server, &format!("{name}.par2"), &index, 64 * 1024)
                .await
                .0,
        );
        files.push(
            post(
                server,
                &format!("{name}.vol00+{blocks:02}.par2"),
                &volume,
                64 * 1024,
            )
            .await
            .0,
        );
    }
    Release {
        nzb: nzb(&files),
        video,
        video_ids,
    }
}

#[tokio::test]
async fn a_release_is_fetched_verified_and_imported_once_even_when_completed_twice() {
    let f = fixture().await;
    let server = MockNewsServer::start(Some(USER), Some(PASSWORD)).await;
    f.news_server(server.port, Some(USER), Some(PASSWORD)).await;
    let release = release(&server, "Fixture.Show.S01E01", 2).await;
    let row = f.queue("Fixture.Show.S01E01", &release.nzb).await;

    // Two completions race: the per-row lock lets one through; the other finds it finished.
    let worker = Arc::new(f.worker());
    let (a, b) = tokio::join!(worker.process(&row.id), worker.process(&row.id));
    let mut outcomes = vec![a.unwrap(), b.unwrap()];
    outcomes.sort_by_key(|outcome| format!("{outcome:?}"));
    assert_eq!(
        outcomes,
        vec![ProcessOutcome::Completed, ProcessOutcome::Skipped]
    );
    assert_eq!(
        worker.process(&row.id).await.unwrap(),
        ProcessOutcome::Skipped
    );

    let calls = f.importer.calls();
    assert_eq!(calls.len(), 1, "imported exactly once");
    assert_eq!(f.importer.max_in_flight.load(Ordering::SeqCst), 1);
    let names: Vec<&str> = calls[0]
        .1
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["Fixture.Show.S01E01.mkv"],
        "PAR2 files are not imported"
    );
    let dir = f.job_dir("Fixture.Show.S01E01");
    assert_eq!(
        std::fs::read(dir.join("Fixture.Show.S01E01.mkv")).unwrap(),
        release.video
    );
    // The recovery volume was not needed, so it was never fetched.
    assert!(!dir.join("Fixture.Show.S01E01.vol00+02.par2").exists());
    // The articles' hostile yEnc names were never used.
    assert!(!f.folder.path().join("escaped.bin").exists());
    assert!(!dir.join("escaped.bin").exists());

    let row = f.row(&row.id).await;
    assert_eq!(row.state, STATE_COMPLETED);
    assert_eq!(row.progress.as_deref(), Some("100"));
    assert!(row.completed_at.is_some());
    assert!(row.error_message.is_none());
}

#[tokio::test]
async fn missing_and_damaged_articles_are_rebuilt_from_par2_volumes() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;
    let release = release(&server, "Repair.Me", 6).await;
    // One article is gone everywhere, another fails its CRC.
    server.remove_article(&release.video_ids[1]).await;
    let mut damaged = yenc::encode_article(
        "x",
        release.video.len() as u64,
        Some((4, 6, 21_000)),
        &release.video[21_000..28_000],
    );
    let middle = damaged.len() / 2;
    damaged[middle] ^= 0x55;
    server.add_article(&release.video_ids[3], damaged).await;
    let row = f.queue("Repair.Me", &release.nzb).await;

    assert_eq!(
        f.worker().process(&row.id).await.unwrap(),
        ProcessOutcome::Completed
    );
    let dir = f.job_dir("Repair.Me");
    assert_eq!(
        std::fs::read(dir.join("Repair.Me.mkv")).unwrap(),
        release.video
    );
    assert!(
        dir.join("Repair.Me.vol00+06.par2").exists(),
        "volumes fetched for the repair"
    );
    assert_eq!(f.importer.calls().len(), 1);
}

#[tokio::test]
async fn damage_beyond_repair_or_without_par2_fails_with_a_reason_and_imports_nothing() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;

    let too_damaged = release(&server, "Too.Damaged", 1).await;
    for id in &too_damaged.video_ids[..3] {
        server.remove_article(id).await;
    }
    let row = f.queue("Too.Damaged", &too_damaged.nzb).await;
    let outcome = f.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("too damaged to repair")),
        "{outcome:?}"
    );
    let row = f.row(&row.id).await;
    assert_eq!(row.state, STATE_FAILED);
    assert!(row.error_message.unwrap().contains("too damaged"));

    let bare = release(&server, "No.Par2", 0).await;
    server.remove_article(&bare.video_ids[0]).await;
    let row = f.queue("No.Par2", &bare.nzb).await;
    let outcome = f.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("no PAR2 files")),
        "{outcome:?}"
    );
    assert!(
        f.importer.calls().is_empty(),
        "a damaged release is never imported"
    );
    // A failed row is left alone afterwards.
    assert_eq!(
        f.worker().process(&row.id).await.unwrap(),
        ProcessOutcome::Skipped
    );
}

#[tokio::test]
async fn missing_or_refused_credentials_fail_at_once_and_name_the_server() {
    let f = fixture().await;
    let server = MockNewsServer::start(Some(USER), Some(PASSWORD)).await;
    let release = release(&server, "Creds", 0).await;

    // No news server at all.
    let row = f.queue("Creds.None", &release.nzb).await;
    let outcome = f.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("no news server")),
        "{outcome:?}"
    );

    // A user name with no password: refused before any connection.
    f.news_server(server.port, Some(USER), None).await;
    let row = f.queue("Creds.Missing", &release.nzb).await;
    let outcome = f.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("has no saved password")),
        "{outcome:?}"
    );
    assert_eq!(server.bodies_served(), 0);
    assert_eq!(server.sign_ins_refused(), 0);

    // A wrong password: the server says no, the row fails and is not retried.
    let wrong = fixture().await;
    wrong
        .news_server(server.port, Some(USER), Some("wrong"))
        .await;
    let row = wrong.queue("Creds.Wrong", &release.nzb).await;
    let outcome = wrong.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("refused the sign-in")),
        "{outcome:?}"
    );
    let row = wrong.row(&row.id).await;
    assert_eq!(row.retry_count, 0);
    assert!(server.sign_ins_refused() >= 1);
    assert!(
        !row.error_message.unwrap().contains("wrong"),
        "the password never appears in the reason"
    );
}

#[tokio::test]
async fn an_unreachable_server_is_retried_later_then_given_up() {
    let f = fixture().await;
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    f.news_server(closed, None, None).await;
    let server = MockNewsServer::start(None, None).await;
    let release = release(&server, "Away", 0).await;
    let row = f.queue("Away", &release.nzb).await;
    let worker = f.worker();
    let outcome = worker.process(&row.id).await.unwrap();
    assert!(matches!(outcome, ProcessOutcome::Retry(_)), "{outcome:?}");
    let after = f.row(&row.id).await;
    assert_eq!(after.state, STATE_QUEUED);
    assert_eq!(after.retry_count, 1);
    assert!(
        !UsenetWorker::due(&after, chrono::Utc::now()),
        "it waits before trying again (updated_at {:?})",
        after.updated_at
    );
    assert!(UsenetWorker::due(
        &after,
        chrono::Utc::now() + chrono::Duration::minutes(5)
    ));
    for _ in 1..MAX_ATTEMPTS {
        worker.process(&row.id).await.unwrap();
    }
    let after = f.row(&row.id).await;
    assert_eq!(after.state, STATE_FAILED);
    assert!(after.error_message.unwrap().contains("gave up"));
}

#[tokio::test]
async fn a_restart_resumes_from_what_is_on_disk() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;
    let first = payload(3, 20_000);
    let second = payload(4, 20_000);
    let (first_xml, _) = post(&server, "Resume.part1.mkv", &first, 5_000).await;
    let (second_xml, _) = post(&server, "Resume.part2.mkv", &second, 5_000).await;
    let row = f
        .queue("Resume", &nzb(&[first_xml.clone(), second_xml]))
        .await;

    // Stopped mid-download: the first file finished, the second had not.
    let dir = f.job_dir("Resume");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Resume.part1.mkv"), &first).unwrap();
    std::fs::write(
        dir.join(RESUME_FILE),
        r#"{"complete":["Resume.part1.mkv"],"damaged":{}}"#,
    )
    .unwrap();
    UsenetDownload::update_by_id(
        &f.db,
        &row.id,
        UpdateUsenetDownloadInput {
            state: Some(STATE_DOWNLOADING.into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        f.worker().process(&row.id).await.unwrap(),
        ProcessOutcome::Completed
    );
    assert_eq!(
        server.bodies_served(),
        4,
        "only the unfinished file is fetched again"
    );
    assert_eq!(std::fs::read(dir.join("Resume.part2.mkv")).unwrap(), second);

    // Stopped mid-import: nothing is fetched, the import runs again (and is itself idempotent).
    let again = f.queue("Resume.Again", &nzb(&[first_xml])).await;
    let again_dir = f.job_dir("Resume.Again");
    std::fs::create_dir_all(&again_dir).unwrap();
    std::fs::write(again_dir.join("Done.mkv"), &first).unwrap();
    UsenetDownload::update_by_id(
        &f.db,
        &again.id,
        UpdateUsenetDownloadInput {
            state: Some(STATE_IMPORTING.into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let served = server.bodies_served();
    assert_eq!(
        f.worker().process(&again.id).await.unwrap(),
        ProcessOutcome::Completed
    );
    assert_eq!(server.bodies_served(), served);
    assert_eq!(f.importer.calls().len(), 2);
    // Every unfinished row is found on start-up.
    assert!(f.worker().pending().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_hostile_nzb_fails_the_row_and_writes_nothing_outside_its_folder() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;
    let (xml, _) = post(&server, "../../outside.mkv", &payload(1, 1000), 500).await;
    let row = f.queue("Hostile", &nzb(&[xml])).await;
    let outcome = f.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("NZB was refused")),
        "{outcome:?}"
    );
    assert_eq!(server.bodies_served(), 0);
    assert!(!f.folder.path().join("outside.mkv").exists());
    assert!(!f.folder.path().join("usenet/outside.mkv").exists());
}

#[tokio::test]
async fn a_row_pointing_outside_a_usenet_job_folder_is_refused() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;
    let (xml, _) = post(&server, "show.mkv", &payload(2, 1000), 500).await;
    let row = f.queue("Elsewhere", &nzb(&[xml])).await;
    let library = f.folder.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    std::fs::write(library.join("keep.mkv"), b"keep").unwrap();
    UsenetDownload::update_by_id(
        &f.db,
        &row.id,
        UpdateUsenetDownloadInput {
            download_path: Some(Some(library.to_string_lossy().to_string())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let outcome = f.worker().process(&row.id).await.unwrap();
    assert!(
        matches!(&outcome, ProcessOutcome::Failed(why) if why.contains("not a Usenet job folder")),
        "{outcome:?}"
    );
    assert_eq!(server.bodies_served(), 0);
    assert_eq!(std::fs::read(library.join("keep.mkv")).unwrap(), b"keep");
}

#[test]
fn only_folders_directly_inside_a_usenet_folder_are_job_folders() {
    use super::worker::job_dir;
    assert!(job_dir(Some("/data/downloads/usenet/Show.S01E01-abc")).is_ok());
    for bad in [
        None,
        Some("relative/usenet/job"),
        Some("/data/downloads/usenet/../library"),
        Some("/data/downloads/usenet"),
        Some("/data/library/Show"),
        Some("/data/downloads/usenet/.hidden"),
        Some("/data/downloads/usenet/job/.."),
    ] {
        assert!(job_dir(bad).is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn missing_articles_fall_back_to_lower_priority_news_server_and_skip_broken_config() {
    let f = fixture().await;
    let primary = MockNewsServer::start(Some(USER), Some(PASSWORD)).await;
    let backup = MockNewsServer::start(Some(USER), Some(PASSWORD)).await;
    let release = release(&primary, "Fallback.Show.S01E01", 0).await;
    // Move one article exclusively onto the backup server.
    primary.remove_article(&release.video_ids[1]).await;
    let chunk = &release.video[7_000..14_000];
    let article = yenc::encode_article(
        "Fallback.Show.S01E01.mkv",
        release.video.len() as u64,
        Some((2, release.video_ids.len() as u32, 7_000)),
        chunk,
    );
    backup.add_article(&release.video_ids[1], article).await;

    // A misconfigured enabled server (username without password) must not block the valid pair.
    f.news_server(1, Some(USER), None).await;
    f.news_server(primary.port, Some(USER), Some(PASSWORD))
        .await;
    f.news_server(backup.port, Some(USER), Some(PASSWORD)).await;

    let row = f.queue("Fallback.Show.S01E01", &release.nzb).await;
    assert_eq!(
        f.worker().process(&row.id).await.unwrap(),
        ProcessOutcome::Completed
    );
    let dir = f.job_dir("Fallback.Show.S01E01");
    assert_eq!(
        std::fs::read(dir.join("Fallback.Show.S01E01.mkv")).unwrap(),
        release.video
    );
    assert_eq!(backup.bodies_served(), 1);
    assert_eq!(f.importer.calls().len(), 1);
}

#[tokio::test]
async fn a_restart_during_verification_repairs_without_refetching_completed_files() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;
    let release = release(&server, "Verify.Restart", 4).await;
    let row = f.queue("Verify.Restart", &release.nzb).await;

    let dir = f.job_dir("Verify.Restart");
    std::fs::create_dir_all(&dir).unwrap();
    // Simulate a crash after downloading the data file (with one damaged slice) and the PAR2 index.
    let mut damaged = release.video.clone();
    damaged[100] ^= 0xFF;
    std::fs::write(dir.join("Verify.Restart.mkv"), &damaged).unwrap();
    let index = par2::create(&[("Verify.Restart.mkv", &release.video)], 4096, 0);
    std::fs::write(dir.join("Verify.Restart.par2"), &index).unwrap();
    std::fs::write(
        dir.join(RESUME_FILE),
        r#"{"complete":["Verify.Restart.mkv","Verify.Restart.par2"],"damaged":{}}"#,
    )
    .unwrap();
    UsenetDownload::update_by_id(
        &f.db,
        &row.id,
        UpdateUsenetDownloadInput {
            state: Some(STATE_VERIFYING.into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        f.worker().process(&row.id).await.unwrap(),
        ProcessOutcome::Completed
    );
    // Only the PAR2 recovery volume needed to be fetched (1 article); data and index were reused.
    assert_eq!(server.bodies_served(), 1);
    assert_eq!(
        std::fs::read(dir.join("Verify.Restart.mkv")).unwrap(),
        release.video
    );
}

#[tokio::test]
async fn a_cancelled_download_is_skipped_and_never_imported_or_resumed() {
    let f = fixture().await;
    let server = MockNewsServer::start(None, None).await;
    f.news_server(server.port, None, None).await;
    let release = release(&server, "Cancel.Show.S01E01", 2).await;
    let row = f.queue("Cancel.Show.S01E01", &release.nzb).await;

    UsenetDownload::update_by_id(
        &f.db,
        &row.id,
        UpdateUsenetDownloadInput {
            state: Some(STATE_CANCELLED.into()),
            error_message: Some(Some("Cancelled by user".into())),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(!is_active(STATE_CANCELLED));
    assert!(f.worker().pending().await.unwrap().is_empty());
    assert_eq!(
        f.worker().process(&row.id).await.unwrap(),
        ProcessOutcome::Skipped
    );
    assert_eq!(server.bodies_served(), 0);
    assert!(f.importer.calls().is_empty());
    assert_eq!(f.row(&row.id).await.state, STATE_CANCELLED);
}
