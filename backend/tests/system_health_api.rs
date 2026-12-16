//! `systemHealth` end to end against a real (temporary) server: administrators only, every area
//! answers with an explicit state, recorded text is redacted, and refreshes are bounded by the
//! report cache. All data is synthetic.

mod common;

use common::TestApp;
use serde_json::{Value, json};

const HEALTH: &str = "query H($refresh: Boolean) { systemHealth(refresh: $refresh) { \
    overall generatedAt fromCache refreshAfterSeconds \
    checks { area state title detail observedAt fixPath fixLabel } } }";

const AREAS: [&str; 11] = [
    "NAS",
    "CAPACITY",
    "DOWNLOADS",
    "SOURCES",
    "SCHEDULER",
    "IMPORTS",
    "SCANS",
    "PROBES",
    "TRANSCODES",
    "BACKUP",
    "RESTORE_VERIFICATION",
];

fn check<'a>(report: &'a Value, area: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["area"] == area)
        .unwrap_or_else(|| panic!("no {area} check in {report}"))
}

#[test]
fn system_health_is_admin_only_complete_redacted_and_bounded() {
    common::run_app_test(|| async {
        let app = TestApp::start().await;

        // Signed out: refused, and nothing of the report is returned.
        let mut anonymous = app.client();
        let refused = anonymous.post(HEALTH, json!({})).await;
        assert!(!refused.errors().is_empty(), "{}", refused.body);
        assert!(refused.body["data"].is_null() || refused.body["data"]["systemHealth"].is_null());

        let mut admin = app.admin_client().await;
        // A failed restore drill whose message quotes a share with its sign-in.
        let recorded = admin
            .query(
                "mutation S($input: CreateAppSettingInput!) { createAppSetting(input: $input) { success error } }",
                json!({ "input": {
                    "key": "backup.restore_verification",
                    "category": "backup",
                    "value": json!({
                        "at": "2026-12-15T12:00:00Z",
                        "ok": false,
                        "detail": "could not open smb://drill:Sup3rSecret@nas.invalid/restore"
                    }).to_string(),
                } }),
            )
            .await;
        assert_eq!(recorded["createAppSetting"]["success"], true, "{recorded}");
        // What the storage guard (free-space reserves) records about downloads it paused: the
        // report may say downloads are paused, never which ones.
        let paused_hash = "0123456789abcdef0123456789abcdef01234567";
        let guard = admin
            .query(
                "mutation S($input: CreateAppSettingInput!) { createAppSetting(input: $input) { success error } }",
                json!({ "input": {
                    "key": "storage_guard.paused_downloads",
                    "category": "storage_guard",
                    "value": json!([paused_hash]).to_string(),
                } }),
            )
            .await;
        assert_eq!(guard["createAppSetting"]["success"], true, "{guard}");

        let first = admin.query(HEALTH, json!({})).await;
        let report = &first["systemHealth"];
        assert_eq!(report["fromCache"], false, "{report}");
        for area in AREAS {
            let state = check(report, area)["state"].as_str().unwrap();
            assert!(
                [
                    "HEALTHY",
                    "UNKNOWN",
                    "STALE",
                    "WARNING",
                    "UNAVAILABLE",
                    "FAILED"
                ]
                .contains(&state),
                "{area}: {state}"
            );
        }
        // A fresh server has no backups, scans or imports recorded: explicit, not healthy.
        assert_eq!(check(report, "IMPORTS")["state"], "UNKNOWN", "{report}");
        assert_eq!(check(report, "SCANS")["state"], "UNKNOWN", "{report}");
        let restore = check(report, "RESTORE_VERIFICATION");
        assert_eq!(restore["state"], "FAILED", "{restore}");
        assert_eq!(restore["fixPath"], "/settings/backup");
        let text = first.to_string();
        assert!(
            !text.contains("Sup3rSecret") && !text.contains("drill:"),
            "{text}"
        );
        assert!(text.contains("smb://nas.invalid/restore"), "{text}");
        assert!(!text.contains(paused_hash), "{text}");
        // No backup service here, and a failed drill: backup existence and restore
        // verification are separate checks with separate states.
        assert_ne!(check(report, "BACKUP")["state"], "HEALTHY", "{report}");
        assert_eq!(report["overall"], "FAILED");

        // Within the cache's lifetime the same report is returned, forced or not.
        let again = admin.query(HEALTH, json!({ "refresh": false })).await;
        assert_eq!(again["systemHealth"]["fromCache"], true);
        assert_eq!(again["systemHealth"]["generatedAt"], report["generatedAt"]);
        let forced = admin.query(HEALTH, json!({ "refresh": true })).await;
        assert_eq!(forced["systemHealth"]["fromCache"], true);
        assert!(
            forced["systemHealth"]["refreshAfterSeconds"]
                .as_i64()
                .unwrap()
                <= 10
        );

        app.shutdown().await;
    });
}
