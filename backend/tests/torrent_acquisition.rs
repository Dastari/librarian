//! Torrent acquisition from search or feed to a playable library item (issue #57).
//!
//! `acquisition_pipeline.rs` covers the decisions one at a time (profile rules, pack hunting,
//! feed matching, cleanup). This file follows one wanted release all the way through with real
//! media, the way a person would see it, with the library's automatic folder organisation off:
//!
//! - the release is found (indexer search for a season pack, an RSS feed for single episodes),
//! - it downloads over loopback from [`MockIndexer`] and keeps seeding, its payload untouched,
//! - each video is linked to the episode it is, a library file that is already there is never
//!   overwritten, and the bundled subtitles come along under library names,
//! - ffprobe analyses the imported file, the subtitles are listed and served as WebVTT, the
//!   video streams, the show's artwork is left as it was, and a rescan moves nothing.
//!
//! Libraries are local folders and a simulated SMB share ([`common::sim_share::SimShare`]).
//! Nothing here reaches a network service: indexer, tracker, peer and share are all in-process.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::mock_indexer::{MockIndexer, PayloadFile};
use common::sim_share::SimShare;
use common::{ACCESS_COOKIE, GqlClient, TestApp, TestAppOptions};
use serde_json::{Value, json};

const SETTLE: Duration = Duration::from_secs(90);

const POSTER: &str = "https://image.tmdb.org/t/p/original/synthetic-poster.jpg";
const BACKDROP: &str = "https://image.tmdb.org/t/p/original/synthetic-backdrop.jpg";
const STILL: &str = "https://image.tmdb.org/t/p/original/synthetic-still.jpg";

const SUBTITLE_TEXT: &str = "1\n00:00:00,500 --> 00:00:02,000\nSynthetic caption\n";

// ---------------------------------------------------------------------------
// A season pack from an indexer search into a local library
// ---------------------------------------------------------------------------

#[test]
fn a_season_pack_from_search_is_ready_to_play_with_organisation_off() {
    common::run_app_test(|| async {
        let media = tempfile::tempdir().unwrap();
        let first = video(media.path(), "e01.mkv", 440);
        let second = video(media.path(), "e02.mkv", 550);
        let third = video(media.path(), "e03.mkv", 660);

        let indexer = MockIndexer::start().await;
        let folder = "Ready.Show.S01.1080p.WEB-DL.x264-GRP";
        let pack = indexer
            .add_release_with_files(
                "Ready Show S01 1080p WEB-DL x264-GRP",
                Some(folder),
                &[
                    PayloadFile::with_contents("Ready.Show.S01E01.1080p.mkv", first.clone()),
                    PayloadFile::with_contents("Ready.Show.S01E02.1080p.mkv", second.clone()),
                    PayloadFile::with_contents("Ready.Show.S01E03.1080p.mkv", third.clone()),
                    // A season pack's subtitles, one folder per episode (Q118).
                    PayloadFile::with_contents(
                        "Subs/Ready.Show.S01E01.1080p/2_English.srt",
                        SUBTITLE_TEXT.as_bytes().to_vec(),
                    ),
                    // And one named after its video.
                    PayloadFile::with_contents(
                        "Ready.Show.S01E02.1080p.en.srt",
                        SUBTITLE_TEXT.as_bytes().to_vec(),
                    ),
                ],
            )
            .await;
        // A higher-seeder 720p pack must be rejected by the quality profile.
        let wrong_res_pack = indexer
            .add_release_with_files(
                "Ready Show S01 720p WEB-DL x264-LOWRES",
                Some("Ready.Show.S01.720p.WEB-DL.x264-LOWRES"),
                &[
                    PayloadFile::new("Ready.Show.S01E01.720p.mkv", 24 * 1024),
                    PayloadFile::new("Ready.Show.S01E02.720p.mkv", 24 * 1024),
                    PayloadFile::new("Ready.Show.S01E03.720p.mkv", 24 * 1024),
                ],
            )
            .await;
        indexer.amend_last(|release| release.seeders = 99);
        // A same-episode single release with fewer seeders: the pack must win the hunt.
        let single = indexer
            .add_release(
                "Ready Show S01E01 1080p WEB-DL x264-OTHER",
                "single.mkv",
                32 * 1024,
            )
            .await;
        indexer.amend_last(|release| release.seeders = 5);

        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            with_transcode: true,
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(
            &mut admin,
            "subtitles.preferred_languages",
            "eng",
            "subtitles",
        )
        .await;

        let library_path = app.path("media/tv");
        std::fs::create_dir_all(&library_path).unwrap();
        let library_path = library_path.to_string_lossy().to_string();
        let library = create_library(&mut admin, &library_path).await;
        add_indexer(&mut admin, &indexer).await;
        let profile = create_profile(
            &mut admin,
            json!({ "allowSeasonPacks": true, "allowedResolutions": ["1080p"] }),
        )
        .await;
        let show = create_show(&mut admin, &library, "Ready Show", Some(&profile)).await;
        let e01 = create_episode(&mut admin, &show, 1, "First Light", true).await;
        let e02 = create_episode(&mut admin, &show, 2, "Second Wind", true).await;
        let e03 = create_episode(&mut admin, &show, 3, "Third Act", false).await;

        // The third episode is already in the library: a different file, at exactly the place the
        // naming pattern would put the pack's copy.
        let season = Path::new(&library_path).join("Ready Show/Season 01");
        let kept = season.join("Ready Show - S01E03 - Third Act.mkv");
        std::fs::create_dir_all(&season).unwrap();
        let kept_bytes = video(media.path(), "kept.mkv", 770);
        std::fs::write(&kept, &kept_bytes).unwrap();
        let kept_record = common::playback::create(
            &mut admin,
            "MediaFile",
            json!({
                "libraryId": library, "episodeId": e03, "path": kept.to_string_lossy(),
                "relativePath": "Ready Show/Season 01/Ready Show - S01E03 - Third Act.mkv",
                "size": kept_bytes.len(), "isHdr": false, "addedAt": "2026-12-01T00:00:00Z"
            }),
        )
        .await;
        update(
            &mut admin,
            "Episode",
            &e03,
            json!({ "mediaFileId": kept_record }),
        )
        .await;

        // Discovery and selection: one search, the pack chosen over the single episode.
        let searched = admin
            .query(
                "mutation S($id: String!) { searchMissing(input: { showId: $id }) \
                 { success error queued } }",
                json!({ "id": show }),
            )
            .await;
        assert_eq!(searched["searchMissing"]["queued"], 1, "{searched}");
        assert!(
            torrent(&mut admin, &wrong_res_pack.info_hash).await["id"].is_null(),
            "the 720p pack must be rejected by the quality profile"
        );
        assert!(
            torrent(&mut admin, &single.info_hash).await["id"].is_null(),
            "the single episode must not be grabbed alongside the pack"
        );

        let grabbed = wait_for_post_process(&mut admin, &pack.info_hash).await;
        assert_eq!(grabbed["showId"], show, "{grabbed}");
        assert_eq!(grabbed["season"], 1, "{grabbed}");
        // Two episodes in, one refused to protect the file already there: partial, not failed.
        assert_eq!(grabbed["postProcessStatus"], "partial", "{grabbed}");

        // The download is untouched and still seeding.
        let save_path = PathBuf::from(grabbed["savePath"].as_str().unwrap());
        let payload = locate_payload(&save_path, folder);
        for (name, bytes) in [
            ("Ready.Show.S01E01.1080p.mkv", &first),
            ("Ready.Show.S01E02.1080p.mkv", &second),
            ("Ready.Show.S01E03.1080p.mkv", &third),
        ] {
            assert_eq!(
                &std::fs::read(payload.join(name)).unwrap(),
                bytes,
                "the payload's {name} must be left exactly as downloaded"
            );
        }
        assert!(
            payload
                .join("Subs/Ready.Show.S01E01.1080p/2_English.srt")
                .is_file()
        );
        assert!(payload.join("Ready.Show.S01E02.1080p.en.srt").is_file());
        assert_eq!(live_state(&mut admin, &pack.info_hash).await, "seeding");

        // The file that was there is still there, unchanged, and still the third episode's.
        assert_eq!(
            std::fs::read(&kept).unwrap(),
            kept_bytes,
            "never overwritten"
        );
        let third_episode = episode(&mut admin, &e03).await;
        assert_eq!(third_episode["mediaFileId"], kept_record, "{third_episode}");
        assert_eq!(
            media_file(&mut admin, &kept_record).await["path"],
            kept.to_string_lossy().as_ref()
        );
        // The refused file keeps its own record at the download's path, so a person can still
        // match or approve it; the library's record was not taken over for it.
        let refused = payload.join("Ready.Show.S01E03.1080p.mkv");
        let refused_rows = admin
            .query(
                "query($path:String!){mediaFiles(where:{path:{eq:$path}}){edges{node{id libraryId episodeId}}}}",
                json!({ "path": refused.to_string_lossy() }),
            )
            .await;
        let refused_rows = refused_rows["mediaFiles"]["edges"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(refused_rows.len(), 1, "{refused_rows:?}");
        assert_ne!(refused_rows[0]["node"]["id"], kept_record);
        assert!(refused_rows[0]["node"]["episodeId"].is_null());
        assert!(
            notification_titles(&mut admin)
                .await
                .iter()
                .any(|title| title == "Torrent import conflict skipped"),
            "the person is told why the third episode was not imported"
        );

        // The two wanted episodes are linked, analysed and have their subtitles.
        let http = reqwest::Client::new();
        let cookie = format!("{ACCESS_COOKIE}={}", admin.cookies[ACCESS_COOKIE]);
        for (episode_id, name, source) in [
            (&e01, "Ready Show - S01E01 - First Light", &first),
            (&e02, "Ready Show - S01E02 - Second Wind", &second),
        ] {
            let placed = season.join(format!("{name}.mkv"));
            assert_eq!(&std::fs::read(&placed).unwrap(), source, "{name}");
            // A hard link into the library: the seeding copy costs no second copy on disk.
            assert!(
                same_inode(&placed, &payload.join(source_name(source, &first, &second))),
                "{name} should share the download's blocks"
            );
            let linked = episode(&mut admin, episode_id).await;
            assert_eq!(linked["wanted"], false, "{linked}");
            assert_eq!(
                linked["stillUrl"], STILL,
                "artwork is left as it was: {linked}"
            );
            let file_id = linked["mediaFileId"].as_str().expect("linked").to_string();
            let file = wait_for_analysis(&mut admin, &file_id).await;
            assert_eq!(file["path"], placed.to_string_lossy().as_ref(), "{file}");
            assert_eq!(
                file["relativePath"],
                format!("Ready Show/Season 01/{name}.mkv"),
                "{file}"
            );
            assert_eq!(file["episodeId"], *episode_id);
            assert_eq!(file["libraryId"], library);
            assert_eq!(file["videoCodec"], "h264", "{file}");
            assert_eq!(file["audioCodec"], "aac", "{file}");
            assert!(file["duration"].as_i64().unwrap_or(0) >= 2, "{file}");

            let subtitle_path = season.join(format!("{name}.en.srt"));
            assert_eq!(
                std::fs::read_to_string(&subtitle_path).unwrap(),
                SUBTITLE_TEXT
            );
            let subtitle = wait_for_sidecar(&mut admin, &file_id).await;
            assert_eq!(subtitle["language"], "eng", "{subtitle}");
            assert_eq!(
                subtitle["filePath"],
                subtitle_path.to_string_lossy().as_ref()
            );
            assert_playable(
                &http,
                &app,
                &cookie,
                &file_id,
                subtitle["id"].as_str().unwrap(),
                true,
            )
            .await;
            // Configured for English, and English is here: no automatic download is spent on it.
            assert!(
                auto_skip_reason(&mut admin, &file_id).await.is_some(),
                "{name} already has an English subtitle"
            );
        }

        let shown = admin
            .query(
                "query S($id: String!) { show(id: $id) { posterUrl backdropUrl } }",
                json!({ "id": show }),
            )
            .await;
        assert_eq!(shown["show"]["posterUrl"], POSTER, "{shown}");
        assert_eq!(shown["show"]["backdropUrl"], BACKDROP, "{shown}");

        // Organisation is off: a rescan neither moves nor duplicates anything.
        let before = list_tree(&library_path);
        scan(&mut admin, &library).await;
        assert_eq!(
            list_tree(&library_path),
            before,
            "a rescan must not move files"
        );
        assert_eq!(library_file_count(&mut admin, &library).await, 3);

        app.shutdown().await;
        indexer.shutdown().await;
    });
}

// ---------------------------------------------------------------------------
// Single episodes from an RSS feed into a library on a share
// ---------------------------------------------------------------------------

#[test]
fn feed_episodes_import_onto_a_share_without_overwriting_and_play() {
    common::run_app_test(|| async {
        let media = tempfile::tempdir().unwrap();
        let first = video(media.path(), "e01.mkv", 330);
        let second = video(media.path(), "e02.mkv", 360);

        let indexer = MockIndexer::start().await;
        // A 720p item in the feed must be filtered out by the show's quality profile.
        let wrong_res = indexer
            .add_release(
                "Share Show S01E01 720p WEB-DL x264-LOWRES",
                "Share.Show.S01E01.720p.mkv",
                24 * 1024,
            )
            .await;
        let release_one = indexer
            .add_release_with_files(
                "Share Show S01E01 1080p WEB-DL x264-GRP",
                Some("Share.Show.S01E01.1080p.WEB-DL.x264-GRP"),
                &[
                    PayloadFile::with_contents("Share.Show.S01E01.1080p.mkv", first.clone()),
                    PayloadFile::with_contents(
                        "Subs/2_English.srt",
                        SUBTITLE_TEXT.as_bytes().to_vec(),
                    ),
                ],
            )
            .await;
        let release_two = indexer
            .add_release_with_files(
                "Share Show S01E02 1080p WEB-DL x264-GRP",
                None,
                &[PayloadFile::with_contents(
                    "Share.Show.S01E02.1080p.mkv",
                    second.clone(),
                )],
            )
            .await;

        let share_folder = tempfile::tempdir().unwrap();
        let host = format!("sim-{}.invalid", uuid::Uuid::new_v4().simple());
        let share = SimShare::register(&host, share_folder.path());
        let library_path = format!("{share}/TV");
        let library_local = share_folder.path().join("TV");

        // Something unrelated already sits where the second episode would go.
        let stray_local = library_local.join("Share Show/Season 01/Share Show - S01E02 - Two.mkv");
        std::fs::create_dir_all(stray_local.parent().unwrap()).unwrap();
        std::fs::write(&stray_local, b"somebody else's file").unwrap();

        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            fast_auto_download: true,
            with_transcode: true,
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(
            &mut admin,
            "subtitles.preferred_languages",
            "eng",
            "subtitles",
        )
        .await;
        let library = create_library(&mut admin, &library_path).await;
        let profile = create_profile(
            &mut admin,
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;
        let show = create_show(&mut admin, &library, "Share Show", Some(&profile)).await;
        let e01 = create_episode(&mut admin, &show, 1, "One", true).await;
        let e02 = create_episode(&mut admin, &show, 2, "Two", true).await;

        // No indexer source: the feed is the only way in.
        let user_id = admin.user_id.clone().unwrap();
        // A catalogue-only poll would defer the first grab for 30 minutes.
        // Enable grabbing before the scheduler can see this feed.
        common::enable_auto_download(&mut admin).await;
        let feed = admin
            .query(
                r#"mutation C($input: CreateRssFeedInput!) {
                     createRssFeed(input: $input) { success error rssFeed { id } }
                   }"#,
                json!({ "input": {
                    "userId": user_id, "libraryId": library, "name": "Mock feed",
                    "url": format!("{}?t=search&apikey={}", indexer.api_url, indexer.api_key),
                    "enabled": true, "pollIntervalMinutes": 30
                }}),
            )
            .await;
        assert_eq!(feed["createRssFeed"]["success"], true, "{feed}");

        let one = wait_for_post_process(&mut admin, &release_one.info_hash).await;
        assert_eq!(one["episodeId"], e01, "{one}");
        assert_eq!(one["postProcessStatus"], "completed", "{one}");
        let two = wait_for_post_process(&mut admin, &release_two.info_hash).await;
        assert_eq!(two["episodeId"], e02, "{two}");
        assert_ne!(two["postProcessStatus"], "completed", "{two}");
        assert!(
            torrent(&mut admin, &wrong_res.info_hash).await["id"].is_null(),
            "the 720p feed release must not be grabbed when the profile requires 1080p"
        );

        // The stray file is untouched, the second episode is still wanted, and a conflict
        // notification is emitted.
        assert_eq!(
            std::fs::read(&stray_local).unwrap(),
            b"somebody else's file"
        );
        let still_wanted = episode(&mut admin, &e02).await;
        assert!(still_wanted["mediaFileId"].is_null(), "{still_wanted}");
        assert_eq!(still_wanted["wanted"], true, "{still_wanted}");
        assert!(
            notification_titles(&mut admin)
                .await
                .iter()
                .any(|title| title == "Torrent import conflict skipped"),
            "a conflict on a share must report why the file was not overwritten"
        );

        // Both downloads are still there and seeding; the share got a copy, not a link.
        let payload_one = locate_payload(
            Path::new(one["savePath"].as_str().unwrap()),
            "Share.Show.S01E01.1080p.WEB-DL.x264-GRP",
        );
        assert_eq!(
            std::fs::read(payload_one.join("Share.Show.S01E01.1080p.mkv")).unwrap(),
            first
        );
        assert!(payload_one.join("Subs/2_English.srt").is_file());
        let payload_two = locate_file(
            Path::new(two["savePath"].as_str().unwrap()),
            "Share.Show.S01E02.1080p.mkv",
        );
        assert_eq!(std::fs::read(payload_two).unwrap(), second);
        assert_eq!(
            live_state(&mut admin, &release_one.info_hash).await,
            "seeding"
        );
        assert_eq!(
            live_state(&mut admin, &release_two.info_hash).await,
            "seeding"
        );

        let placed = format!("{library_path}/Share Show/Season 01/Share Show - S01E01 - One.mkv");
        let placed_local = library_local.join("Share Show/Season 01/Share Show - S01E01 - One.mkv");
        assert_eq!(std::fs::read(&placed_local).unwrap(), first);
        assert!(
            !same_inode(
                &placed_local,
                &payload_one.join("Share.Show.S01E01.1080p.mkv")
            ),
            "a share has no hard links: the library gets its own copy"
        );
        // A second completion after a cross-device copy must reuse its receipt.
        let replay = admin.query(r#"mutation Replay($hash: String!) {
            processSource(sourceType:"torrent", sourceId:$hash) { success filesProcessed filesFailed error }
        }"#, json!({"hash":release_one.info_hash})).await;
        assert_eq!(replay["processSource"]["success"], true, "{replay}");
        assert_eq!(replay["processSource"]["filesFailed"], 0, "{replay}");
        let receipt = admin.query(r#"query Receipt($hash: String!) {
            pendingFileMatches(where:{sourceId:{eq:$hash}}){edges{node{id copiedAt copyError episodeId}}}
        }"#,json!({"hash":release_one.info_hash})).await;
        let rows = receipt["pendingFileMatches"]["edges"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["node"]["episodeId"], e01);
        assert!(rows[0]["node"]["copiedAt"].is_string(), "{receipt}");
        assert!(rows[0]["node"]["copyError"].is_null(), "{receipt}");
        assert_eq!(
            torrent(&mut admin, &release_one.info_hash).await["postProcessStatus"],
            "completed"
        );
        assert_eq!(std::fs::read(&placed_local).unwrap(), first);
        let subtitle_local =
            library_local.join("Share Show/Season 01/Share Show - S01E01 - One.en.srt");
        assert_eq!(
            std::fs::read_to_string(&subtitle_local).unwrap(),
            SUBTITLE_TEXT
        );

        let linked = episode(&mut admin, &e01).await;
        assert_eq!(linked["wanted"], false, "{linked}");
        assert_eq!(
            linked["stillUrl"], STILL,
            "artwork is left as it was: {linked}"
        );
        let file_id = linked["mediaFileId"].as_str().expect("linked").to_string();
        let file = wait_for_analysis(&mut admin, &file_id).await;
        assert_eq!(file["path"], placed, "{file}");
        assert_eq!(
            file["relativePath"], "Share Show/Season 01/Share Show - S01E01 - One.mkv",
            "{file}"
        );
        assert_eq!(file["episodeId"], e01);
        assert_eq!(file["libraryId"], library);
        assert_eq!(file["videoCodec"], "h264", "{file}");
        assert_eq!(file["audioCodec"], "aac", "{file}");
        assert!(file["duration"].as_i64().unwrap_or(0) >= 2, "{file}");
        let subtitle = wait_for_sidecar(&mut admin, &file_id).await;
        assert_eq!(subtitle["language"], "eng", "{subtitle}");
        assert_eq!(
            subtitle["filePath"],
            format!("{library_path}/Share Show/Season 01/Share Show - S01E01 - One.en.srt")
        );
        assert!(
            auto_skip_reason(&mut admin, &file_id).await.is_some(),
            "the share episode already has a configured English subtitle"
        );
        let http = reqwest::Client::new();
        let cookie = format!("{ACCESS_COOKIE}={}", admin.cookies[ACCESS_COOKIE]);
        assert_playable(
            &http,
            &app,
            &cookie,
            &file_id,
            subtitle["id"].as_str().unwrap(),
            true,
        )
        .await;

        let shown = admin
            .query(
                "query S($id: String!) { show(id: $id) { posterUrl backdropUrl } }",
                json!({ "id": show }),
            )
            .await;
        assert_eq!(shown["show"]["posterUrl"], POSTER, "{shown}");
        assert_eq!(shown["show"]["backdropUrl"], BACKDROP, "{shown}");

        // Organisation is off on the share too: a rescan moves nothing on disk.
        let before = list_tree(&library_local);
        scan(&mut admin, &library).await;
        assert_eq!(
            list_tree(&library_local),
            before,
            "a rescan on a share with auto_organize=false must not move files"
        );

        // This small fixture falls below the configured 1080p quality target.
        // A stale pending match must not displace that real quality decision.
        let query = r#"query State($id: String!) {
            contentStatuses(inputs: [{contentType: EPISODE, id: $id}]) { status }
        }"#;
        let before = admin.query(query, json!({"id":e01})).await;
        assert_eq!(
            before["contentStatuses"][0]["status"], "UPGRADABLE",
            "{before}"
        );
        let receipt_id = rows[0]["node"]["id"].as_str().unwrap();
        update(
            &mut admin,
            "PendingFileMatch",
            receipt_id,
            json!({"copiedAt":null}),
        )
        .await;
        let status = admin.query(query, json!({"id":e01})).await;
        assert_eq!(status, before);
        update(
            &mut admin,
            "PendingFileMatch",
            receipt_id,
            json!({
                "copiedAt":rows[0]["node"]["copiedAt"], "copyError":null,
                "unmatchedReason":null, "verificationReason":null, "verificationStatus":"matched"
            }),
        )
        .await;

        app.shutdown().await;
        indexer.shutdown().await;
    });
}

// ---------------------------------------------------------------------------
// A single episode from indexer search with direct-play MP4 readiness
// ---------------------------------------------------------------------------

#[test]
fn a_single_episode_from_search_imports_and_direct_plays() {
    common::run_app_test(|| async {
        let media = tempfile::tempdir().unwrap();
        let episode_mp4 = video_mp4(media.path(), "e01.mp4", 520);

        let indexer = MockIndexer::start().await;
        let wrong_res = indexer
            .add_release(
                "Direct Show S01E01 720p WEB-DL x264-LOWRES",
                "Direct.Show.S01E01.720p.mp4",
                24 * 1024,
            )
            .await;
        indexer.amend_last(|release| release.seeders = 50);
        let release = indexer
            .add_release_with_files(
                "Direct Show S01E01 1080p WEB-DL x264-GRP",
                Some("Direct.Show.S01E01.1080p.WEB-DL.x264-GRP"),
                &[
                    PayloadFile::with_contents("Direct.Show.S01E01.1080p.mp4", episode_mp4.clone()),
                    PayloadFile::with_contents(
                        "Direct.Show.S01E01.1080p.en.srt",
                        SUBTITLE_TEXT.as_bytes().to_vec(),
                    ),
                ],
            )
            .await;

        let app = TestApp::start_with(TestAppOptions {
            with_auto_download: true,
            with_transcode: true,
            ..Default::default()
        })
        .await;
        let mut admin = app.admin_client().await;
        set_setting(
            &mut admin,
            "subtitles.preferred_languages",
            "eng",
            "subtitles",
        )
        .await;

        let library_path = app.path("media/tv");
        std::fs::create_dir_all(&library_path).unwrap();
        let library_path = library_path.to_string_lossy().to_string();
        let library = create_library(&mut admin, &library_path).await;
        add_indexer(&mut admin, &indexer).await;
        let profile = create_profile(
            &mut admin,
            json!({ "allowSeasonPacks": false, "allowedResolutions": ["1080p"] }),
        )
        .await;
        let show = create_show(&mut admin, &library, "Direct Show", Some(&profile)).await;
        let e01 = create_episode(&mut admin, &show, 1, "Pilot", true).await;

        let searched = admin
            .query(
                "mutation S($id: String!) { searchMissing(input: { showId: $id }) \
                 { success error queued } }",
                json!({ "id": show }),
            )
            .await;
        assert_eq!(searched["searchMissing"]["queued"], 1, "{searched}");
        assert!(
            torrent(&mut admin, &wrong_res.info_hash).await["id"].is_null(),
            "720p release must be rejected by the quality profile"
        );

        let grabbed = wait_for_post_process(&mut admin, &release.info_hash).await;
        assert_eq!(grabbed["showId"], show, "{grabbed}");
        assert_eq!(grabbed["episodeId"], e01, "{grabbed}");
        assert!(grabbed["season"].is_null(), "{grabbed}");
        assert_eq!(grabbed["postProcessStatus"], "completed", "{grabbed}");
        assert_eq!(live_state(&mut admin, &release.info_hash).await, "seeding");

        let payload = locate_payload(
            Path::new(grabbed["savePath"].as_str().unwrap()),
            "Direct.Show.S01E01.1080p.WEB-DL.x264-GRP",
        );
        let source_video = payload.join("Direct.Show.S01E01.1080p.mp4");
        assert_eq!(std::fs::read(&source_video).unwrap(), episode_mp4);
        assert!(payload.join("Direct.Show.S01E01.1080p.en.srt").is_file());

        let placed =
            Path::new(&library_path).join("Direct Show/Season 01/Direct Show - S01E01 - Pilot.mp4");
        assert_eq!(std::fs::read(&placed).unwrap(), episode_mp4);
        assert!(same_inode(&placed, &source_video));

        let linked = episode(&mut admin, &e01).await;
        assert_eq!(linked["wanted"], false, "{linked}");
        assert_eq!(linked["stillUrl"], STILL, "{linked}");
        let file_id = linked["mediaFileId"].as_str().expect("linked").to_string();
        let file = wait_for_analysis(&mut admin, &file_id).await;
        assert_eq!(file["path"], placed.to_string_lossy().as_ref(), "{file}");
        assert_eq!(
            file["relativePath"], "Direct Show/Season 01/Direct Show - S01E01 - Pilot.mp4",
            "{file}"
        );
        assert_eq!(file["videoCodec"], "h264", "{file}");
        assert_eq!(file["audioCodec"], "aac", "{file}");

        let subtitle = wait_for_sidecar(&mut admin, &file_id).await;
        assert_eq!(subtitle["language"], "eng", "{subtitle}");
        let http = reqwest::Client::new();
        let cookie = format!("{ACCESS_COOKIE}={}", admin.cookies[ACCESS_COOKIE]);
        assert_playable(
            &http,
            &app,
            &cookie,
            &file_id,
            subtitle["id"].as_str().unwrap(),
            false,
        )
        .await;

        let before = list_tree(&library_path);
        scan(&mut admin, &library).await;
        assert_eq!(list_tree(&library_path), before);
        assert_eq!(library_file_count(&mut admin, &library).await, 1);

        app.shutdown().await;
        indexer.shutdown().await;
    });
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// A three-second H.264/AAC Matroska file, distinct per `frequency`.
fn video(dir: &Path, name: &str, frequency: u32) -> Vec<u8> {
    let path = dir.join(name);
    let output = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=160x90:rate=10")
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency={frequency}:sample_rate=48000"))
        .args([
            "-t",
            "3",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
        ])
        .args(["-threads", "1", "-c:a", "aac", "-b:a", "48k"])
        .arg(&path)
        .output()
        .expect("ffmpeg must be installed for torrent acquisition tests");
    assert!(
        output.status.success(),
        "ffmpeg: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(path).unwrap()
}

/// A three-second H.264/AAC MP4 file with faststart, ready for direct browser play.
fn video_mp4(dir: &Path, name: &str, frequency: u32) -> Vec<u8> {
    let path = dir.join(name);
    let output = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=160x90:rate=10")
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency={frequency}:sample_rate=48000"))
        .args([
            "-t",
            "3",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            "-c:a",
            "aac",
            "-b:a",
            "48k",
            "-movflags",
            "+faststart",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg must be installed for torrent acquisition tests");
    assert!(
        output.status.success(),
        "ffmpeg: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(path).unwrap()
}

fn source_name<'a>(bytes: &[u8], first: &[u8], second: &[u8]) -> &'a str {
    if bytes == first {
        "Ready.Show.S01E01.1080p.mkv"
    } else if bytes == second {
        "Ready.Show.S01E02.1080p.mkv"
    } else {
        "Ready.Show.S01E03.1080p.mkv"
    }
}

#[cfg(unix)]
fn same_inode(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (left, right) = (
        std::fs::metadata(left).unwrap(),
        std::fs::metadata(right).unwrap(),
    );
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_inode(_left: &Path, _right: &Path) -> bool {
    false
}

/// The folder holding a multi-file torrent's payload: the save path itself or `<save>/<name>`.
fn locate_payload(save_path: &Path, folder: &str) -> PathBuf {
    let nested = save_path.join(folder);
    if nested.is_dir() {
        nested
    } else {
        save_path.to_path_buf()
    }
}

fn locate_file(save_path: &Path, name: &str) -> PathBuf {
    if save_path.is_file() {
        return save_path.to_path_buf();
    }
    save_path.join(name)
}

fn list_tree(root: impl AsRef<Path>) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .to_string(),
                );
            }
        }
    }
    let mut files = Vec::new();
    walk(root.as_ref(), root.as_ref(), &mut files);
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// GraphQL helpers (generated entity operations only)
// ---------------------------------------------------------------------------

async fn set_setting(admin: &mut GqlClient, key: &str, value: &str, category: &str) {
    let existing = admin
        .query(
            "query K($key: String!) { appSettings(where: { key: { eq: $key } }) \
             { edges { node { id } } } }",
            json!({ "key": key }),
        )
        .await;
    if let Some(id) = existing["appSettings"]["edges"][0]["node"]["id"].as_str() {
        update(admin, "AppSetting", id, json!({ "value": value })).await;
        return;
    }
    let result = admin
        .query(
            "mutation S($input: CreateAppSettingInput!) { createAppSetting(input: $input) \
             { success error } }",
            json!({ "input": { "key": key, "value": value, "category": category } }),
        )
        .await;
    assert_eq!(result["createAppSetting"]["success"], true, "{result}");
}

async fn update(admin: &mut GqlClient, kind: &str, id: &str, input: Value) {
    let field = format!("update{kind}");
    let data = admin
        .query(
            &format!(
                "mutation($id:String!,$input:Update{kind}Input!){{{field}(id:$id,input:$input){{success error}}}}"
            ),
            json!({ "id": id, "input": input }),
        )
        .await;
    assert_eq!(data[&field]["success"], true, "{data}");
}

async fn create_library(admin: &mut GqlClient, path: &str) -> String {
    let owner = admin.user_id.clone().expect("administrator");
    common::playback::create(
        admin,
        "Library",
        json!({
            "userId": owner, "name": "TV", "path": path, "libraryType": "tv",
            "autoScan": false, "autoOrganize": false, "namingPattern": "",
            "scanIntervalMinutes": 60, "watchForChanges": false, "scanning": false
        }),
    )
    .await
}

async fn add_indexer(admin: &mut GqlClient, indexer: &MockIndexer) {
    let source = common::playback::create(
        admin,
        "Source",
        json!({
            "name": "Mock Torznab", "sourceType": "torrent_indexer", "definitionId": "torznab",
            "enabled": true, "priority": 1, "mediaTypes": "tv,movies", "siteUrl": indexer.base_url,
            "supportsSearch": true, "supportsTvSearch": true, "supportsMovieSearch": true,
            "supportsMusicSearch": false, "supportsBookSearch": false,
            "credentials": format!("{{\"ApiKey\":\"{}\"}}", indexer.api_key), "errorCount": 0
        }),
    )
    .await;
    admin
        .wait_until(
            SETTLE,
            "the source to become loadable",
            "mutation T($id: String!) { testSource(id: $id) { success error } }",
            json!({ "id": source }),
            |data| data["testSource"]["success"] == json!(true),
        )
        .await;
}

async fn create_profile(admin: &mut GqlClient, overrides: Value) -> String {
    let mut input = json!({
        "name": "Profile", "mediaKind": "VIDEO", "allowedResolutions": [],
        "allowedVideoCodecs": [], "allowedAudioFormats": [], "allowedHdrTypes": [],
        "allowedSources": [], "releaseGroupBlacklist": [], "releaseGroupWhitelist": [],
        "preferredLanguages": [], "preferredReleaseGroups": [], "resolutionPreference": [],
        "requireHdr": false, "requireLanguageMatch": false, "upgradeUntilCutoff": true,
        "minSeeders": 1, "allowSeasonPacks": true, "preferProperRepack": true, "isDefault": false
    });
    for (key, value) in overrides.as_object().unwrap() {
        input[key] = value.clone();
    }
    common::playback::create(admin, "QualityProfile", input).await
}

async fn create_show(
    admin: &mut GqlClient,
    library: &str,
    name: &str,
    profile: Option<&str>,
) -> String {
    let owner = admin.user_id.clone().unwrap();
    common::playback::create(
        admin,
        "Show",
        json!({
            "userId": owner, "libraryId": library, "name": name, "genres": [],
            "autoDownload": true, "autoDownloadMode": "WANTED", "qualityProfileId": profile,
            "posterUrl": POSTER, "backdropUrl": BACKDROP
        }),
    )
    .await
}

async fn create_episode(
    admin: &mut GqlClient,
    show: &str,
    number: i32,
    title: &str,
    wanted: bool,
) -> String {
    common::playback::create(
        admin,
        "Episode",
        json!({
            "showId": show, "season": 1, "episode": number, "title": title, "wanted": wanted,
            "stillUrl": STILL,
            "airDate": (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d").to_string()
        }),
    )
    .await
}

const TORRENT_FIELDS: &str =
    "id infoHash showId season episodeId savePath postProcessStatus postProcessError";

async fn torrent(admin: &mut GqlClient, hash: &str) -> Value {
    admin
        .query(
            &format!(
                "query T($hash: String!) {{ torrents(where: {{ infoHash: {{ eq: $hash }} }}) \
                 {{ edges {{ node {{ {TORRENT_FIELDS} }} }} }} }}"
            ),
            json!({ "hash": hash }),
        )
        .await["torrents"]["edges"][0]["node"]
        .clone()
}

async fn wait_for_post_process(admin: &mut GqlClient, hash: &str) -> Value {
    admin
        .wait_until(
            SETTLE,
            "the torrent to download and be imported",
            &format!(
                "query T($hash: String!) {{ torrents(where: {{ infoHash: {{ eq: $hash }} }}) \
                 {{ edges {{ node {{ {TORRENT_FIELDS} }} }} }} }}"
            ),
            json!({ "hash": hash }),
            |data| !data["torrents"]["edges"][0]["node"]["postProcessStatus"].is_null(),
        )
        .await["torrents"]["edges"][0]["node"]
        .clone()
}

async fn live_state(admin: &mut GqlClient, hash: &str) -> String {
    let data = admin
        .query("query { liveTorrents { infoHash state } }", json!({}))
        .await;
    data["liveTorrents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|torrent| torrent["infoHash"].as_str() == Some(hash))
        .and_then(|torrent| torrent["state"].as_str())
        .unwrap_or("gone")
        .to_string()
}

async fn episode(admin: &mut GqlClient, id: &str) -> Value {
    admin
        .query(
            "query E($id: String!) { episode(id: $id) { id wanted mediaFileId stillUrl } }",
            json!({ "id": id }),
        )
        .await["episode"]
        .clone()
}

const MEDIA_FILE_FIELDS: &str =
    "id path relativePath episodeId libraryId videoCodec audioCodec duration analyzedAt";

async fn media_file(admin: &mut GqlClient, id: &str) -> Value {
    admin
        .query(
            &format!("query M($id: String!) {{ mediaFile(id: $id) {{ {MEDIA_FILE_FIELDS} }} }}"),
            json!({ "id": id }),
        )
        .await["mediaFile"]
        .clone()
}

async fn wait_for_analysis(admin: &mut GqlClient, id: &str) -> Value {
    admin
        .wait_until(
            SETTLE,
            "ffprobe to analyse the imported file",
            &format!("query M($id: String!) {{ mediaFile(id: $id) {{ {MEDIA_FILE_FIELDS} }} }}"),
            json!({ "id": id }),
            |data| data["mediaFile"]["analyzedAt"].is_string(),
        )
        .await["mediaFile"]
        .clone()
}

async fn wait_for_sidecar(admin: &mut GqlClient, media_file_id: &str) -> Value {
    let data = admin
        .wait_until(
            SETTLE,
            "the carried subtitle to be listed",
            "query S($id: String!) { subtitles(where: { mediaFileId: { eq: $id } }) \
             { edges { node { id sourceType language filePath isForced } } } }",
            json!({ "id": media_file_id }),
            |data| {
                data["subtitles"]["edges"].as_array().is_some_and(|rows| {
                    rows.iter()
                        .any(|row| row["node"]["sourceType"] == "sidecar")
                })
            },
        )
        .await;
    data["subtitles"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["node"].clone())
        .find(|row| row["sourceType"] == "sidecar")
        .unwrap()
}

/// Why the automatic subtitle fetch would leave this file alone, from the stored rows and the
/// configured languages, without spending a provider request.
async fn auto_skip_reason(admin: &mut GqlClient, media_file_id: &str) -> Option<String> {
    use librarian::graphql::entities::Subtitle;
    let data = admin
        .query(
            "query S($id: String!) { subtitles(where: { mediaFileId: { eq: $id } }) \
             { edges { node { id sourceType language isForced } } } }",
            json!({ "id": media_file_id }),
        )
        .await;
    let rows: Vec<Subtitle> = data["subtitles"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| Subtitle {
            id: row["node"]["id"].as_str().unwrap().into(),
            media_file_id: media_file_id.into(),
            source_type: row["node"]["sourceType"].as_str().unwrap().into(),
            stream_index: None,
            file_path: None,
            codec: None,
            codec_long_name: None,
            language: row["node"]["language"].as_str().map(str::to_owned),
            title: None,
            is_default: false,
            is_forced: row["node"]["isForced"] == true,
            is_hearing_impaired: false,
            opensubtitles_id: None,
            downloaded_at: None,
            metadata: None,
            created_at: String::new(),
            updated_at: String::new(),
            media_file: None,
        })
        .collect();
    librarian::services::subtitles::provider::auto_skip_reason(&["eng".to_string()], &rows, false)
}

async fn notification_titles(admin: &mut GqlClient) -> Vec<String> {
    let data = admin
        .query(
            "query { notifications { edges { node { title } } } }",
            json!({}),
        )
        .await;
    data["notifications"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|edge| edge["node"]["title"].as_str().map(str::to_owned))
        .collect()
}

async fn library_file_count(admin: &mut GqlClient, library: &str) -> usize {
    let data = admin
        .query(
            "query($id:String!){mediaFiles(where:{libraryId:{eq:$id}},page:{limit:100,offset:0}){edges{node{id}}}}",
            json!({ "id": library }),
        )
        .await;
    data["mediaFiles"]["edges"].as_array().unwrap().len()
}

async fn scan(admin: &mut GqlClient, library: &str) {
    let started = admin
        .query(
            "mutation($id:String!){scanLibrary(id:$id){success status message}}",
            json!({ "id": library }),
        )
        .await;
    assert_eq!(started["scanLibrary"]["success"], true, "{started}");
    admin
        .wait_until(
            SETTLE,
            "the scan to finish",
            "query($id:String!){libraryScanRuns(where:{libraryId:{eq:$id}}){edges{node{status finishedAt}}} library(id:$id){scanning}}",
            json!({ "id": library }),
            |data| {
                data["library"]["scanning"] == false
                    && data["libraryScanRuns"]["edges"].as_array().is_some_and(|runs| {
                        !runs.is_empty() && runs.iter().all(|run| run["node"]["finishedAt"].is_string())
                    })
            },
        )
        .await;
}

/// The player's view: the file exists, reports its analysed codecs, serves ranged bytes and its
/// chosen `playback_url` (direct stream or HLS remux playlist + first segment), and serves its
/// subtitle as WebVTT.
async fn assert_playable(
    http: &reqwest::Client,
    app: &TestApp,
    cookie: &str,
    file_id: &str,
    subtitle_id: &str,
    expect_hls: bool,
) {
    let info: Value = http
        .get(format!("{}/api/media/{file_id}/info", app.base_url))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["exists"], true, "{info}");
    assert_eq!(info["video_codec"], "h264", "{info}");
    assert_eq!(info["audio_codec"], "aac", "{info}");
    assert!(info["duration"].as_i64().unwrap_or(0) >= 2, "{info}");
    assert_eq!(info["needs_hls"], expect_hls, "{info}");

    let partial = http
        .get(format!("{}/api/media/{file_id}/stream", app.base_url))
        .header("Cookie", cookie)
        .header("Range", "bytes=0-63")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status().as_u16(), 206);
    assert_eq!(partial.bytes().await.unwrap().len(), 64);

    let playback_url = info["playback_url"].as_str().expect("playback_url");
    if expect_hls {
        assert_eq!(
            playback_url,
            format!("/api/media/{file_id}/hls/playlist.m3u8")
        );
        let playlist = http
            .get(format!("{}{playback_url}", app.base_url))
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(
            playlist.status().as_u16(),
            200,
            "HLS playlist for {file_id}"
        );
        let body = playlist.text().await.unwrap();
        assert!(body.starts_with("#EXTM3U"), "{body}");
        let segment = body
            .lines()
            .find(|line| !line.starts_with('#') && !line.trim().is_empty())
            .expect("at least one HLS segment");
        let seg_url = if segment.starts_with('/') {
            format!("{}{segment}", app.base_url)
        } else {
            format!("{}/api/media/{file_id}/hls/{segment}", app.base_url)
        };
        let seg_resp = http
            .get(&seg_url)
            .header("Cookie", cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(seg_resp.status().as_u16(), 200, "HLS segment {seg_url}");
        assert!(!seg_resp.bytes().await.unwrap().is_empty());
    } else {
        assert_eq!(playback_url, format!("/api/media/{file_id}/stream"));
    }

    let vtt = http
        .get(format!(
            "{}/api/media/{file_id}/subtitles/{subtitle_id}.vtt",
            app.base_url
        ))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(vtt.status().as_u16(), 200);
    let body = vtt.text().await.unwrap();
    assert!(body.starts_with("WEBVTT"), "{body}");
    assert!(body.contains("Synthetic caption"), "{body}");
}
