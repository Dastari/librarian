//! `deleteMediaFileFromDisk` over the real API with real files in a temporary library. Deleting
//! cannot be undone, so this pins what it deletes, what it refuses and who may ask for it: an
//! administrator with a recent two-factor verification of the same session (design.md Q168).

mod common;

use common::{DEFAULT_PASSWORD, GqlClient, TestApp, playback};
use hmac_sha1_compat::{Hmac, Mac};
use serde_json::{Value, json};

const DELETE: &str = r#"mutation D($id: String!, $v: String) {
  deleteMediaFileFromDisk(mediaFileId: $id, verification: $v) { success reason }
}"#;
const BEGIN_SETUP: &str = r#"mutation($input: PasswordConfirmationInput!) {
  beginTwoFactorSetup(input: $input) { success error secret }
}"#;
const CONFIRM_SETUP: &str = r#"mutation($input: TwoFactorCodeInput!) {
  confirmTwoFactorSetup(input: $input) { success error recoveryCodes }
}"#;
const BEGIN: &str = r#"mutation($input: BeginProtectedActionInput!) {
  beginProtectedAction(input: $input) { success error challengeToken affectedCount }
}"#;
const CONFIRM: &str = r#"mutation($input: ConfirmProtectedActionInput!) {
  confirmProtectedAction(input: $input) { success error verification }
}"#;

/// RFC 6238 (SHA-1, six digits, 30 seconds), as an authenticator app computes it.
fn totp(secret_base32: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut bits, mut count, mut secret) = (0u32, 0, Vec::new());
    for byte in secret_base32.bytes() {
        let value = ALPHABET.iter().position(|letter| *letter == byte).unwrap() as u32;
        bits = (bits << 5) | value;
        count += 5;
        if count >= 8 {
            count -= 8;
            secret.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).unwrap();
    mac.update(&(now / 30).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[19] & 0x0f) as usize;
    let binary = ((u32::from(digest[offset]) & 0x7f) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    format!("{:06}", binary % 1_000_000)
}

/// Turn on the administrator's two-factor sign-in through the API; returns recovery codes.
async fn enrol(admin: &mut GqlClient) -> Vec<String> {
    let data = admin
        .query(
            BEGIN_SETUP,
            json!({ "input": { "password": DEFAULT_PASSWORD } }),
        )
        .await;
    let secret = data["beginTwoFactorSetup"]["secret"]
        .as_str()
        .unwrap_or_else(|| panic!("{data}"))
        .to_string();
    let data = admin
        .query(CONFIRM_SETUP, json!({ "input": { "code": totp(&secret) } }))
        .await;
    data["confirmTwoFactorSetup"]["recoveryCodes"]
        .as_array()
        .unwrap_or_else(|| panic!("{data}"))
        .iter()
        .map(|code| code.as_str().unwrap().to_string())
        .collect()
}

/// Verify deleting `id` with one recovery code; returns the verification.
async fn verify(admin: &mut GqlClient, id: &str, code: &str) -> String {
    let data = admin
        .query(
            BEGIN,
            json!({ "input": { "action": "DELETE_MEDIA_FILE_FROM_DISK", "targetIds": [id] } }),
        )
        .await;
    let challenge = &data["beginProtectedAction"];
    assert_eq!(challenge["success"], true, "{data}");
    let data = admin
        .query(
            CONFIRM,
            json!({ "input": {
                "challengeToken": challenge["challengeToken"],
                "code": code,
                "confirmAffectedCount": challenge["affectedCount"],
            } }),
        )
        .await;
    data["confirmProtectedAction"]["verification"]
        .as_str()
        .unwrap_or_else(|| panic!("{data}"))
        .to_string()
}
const EXISTS: &str = "query($id:String!){mediaFile(id:$id){id}}";

async fn library(admin: &mut GqlClient, root: &std::path::Path) -> String {
    std::fs::create_dir_all(root).unwrap();
    let owner = admin.user_id.clone();
    playback::create(
        admin,
        "Library",
        json!({
            "userId": owner, "name": "Films", "path": root.to_string_lossy(), "libraryType": "movies",
            "autoScan": false, "autoOrganize": false, "namingPattern": "",
            "scanIntervalMinutes": 60, "watchForChanges": false, "scanning": false
        }),
    )
    .await
}

async fn file(admin: &mut GqlClient, library: &str, path: &std::path::Path) -> String {
    playback::create(
        admin,
        "MediaFile",
        json!({
            "libraryId": library, "path": path.to_string_lossy(), "size": 4,
            "addedAt": "2026-11-05T00:00:00Z", "isHdr": false
        }),
    )
    .await
}

async fn record_exists(admin: &mut GqlClient, id: &str) -> bool {
    !admin.query(EXISTS, json!({ "id": id })).await["mediaFile"].is_null()
}

fn result(data: &Value) -> &Value {
    &data["deleteMediaFileFromDisk"]
}

#[test]
fn deletes_only_inside_the_library_and_only_for_an_administrator() {
    common::run_app_test(|| async {
        let app = TestApp::start().await;
        let mut admin = app.admin_client().await;
        let root = app.path("media/films");
        let library_id = library(&mut admin, &root).await;
        let mut codes = enrol(&mut admin).await.into_iter();

        // A file in its own folder: the file, its record and the emptied folder all go.
        let folder = root.join("Film (2020)");
        std::fs::create_dir_all(&folder).unwrap();
        let film = folder.join("Film (2020).mkv");
        std::fs::write(&film, b"film").unwrap();
        let id = file(&mut admin, &library_id, &film).await;
        // A direct call without a verification changes nothing.
        let response = admin.post(DELETE, json!({ "id": id })).await;
        assert!(
            response
                .errors()
                .iter()
                .any(|error| error.contains("authenticator")),
            "{:?}",
            response.errors()
        );
        assert!(film.exists());
        assert!(record_exists(&mut admin, &id).await);
        let v = verify(&mut admin, &id, &codes.next().unwrap()).await;
        let data = admin.query(DELETE, json!({ "id": id, "v": v })).await;
        assert_eq!(result(&data)["success"], true, "{data}");
        assert!(!film.exists());
        assert!(!folder.exists());
        // The verification was for this one delete: replaying it is refused.
        let response = admin.post(DELETE, json!({ "id": id, "v": v })).await;
        assert!(!response.errors().is_empty());
        assert!(!record_exists(&mut admin, &id).await);

        // A sidecar keeps its folder.
        let kept = root.join("Kept (2021)");
        std::fs::create_dir_all(&kept).unwrap();
        let film = kept.join("Kept (2021).mkv");
        let sidecar = kept.join("Kept (2021).srt");
        std::fs::write(&film, b"film").unwrap();
        std::fs::write(&sidecar, b"text").unwrap();
        let id = file(&mut admin, &library_id, &film).await;
        let v = verify(&mut admin, &id, &codes.next().unwrap()).await;
        let data = admin.query(DELETE, json!({ "id": id, "v": v })).await;
        assert_eq!(result(&data)["success"], true, "{data}");
        assert!(!film.exists());
        assert!(sidecar.exists());

        // A record pointing outside the root is refused, and loses neither file nor record.
        let outside = app.path("media/outside.mkv");
        std::fs::write(&outside, b"keep").unwrap();
        let id = file(&mut admin, &library_id, &outside).await;
        let v = verify(&mut admin, &id, &codes.next().unwrap()).await;
        let data = admin.query(DELETE, json!({ "id": id, "v": v })).await;
        assert_eq!(result(&data)["success"], false, "{data}");
        assert!(result(&data)["reason"].is_string(), "{data}");
        assert!(outside.exists());
        assert!(record_exists(&mut admin, &id).await);

        // A file already gone from disk still clears its record.
        let gone = root.join("Gone.mkv");
        let id = file(&mut admin, &library_id, &gone).await;
        let v = verify(&mut admin, &id, &codes.next().unwrap()).await;
        let data = admin.query(DELETE, json!({ "id": id, "v": v })).await;
        assert_eq!(result(&data)["success"], true, "{data}");
        assert!(!record_exists(&mut admin, &id).await);

        // Signed out, nothing happens.
        let protected = root.join("Protected.mkv");
        std::fs::write(&protected, b"keep").unwrap();
        let id = file(&mut admin, &library_id, &protected).await;
        let v = verify(&mut admin, &id, &codes.next().unwrap()).await;
        let response = app.client().post(DELETE, json!({ "id": id, "v": v })).await;
        assert!(!response.errors().is_empty());
        assert!(protected.exists());
        assert!(record_exists(&mut admin, &id).await);

        app.shutdown().await;
    });
}
