//! The restore verification record: what a real restore drill writes and what the system health
//! screen trusts (issues #67 and #74).
//!
//! `librarian backup check --database <RESTORED> --record-for <INSTANCE_DATABASE>` checks a
//! restored staging copy read-only and, only when asked, stores the outcome in the instance's
//! `backup.restore_verification` setting. The health screen reads that setting. Because any
//! administrator can write an arbitrary setting through the generic `AppSetting` mutations, a
//! plain `{"ok": true}` must never count as a verified restore. So the record is **sealed**:
//!
//! - The seal is HMAC-SHA256 over the record's format, time, outcome and detail, keyed by a key
//!   derived from the instance's credential key (`LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE`). That key
//!   lives outside the database and is never readable through GraphQL, so a generic setting write
//!   cannot produce a valid seal. The derived key is domain-separated, so the seal reveals nothing
//!   about the key and cannot be confused with any other use of it.
//! - The record holds no secret: a time, a yes/no and a counts-only summary.
//! - The time is when the check finished, taken from the clock of the machine that ran it. A time
//!   more than [`MAX_CLOCK_SKEW`] in the future is refused.
//!
//! This file is the shared contract. The writer (#100) and the health screen (#74) carry the same
//! copy and are tested against the same fixtures (`restore_verification_fixtures.json`).

use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The setting the record lives in.
pub const SETTING_KEY: &str = "backup.restore_verification";
/// The setting's category.
pub const SETTING_CATEGORY: &str = "backup";
/// Names the shape and seal of the record. A record without it is a generic claim.
pub const FORMAT: &str = "librarian.restore-verification/1";
/// The detail is cut to this many characters before sealing.
pub const MAX_DETAIL: usize = 240;
/// How far in the future a record's time may be (clock differences between machines).
pub const MAX_CLOCK_SKEW: chrono::Duration = chrono::Duration::minutes(5);

const SEAL_KEY_CONTEXT: &[u8] = b"librarian/restore-verification/seal-key/v1";

/// One restore drill's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreVerification {
    /// When the check finished.
    pub at: DateTime<Utc>,
    /// Whether the restored copy was ready to publish.
    pub ok: bool,
    /// A counts-only summary, or what was wrong. Never a secret.
    pub detail: String,
}

/// What the stored setting amounts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordStatus {
    /// No record has been stored.
    Missing,
    /// A sealed record that this instance's key confirms.
    Trusted(RestoreVerification),
    /// Something is stored, but it is not a record this instance can confirm. Never counts as a
    /// verified restore, whatever it claims.
    Untrusted(UntrustedReason),
    /// A sealed record is stored, but this server has no credential key to confirm it with.
    CannotConfirm,
}

/// Why a stored value is not trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrustedReason {
    /// Not the record format at all, e.g. a hand-written `{"ok": true}`.
    NotARecord,
    /// The record format, but a field is missing or malformed.
    Malformed,
    /// The seal does not match this instance's key: written by hand, edited, or from another
    /// installation.
    BadSeal,
    /// Dated in the future.
    FutureTime,
}

impl UntrustedReason {
    /// Words for an administrator.
    pub fn explain(self) -> &'static str {
        match self {
            Self::NotARecord => {
                "The stored value was not written by `librarian backup check --record-for`, so it does not count as a verified restore."
            }
            Self::Malformed => {
                "The stored record is incomplete or damaged, so it does not count as a verified restore."
            }
            Self::BadSeal => {
                "The stored record's seal does not match this server's credential key: it was edited, written by hand, or made by another installation. It does not count as a verified restore."
            }
            Self::FutureTime => {
                "The stored record is dated in the future, so its time cannot be trusted. Check the clock of the machine that ran the drill."
            }
        }
    }
}

/// Fold whitespace and cut to [`MAX_DETAIL`] characters.
pub fn tidy_detail(detail: &str) -> String {
    let folded = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= MAX_DETAIL {
        return folded;
    }
    let mut cut: String = folded.chars().take(MAX_DETAIL - 1).collect();
    cut.push('…');
    cut
}

fn seal_key(credential_key_b64: &str) -> anyhow::Result<[u8; 32]> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(credential_key_b64.trim())
        .map_err(|_| anyhow::anyhow!("The credential key is not valid base64"))?;
    anyhow::ensure!(raw.len() == 32, "The credential key must be 32 bytes");
    let mut mac = HmacSha256::new_from_slice(&raw).expect("HMAC takes any key length");
    mac.update(SEAL_KEY_CONTEXT);
    Ok(mac.finalize().into_bytes().into())
}

/// The exact bytes the seal covers: a JSON array, so no field can bleed into another.
fn sealed_message(at: &str, ok: bool, detail: &str) -> Vec<u8> {
    serde_json::to_vec(&(FORMAT, at, ok, detail)).expect("strings and bools serialize")
}

fn mac_for(
    credential_key_b64: &str,
    at: &str,
    ok: bool,
    detail: &str,
) -> anyhow::Result<HmacSha256> {
    let key = seal_key(credential_key_b64)?;
    let mut mac = HmacSha256::new_from_slice(&key).expect("HMAC takes any key length");
    mac.update(&sealed_message(at, ok, detail));
    Ok(mac)
}

/// The setting value for `record`, sealed with the instance's credential key (base64, as
/// configured). The detail is tidied first and the time is kept to whole seconds.
pub fn seal(record: &RestoreVerification, credential_key_b64: &str) -> anyhow::Result<String> {
    let at = record.at.to_rfc3339_opts(SecondsFormat::Secs, true);
    let detail = tidy_detail(&record.detail);
    let seal = hex::encode(
        mac_for(credential_key_b64, &at, record.ok, &detail)?
            .finalize()
            .into_bytes(),
    );
    Ok(serde_json::json!({
        "format": FORMAT,
        "at": at,
        "ok": record.ok,
        "detail": detail,
        "seal": seal,
    })
    .to_string())
}

/// Judge a stored setting value. `credential_key_b64` is this server's key, if it has one.
pub fn read(
    value: Option<&str>,
    credential_key_b64: Option<&str>,
    now: DateTime<Utc>,
) -> RecordStatus {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return RecordStatus::Missing;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(value) else {
        return RecordStatus::Untrusted(UntrustedReason::NotARecord);
    };
    if json.get("format").and_then(|format| format.as_str()) != Some(FORMAT) {
        return RecordStatus::Untrusted(UntrustedReason::NotARecord);
    }
    let (Some(at_text), Some(ok), Some(detail), Some(seal)) = (
        json.get("at").and_then(|at| at.as_str()),
        json.get("ok").and_then(|ok| ok.as_bool()),
        json.get("detail").and_then(|detail| detail.as_str()),
        json.get("seal").and_then(|seal| seal.as_str()),
    ) else {
        return RecordStatus::Untrusted(UntrustedReason::Malformed);
    };
    let (Ok(at), Ok(seal)) = (DateTime::parse_from_rfc3339(at_text), hex::decode(seal)) else {
        return RecordStatus::Untrusted(UntrustedReason::Malformed);
    };
    let Some(key) = credential_key_b64 else {
        return RecordStatus::CannotConfirm;
    };
    let Ok(mac) = mac_for(key, at_text, ok, detail) else {
        return RecordStatus::CannotConfirm;
    };
    if mac.verify_slice(&seal).is_err() {
        return RecordStatus::Untrusted(UntrustedReason::BadSeal);
    }
    let at = at.with_timezone(&Utc);
    if at - now > MAX_CLOCK_SKEW {
        return RecordStatus::Untrusted(UntrustedReason::FutureTime);
    }
    RecordStatus::Trusted(RestoreVerification {
        at,
        ok,
        detail: detail.to_string(),
    })
}

#[cfg(test)]
#[path = "restore_verification_tests.rs"]
pub(crate) mod tests;
