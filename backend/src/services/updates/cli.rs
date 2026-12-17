//! Offline CLI handler for `librarian update keygen|sign-manifest|verify-manifest`.
//! Runs without server configuration, secrets, or database access so both CI release signing
//! and the privileged systemd updater can invoke the exact same verification logic.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Utc};

use super::manifest::{
    SCHEMA_VERSION, TrustStore, VerifyParams, advance_watermark, build_manifest_from_files,
    generate_signing_keypair, load_rollback_state, load_signing_key, load_trust_store,
    save_rollback_state, sign_manifest_bytes, verify_archive_file, verify_manifest_bytes,
    write_new_file,
};
use super::version::{Channel, parse_tag};
use crate::cli::UpdateCommand;

fn parse_rfc3339(value: &str, flag: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.trim())
        .map(|dt| dt.with_timezone(&Utc))
        .with_context(|| format!("Invalid RFC 3339 timestamp for {flag}"))
}

pub fn run_update_command(command: UpdateCommand) -> Result<()> {
    match command {
        UpdateCommand::Keygen {
            key_id,
            private_out,
            public_out,
            not_before,
            not_after,
        } => {
            let not_before = not_before
                .as_deref()
                .map(|v| parse_rfc3339(v, "--not-before"))
                .transpose()?;
            let not_after = not_after
                .as_deref()
                .map(|v| parse_rfc3339(v, "--not-after"))
                .transpose()?;
            let (private, public) = generate_signing_keypair(&key_id, not_before, not_after)?;
            let trust_store = TrustStore {
                schema_version: SCHEMA_VERSION,
                keys: vec![public],
            };
            let private_bytes = serde_json::to_vec_pretty(&private)?;
            let public_bytes = serde_json::to_vec_pretty(&trust_store)?;
            write_new_file(Path::new(&private_out), &private_bytes, true)?;
            write_new_file(Path::new(&public_out), &public_bytes, false)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "keyId": key_id,
                    "privateOut": private_out,
                    "publicOut": public_out
                }))?
            );
            Ok(())
        }
        UpdateCommand::SignManifest {
            repository,
            tag,
            channel,
            artifacts,
            signing_key_files,
            manifest_out,
            signature_out,
            sequence,
            issued_at,
            expires_in_days,
        } => {
            let channel = Channel::parse(&channel)
                .ok_or_else(|| anyhow!("Invalid channel '{channel}'; expected stable or dev"))?;
            if expires_in_days <= 0 {
                bail!("--expires-in-days must be positive");
            }
            let issued_at = match issued_at.as_deref() {
                Some(raw) => parse_rfc3339(raw, "--issued-at")?,
                None => Utc::now(),
            };
            let expires_at = issued_at + Duration::days(expires_in_days);
            let sequence = sequence
                .unwrap_or_else(|| u64::try_from(issued_at.timestamp().max(1)).unwrap_or(1));
            let artifact_paths: Vec<(String, PathBuf)> = artifacts
                .into_iter()
                .map(|(platform, path)| (platform, PathBuf::from(path)))
                .collect();
            let manifest = build_manifest_from_files(
                &repository,
                &tag,
                channel,
                sequence,
                issued_at,
                expires_at,
                &artifact_paths,
            )?;
            let mut keys = Vec::with_capacity(signing_key_files.len());
            for path in &signing_key_files {
                keys.push(load_signing_key(Path::new(path))?);
            }
            let raw_manifest = serde_json::to_vec_pretty(&manifest)?;
            let envelope = sign_manifest_bytes(&raw_manifest, &keys)?;
            let raw_signature = serde_json::to_vec_pretty(&envelope)?;
            if let Some(parent) = Path::new(&manifest_out).parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            if let Some(parent) = Path::new(&signature_out).parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::write(&manifest_out, &raw_manifest)
                .with_context(|| format!("Could not write {manifest_out}"))?;
            fs::write(&signature_out, &raw_signature)
                .with_context(|| format!("Could not write {signature_out}"))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "repository": manifest.repository,
                    "tag": manifest.tag,
                    "version": manifest.version,
                    "channel": manifest.channel,
                    "sequence": manifest.sequence,
                    "manifestSha256": envelope.manifest_sha256,
                    "keyIds": envelope.signatures.iter().map(|s| s.key_id.as_str()).collect::<Vec<_>>(),
                    "expiresAt": manifest.expires_at,
                }))?
            );
            Ok(())
        }
        UpdateCommand::VerifyManifest {
            trust_keys,
            manifest,
            signature,
            repository,
            platform,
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
        } => {
            let trust = load_trust_store(Path::new(&trust_keys))?;
            let raw_manifest = fs::read(&manifest)
                .with_context(|| format!("Could not read manifest {manifest}"))?;
            let raw_signature = fs::read(&signature)
                .with_context(|| format!("Could not read signature {signature}"))?;
            let expected_channel = channel
                .as_deref()
                .map(|raw| {
                    Channel::parse(raw)
                        .ok_or_else(|| anyhow!("Invalid channel '{raw}'; expected stable or dev"))
                })
                .transpose()?;
            let running = running_version
                .as_deref()
                .map(|raw| {
                    parse_tag(raw).ok_or_else(|| anyhow!("Invalid --running-version '{raw}'"))
                })
                .transpose()?;
            let now = match now.as_deref() {
                Some(raw) => parse_rfc3339(raw, "--now")?,
                None => Utc::now(),
            };
            let mut state = match state_file.as_deref() {
                Some(path) => Some(load_rollback_state(Path::new(path))?),
                None => None,
            };
            let params = VerifyParams {
                repository: &repository,
                platform: &platform,
                expected_channel,
                expected_tag: expected_tag.as_deref(),
                expected_version: expected_version.as_deref(),
                expected_manifest_sha256: expected_manifest_sha256.as_deref(),
                running_version: running.as_ref(),
                require_newer_than_running: require_newer,
                now,
            };
            let verified = verify_manifest_bytes(
                &trust,
                &raw_manifest,
                &raw_signature,
                &params,
                state.as_ref(),
            )?;
            let archive_verified = if let Some(archive_path) = archive.as_deref() {
                verify_archive_file(Path::new(archive_path), &verified.artifact)?;
                true
            } else {
                false
            };
            if record_state {
                let state_path = state_file
                    .as_deref()
                    .context("--record-state requires --state-file")?;
                let mut current = state.take().unwrap_or_default();
                let record_channel = expected_channel.unwrap_or(verified.channel);
                advance_watermark(&mut current, &verified, record_channel)?;
                save_rollback_state(Path::new(state_path), &current)?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&verified.summary(archive_verified))?
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keygen_sign_verify_rotation_replay_and_tamper_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let priv1 = dir.path().join("k1.private.json");
        let pub1 = dir.path().join("k1.public.json");
        let priv2 = dir.path().join("k2.private.json");
        let pub2 = dir.path().join("k2.public.json");

        run_update_command(UpdateCommand::Keygen {
            key_id: "key-2026-a".into(),
            private_out: priv1.to_string_lossy().into(),
            public_out: pub1.to_string_lossy().into(),
            not_before: Some("2026-01-01T00:00:00Z".into()),
            not_after: Some("2028-01-01T00:00:00Z".into()),
        })
        .unwrap();
        // Refuses to overwrite existing key files.
        assert!(
            run_update_command(UpdateCommand::Keygen {
                key_id: "key-2026-a".into(),
                private_out: priv1.to_string_lossy().into(),
                public_out: pub1.to_string_lossy().into(),
                not_before: None,
                not_after: None,
            })
            .is_err()
        );

        run_update_command(UpdateCommand::Keygen {
            key_id: "key-2027-b".into(),
            private_out: priv2.to_string_lossy().into(),
            public_out: pub2.to_string_lossy().into(),
            not_before: Some("2026-01-01T00:00:00Z".into()),
            not_after: Some("2029-01-01T00:00:00Z".into()),
        })
        .unwrap();

        let archive = dir.path().join("librarian-0.7.0-linux-x86_64.tar.gz");
        fs::write(&archive, b"synthetic-signed-release-tarball").unwrap();
        let manifest_out = dir.path().join("librarian-release-manifest.json");
        let sig_out = dir.path().join("librarian-release-manifest.json.sig");

        // Dual-sign with k1 and k2 (rotation overlap).
        run_update_command(UpdateCommand::SignManifest {
            repository: "Dastari/librarian".into(),
            tag: "v0.7.0".into(),
            channel: "stable".into(),
            artifacts: vec![("linux-x86_64".into(), archive.to_string_lossy().into())],
            signing_key_files: vec![
                priv1.to_string_lossy().into(),
                priv2.to_string_lossy().into(),
            ],
            manifest_out: manifest_out.to_string_lossy().into(),
            signature_out: sig_out.to_string_lossy().into(),
            sequence: Some(700),
            issued_at: Some("2026-12-17T00:00:00Z".into()),
            expires_in_days: 30,
        })
        .unwrap();

        let state_file = dir.path().join("rollback-state.json");
        // Verify with k2-only trust store + archive bytes + record anti-rollback state.
        run_update_command(UpdateCommand::VerifyManifest {
            trust_keys: pub2.to_string_lossy().into(),
            manifest: manifest_out.to_string_lossy().into(),
            signature: sig_out.to_string_lossy().into(),
            repository: "Dastari/librarian".into(),
            platform: "linux-x86_64".into(),
            channel: Some("stable".into()),
            expected_tag: Some("v0.7.0".into()),
            expected_version: Some("0.7.0".into()),
            expected_manifest_sha256: None,
            running_version: Some("0.6.0".into()),
            require_newer: true,
            state_file: Some(state_file.to_string_lossy().into()),
            record_state: true,
            archive: Some(archive.to_string_lossy().into()),
            now: Some("2026-12-17T01:00:00Z".into()),
        })
        .unwrap();
        assert!(state_file.is_file());

        // Expired clock is rejected.
        assert!(
            run_update_command(UpdateCommand::VerifyManifest {
                trust_keys: pub2.to_string_lossy().into(),
                manifest: manifest_out.to_string_lossy().into(),
                signature: sig_out.to_string_lossy().into(),
                repository: "Dastari/librarian".into(),
                platform: "linux-x86_64".into(),
                channel: Some("stable".into()),
                expected_tag: None,
                expected_version: None,
                expected_manifest_sha256: None,
                running_version: Some("0.6.0".into()),
                require_newer: true,
                state_file: Some(state_file.to_string_lossy().into()),
                record_state: false,
                archive: Some(archive.to_string_lossy().into()),
                now: Some("2027-02-01T00:00:00Z".into()),
            })
            .is_err()
        );

        // Tampered archive fails before extraction.
        fs::write(&archive, b"synthetic-signed-release-tarbalX").unwrap();
        assert!(
            run_update_command(UpdateCommand::VerifyManifest {
                trust_keys: pub2.to_string_lossy().into(),
                manifest: manifest_out.to_string_lossy().into(),
                signature: sig_out.to_string_lossy().into(),
                repository: "Dastari/librarian".into(),
                platform: "linux-x86_64".into(),
                channel: Some("stable".into()),
                expected_tag: None,
                expected_version: None,
                expected_manifest_sha256: None,
                running_version: Some("0.6.0".into()),
                require_newer: true,
                state_file: Some(state_file.to_string_lossy().into()),
                record_state: false,
                archive: Some(archive.to_string_lossy().into()),
                now: Some("2026-12-17T01:00:00Z".into()),
            })
            .is_err()
        );
    }
}
