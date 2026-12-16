//! What a restored installation holds, checked before it is published (issue #67).
//!
//! `librarian backup restore` writes a verified snapshot into new, offline staging targets. Before
//! an administrator points the service at them, [`recovery_report`] reads the staged database
//! through the generated entities and answers the questions that decide whether the restore is
//! usable on this machine:
//!
//! - **Can anyone sign in?** Accounts, and active administrators with a usable password hash.
//! - **Is the catalogue there?** Libraries and stored settings.
//! - **Can the secrets be read with the key configured here?** Every encrypted value (source and
//!   feed credentials, file-server and Usenet passwords, two-factor secrets) is classified as
//!   readable, encrypted under another key, unreadable, or waiting for a key. Values are decrypted
//!   only to prove they can be, then dropped: nothing secret, not even a key id, is printed or
//!   logged.
//!
//! The backup itself never contains the credential key (it lives outside the database, see
//! `docs/source-credential-rotation.md`); this report is what tells an administrator that the key
//! they restored alongside it is the right one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;

use crate::db::Database;
use crate::graphql::entities::{
    AppSetting, AppSettingWhereInput, CreateAppSettingInput, Library, NetworkServer, RssFeed,
    Source, UpdateAppSettingInput, UsenetServer, User,
};
use crate::services::restore_verification::{self, RestoreVerification};
use crate::services::sources::encryption::CredentialEncryption;

/// The application setting older versions kept their key in (`docs/source-credential-rotation.md`).
const LEGACY_KEY_SETTING: &str = "sources_encryption_key";

/// How the encrypted values of one kind fared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecretCounts {
    /// Decrypted with the configured key (or the legacy stored key).
    pub readable: usize,
    /// A current envelope made under a different key than the one configured.
    pub other_key: usize,
    /// Under the configured key's id but failing authentication, or malformed.
    pub unreadable: usize,
    /// Encrypted, but no key is configured to read it.
    pub needs_key: usize,
    /// Stored before encryption existed; readable without a key.
    pub plaintext: usize,
}

impl SecretCounts {
    pub fn encrypted(&self) -> usize {
        self.readable + self.other_key + self.unreadable + self.needs_key
    }

    fn add(&mut self, outcome: SecretOutcome) {
        match outcome {
            SecretOutcome::Readable => self.readable += 1,
            SecretOutcome::OtherKey => self.other_key += 1,
            SecretOutcome::Unreadable => self.unreadable += 1,
            SecretOutcome::NeedsKey => self.needs_key += 1,
            SecretOutcome::Plaintext => self.plaintext += 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretOutcome {
    Readable,
    OtherKey,
    Unreadable,
    NeedsKey,
    Plaintext,
}

/// The keys a restored value may be under.
struct Keys<'a> {
    active: Option<&'a CredentialEncryption>,
    legacy: Option<CredentialEncryption>,
}

impl Keys<'_> {
    fn classify(&self, stored: &str) -> Option<SecretOutcome> {
        if stored.is_empty() {
            return None;
        }
        Some(if stored.starts_with("v2:") {
            let Some(active) = self.active else {
                return Some(SecretOutcome::NeedsKey);
            };
            let key_id = stored.split(':').nth(1).unwrap_or_default();
            if key_id != active.key_id() {
                SecretOutcome::OtherKey
            } else if active.decrypt_envelope(stored).is_ok() {
                SecretOutcome::Readable
            } else {
                SecretOutcome::Unreadable
            }
        } else if CredentialEncryption::looks_like_envelope(stored) {
            let candidates: Vec<&CredentialEncryption> =
                self.legacy.iter().chain(self.active).collect();
            if candidates.is_empty() {
                SecretOutcome::NeedsKey
            } else if candidates
                .iter()
                .any(|key| key.decrypt_legacy_envelope(stored).is_ok())
            {
                SecretOutcome::Readable
            } else {
                SecretOutcome::Unreadable
            }
        } else {
            SecretOutcome::Plaintext
        })
    }

    /// The separate ciphertext and nonce columns of a Usenet password.
    fn classify_pair(&self, ciphertext: &str, nonce: &str) -> Option<SecretOutcome> {
        if ciphertext.is_empty() {
            return None;
        }
        let candidates: Vec<&CredentialEncryption> =
            self.legacy.iter().chain(self.active).collect();
        Some(if candidates.is_empty() {
            SecretOutcome::NeedsKey
        } else if candidates
            .iter()
            .any(|key| key.decrypt(ciphertext, nonce).is_ok())
        {
            SecretOutcome::Readable
        } else {
            SecretOutcome::Unreadable
        })
    }
}

/// What a restored database holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub users: usize,
    /// Active administrators whose password hash can be signed in with.
    pub sign_in_admins: usize,
    pub libraries: usize,
    pub settings: usize,
    /// Encrypted values by what holds them, e.g. "source credentials".
    pub secrets: BTreeMap<&'static str, SecretCounts>,
    /// Whether a key was configured for the check.
    pub key_configured: bool,
}

impl RecoveryReport {
    fn total(&self) -> SecretCounts {
        self.secrets
            .values()
            .fold(SecretCounts::default(), |mut sum, counts| {
                sum.readable += counts.readable;
                sum.other_key += counts.other_key;
                sum.unreadable += counts.unreadable;
                sum.needs_key += counts.needs_key;
                sum.plaintext += counts.plaintext;
                sum
            })
    }

    /// What stops this restore from being published as it is, in words an administrator can act
    /// on. Empty when it is ready.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.sign_in_admins == 0 {
            problems.push(
                "No active administrator can sign in to the restored installation. Restore a newer snapshot, or reset an administrator's password after starting it.".to_string(),
            );
        }
        let total = self.total();
        if total.needs_key > 0 {
            problems.push(format!(
                "{} encrypted value(s) cannot be checked: no credential key is configured. Set LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE to the key file that was in use when the backup was taken, then run the check again.",
                total.needs_key
            ));
        }
        if total.other_key > 0 {
            problems.push(format!(
                "{} encrypted value(s) were made with a different credential key than the one configured. Configure the key that was in use when the backup was taken; without it these sign-ins must be entered again.",
                total.other_key
            ));
        }
        if total.unreadable > 0 {
            problems.push(format!(
                "{} encrypted value(s) could not be decrypted with the configured key (damaged, or from another installation). Those sign-ins must be entered again.",
                total.unreadable
            ));
        }
        problems
    }

    /// A summary safe to print: counts only.
    pub fn render(&self) -> String {
        let mut lines = vec![
            format!(
                "Accounts: {} ({} administrator(s) can sign in)",
                self.users, self.sign_in_admins
            ),
            format!("Libraries: {}", self.libraries),
            format!("Settings: {}", self.settings),
        ];
        if self.secrets.is_empty() {
            lines.push("Encrypted values: none".to_string());
        }
        for (what, counts) in &self.secrets {
            lines.push(format!(
                "{what}: {} readable, {} under another key, {} unreadable, {} waiting for a key, {} stored unencrypted",
                counts.readable, counts.other_key, counts.unreadable, counts.needs_key, counts.plaintext
            ));
        }
        let problems = self.problems();
        if problems.is_empty() {
            lines.push(
                "Ready: accounts, libraries, settings and encrypted values all check out."
                    .to_string(),
            );
        } else {
            for problem in problems {
                lines.push(format!("NOT READY: {problem}"));
            }
        }
        lines.join("\n")
    }
}

impl RecoveryReport {
    /// The outcome a restore drill records for the health screen: ready or not, with a
    /// counts-only summary or what is wrong. `at` is when the check finished.
    pub fn verification(&self, at: chrono::DateTime<Utc>) -> RestoreVerification {
        let problems = self.problems();
        let total = self.total();
        let detail = if problems.is_empty() {
            format!(
                "Restored copy ready: {} account(s), {} administrator(s) can sign in, {} libraries, {} settings, {} encrypted value(s) readable.",
                self.users, self.sign_in_admins, self.libraries, self.settings, total.readable
            )
        } else {
            problems.join(" ")
        };
        RestoreVerification {
            at,
            ok: problems.is_empty(),
            detail: restore_verification::tidy_detail(&detail),
        }
    }
}

/// What a drill records when the restored copy could not be read at all. Fixed words: the
/// underlying error may name paths and is printed to the operator instead.
pub fn unreadable_verification(at: chrono::DateTime<Utc>) -> RestoreVerification {
    RestoreVerification {
        at,
        ok: false,
        detail: "The restored database could not be read, so the check did not finish. Restore the snapshot again into new staging targets and repeat the check.".to_string(),
    }
}

/// Open a restored staging database read-only. Nothing done through it can change the file.
pub async fn open_restored_read_only(path: &Path) -> Result<Database> {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("Cannot open the restored database {}", path.display()))?;
    Ok(Database::new(pool))
}

/// The recovery report for a restored staging file, opened read-only and checked against
/// `credential_key` (base64, as configured on this machine), or none.
pub async fn check_restored_file(
    path: &Path,
    credential_key: Option<&str>,
) -> Result<RecoveryReport> {
    let key = credential_key
        .map(CredentialEncryption::from_base64_key)
        .transpose()
        .context("The configured credential key is malformed")?;
    let db = open_restored_read_only(path).await?;
    let report = recovery_report(&db, key.as_ref()).await;
    db.pool().close().await;
    report
}

/// Decide where `backup check --record-for <INSTANCE_DATABASE>` may record, before anything is
/// checked. The named file must exist, must be the database this environment's service uses
/// (`configured`, from `DATABASE_PATH`), and must not be the restored copy being checked: the
/// record belongs to the live instance, and the restored copy is never written.
pub fn resolve_record_target(
    restored: &Path,
    record_for: &Path,
    configured: &Path,
) -> Result<PathBuf> {
    let instance = record_for.canonicalize().with_context(|| {
        format!(
            "No instance database at {}; the record is only written into an existing installation",
            record_for.display()
        )
    })?;
    anyhow::ensure!(
        instance.is_file(),
        "{} is not a database file",
        instance.display()
    );
    let configured = configured.canonicalize().with_context(|| {
        format!(
            "This environment's DATABASE_PATH ({}) does not exist. Run the check through `librarian-release run --` so the instance's settings are loaded",
            configured.display()
        )
    })?;
    anyhow::ensure!(
        instance == configured,
        "--record-for names {}, but this environment's service uses {}. Name the database of the instance the drill is for, and run through `librarian-release run --` so its settings are loaded",
        instance.display(),
        configured.display()
    );
    let restored = restored
        .canonicalize()
        .with_context(|| format!("No restored database at {}", restored.display()))?;
    anyhow::ensure!(
        restored != instance,
        "The restored copy and the instance are the same file ({}). Check a staging copy made by `backup restore`; the record goes into the live instance",
        instance.display()
    );
    Ok(instance)
}

/// Store `record`, sealed with the instance's credential key, in the instance database at
/// `instance` (`backup.restore_verification`), through the generated `AppSetting` entity. Opens
/// an existing file only, and changes no other row. Returns the stored value.
pub async fn record_verification(
    instance: &Path,
    record: &RestoreVerification,
    credential_key: &str,
) -> Result<String> {
    let value = restore_verification::seal(record, credential_key)?;
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(instance)
        .create_if_missing(false)
        .busy_timeout(std::time::Duration::from_secs(30));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("Cannot open the instance database {}", instance.display()))?;
    let service = crate::services::DatabaseService::new(Database::new(pool));
    let result = store_setting(service.pool(), &value).await;
    service.pool().pool().close().await;
    result.context("Cannot record the restore verification in the instance database")?;
    Ok(value)
}

async fn store_setting(db: &Database, value: &str) -> Result<()> {
    let existing = AppSetting::query(db.pool())
        .filter(AppSettingWhereInput {
            key: Some(graphql_orm::graphql::filters::StringFilter {
                eq: Some(restore_verification::SETTING_KEY.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .fetch_all()
        .await?
        .into_iter()
        .next();
    match existing {
        Some(row) => {
            AppSetting::update_by_id(
                db,
                &row.id,
                UpdateAppSettingInput {
                    value: Some(value.to_string()),
                    ..Default::default()
                },
            )
            .await?;
        }
        None => {
            AppSetting::insert(
                db,
                CreateAppSettingInput {
                    key: restore_verification::SETTING_KEY.to_string(),
                    value: value.to_string(),
                    description: Some(
                        "The last restore drill, sealed by `librarian backup check --record-for`; read by Settings › Health".to_string(),
                    ),
                    category: restore_verification::SETTING_CATEGORY.to_string(),
                },
            )
            .await?;
        }
    }
    Ok(())
}

/// Read `db` (a restored staging database) and check it against `active_key`, the credential
/// key configured on this machine, or none.
pub async fn recovery_report(
    db: &Database,
    active_key: Option<&CredentialEncryption>,
) -> Result<RecoveryReport> {
    let settings = AppSetting::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored settings")?;
    let legacy = settings
        .iter()
        .find(|setting| setting.key == LEGACY_KEY_SETTING)
        .and_then(|setting| {
            CredentialEncryption::from_base64_key(setting.value.trim_matches('"')).ok()
        });
    let keys = Keys {
        active: active_key,
        legacy,
    };
    let users = User::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored accounts")?;
    let libraries = Library::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored libraries")?;

    let mut secrets: BTreeMap<&'static str, SecretCounts> = BTreeMap::new();
    let mut tally = |what: &'static str, outcome: Option<SecretOutcome>| {
        if let Some(outcome) = outcome {
            secrets.entry(what).or_default().add(outcome);
        }
    };
    for source in Source::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored sources")?
    {
        tally("source credentials", keys.classify(&source.credentials));
    }
    for server in NetworkServer::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored file servers")?
    {
        tally("file-server passwords", keys.classify(&server.password));
    }
    for feed in RssFeed::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored feeds")?
    {
        tally("feed addresses", keys.classify(&feed.url));
    }
    for server in UsenetServer::query(db.pool())
        .fetch_all()
        .await
        .context("Cannot read the restored Usenet servers")?
    {
        if let (Some(ciphertext), Some(nonce)) =
            (&server.encrypted_password, &server.password_nonce)
        {
            tally("Usenet passwords", keys.classify_pair(ciphertext, nonce));
        }
    }
    for user in &users {
        for secret in [&user.totp_secret, &user.totp_pending_secret]
            .into_iter()
            .flatten()
        {
            tally("two-factor secrets", keys.classify(secret));
        }
    }

    Ok(RecoveryReport {
        users: users.len(),
        sign_in_admins: users
            .iter()
            .filter(|user| {
                user.is_active && user.role == "admin" && user.password_hash.starts_with("$argon2")
            })
            .count(),
        libraries: libraries.len(),
        settings: settings.len(),
        secrets,
        key_configured: active_key.is_some(),
    })
}

#[cfg(test)]
#[path = "backup_recovery_tests.rs"]
mod tests;
