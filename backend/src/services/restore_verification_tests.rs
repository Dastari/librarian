//! The shared restore verification contract, checked against the synthetic fixtures that the
//! writer (#100) and the health screen (#74) both use.

use super::*;

const FIXTURES: &str = include_str!("restore_verification_fixtures.json");

pub(crate) struct Fixtures {
    pub now: DateTime<Utc>,
    pub key: String,
    pub cases: Vec<serde_json::Value>,
}

pub(crate) fn fixtures() -> Fixtures {
    let json: serde_json::Value = serde_json::from_str(FIXTURES).expect("fixtures parse");
    Fixtures {
        now: json["now"].as_str().unwrap().parse().unwrap(),
        key: json["key"].as_str().unwrap().to_string(),
        cases: json["cases"].as_array().unwrap().clone(),
    }
}

/// How `read` judges one fixture case, with the server key the case asks for.
pub(crate) fn read_case(fixtures: &Fixtures, case: &serde_json::Value) -> RecordStatus {
    let server_key = case["serverKey"].as_bool().unwrap_or(true);
    read(
        case["value"].as_str(),
        server_key.then_some(fixtures.key.as_str()),
        fixtures.now,
    )
}

#[test]
fn every_fixture_is_judged_as_recorded() {
    let fixtures = fixtures();
    assert!(fixtures.cases.len() >= 10);
    for case in &fixtures.cases {
        let name = case["name"].as_str().unwrap();
        let status = read_case(&fixtures, case);
        match case["status"].as_str().unwrap() {
            "missing" => assert_eq!(status, RecordStatus::Missing, "{name}"),
            "cannot_confirm" => assert_eq!(status, RecordStatus::CannotConfirm, "{name}"),
            "trusted" => assert_eq!(
                status,
                RecordStatus::Trusted(RestoreVerification {
                    at: case["at"].as_str().unwrap().parse().unwrap(),
                    ok: case["ok"].as_bool().unwrap(),
                    detail: case["detail"].as_str().unwrap().to_string(),
                }),
                "{name}"
            ),
            "untrusted" => {
                let reason = match case["reason"].as_str().unwrap() {
                    "NotARecord" => UntrustedReason::NotARecord,
                    "Malformed" => UntrustedReason::Malformed,
                    "BadSeal" => UntrustedReason::BadSeal,
                    "FutureTime" => UntrustedReason::FutureTime,
                    other => panic!("unknown reason {other}"),
                };
                assert_eq!(status, RecordStatus::Untrusted(reason), "{name}");
            }
            other => panic!("unknown status {other}"),
        }
    }
}

/// Sealing the trusted fixtures' facts again gives the very same records, so the writer and the
/// reader agree byte for byte on what is sealed.
#[test]
fn sealing_reproduces_the_trusted_fixtures() {
    let fixtures = fixtures();
    let mut sealed = 0;
    for case in fixtures
        .cases
        .iter()
        .filter(|case| case["status"] == "trusted")
    {
        let record = RestoreVerification {
            at: case["at"].as_str().unwrap().parse().unwrap(),
            ok: case["ok"].as_bool().unwrap(),
            detail: case["detail"].as_str().unwrap().to_string(),
        };
        let value: serde_json::Value =
            serde_json::from_str(&seal(&record, &fixtures.key).unwrap()).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(case["value"].as_str().unwrap()).unwrap();
        assert_eq!(value, expected, "{}", case["name"]);
        sealed += 1;
    }
    assert!(sealed >= 3);
}

#[test]
fn a_sealed_record_reads_back_and_any_edit_breaks_it() {
    let fixtures = fixtures();
    let record = RestoreVerification {
        at: "2026-12-16T11:59:30.750Z".parse().unwrap(),
        ok: true,
        detail: "  Restored copy ready:\n 1 account(s)  ".to_string(),
    };
    let value = seal(&record, &fixtures.key).unwrap();
    let RecordStatus::Trusted(back) = read(Some(&value), Some(&fixtures.key), fixtures.now) else {
        panic!("not trusted: {value}");
    };
    // Whole seconds, tidied detail.
    assert_eq!(
        back.at,
        "2026-12-16T11:59:30Z".parse::<DateTime<Utc>>().unwrap()
    );
    assert_eq!(back.detail, "Restored copy ready: 1 account(s)");
    for (field, replacement) in [
        ("at", serde_json::json!("2026-12-16T11:59:31Z")),
        ("ok", serde_json::json!(false)),
        (
            "detail",
            serde_json::json!("Restored copy ready: 2 account(s)"),
        ),
    ] {
        let mut json: serde_json::Value = serde_json::from_str(&value).unwrap();
        json[field] = replacement;
        assert_eq!(
            read(Some(&json.to_string()), Some(&fixtures.key), fixtures.now),
            RecordStatus::Untrusted(UntrustedReason::BadSeal),
            "{field}"
        );
    }
}

#[test]
fn a_record_holds_no_key_material() {
    let fixtures = fixtures();
    let value = seal(
        &RestoreVerification {
            at: fixtures.now,
            ok: true,
            detail: "ready".into(),
        },
        &fixtures.key,
    )
    .unwrap();
    assert!(!value.contains(&fixtures.key));
    let key_id =
        crate::services::sources::encryption::CredentialEncryption::from_base64_key(&fixtures.key)
            .unwrap()
            .key_id()
            .to_string();
    assert!(!value.contains(&key_id));
}

#[test]
fn a_small_clock_difference_is_allowed() {
    let fixtures = fixtures();
    let value = seal(
        &RestoreVerification {
            at: fixtures.now + chrono::Duration::minutes(4),
            ok: true,
            detail: "ready".into(),
        },
        &fixtures.key,
    )
    .unwrap();
    assert!(matches!(
        read(Some(&value), Some(&fixtures.key), fixtures.now),
        RecordStatus::Trusted(_)
    ));
}

#[test]
fn long_details_are_cut_and_blank_values_are_missing() {
    let long = "word ".repeat(200);
    let tidy = tidy_detail(&long);
    assert_eq!(tidy.chars().count(), MAX_DETAIL);
    assert!(tidy.ends_with('…'));
    let fixtures = fixtures();
    assert_eq!(
        read(Some("  "), Some(&fixtures.key), fixtures.now),
        RecordStatus::Missing
    );
    assert!(
        seal(
            &RestoreVerification {
                at: fixtures.now,
                ok: true,
                detail: String::new()
            },
            "not-a-key"
        )
        .is_err()
    );
}
