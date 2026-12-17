//! Minimal CLI parsing for server run modes and explicit schema administration.

use std::env;

use anyhow::{Context, Result};

use crate::app_mode::RunMode;

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum SchemaCommand {
    Plan,
    Apply {
        plan_hash: String,
        backup_snapshot_id: String,
    },
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum CredentialCommand {
    Plan {
        new_key_file: String,
    },
    Rotate {
        new_key_file: String,
        backup_snapshot_id: String,
    },
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct BackupRestoreCommand {
    pub snapshot_id: String,
    pub database_path: String,
    pub object_root: String,
}

/// `backup check --database <RESTORED_FILE> [--record-for <INSTANCE_DATABASE>]` (issues #67, #74).
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct BackupCheckCommand {
    /// The restored staging database to check. Opened read-only.
    pub database_path: String,
    /// Opt-in: the instance database the drill is for, where the sealed outcome is recorded.
    pub record_for: Option<String>,
}

/// Offline maintenance run while the server is stopped.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum MaintenanceCommand {
    /// Take and verify a full backup in the configured backup repository.
    BackupCreate,
    /// Merge torrent rows that share an info hash; a dry run unless `apply`.
    RepairDuplicateTorrents { apply: bool },
    /// Operator account recovery: make the named account an active administrator, turn its
    /// two-factor sign-in off and print a one-time reset link path.
    RecoverAdmin { account: String },
}

/// Offline release-signing and verification commands (`librarian update ...`).
/// These never read server secrets or open the application database.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum UpdateCommand {
    Keygen {
        key_id: String,
        private_out: String,
        public_out: String,
        not_before: Option<String>,
        not_after: Option<String>,
    },
    SignManifest {
        repository: String,
        tag: String,
        channel: String,
        artifacts: Vec<(String, String)>,
        signing_key_files: Vec<String>,
        manifest_out: String,
        signature_out: String,
        sequence: Option<u64>,
        issued_at: Option<String>,
        expires_in_days: i64,
    },
    VerifyManifest {
        trust_keys: String,
        manifest: String,
        signature: String,
        repository: String,
        platform: String,
        channel: Option<String>,
        expected_tag: Option<String>,
        expected_version: Option<String>,
        expected_manifest_sha256: Option<String>,
        running_version: Option<String>,
        require_newer: bool,
        state_file: Option<String>,
        record_state: bool,
        archive: Option<String>,
        now: Option<String>,
    },
}

#[derive(Debug, Default)]
pub struct CliOptions {
    pub run_mode_override: Option<RunMode>,
    pub schema_command: Option<SchemaCommand>,
    pub credential_command: Option<CredentialCommand>,
    pub backup_restore: Option<BackupRestoreCommand>,
    /// `backup check`: report on a restored staging database (issue #67), and optionally record
    /// the outcome for the instance's health screen (#74).
    pub backup_check: Option<BackupCheckCommand>,
    pub maintenance: Option<MaintenanceCommand>,
    pub update_command: Option<UpdateCommand>,
}

impl CliOptions {
    pub fn from_args() -> Result<Self> {
        Self::from_iter(env::args().skip(1))
    }

    fn from_iter(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut options = CliOptions::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--tray" => options.run_mode_override = Some(RunMode::Tray),
                "--service" => options.run_mode_override = Some(RunMode::Service),
                "--server" => options.run_mode_override = Some(RunMode::Server),
                "--run-mode" => {
                    if let Some(value) = args.next() {
                        options.run_mode_override = RunMode::from_arg(&value);
                    }
                }
                _ if arg.starts_with("--run-mode=") => {
                    if let Some(value) = arg.split_once('=').map(|(_, v)| v) {
                        options.run_mode_override = RunMode::from_arg(value);
                    }
                }
                "accounts" => {
                    if args.next().as_deref() != Some("recover-admin") {
                        anyhow::bail!(
                            "Expected `accounts recover-admin --account <NAME_OR_EMAIL>`"
                        );
                    }
                    let mut account = None;
                    while let Some(flag) = args.next() {
                        match flag.as_str() {
                            "--account" => {
                                account = Some(args.next().context("Missing value for --account")?)
                            }
                            _ if flag.starts_with("--account=") => {
                                account = flag.split_once('=').map(|(_, value)| value.to_string())
                            }
                            _ => anyhow::bail!("Unknown accounts recover-admin argument `{flag}`"),
                        }
                    }
                    let account = account
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .context("accounts recover-admin requires --account")?;
                    options.maintenance = Some(MaintenanceCommand::RecoverAdmin { account });
                }
                "repair" => {
                    if args.next().as_deref() != Some("duplicate-torrents") {
                        anyhow::bail!("Expected `repair duplicate-torrents [--apply]`");
                    }
                    let apply = match args.next().as_deref() {
                        None => false,
                        Some("--apply") => true,
                        Some(other) => {
                            anyhow::bail!("Unknown repair duplicate-torrents argument `{other}`")
                        }
                    };
                    options.maintenance =
                        Some(MaintenanceCommand::RepairDuplicateTorrents { apply });
                }
                "backup" => {
                    match args.next().as_deref() {
                        Some("restore") => {}
                        Some("check") => {
                            let mut database_path = None;
                            let mut record_for = None;
                            while let Some(flag) = args.next() {
                                let (name, inline) = match flag.split_once('=') {
                                    Some((name, value)) => {
                                        (name.to_string(), Some(value.to_string()))
                                    }
                                    None => (flag.clone(), None),
                                };
                                let slot = match name.as_str() {
                                    "--database" => &mut database_path,
                                    "--record-for" => &mut record_for,
                                    _ => anyhow::bail!("Unknown backup check argument `{flag}`"),
                                };
                                anyhow::ensure!(slot.is_none(), "`{name}` given twice");
                                let value = inline
                                    .or_else(|| args.next())
                                    .filter(|value| !value.is_empty() && !value.starts_with("--"))
                                    .with_context(|| format!("`{name}` needs a file"))?;
                                *slot = Some(value);
                            }
                            let database_path = database_path
                                .context("backup check requires --database <RESTORED_FILE>")?;
                            options.backup_check = Some(BackupCheckCommand {
                                database_path,
                                record_for,
                            });
                            continue;
                        }
                        Some("create") => {
                            if let Some(extra) = args.next() {
                                anyhow::bail!("Unknown backup create argument `{extra}`");
                            }
                            options.maintenance = Some(MaintenanceCommand::BackupCreate);
                            continue;
                        }
                        _ => anyhow::bail!(
                            "Expected `backup create`, `backup restore --snapshot <ID> --database <NEW_FILE> --objects <NEW_DIRECTORY>` or `backup check --database <RESTORED_FILE> [--record-for <INSTANCE_DATABASE>]`"
                        ),
                    }
                    let mut snapshot_id = None;
                    let mut database_path = None;
                    let mut object_root = None;
                    while let Some(flag) = args.next() {
                        let (key, value) = if let Some((key, value)) = flag.split_once('=') {
                            (key.to_string(), value.to_string())
                        } else {
                            (
                                flag,
                                args.next()
                                    .context("Missing backup restore argument value")?,
                            )
                        };
                        match key.as_str() {
                            "--snapshot" => snapshot_id = Some(value),
                            "--database" => database_path = Some(value),
                            "--objects" => object_root = Some(value),
                            _ => anyhow::bail!("Unknown backup restore argument `{key}`"),
                        }
                    }
                    options.backup_restore = Some(BackupRestoreCommand {
                        snapshot_id: snapshot_id.context("backup restore requires --snapshot")?,
                        database_path: database_path.context(
                            "backup restore requires --database with a new staging file",
                        )?,
                        object_root: object_root.context(
                            "backup restore requires --objects with a new staging directory",
                        )?,
                    });
                }
                "schema" => {
                    let operation = args
                        .next()
                        .context("Missing schema operation; expected `plan` or `apply`")?;
                    options.schema_command = Some(match operation.as_str() {
                        "plan" => SchemaCommand::Plan,
                        "apply" => {
                            let mut plan_hash = None;
                            let mut backup_snapshot_id = None;
                            while let Some(flag) = args.next() {
                                match flag.as_str() {
                                    "--plan-hash" => {
                                        plan_hash = Some(
                                            args.next().context("Missing value for --plan-hash")?,
                                        )
                                    }
                                    "--backup-snapshot" => {
                                        backup_snapshot_id = Some(
                                            args.next()
                                                .context("Missing value for --backup-snapshot")?,
                                        )
                                    }
                                    _ if flag.starts_with("--plan-hash=") => {
                                        plan_hash =
                                            flag.split_once('=').map(|(_, value)| value.to_string())
                                    }
                                    _ if flag.starts_with("--backup-snapshot=") => {
                                        backup_snapshot_id =
                                            flag.split_once('=').map(|(_, value)| value.to_string())
                                    }
                                    _ => anyhow::bail!(
                                        "Unknown schema apply argument `{flag}`; expected \
                                         --plan-hash and --backup-snapshot"
                                    ),
                                }
                            }
                            SchemaCommand::Apply {
                                plan_hash: plan_hash
                                    .filter(|value| !value.trim().is_empty())
                                    .context("schema apply requires --plan-hash")?,
                                backup_snapshot_id: backup_snapshot_id
                                    .filter(|value| !value.trim().is_empty())
                                    .context("schema apply requires --backup-snapshot")?,
                            }
                        }
                        _ => anyhow::bail!(
                            "Unknown schema operation `{operation}`; expected `plan` or `apply`"
                        ),
                    });
                    break;
                }
                "credentials" => {
                    let operation = args
                        .next()
                        .context("Missing credentials operation; expected `plan` or `rotate`")?;
                    let mut new_key_file = None;
                    let mut backup_snapshot_id = None;
                    while let Some(flag) = args.next() {
                        match flag.as_str() {
                            "--new-key-file" => {
                                new_key_file =
                                    Some(args.next().context("Missing value for --new-key-file")?)
                            }
                            "--backup-snapshot" => {
                                backup_snapshot_id = Some(
                                    args.next().context("Missing value for --backup-snapshot")?,
                                )
                            }
                            _ if flag.starts_with("--new-key-file=") => {
                                new_key_file =
                                    flag.split_once('=').map(|(_, value)| value.to_string())
                            }
                            _ if flag.starts_with("--backup-snapshot=") => {
                                backup_snapshot_id =
                                    flag.split_once('=').map(|(_, value)| value.to_string())
                            }
                            _ => anyhow::bail!(
                                "Unknown credentials argument `{flag}`; expected --new-key-file \
                                 and, for rotate, --backup-snapshot"
                            ),
                        }
                    }
                    let new_key_file = new_key_file
                        .filter(|value| !value.trim().is_empty())
                        .context("credentials command requires --new-key-file")?;
                    options.credential_command = Some(match operation.as_str() {
                        "plan" => CredentialCommand::Plan { new_key_file },
                        "rotate" => CredentialCommand::Rotate {
                            new_key_file,
                            backup_snapshot_id: backup_snapshot_id
                                .filter(|value| !value.trim().is_empty())
                                .context("credentials rotate requires --backup-snapshot")?,
                        },
                        _ => anyhow::bail!(
                            "Unknown credentials operation `{operation}`; expected `plan` or `rotate`"
                        ),
                    });
                    break;
                }
                "update" => {
                    let operation = args.next().context(
                        "Missing update operation; expected `keygen`, `sign-manifest`, or `verify-manifest`",
                    )?;
                    options.update_command = Some(match operation.as_str() {
                        "keygen" => {
                            let mut key_id = None;
                            let mut private_out = None;
                            let mut public_out = None;
                            let mut not_before = None;
                            let mut not_after = None;
                            while let Some(flag) = args.next() {
                                let (name, inline) = match flag.split_once('=') {
                                    Some((name, value)) => {
                                        (name.to_string(), Some(value.to_string()))
                                    }
                                    None => (flag.clone(), None),
                                };
                                let value = inline
                                    .or_else(|| args.next())
                                    .filter(|v| !v.trim().is_empty())
                                    .with_context(|| format!("Missing value for {name}"))?;
                                match name.as_str() {
                                    "--key-id" => key_id = Some(value),
                                    "--private-out" => private_out = Some(value),
                                    "--public-out" => public_out = Some(value),
                                    "--not-before" => not_before = Some(value),
                                    "--not-after" => not_after = Some(value),
                                    _ => anyhow::bail!("Unknown update keygen argument `{flag}`"),
                                }
                            }
                            UpdateCommand::Keygen {
                                key_id: key_id.context("update keygen requires --key-id")?,
                                private_out: private_out
                                    .context("update keygen requires --private-out")?,
                                public_out: public_out
                                    .context("update keygen requires --public-out")?,
                                not_before,
                                not_after,
                            }
                        }
                        "sign-manifest" => {
                            let mut repository = None;
                            let mut tag = None;
                            let mut channel = None;
                            let mut artifacts = Vec::new();
                            let mut signing_key_files = Vec::new();
                            let mut manifest_out = None;
                            let mut signature_out = None;
                            let mut sequence = None;
                            let mut issued_at = None;
                            let mut expires_in_days: i64 = 30;
                            while let Some(flag) = args.next() {
                                let (name, inline) = match flag.split_once('=') {
                                    Some((name, value)) => {
                                        (name.to_string(), Some(value.to_string()))
                                    }
                                    None => (flag.clone(), None),
                                };
                                let value = inline
                                    .or_else(|| args.next())
                                    .filter(|v| !v.trim().is_empty())
                                    .with_context(|| format!("Missing value for {name}"))?;
                                match name.as_str() {
                                    "--repository" => repository = Some(value),
                                    "--tag" => tag = Some(value),
                                    "--channel" => channel = Some(value),
                                    "--artifact" => {
                                        let (platform, path) = value.split_once('=').context(
                                            "--artifact must be formatted as <PLATFORM>=<PATH>",
                                        )?;
                                        if platform.trim().is_empty() || path.trim().is_empty() {
                                            anyhow::bail!(
                                                "--artifact must be formatted as <PLATFORM>=<PATH>"
                                            );
                                        }
                                        artifacts.push((
                                            platform.trim().to_string(),
                                            path.trim().to_string(),
                                        ));
                                    }
                                    "--signing-key-file" => signing_key_files.push(value),
                                    "--manifest-out" => manifest_out = Some(value),
                                    "--signature-out" => signature_out = Some(value),
                                    "--sequence" => {
                                        sequence =
                                            Some(value.parse::<u64>().context(
                                                "--sequence must be a positive integer",
                                            )?);
                                    }
                                    "--issued-at" => issued_at = Some(value),
                                    "--expires-in-days" => {
                                        expires_in_days = value
                                            .parse::<i64>()
                                            .context("--expires-in-days must be an integer")?;
                                    }
                                    _ => anyhow::bail!(
                                        "Unknown update sign-manifest argument `{flag}`"
                                    ),
                                }
                            }
                            if artifacts.is_empty() {
                                anyhow::bail!(
                                    "update sign-manifest requires at least one --artifact <PLATFORM>=<PATH>"
                                );
                            }
                            if signing_key_files.is_empty() {
                                anyhow::bail!(
                                    "update sign-manifest requires at least one --signing-key-file"
                                );
                            }
                            UpdateCommand::SignManifest {
                                repository: repository
                                    .context("update sign-manifest requires --repository")?,
                                tag: tag.context("update sign-manifest requires --tag")?,
                                channel: channel
                                    .context("update sign-manifest requires --channel")?,
                                artifacts,
                                signing_key_files,
                                manifest_out: manifest_out
                                    .context("update sign-manifest requires --manifest-out")?,
                                signature_out: signature_out
                                    .context("update sign-manifest requires --signature-out")?,
                                sequence,
                                issued_at,
                                expires_in_days,
                            }
                        }
                        "verify-manifest" => {
                            let mut trust_keys = None;
                            let mut manifest = None;
                            let mut signature = None;
                            let mut repository = None;
                            let mut platform = None;
                            let mut channel = None;
                            let mut expected_tag = None;
                            let mut expected_version = None;
                            let mut expected_manifest_sha256 = None;
                            let mut running_version = None;
                            let mut require_newer = false;
                            let mut state_file = None;
                            let mut record_state = false;
                            let mut archive = None;
                            let mut now = None;
                            while let Some(flag) = args.next() {
                                match flag.as_str() {
                                    "--require-newer" => {
                                        require_newer = true;
                                        continue;
                                    }
                                    "--record-state" => {
                                        record_state = true;
                                        continue;
                                    }
                                    _ => {}
                                }
                                let (name, inline) = match flag.split_once('=') {
                                    Some((name, value)) => {
                                        (name.to_string(), Some(value.to_string()))
                                    }
                                    None => (flag.clone(), None),
                                };
                                let value = inline
                                    .or_else(|| args.next())
                                    .filter(|v| !v.trim().is_empty())
                                    .with_context(|| format!("Missing value for {name}"))?;
                                match name.as_str() {
                                    "--trust-keys" => trust_keys = Some(value),
                                    "--manifest" => manifest = Some(value),
                                    "--signature" => signature = Some(value),
                                    "--repository" => repository = Some(value),
                                    "--platform" => platform = Some(value),
                                    "--channel" => channel = Some(value),
                                    "--expected-tag" => expected_tag = Some(value),
                                    "--expected-version" => expected_version = Some(value),
                                    "--expected-manifest-sha256" => {
                                        expected_manifest_sha256 = Some(value)
                                    }
                                    "--running-version" => running_version = Some(value),
                                    "--state-file" => state_file = Some(value),
                                    "--archive" => archive = Some(value),
                                    "--now" => now = Some(value),
                                    _ => anyhow::bail!(
                                        "Unknown update verify-manifest argument `{flag}`"
                                    ),
                                }
                            }
                            UpdateCommand::VerifyManifest {
                                trust_keys: trust_keys
                                    .context("update verify-manifest requires --trust-keys")?,
                                manifest: manifest
                                    .context("update verify-manifest requires --manifest")?,
                                signature: signature
                                    .context("update verify-manifest requires --signature")?,
                                repository: repository
                                    .context("update verify-manifest requires --repository")?,
                                platform: platform
                                    .context("update verify-manifest requires --platform")?,
                                channel,
                                expected_tag,
                                expected_version,
                                expected_manifest_sha256,
                                running_version,
                                require_newer,
                                state_file,
                                record_state,
                                archive,
                                now,
                            }
                        }
                        _ => anyhow::bail!(
                            "Unknown update operation `{operation}`; expected `keygen`, `sign-manifest`, or `verify-manifest`"
                        ),
                    });
                    break;
                }
                _ => {}
            }
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliOptions> {
        CliOptions::from_iter(args.iter().map(|value| value.to_string()))
    }

    #[test]
    fn backup_check_names_the_restored_database() -> anyhow::Result<()> {
        let check = |database: &str, record_for: Option<&str>| BackupCheckCommand {
            database_path: database.to_string(),
            record_for: record_for.map(str::to_string),
        };
        assert_eq!(
            parse(&["backup", "check", "--database", "/srv/restore/librarian.db"])?.backup_check,
            Some(check("/srv/restore/librarian.db", None))
        );
        assert_eq!(
            parse(&["backup", "check", "--database=/tmp/x.db"])?.backup_check,
            Some(check("/tmp/x.db", None))
        );
        assert!(parse(&["backup", "check"]).is_err());
        assert!(parse(&["backup", "check", "--database", "a.db", "--now"]).is_err());
        Ok(())
    }

    #[test]
    fn recording_a_drill_is_explicit_and_names_the_instance() -> anyhow::Result<()> {
        let parsed = parse(&[
            "backup",
            "check",
            "--record-for",
            "/var/lib/librarian/librarian.db",
            "--database",
            "/srv/restore/librarian.db",
        ])?
        .backup_check
        .unwrap();
        assert_eq!(parsed.database_path, "/srv/restore/librarian.db");
        assert_eq!(
            parsed.record_for.as_deref(),
            Some("/var/lib/librarian/librarian.db")
        );
        // A bare flag, a missing value, a repeated flag and a record without a check are refused.
        for args in [
            &["backup", "check", "--database", "a.db", "--record"][..],
            &["backup", "check", "--database", "a.db", "--record-for"],
            &[
                "backup",
                "check",
                "--database",
                "a.db",
                "--record-for",
                "--database",
            ],
            &[
                "backup",
                "check",
                "--database",
                "a.db",
                "--database",
                "b.db",
            ],
            &["backup", "check", "--record-for", "live.db"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn offline_restore_requires_explicit_new_targets() {
        assert!(parse(&["backup", "restore", "--snapshot", "snapshot"]).is_err());
        assert!(
            parse(&[
                "backup",
                "restore",
                "--snapshot",
                "snapshot",
                "--database",
                "new.db"
            ])
            .is_err()
        );
        let parsed = parse(&[
            "backup",
            "restore",
            "--snapshot=snapshot",
            "--database",
            "new.db",
            "--objects",
            "new-objects",
        ])
        .unwrap();
        assert_eq!(
            parsed.backup_restore,
            Some(BackupRestoreCommand {
                snapshot_id: "snapshot".into(),
                database_path: "new.db".into(),
                object_root: "new-objects".into(),
            })
        );
        assert!(parse(&["backup", "restore", "--replace", "yes"]).is_err());
    }

    #[test]
    fn parses_offline_maintenance() -> Result<()> {
        assert_eq!(
            parse(&["backup", "create"])?.maintenance,
            Some(MaintenanceCommand::BackupCreate)
        );
        assert_eq!(
            parse(&["repair", "duplicate-torrents"])?.maintenance,
            Some(MaintenanceCommand::RepairDuplicateTorrents { apply: false })
        );
        assert_eq!(
            parse(&["repair", "duplicate-torrents", "--apply"])?.maintenance,
            Some(MaintenanceCommand::RepairDuplicateTorrents { apply: true })
        );
        assert_eq!(
            parse(&[
                "accounts",
                "recover-admin",
                "--account",
                "owner@example.test"
            ])?
            .maintenance,
            Some(MaintenanceCommand::RecoverAdmin {
                account: "owner@example.test".into()
            })
        );
        assert_eq!(
            parse(&["accounts", "recover-admin", "--account=owner"])?.maintenance,
            Some(MaintenanceCommand::RecoverAdmin {
                account: "owner".into()
            })
        );
        assert!(parse(&["accounts", "recover-admin"]).is_err());
        assert!(parse(&["accounts", "recover-admin", "--account", " "]).is_err());
        assert!(parse(&["accounts", "reset"]).is_err());
        assert!(parse(&["backup", "create", "--now"]).is_err());
        assert!(parse(&["repair", "torrents"]).is_err());
        assert!(parse(&["repair", "duplicate-torrents", "--yes"]).is_err());
        Ok(())
    }

    #[test]
    fn parses_schema_plan() -> Result<()> {
        assert_eq!(
            parse(&["schema", "plan"])?.schema_command,
            Some(SchemaCommand::Plan)
        );
        Ok(())
    }

    #[test]
    fn schema_apply_requires_plan_hash_and_backup() {
        assert!(parse(&["schema", "apply"]).is_err());
        assert!(
            parse(&["schema", "apply", "--plan-hash", "abc"]).is_err(),
            "a reviewed plan without a verified backup must not be accepted"
        );
    }

    #[test]
    fn parses_explicit_schema_apply() -> Result<()> {
        assert_eq!(
            parse(&[
                "schema",
                "apply",
                "--plan-hash=abc",
                "--backup-snapshot",
                "snapshot-id",
            ])?
            .schema_command,
            Some(SchemaCommand::Apply {
                plan_hash: "abc".to_string(),
                backup_snapshot_id: "snapshot-id".to_string(),
            })
        );
        Ok(())
    }

    #[test]
    fn credential_rotation_requires_a_verified_backup_argument() {
        assert!(parse(&["credentials", "rotate", "--new-key-file", "/secret/new.key"]).is_err());
    }

    #[test]
    fn parses_credential_plan_and_rotation() -> Result<()> {
        assert_eq!(
            parse(&["credentials", "plan", "--new-key-file=/secret/new.key"])?.credential_command,
            Some(CredentialCommand::Plan {
                new_key_file: "/secret/new.key".to_string(),
            })
        );
        assert_eq!(
            parse(&[
                "credentials",
                "rotate",
                "--new-key-file",
                "/secret/new.key",
                "--backup-snapshot",
                "snapshot-id",
            ])?
            .credential_command,
            Some(CredentialCommand::Rotate {
                new_key_file: "/secret/new.key".to_string(),
                backup_snapshot_id: "snapshot-id".to_string(),
            })
        );
        Ok(())
    }
}
