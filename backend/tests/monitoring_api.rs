//! Monitoring choices and the automatic-download scope through the real GraphQL schema
//! (design.md Q175–Q177): `setShowMonitoring`, `automaticDownloadScope` and
//! `confirmAutomaticDownloadScope`. A disposable app with no indexer and no download client:
//! nothing here can search or grab.

mod common;

use common::TestApp;
use serde_json::{Value, json};

const SCOPE: &str = r#"query S($exclude: [MonitoredTitleInput!]) {
  automaticDownloadScope(excludeTitles: $exclude) {
    enabled targets upcoming token sourcesEnabled sourcesDisabled unmonitoredTitles
    titles { kind id name targets seasons excluded }
  }
}"#;

const CONFIRM: &str = r#"mutation C($input: ConfirmAutomaticDownloadScopeInput!) {
  confirmAutomaticDownloadScope(input: $input) { success error changed turnedOff scope { enabled targets } }
}"#;

const SET: &str = r#"mutation M($input: SetShowMonitoringInput!) {
  setShowMonitoring(input: $input) { success error aired upcoming show { id autoDownloadMode monitorFrom } }
}"#;

#[test]
fn a_show_is_enrolled_previewed_and_confirmed_through_graphql() {
    common::run_app_test(|| async {
        let app = TestApp::start().await;
        let mut admin = app.admin_client().await;
        let admin_id = admin.user_id.clone().expect("admin id");
        let library = create_library(&mut admin, &admin_id).await;
        let show = create_show(&mut admin, &admin_id, &library, "Enrolled Show").await;
        let other = create_show(&mut admin, &admin_id, &library, "Scanned Show").await;
        let mut season_two = Vec::new();
        for number in 1..=3 {
            create_episode(&mut admin, &show, 1, number, "2020-01-0", false).await;
            season_two.push(create_episode(&mut admin, &show, 2, number, "2021-01-0", false).await);
            create_episode(&mut admin, &other, 1, number, "2019-01-0", false).await;
        }

        // Nothing is monitored: the preview finds nothing to search and two unmonitored shows.
        let empty = admin.query(SCOPE, json!({})).await;
        assert_eq!(empty["automaticDownloadScope"]["targets"], 0, "{empty}");
        assert_eq!(empty["automaticDownloadScope"]["enabled"], false);
        assert_eq!(empty["automaticDownloadScope"]["unmonitoredTitles"], 2);

        // An empty explicit choice is refused.
        let refused = admin
            .query(
                SET,
                json!({ "input": { "showId": show, "mode": "WANTED" } }),
            )
            .await;
        assert_eq!(refused["setShowMonitoring"]["success"], false, "{refused}");

        let enrolled = admin
            .query(
                SET,
                json!({ "input": { "showId": show, "mode": "WANTED", "seasons": [2] } }),
            )
            .await;
        assert_eq!(enrolled["setShowMonitoring"]["success"], true, "{enrolled}");
        assert_eq!(enrolled["setShowMonitoring"]["aired"], 3);
        assert_eq!(
            enrolled["setShowMonitoring"]["show"]["autoDownloadMode"],
            "WANTED"
        );

        let reviewed = admin.query(SCOPE, json!({})).await;
        let scope = &reviewed["automaticDownloadScope"];
        assert_eq!(scope["targets"], 3, "{reviewed}");
        assert_eq!(scope["titles"][0]["id"], show.as_str());
        assert_eq!(scope["titles"][0]["seasons"], json!([2]));
        assert_eq!(scope["sourcesEnabled"], 0);
        let token = scope["token"].as_str().expect("token").to_string();

        // Previewing wrote nothing: season 1 is still unwanted and nothing else changed.
        let again = admin.query(SCOPE, json!({})).await;
        assert_eq!(again["automaticDownloadScope"]["token"], token.as_str());

        // The selection changes after review: confirmation is refused and nothing turns on.
        let future = admin
            .query(SET, json!({ "input": { "showId": show, "mode": "ALL" } }))
            .await;
        assert_eq!(future["setShowMonitoring"]["success"], true, "{future}");
        let stale = admin
            .query(
                CONFIRM,
                json!({ "input": { "token": token, "enable": true } }),
            )
            .await;
        assert_eq!(
            stale["confirmAutomaticDownloadScope"]["success"], false,
            "{stale}"
        );
        assert_eq!(stale["confirmAutomaticDownloadScope"]["changed"], true);
        assert_eq!(
            stale["confirmAutomaticDownloadScope"]["scope"]["enabled"],
            false
        );

        let fresh = admin.query(SCOPE, json!({})).await;
        assert_eq!(fresh["automaticDownloadScope"]["targets"], 6);
        let token = fresh["automaticDownloadScope"]["token"]
            .as_str()
            .unwrap()
            .to_string();
        let applied = admin
            .query(
                CONFIRM,
                json!({ "input": { "token": token, "enable": true } }),
            )
            .await;
        assert_eq!(
            applied["confirmAutomaticDownloadScope"]["success"], true,
            "{applied}"
        );
        assert_eq!(
            applied["confirmAutomaticDownloadScope"]["scope"]["enabled"],
            true
        );

        // Signed out, neither the scope nor a monitoring change is available.
        let mut anonymous = app.client();
        let denied = anonymous.post(SCOPE, json!({})).await;
        assert!(!denied.errors().is_empty(), "the scope is admin-only");
        let denied = anonymous
            .post(SET, json!({ "input": { "showId": show, "mode": "NONE" } }))
            .await;
        assert!(
            !denied.errors().is_empty(),
            "monitoring needs a signed-in owner"
        );

        app.shutdown().await;
    });
}

const CREATE_SETTING: &str = r#"mutation C($input: CreateAppSettingInput!) {
  createAppSetting(input: $input) { success error appSetting { id key value } }
}"#;

const UPDATE_SETTING: &str = r#"mutation U($id: String!, $input: UpdateAppSettingInput!) {
  updateAppSetting(id: $id, input: $input) { success error appSetting { id key value } }
}"#;

const UPDATE_SETTINGS: &str = r#"mutation B($where: AppSettingWhereInput, $input: UpdateAppSettingInput!) {
  updateAppSettings(where: $where, input: $input) { success error affectedCount }
}"#;

const DELETE_SETTING: &str = r#"mutation D($id: String!) {
  deleteAppSetting(id: $id) { success error }
}"#;

const SETTINGS: &str = r#"query S($key: String!) {
  appSettings(where: { key: { eq: $key } }) { edges { node { id key value } } }
}"#;

/// A write the server refused: a GraphQL error, or a result that says it did not succeed.
fn refused(response: &common::GqlResponse, root: &str) -> bool {
    !response.errors().is_empty() || response.data()[root]["success"] == false
}

async fn stored(admin: &mut common::GqlClient, key: &str) -> Option<String> {
    let data = admin.query(SETTINGS, json!({ "key": key })).await;
    data["appSettings"]["edges"][0]["node"]["value"]
        .as_str()
        .map(str::to_string)
}

async fn scheduler_enabled(app: &TestApp) -> bool {
    librarian::jobs::auto_settings::AutoDownloadSettings::load(&app.db)
        .await
        .enabled
}

#[test]
fn automatic_downloads_only_turn_on_through_a_reviewed_scope() {
    common::run_app_test(|| async {
        let app = TestApp::start().await;
        let mut admin = app.admin_client().await;
        let admin_id = admin.user_id.clone().expect("admin id");
        let library = create_library(&mut admin, &admin_id).await;
        let show = create_show(&mut admin, &admin_id, &library, "Backlog").await;
        for number in 1..=4 {
            create_episode(&mut admin, &show, 1, number, "2020-01-0", false).await;
        }
        let set = admin
            .query(SET, json!({ "input": { "showId": show, "mode": "ALL" } }))
            .await;
        assert_eq!(set["setShowMonitoring"]["success"], true, "{set}");
        let key = "auto_download.enabled";

        // Direct creation, on in any spelling the scheduler reads: refused, nothing stored.
        for value in ["true", "\"on\"", "\"1\"", " true "] {
            let attempt = admin
                .post(
                    CREATE_SETTING,
                    json!({ "input": { "key": key, "value": value, "category": "auto_download" } }),
                )
                .await;
            assert!(
                refused(&attempt, "createAppSetting"),
                "{value}: {attempt:?}"
            );
            assert_eq!(stored(&mut admin, key).await, None, "{value} was stored");
        }
        assert!(!scheduler_enabled(&app).await);

        // Server code outside the confirmation is held to the same rule.
        let internal = librarian::graphql::entities::AppSetting::insert(
            &app.db,
            librarian::graphql::entities::CreateAppSettingInput {
                key: key.to_string(),
                value: "true".to_string(),
                description: None,
                category: "auto_download".to_string(),
            },
        )
        .await;
        assert!(internal.is_err(), "an internal write turned it on");
        assert_eq!(stored(&mut admin, key).await, None);

        // Another setting renamed onto the switch while it reads as on: refused.
        let flag = admin
            .query(
                CREATE_SETTING,
                json!({ "input": { "key": "custom.flag", "value": "true", "category": "auto_download" } }),
            )
            .await;
        assert_eq!(flag["createAppSetting"]["success"], true, "{flag}");
        let flag_id = flag["createAppSetting"]["appSetting"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let renamed = admin
            .post(
                UPDATE_SETTING,
                json!({ "id": flag_id, "input": { "key": key } }),
            )
            .await;
        assert!(refused(&renamed, "updateAppSetting"), "{renamed:?}");
        assert_eq!(
            stored(&mut admin, "custom.flag").await.as_deref(),
            Some("true")
        );
        assert_eq!(stored(&mut admin, key).await, None);

        // Off is an ordinary setting, and so are the others.
        let off = admin
            .query(
                CREATE_SETTING,
                json!({ "input": { "key": key, "value": "false", "category": "auto_download" } }),
            )
            .await;
        assert_eq!(off["createAppSetting"]["success"], true, "{off}");
        let switch_id = off["createAppSetting"]["appSetting"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let interval = admin
            .query(
                CREATE_SETTING,
                json!({ "input": { "key": "auto_download.interval_minutes", "value": "30", "category": "auto_download" } }),
            )
            .await;
        assert_eq!(interval["createAppSetting"]["success"], true, "{interval}");

        // Updating the switch on, alone or in bulk: refused and rolled back.
        let update = admin
            .post(
                UPDATE_SETTING,
                json!({ "id": switch_id, "input": { "value": "true" } }),
            )
            .await;
        assert!(refused(&update, "updateAppSetting"), "{update:?}");
        let bulk = admin
            .post(
                UPDATE_SETTINGS,
                json!({ "where": { "category": { "eq": "auto_download" } }, "input": { "value": "true" } }),
            )
            .await;
        assert!(refused(&bulk, "updateAppSettings"), "{bulk:?}");
        assert_eq!(stored(&mut admin, key).await.as_deref(), Some("false"));
        assert_eq!(
            stored(&mut admin, "auto_download.interval_minutes")
                .await
                .as_deref(),
            Some("30"),
            "the refused bulk write changed nothing"
        );
        assert!(!scheduler_enabled(&app).await);

        // A reviewed scope turns it on.
        let reviewed = admin.query(SCOPE, json!({})).await;
        assert_eq!(
            reviewed["automaticDownloadScope"]["targets"], 4,
            "{reviewed}"
        );
        let token = reviewed["automaticDownloadScope"]["token"]
            .as_str()
            .unwrap()
            .to_string();
        let applied = admin
            .query(
                CONFIRM,
                json!({ "input": { "token": token, "enable": true } }),
            )
            .await;
        assert_eq!(
            applied["confirmAutomaticDownloadScope"]["success"], true,
            "{applied}"
        );
        assert_eq!(stored(&mut admin, key).await.as_deref(), Some("true"));
        assert!(scheduler_enabled(&app).await);

        // While on, saving it on again and other settings are ordinary writes.
        let again = admin
            .query(
                UPDATE_SETTING,
                json!({ "id": switch_id, "input": { "value": "true", "description": "Kept on" } }),
            )
            .await;
        assert_eq!(again["updateAppSetting"]["success"], true, "{again}");

        // Turning it off is always allowed; turning it back on needs another review.
        let disabled = admin
            .query(
                UPDATE_SETTING,
                json!({ "id": switch_id, "input": { "value": "false" } }),
            )
            .await;
        assert_eq!(disabled["updateAppSetting"]["success"], true, "{disabled}");
        assert!(!scheduler_enabled(&app).await);
        let reenable = admin
            .post(
                UPDATE_SETTING,
                json!({ "id": switch_id, "input": { "value": "true" } }),
            )
            .await;
        assert!(refused(&reenable, "updateAppSetting"), "{reenable:?}");
        assert_eq!(stored(&mut admin, key).await.as_deref(), Some("false"));

        // The backlog grows after the review: the old token cannot turn it back on.
        create_episode(&mut admin, &show, 2, 1, "2021-01-0", false).await;
        let stale = admin
            .query(
                CONFIRM,
                json!({ "input": { "token": token, "enable": true } }),
            )
            .await;
        assert_eq!(
            stale["confirmAutomaticDownloadScope"]["success"], false,
            "{stale}"
        );
        assert_eq!(stale["confirmAutomaticDownloadScope"]["changed"], true);
        assert_eq!(
            stale["confirmAutomaticDownloadScope"]["scope"]["targets"],
            5
        );
        assert_eq!(stored(&mut admin, key).await.as_deref(), Some("false"));

        // Deleting the switch is turning it off.
        let deleted = admin
            .query(DELETE_SETTING, json!({ "id": switch_id }))
            .await;
        assert_eq!(deleted["deleteAppSetting"]["success"], true, "{deleted}");
        assert_eq!(stored(&mut admin, key).await, None);
        assert!(!scheduler_enabled(&app).await);

        app.shutdown().await;
    });
}

async fn create_library(admin: &mut common::GqlClient, user_id: &str) -> String {
    let created = admin
        .query(
            r#"mutation C($input: CreateLibraryInput!) {
                 createLibrary(input: $input) { success error library { id } }
               }"#,
            json!({ "input": {
                "userId": user_id,
                "name": "Monitoring",
                "path": "/tmp/monitoring",
                "libraryType": "tv",
                "autoScan": false,
                "autoOrganize": false,
                "namingPattern": "",
                "scanIntervalMinutes": 60,
                "watchForChanges": false,
                "scanning": false
            }}),
        )
        .await;
    id(&created, "createLibrary", "library")
}

async fn create_show(
    admin: &mut common::GqlClient,
    user_id: &str,
    library_id: &str,
    name: &str,
) -> String {
    let created = admin
        .query(
            r#"mutation C($input: CreateShowInput!) {
                 createShow(input: $input) { success error show { id } }
               }"#,
            json!({ "input": {
                "userId": user_id,
                "libraryId": library_id,
                "name": name,
                "genres": [],
                "autoDownload": false,
                "autoDownloadMode": "NONE"
            }}),
        )
        .await;
    id(&created, "createShow", "show")
}

async fn create_episode(
    admin: &mut common::GqlClient,
    show_id: &str,
    season: i32,
    number: i32,
    date_prefix: &str,
    wanted: bool,
) -> String {
    let created = admin
        .query(
            r#"mutation C($input: CreateEpisodeInput!) {
                 createEpisode(input: $input) { success error episode { id } }
               }"#,
            json!({ "input": {
                "showId": show_id,
                "season": season,
                "episode": number,
                "airDate": format!("{date_prefix}{number}"),
                "wanted": wanted,
                "ignored": false
            }}),
        )
        .await;
    id(&created, "createEpisode", "episode")
}

fn id(data: &Value, root: &str, entity: &str) -> String {
    assert_eq!(data[root]["success"], true, "{data}");
    data[root][entity]["id"]
        .as_str()
        .expect("created id")
        .to_string()
}
