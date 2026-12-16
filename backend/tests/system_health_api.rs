//! `systemHealth` end to end against a real (temporary) server: administrators only (signed out
//! and signed-in members are refused, whether or not a report is cached and whether or not they
//! ask for a refresh), every area answers with an explicit state, a generic setting cannot claim a
//! verified restore while a sealed drill record is shown, and refreshes are bounded by the report
//! cache. All data is synthetic; the restore records come from the fixtures the drill's writer is
//! tested against too.

mod common;

use std::time::Duration;

use common::{DEFAULT_PASSWORD, REGISTER_MUTATION, TestApp, TestAppOptions};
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

const FIXTURES: &str = include_str!("../src/services/restore_verification_fixtures.json");

const CREATE_SETTING: &str = "mutation S($input: CreateAppSettingInput!) { \
    createAppSetting(input: $input) { success error appSetting { id } } }";
const UPDATE_SETTING: &str = "mutation U($id: String!, $input: UpdateAppSettingInput!) { \
    updateAppSetting(id: $id, input: $input) { success error } }";

fn check<'a>(report: &'a Value, area: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["area"] == area)
        .unwrap_or_else(|| panic!("no {area} check in {report}"))
}

fn fixture(fixtures: &Value, name: &str) -> Value {
    fixtures["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap_or_else(|| panic!("no fixture {name}"))
        .clone()
}

/// A refused request carries an error with `code` and no part of the report.
async fn assert_refused(client: &mut common::GqlClient, who: &str, code: &str) {
    for refresh in [false, true] {
        let refused = client.post(HEALTH, json!({ "refresh": refresh })).await;
        assert!(
            !refused.errors().is_empty(),
            "{who} (refresh {refresh}): {}",
            refused.body
        );
        assert!(
            refused.body["data"].is_null() || refused.body["data"]["systemHealth"].is_null(),
            "{who} (refresh {refresh}): {}",
            refused.body
        );
        assert_eq!(
            refused.body["errors"][0]["extensions"]["code"], code,
            "{who} (refresh {refresh}): {}",
            refused.body
        );
        let text = refused.body.to_string();
        for leaked in ["RESTORE_VERIFICATION", "generatedAt", "checks", "fromCache"] {
            assert!(!text.contains(leaked), "{who} saw {leaked}: {text}");
        }
    }
}

#[test]
fn system_health_is_admin_only_complete_trustworthy_and_bounded() {
    common::run_app_test(|| async {
        let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
        // The server's credential key is the fixtures' synthetic key, so the fixtures' sealed
        // records are this server's own.
        let app = TestApp::start_with(TestAppOptions {
            credential_key: Some(fixtures["key"].as_str().unwrap().to_string()),
            ..Default::default()
        })
        .await;

        // Signed out: refused.
        let mut anonymous = app.client();
        assert_refused(&mut anonymous, "signed out", "UNAUTHORIZED").await;

        // A signed-in member, invited by the administrator.
        let mut admin = app.admin_client().await;
        let invite = admin
            .query(
                "mutation I($input: CreateInviteLinkInput!) { createInviteLink(input: $input) { success token } }",
                json!({ "input": { "role": "member", "maxUses": 1, "expiresInDays": 7 } }),
            )
            .await;
        let token = invite["createInviteLink"]["token"].as_str().unwrap();
        let mut member = app.client();
        let registered = member
            .query(
                REGISTER_MUTATION,
                json!({ "input": { "email": "member@example.test", "name": "Member",
                                   "password": DEFAULT_PASSWORD, "inviteToken": token } }),
            )
            .await;
        assert_eq!(registered["register"]["success"], true, "{registered}");
        let me = member.query("query { me { role } }", json!({})).await;
        assert_eq!(me["me"]["role"], "member", "the member is signed in: {me}");

        // Before any report is cached: refused, and nothing is gathered for them.
        assert_refused(&mut member, "member, nothing cached", "FORBIDDEN").await;

        // A generic setting claiming a verified restore, as any administrator can write it.
        let claim = admin
            .query(
                CREATE_SETTING,
                json!({ "input": {
                    "key": "backup.restore_verification",
                    "category": "backup",
                    "value": json!({
                        "at": "2026-12-15T12:00:00Z",
                        "ok": true,
                        "detail": "Restore verified by hand"
                    }).to_string(),
                } }),
            )
            .await;
        assert_eq!(claim["createAppSetting"]["success"], true, "{claim}");
        let setting_id = claim["createAppSetting"]["appSetting"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        // What the storage guard (free-space reserves) records about downloads it paused: the
        // report may say downloads are paused, never which ones.
        let paused_hash = "0123456789abcdef0123456789abcdef01234567";
        let guard = admin
            .query(
                CREATE_SETTING,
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
        // The generic claim is not a verified restore.
        let restore = check(report, "RESTORE_VERIFICATION");
        assert_eq!(restore["state"], "WARNING", "{restore}");
        assert_eq!(
            restore["title"],
            "The recorded restore check cannot be trusted"
        );
        assert!(restore["observedAt"].is_null(), "{restore}");
        assert_eq!(restore["fixPath"], "/settings/backup");
        let text = first.to_string();
        assert!(!text.contains("Restore verified by hand"), "{text}");
        assert!(!text.contains(paused_hash), "{text}");
        // No backup service here: backup existence and restore verification are separate checks.
        assert_ne!(check(report, "BACKUP")["state"], "HEALTHY", "{report}");
        assert_ne!(report["overall"], "HEALTHY");

        // With a report cached: the member is still refused, asking for a refresh or not, and
        // their refresh does not replace the cached report.
        assert_refused(&mut member, "member, report cached", "FORBIDDEN").await;
        let again = admin.query(HEALTH, json!({ "refresh": false })).await;
        assert_eq!(again["systemHealth"]["fromCache"], true);
        assert_eq!(again["systemHealth"]["generatedAt"], report["generatedAt"]);
        // Within the minimum interval a forced refresh returns the cached report too.
        let forced = admin.query(HEALTH, json!({ "refresh": true })).await;
        assert_eq!(forced["systemHealth"]["fromCache"], true);
        assert_eq!(forced["systemHealth"]["generatedAt"], report["generatedAt"]);
        let wait = forced["systemHealth"]["refreshAfterSeconds"]
            .as_i64()
            .unwrap();
        assert!((0..=10).contains(&wait), "{forced}");

        // A real drill's sealed record (the shared fixture of a failed drill) replaces the claim.
        let failed = fixture(&fixtures, "failed_drill");
        let updated = admin
            .query(
                UPDATE_SETTING,
                json!({ "id": setting_id, "input": { "value": failed["value"] } }),
            )
            .await;
        assert_eq!(updated["updateAppSetting"]["success"], true, "{updated}");
        tokio::time::sleep(Duration::from_millis(wait as u64 * 1000 + 500)).await;
        let refreshed = admin.query(HEALTH, json!({ "refresh": true })).await;
        let report = &refreshed["systemHealth"];
        assert_eq!(report["fromCache"], false, "{report}");
        let restore = check(report, "RESTORE_VERIFICATION");
        assert_eq!(restore["state"], "FAILED", "{restore}");
        assert_eq!(restore["detail"], failed["detail"], "{restore}");
        assert_eq!(
            restore["observedAt"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap(),
            failed["at"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        assert_eq!(report["overall"], "FAILED");
        // The member is refused against the new report as well.
        assert_refused(&mut member, "member, after a refresh", "FORBIDDEN").await;

        app.shutdown().await;
    });
}
