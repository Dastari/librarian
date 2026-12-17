//! Cryptographically signed release metadata, pinned trust store, freshness, and anti-rollback
//! (issues #116 and #117).
//!
//! Trust never comes from the download channel:
//! - Verification keys are provisioned out of band in a root-owned trust store file
//!   (`LIBRARIAN_UPDATE_TRUST_KEYS_FILE`, default `/opt/librarian/trust/update-signing-keys.json`).
//! - If no valid, active verification key is provisioned, verification fails closed and no release
//!   is advertised, notified, staged, or installed.
//! - Each release publishes `librarian-release-manifest.json` and
//!   `librarian-release-manifest.json.sig`. The Ed25519 signature covers a fixed domain prefix
//!   followed by the exact raw manifest bytes, binding version, tag, repository, channel,
//!   monotonic sequence, issue/expiry timestamps, and every platform artifact's name, exact byte
//!   length, and SHA-256 digest.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Duration, Utc};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::Rng;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::github::{ARCHIVE_SIZE_CAP, platform_asset_pattern, sha256_hex, valid_repository};
use super::version::{Channel, parse_tag};

/// Release asset holding the canonical JSON release metadata.
pub const MANIFEST_ASSET: &str = "librarian-release-manifest.json";
/// Release asset holding the detached Ed25519 signature envelope over [`MANIFEST_ASSET`].
pub const MANIFEST_SIG_ASSET: &str = "librarian-release-manifest.json.sig";
/// Maximum accepted size of [`MANIFEST_ASSET`].
pub const MANIFEST_SIZE_CAP: u64 = 256 * 1024;
/// Maximum accepted size of [`MANIFEST_SIG_ASSET`].
pub const SIGNATURE_SIZE_CAP: u64 = 64 * 1024;
/// Maximum accepted size of a trust store file.
pub const TRUST_STORE_SIZE_CAP: u64 = 128 * 1024;
/// Maximum signatures carried in one envelope (supports multi-key rotation overlap).
pub const MAX_SIGNATURES: usize = 16;
/// Maximum manifest validity window from `issuedAt` to `expiresAt`.
pub const MAX_MANIFEST_LIFETIME_DAYS: i64 = 180;
/// Allowed clock skew for `issuedAt` in the future.
pub const CLOCK_SKEW_TOLERANCE_SECS: i64 = 600;
/// Domain separation prefix signed ahead of the raw manifest bytes.
pub const MANIFEST_DOMAIN_PREFIX: &[u8] = b"librarian-release-manifest-v1\n";
/// Default out-of-band path for the root-owned pinned public key trust store.
pub const DEFAULT_TRUST_KEYS_PATH: &str = "/opt/librarian/trust/update-signing-keys.json";
/// Schema version for manifest, signature envelope, trust store, and signing key files.
pub const SCHEMA_VERSION: u32 = 1;

/// Configured path to the out-of-band update signing trust store.
pub fn trust_keys_path() -> PathBuf {
    std::env::var("LIBRARIAN_UPDATE_TRUST_KEYS_FILE")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TRUST_KEYS_PATH))
}

/// Pinned verification keys provisioned outside the release download channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustStore {
    pub schema_version: u32,
    pub keys: Vec<TrustedKey>,
}

/// One pinned Ed25519 public verification key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedKey {
    pub key_id: String,
    pub algorithm: String,
    /// Base64-encoded 32-byte Ed25519 verifying key.
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<String>,
    #[serde(default)]
    pub revoked: bool,
}

/// Offline / CI-only private Ed25519 signing key file. Never committed to the repository.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SigningKeyFile {
    pub schema_version: u32,
    pub key_id: String,
    pub algorithm: String,
    /// Base64-encoded 32-byte Ed25519 seed.
    pub private_key: String,
}

impl std::fmt::Debug for SigningKeyFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKeyFile")
            .field("schema_version", &self.schema_version)
            .field("key_id", &self.key_id)
            .field("algorithm", &self.algorithm)
            .field("private_key", &"[redacted]")
            .finish()
    }
}

/// Signed release metadata covering repository, version, channel, freshness, and artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub repository: String,
    pub tag: String,
    pub version: String,
    /// `stable` or `dev`.
    pub channel: String,
    /// Strictly monotonic release sequence (anti-rollback counter).
    pub sequence: u64,
    /// RFC 3339 timestamp when the manifest was signed.
    pub issued_at: String,
    /// RFC 3339 timestamp after which the manifest must be rejected.
    pub expires_at: String,
    pub artifacts: Vec<SignedArtifact>,
}

/// One platform archive authenticated by [`ReleaseManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignedArtifact {
    /// Target platform, e.g. `linux-x86_64` or `windows-x86_64`.
    pub platform: String,
    /// Exact release asset file name (no directory separators).
    pub name: String,
    /// Exact archive length in bytes.
    pub size: u64,
    /// Exact lower-case hex SHA-256 digest of the archive bytes.
    pub sha256: String,
}

/// Detached signature envelope published as `librarian-release-manifest.json.sig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignatureEnvelope {
    pub schema_version: u32,
    /// Lower-case hex SHA-256 of the exact raw manifest bytes.
    pub manifest_sha256: String,
    pub signatures: Vec<ManifestSignature>,
}

/// One Ed25519 signature entry inside [`SignatureEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManifestSignature {
    pub key_id: String,
    pub algorithm: String,
    /// Base64-encoded 64-byte Ed25519 signature over `MANIFEST_DOMAIN_PREFIX || raw_manifest`.
    pub signature: String,
}

/// Persisted per-channel anti-rollback watermark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelWatermark {
    pub highest_version: String,
    pub highest_sequence: u64,
    pub highest_issued_at: String,
    pub last_manifest_sha256: String,
}

/// Persisted anti-rollback state scoped to one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RollbackState {
    pub repository: Option<String>,
    pub channels: BTreeMap<String, ChannelWatermark>,
}

/// Parameters required to verify a release manifest against local trust and policy.
#[derive(Debug, Clone)]
pub struct VerifyParams<'a> {
    pub repository: &'a str,
    pub platform: &'a str,
    /// If set, the manifest's channel must match this channel (`stable` rejects `dev` manifests).
    pub expected_channel: Option<Channel>,
    /// If set, the manifest's `tag` must match exactly.
    pub expected_tag: Option<&'a str>,
    /// If set, the manifest's `version` must match exactly.
    pub expected_version: Option<&'a str>,
    /// If set, the SHA-256 of the raw manifest bytes must match exactly.
    pub expected_manifest_sha256: Option<&'a str>,
    /// Running version of this server; manifests older than this are rejected as rollbacks.
    pub running_version: Option<&'a Version>,
    /// Reject manifests equal to `running_version` (true for upgrade execution, false for check).
    pub require_newer_than_running: bool,
    /// Wall-clock time for expiry and key validity checks.
    pub now: DateTime<Utc>,
}

/// Output of full cryptographic and policy verification of a release manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedManifest {
    pub manifest: ReleaseManifest,
    pub version: Version,
    pub channel: Channel,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub manifest_sha256: String,
    pub signing_key_id: String,
    pub artifact: SignedArtifact,
    pub raw_manifest: Vec<u8>,
    pub raw_signature: Vec<u8>,
}

/// Machine-readable summary emitted by `librarian update verify-manifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationSummary {
    pub repository: String,
    pub tag: String,
    pub version: String,
    pub channel: String,
    pub sequence: u64,
    pub issued_at: String,
    pub expires_at: String,
    pub manifest_sha256: String,
    pub signing_key_id: String,
    pub platform: String,
    pub artifact_name: String,
    pub artifact_size: u64,
    pub artifact_sha256: String,
    pub archive_verified: bool,
}

impl VerifiedManifest {
    pub fn summary(&self, archive_verified: bool) -> VerificationSummary {
        VerificationSummary {
            repository: self.manifest.repository.clone(),
            tag: self.manifest.tag.clone(),
            version: self.manifest.version.clone(),
            channel: self.manifest.channel.clone(),
            sequence: self.manifest.sequence,
            issued_at: self.manifest.issued_at.clone(),
            expires_at: self.manifest.expires_at.clone(),
            manifest_sha256: self.manifest_sha256.clone(),
            signing_key_id: self.signing_key_id.clone(),
            platform: self.artifact.platform.clone(),
            artifact_name: self.artifact.name.clone(),
            artifact_size: self.artifact.size,
            artifact_sha256: self.artifact.sha256.clone(),
            archive_verified,
        }
    }
}

fn valid_key_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_sha256_hex(hex_str: &str) -> bool {
    hex_str.len() == 64
        && hex_str
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_rfc3339(value: &str, field: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.trim())
        .map(|dt| dt.with_timezone(&Utc))
        .with_context(|| format!("invalid RFC 3339 timestamp for {field}"))
}

fn signing_payload(raw_manifest: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(MANIFEST_DOMAIN_PREFIX.len() + raw_manifest.len());
    payload.extend_from_slice(MANIFEST_DOMAIN_PREFIX);
    payload.extend_from_slice(raw_manifest);
    payload
}

impl TrustedKey {
    pub fn verifying_key(&self) -> Result<VerifyingKey> {
        if !valid_key_id(&self.key_id) {
            bail!("invalid trust keyId '{}'", self.key_id);
        }
        if self.algorithm != "ed25519" {
            bail!(
                "unsupported signing algorithm '{}' for key '{}'",
                self.algorithm,
                self.key_id
            );
        }
        let decoded = BASE64
            .decode(self.public_key.trim())
            .with_context(|| format!("invalid base64 publicKey for key '{}'", self.key_id))?;
        let bytes: [u8; 32] = decoded.try_into().map_err(|_| {
            anyhow!(
                "publicKey for key '{}' must be 32 raw Ed25519 bytes",
                self.key_id
            )
        })?;
        VerifyingKey::from_bytes(&bytes)
            .with_context(|| format!("invalid Ed25519 publicKey for key '{}'", self.key_id))
    }

    pub fn is_active_at(&self, now: DateTime<Utc>) -> Result<bool> {
        if self.revoked {
            return Ok(false);
        }
        if let Some(not_before) = self.not_before.as_deref() {
            let start = parse_rfc3339(not_before, "notBefore")?;
            if now < start {
                return Ok(false);
            }
        }
        if let Some(not_after) = self.not_after.as_deref() {
            let end = parse_rfc3339(not_after, "notAfter")?;
            if now >= end {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl TrustStore {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported update trust store schemaVersion {} (expected {SCHEMA_VERSION})",
                self.schema_version
            );
        }
        if self.keys.is_empty() {
            bail!("update trust store contains no verification keys");
        }
        let mut seen = HashSet::new();
        for key in &self.keys {
            key.verifying_key()?;
            if !seen.insert(key.key_id.as_str()) {
                bail!("duplicate keyId '{}' in update trust store", key.key_id);
            }
            if let Some(nb) = key.not_before.as_deref() {
                parse_rfc3339(nb, "notBefore")?;
            }
            if let Some(na) = key.not_after.as_deref() {
                parse_rfc3339(na, "notAfter")?;
            }
        }
        Ok(())
    }

    pub fn active_keys(&self, now: DateTime<Utc>) -> Result<Vec<&TrustedKey>> {
        self.validate()?;
        let mut active = Vec::new();
        for key in &self.keys {
            if key.is_active_at(now)? {
                active.push(key);
            }
        }
        if active.is_empty() {
            bail!(
                "no active, unrevoked update signing keys are valid right now; provision a current key in the trust store"
            );
        }
        Ok(active)
    }
}

/// Load and validate the out-of-band trust store from disk. Fails closed on any error.
pub fn load_trust_store(path: &Path) -> Result<TrustStore> {
    let meta = fs::metadata(path).with_context(|| {
        format!(
            "Update verification trust keys are not provisioned at {}. Provision a root-owned trust store outside the download channel (see docs/signed-updates.md).",
            path.display()
        )
    })?;
    if !meta.is_file() {
        bail!(
            "Update trust store path {} is not a regular file",
            path.display()
        );
    }
    if meta.len() == 0 || meta.len() > TRUST_STORE_SIZE_CAP {
        bail!(
            "Update trust store {} size ({} bytes) is outside allowed bounds",
            path.display(),
            meta.len()
        );
    }
    let bytes = fs::read(path)
        .with_context(|| format!("Could not read update trust store {}", path.display()))?;
    let store: TrustStore = serde_json::from_slice(&bytes)
        .with_context(|| format!("Update trust store {} is not valid JSON", path.display()))?;
    store.validate()?;
    Ok(store)
}

/// Load and validate a private signing key file (used by CI/offline release signing and tests).
pub fn load_signing_key(path: &Path) -> Result<SigningKeyFile> {
    let bytes = fs::read(path)
        .with_context(|| format!("Could not read signing key file {}", path.display()))?;
    let key: SigningKeyFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("Signing key file {} is not valid JSON", path.display()))?;
    if key.schema_version != SCHEMA_VERSION {
        bail!(
            "unsupported signing key schemaVersion {}",
            key.schema_version
        );
    }
    if !valid_key_id(&key.key_id) {
        bail!("invalid signing keyId '{}'", key.key_id);
    }
    if key.algorithm != "ed25519" {
        bail!("unsupported signing key algorithm '{}'", key.algorithm);
    }
    let _ = decode_signing_key(&key)?;
    Ok(key)
}

fn decode_signing_key(key: &SigningKeyFile) -> Result<SigningKey> {
    let decoded = BASE64
        .decode(key.private_key.trim())
        .with_context(|| format!("invalid base64 privateKey for key '{}'", key.key_id))?;
    let bytes: [u8; 32] = decoded.try_into().map_err(|_| {
        anyhow!(
            "privateKey for key '{}' must be 32 raw Ed25519 seed bytes",
            key.key_id
        )
    })?;
    Ok(SigningKey::from_bytes(&bytes))
}

/// Generate a fresh Ed25519 signing keypair (offline keygen / test fixtures).
pub fn generate_signing_keypair(
    key_id: &str,
    not_before: Option<DateTime<Utc>>,
    not_after: Option<DateTime<Utc>>,
) -> Result<(SigningKeyFile, TrustedKey)> {
    if !valid_key_id(key_id) {
        bail!("invalid keyId '{key_id}' (use 1..=64 ASCII letters, digits, '-', '_', '.')");
    }
    let mut seed = [0u8; 32];
    rand::rng().fill_bytes(&mut seed);
    let signing = SigningKey::from_bytes(&seed);
    let verifying = signing.verifying_key();
    let private = SigningKeyFile {
        schema_version: SCHEMA_VERSION,
        key_id: key_id.to_string(),
        algorithm: "ed25519".to_string(),
        private_key: BASE64.encode(seed),
    };
    let public = TrustedKey {
        key_id: key_id.to_string(),
        algorithm: "ed25519".to_string(),
        public_key: BASE64.encode(verifying.to_bytes()),
        not_before: not_before.map(|dt| dt.to_rfc3339()),
        not_after: not_after.map(|dt| dt.to_rfc3339()),
        revoked: false,
    };
    Ok((private, public))
}

/// Sign exact raw `librarian-release-manifest.json` bytes with one or more Ed25519 keys.
pub fn sign_manifest_bytes(
    raw_manifest: &[u8],
    signing_keys: &[SigningKeyFile],
) -> Result<SignatureEnvelope> {
    if signing_keys.is_empty() {
        bail!("at least one signing key is required");
    }
    if signing_keys.len() > MAX_SIGNATURES {
        bail!("too many signing keys (maximum {MAX_SIGNATURES})");
    }
    let manifest_sha256 = sha256_hex(raw_manifest);
    let payload = signing_payload(raw_manifest);
    let mut signatures = Vec::with_capacity(signing_keys.len());
    let mut seen_ids = HashSet::new();
    for key_file in signing_keys {
        if !seen_ids.insert(key_file.key_id.as_str()) {
            bail!("duplicate signing keyId '{}'", key_file.key_id);
        }
        let signing = decode_signing_key(key_file)?;
        let sig: Signature = signing.sign(&payload);
        signatures.push(ManifestSignature {
            key_id: key_file.key_id.clone(),
            algorithm: "ed25519".to_string(),
            signature: BASE64.encode(sig.to_bytes()),
        });
    }
    Ok(SignatureEnvelope {
        schema_version: SCHEMA_VERSION,
        manifest_sha256,
        signatures,
    })
}

fn validate_artifact_entry(artifact: &SignedArtifact) -> Result<()> {
    let mut parts = artifact.platform.split('-');
    let (Some(os), Some(arch), None) = (parts.next(), parts.next(), parts.next()) else {
        bail!(
            "invalid platform '{}' in release manifest",
            artifact.platform
        );
    };
    let Some(suffix) = platform_asset_pattern(os, arch) else {
        bail!(
            "unsupported platform '{}' in release manifest",
            artifact.platform
        );
    };
    if artifact.name.is_empty()
        || artifact.name.contains('/')
        || artifact.name.contains('\\')
        || artifact.name.contains("..")
        || !artifact.name.starts_with("librarian-")
        || artifact.name.starts_with("librarian-tv")
        || !artifact.name.ends_with(suffix)
    {
        bail!(
            "invalid artifact name '{}' for platform '{}'",
            artifact.name,
            artifact.platform
        );
    }
    if artifact.size == 0 || artifact.size > ARCHIVE_SIZE_CAP {
        bail!(
            "artifact '{}' size ({} bytes) is outside allowed bounds",
            artifact.name,
            artifact.size
        );
    }
    if !valid_sha256_hex(&artifact.sha256) {
        bail!(
            "artifact '{}' has an invalid SHA-256 digest in release manifest",
            artifact.name
        );
    }
    Ok(())
}

/// Verify raw manifest bytes and detached signature envelope against the pinned trust store,
/// policy parameters, freshness bounds, and persisted anti-rollback state.
pub fn verify_manifest_bytes(
    trust: &TrustStore,
    raw_manifest: &[u8],
    raw_signature: &[u8],
    params: &VerifyParams<'_>,
    rollback_state: Option<&RollbackState>,
) -> Result<VerifiedManifest> {
    if raw_manifest.is_empty() || raw_manifest.len() as u64 > MANIFEST_SIZE_CAP {
        bail!("release manifest size is outside allowed bounds");
    }
    if raw_signature.is_empty() || raw_signature.len() as u64 > SIGNATURE_SIZE_CAP {
        bail!("release signature envelope size is outside allowed bounds");
    }
    // Fail closed if the trust store has no currently active keys.
    let active_keys = trust.active_keys(params.now)?;

    let envelope: SignatureEnvelope = serde_json::from_slice(raw_signature)
        .context("release signature envelope is not valid JSON")?;
    if envelope.schema_version != SCHEMA_VERSION {
        bail!(
            "unsupported signature envelope schemaVersion {}",
            envelope.schema_version
        );
    }
    if envelope.signatures.is_empty() || envelope.signatures.len() > MAX_SIGNATURES {
        bail!("release signature envelope must contain 1..={MAX_SIGNATURES} signatures");
    }
    let manifest_sha256 = sha256_hex(raw_manifest);
    if !valid_sha256_hex(&envelope.manifest_sha256) || envelope.manifest_sha256 != manifest_sha256 {
        bail!("release signature envelope digest does not match the manifest bytes");
    }
    if let Some(expected_digest) = params.expected_manifest_sha256
        && !manifest_sha256.eq_ignore_ascii_case(expected_digest.trim())
    {
        bail!(
            "release manifest digest mismatch (expected {}, got {manifest_sha256})",
            expected_digest.trim()
        );
    }

    // Verify cryptographic signature BEFORE trusting any field inside the manifest JSON.
    let payload = signing_payload(raw_manifest);
    let mut verified_key_id: Option<String> = None;
    let mut failure_reasons: Vec<String> = Vec::new();
    for entry in &envelope.signatures {
        if entry.algorithm != "ed25519" {
            failure_reasons.push(format!(
                "key '{}' uses unsupported algorithm '{}'",
                entry.key_id, entry.algorithm
            ));
            continue;
        }
        let Some(trusted) = trust.keys.iter().find(|k| k.key_id == entry.key_id) else {
            failure_reasons.push(format!(
                "key '{}' is not in the pinned trust store",
                entry.key_id
            ));
            continue;
        };
        if !active_keys.iter().any(|k| k.key_id == trusted.key_id) {
            if trusted.revoked {
                failure_reasons.push(format!("key '{}' has been revoked", trusted.key_id));
            } else {
                failure_reasons.push(format!(
                    "key '{}' is outside its validity window",
                    trusted.key_id
                ));
            }
            continue;
        }
        let sig_bytes = match BASE64.decode(entry.signature.trim()) {
            Ok(bytes) => bytes,
            Err(_) => {
                failure_reasons.push(format!(
                    "key '{}' has malformed base64 signature",
                    entry.key_id
                ));
                continue;
            }
        };
        let Ok(sig_array): std::result::Result<[u8; 64], _> = sig_bytes.try_into() else {
            failure_reasons.push(format!("key '{}' signature is not 64 bytes", entry.key_id));
            continue;
        };
        let signature = Signature::from_bytes(&sig_array);
        let verifying_key = trusted.verifying_key()?;
        if verifying_key.verify_strict(&payload, &signature).is_ok() {
            verified_key_id = Some(trusted.key_id.clone());
            break;
        } else {
            failure_reasons.push(format!(
                "signature verification failed for key '{}'",
                trusted.key_id
            ));
        }
    }
    let signing_key_id = verified_key_id.ok_or_else(|| {
        anyhow!(
            "Release manifest signature could not be verified against pinned trust keys ({})",
            failure_reasons.join("; ")
        )
    })?;

    let manifest: ReleaseManifest = serde_json::from_slice(raw_manifest)
        .context("signed release manifest is not valid JSON")?;
    if manifest.schema_version != SCHEMA_VERSION {
        bail!(
            "unsupported release manifest schemaVersion {}",
            manifest.schema_version
        );
    }
    if !valid_repository(&manifest.repository) || manifest.repository != params.repository {
        bail!(
            "release manifest repository '{}' does not match configured repository '{}'",
            manifest.repository,
            params.repository
        );
    }
    if let Some(expected_tag) = params.expected_tag
        && manifest.tag != expected_tag
    {
        bail!(
            "release manifest tag '{}' does not match release tag '{}'",
            manifest.tag,
            expected_tag
        );
    }
    let version = parse_tag(&manifest.version).ok_or_else(|| {
        anyhow!(
            "release manifest version '{}' is not valid semver",
            manifest.version
        )
    })?;
    if manifest.version != version.to_string() {
        bail!(
            "release manifest version '{}' must be canonical semver '{}'",
            manifest.version,
            version
        );
    }
    let tag_version = parse_tag(&manifest.tag).ok_or_else(|| {
        anyhow!(
            "release manifest tag '{}' is not a version tag",
            manifest.tag
        )
    })?;
    if !manifest.tag.starts_with('v') || tag_version != version {
        bail!(
            "release manifest tag '{}' does not match manifest version '{}'",
            manifest.tag,
            manifest.version
        );
    }
    if let Some(expected_version) = params.expected_version {
        let normalized = expected_version.trim().trim_start_matches('v');
        if manifest.version != normalized {
            bail!(
                "release manifest version '{}' does not match requested version '{}'",
                manifest.version,
                normalized
            );
        }
    }
    let channel = Channel::parse(&manifest.channel).ok_or_else(|| {
        anyhow!(
            "release manifest channel '{}' is not valid",
            manifest.channel
        )
    })?;
    if manifest.channel != channel.as_str() {
        bail!(
            "release manifest channel '{}' must be lower-case '{}'",
            manifest.channel,
            channel.as_str()
        );
    }
    if channel == Channel::Stable && !version.pre.is_empty() {
        bail!(
            "release manifest marks pre-release version '{}' as stable",
            manifest.version
        );
    }
    if let Some(expected_channel) = params.expected_channel {
        match expected_channel {
            Channel::Stable if channel != Channel::Stable => {
                bail!(
                    "release manifest channel '{}' is not allowed on the stable channel",
                    manifest.channel
                );
            }
            Channel::Dev => {
                // Dev follows both dev pre-releases and stable releases.
            }
            Channel::Stable => {}
        }
    }

    // Freshness and expiry validation.
    if manifest.sequence == 0 {
        bail!("release manifest sequence must be greater than zero");
    }
    let issued_at = parse_rfc3339(&manifest.issued_at, "issuedAt")?;
    let expires_at = parse_rfc3339(&manifest.expires_at, "expiresAt")?;
    if issued_at > params.now + Duration::seconds(CLOCK_SKEW_TOLERANCE_SECS) {
        bail!(
            "release manifest issuedAt ({}) is too far in the future",
            manifest.issued_at
        );
    }
    if expires_at <= issued_at {
        bail!("release manifest expiresAt must be after issuedAt");
    }
    if expires_at - issued_at > Duration::days(MAX_MANIFEST_LIFETIME_DAYS) {
        bail!(
            "release manifest validity window exceeds the {MAX_MANIFEST_LIFETIME_DAYS}-day maximum"
        );
    }
    if params.now >= expires_at {
        bail!(
            "release manifest for {} expired at {}",
            manifest.version,
            manifest.expires_at
        );
    }

    // Anti-rollback against running version.
    if let Some(running) = params.running_version {
        if version < *running {
            bail!(
                "refusing rollback: manifest version {} is older than running version {}",
                version,
                running
            );
        }
        if params.require_newer_than_running && version <= *running {
            bail!(
                "refusing update: manifest version {} is not newer than running version {}",
                version,
                running
            );
        }
    }

    // Anti-rollback / replay protection against persisted watermark.
    if let Some(state) = rollback_state
        && state.repository.as_deref() == Some(params.repository)
    {
        let watermark_channel = params.expected_channel.unwrap_or(channel).as_str();
        if let Some(mark) = state.channels.get(watermark_channel) {
            check_against_watermark(
                mark,
                &version,
                manifest.sequence,
                issued_at,
                &manifest_sha256,
            )?;
        }
    }

    // Validate all artifacts and find the unique matching platform entry.
    if manifest.artifacts.is_empty() {
        bail!("release manifest lists no artifacts");
    }
    let mut seen_platforms = HashSet::new();
    let mut matched: Option<SignedArtifact> = None;
    for artifact in &manifest.artifacts {
        validate_artifact_entry(artifact)?;
        if !seen_platforms.insert(artifact.platform.as_str()) {
            bail!(
                "release manifest contains duplicate entries for platform '{}'",
                artifact.platform
            );
        }
        if artifact.platform == params.platform {
            matched = Some(artifact.clone());
        }
    }
    let artifact = matched.ok_or_else(|| {
        anyhow!(
            "release manifest for {} has no signed artifact for platform '{}'",
            manifest.tag,
            params.platform
        )
    })?;

    Ok(VerifiedManifest {
        manifest,
        version,
        channel,
        issued_at,
        expires_at,
        manifest_sha256,
        signing_key_id,
        artifact,
        raw_manifest: raw_manifest.to_vec(),
        raw_signature: raw_signature.to_vec(),
    })
}

fn check_against_watermark(
    mark: &ChannelWatermark,
    version: &Version,
    sequence: u64,
    issued_at: DateTime<Utc>,
    manifest_sha256: &str,
) -> Result<()> {
    let highest_version = parse_tag(&mark.highest_version).ok_or_else(|| {
        anyhow!(
            "corrupt rollback watermark version '{}'",
            mark.highest_version
        )
    })?;
    let highest_issued_at = parse_rfc3339(&mark.highest_issued_at, "highestIssuedAt")?;

    // Exact idempotent re-check of the same manifest is allowed (as long as unexpired).
    if *version == highest_version
        && sequence == mark.highest_sequence
        && manifest_sha256 == mark.last_manifest_sha256
    {
        return Ok(());
    }

    if *version < highest_version {
        bail!(
            "refusing rollback/replay: release {} is older than previously verified release {}",
            version,
            highest_version
        );
    }
    if sequence < mark.highest_sequence {
        bail!(
            "refusing replay: release {} has sequence {} below previously verified sequence {}",
            version,
            sequence,
            mark.highest_sequence
        );
    }
    if *version == highest_version
        && sequence == mark.highest_sequence
        && manifest_sha256 != mark.last_manifest_sha256
    {
        bail!(
            "refusing conflicting manifest: release {} (sequence {}) has a different digest than previously verified",
            version,
            sequence
        );
    }
    if issued_at < highest_issued_at {
        bail!(
            "refusing replay: release {} was issued ({}) earlier than previously verified release ({})",
            version,
            issued_at.to_rfc3339(),
            mark.highest_issued_at
        );
    }
    Ok(())
}

/// Check anti-rollback and advance the persisted watermark for `channel` on `state`.
pub fn advance_watermark(
    state: &mut RollbackState,
    verified: &VerifiedManifest,
    channel: Channel,
) -> Result<()> {
    if state.repository.as_deref() != Some(verified.manifest.repository.as_str()) {
        *state = RollbackState {
            repository: Some(verified.manifest.repository.clone()),
            channels: BTreeMap::new(),
        };
    }
    let key = channel.as_str().to_string();
    if let Some(mark) = state.channels.get(&key) {
        check_against_watermark(
            mark,
            &verified.version,
            verified.manifest.sequence,
            verified.issued_at,
            &verified.manifest_sha256,
        )?;
    }
    state.channels.insert(
        key,
        ChannelWatermark {
            highest_version: verified.manifest.version.clone(),
            highest_sequence: verified.manifest.sequence,
            highest_issued_at: verified.manifest.issued_at.clone(),
            last_manifest_sha256: verified.manifest_sha256.clone(),
        },
    );
    Ok(())
}

/// Load a persisted anti-rollback state file (returns empty default only when the file does not
/// exist yet; fails closed if the file exists and is unreadable or malformed).
pub fn load_rollback_state(path: &Path) -> Result<RollbackState> {
    if !path.exists() {
        return Ok(RollbackState::default());
    }
    let bytes = fs::read(path)
        .with_context(|| format!("Could not read rollback state {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("Rollback state {} is malformed", path.display()))
}

/// Atomically persist an anti-rollback state file.
pub fn save_rollback_state(path: &Path, state: &RollbackState) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(state)?;
    {
        let mut file =
            fs::File::create(&tmp).with_context(|| format!("Could not write {}", tmp.display()))?;
        file.write_all(&data)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("Could not replace {}", path.display()))?;
    Ok(())
}

/// Stream an archive file from disk and verify its exact byte length and SHA-256 digest against
/// the signed artifact record. Must be called before extraction or execution.
pub fn verify_archive_file(path: &Path, artifact: &SignedArtifact) -> Result<String> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("Could not inspect archive {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("archive {} is not a regular file", path.display());
    }
    let mut file = fs::File::open(path)
        .with_context(|| format!("Could not open archive {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > artifact.size {
            bail!(
                "archive {} exceeds signed byte length ({} bytes)",
                artifact.name,
                artifact.size
            );
        }
        hasher.update(&buf[..n]);
    }
    if total != artifact.size {
        bail!(
            "archive {} byte length mismatch (expected {}, got {total})",
            artifact.name,
            artifact.size
        );
    }
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(&artifact.sha256) {
        bail!(
            "archive {} SHA-256 mismatch (expected {}, got {actual})",
            artifact.name,
            artifact.sha256
        );
    }
    Ok(actual)
}

/// Build a canonical [`ReleaseManifest`] from local artifact files on disk (for release signing).
pub fn build_manifest_from_files(
    repository: &str,
    tag: &str,
    channel: Channel,
    sequence: u64,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    artifacts: &[(String, PathBuf)],
) -> Result<ReleaseManifest> {
    if !valid_repository(repository) {
        bail!("invalid repository '{repository}'");
    }
    if !tag.starts_with('v') {
        bail!("release tag '{tag}' must start with 'v'");
    }
    let version = parse_tag(tag).ok_or_else(|| anyhow!("invalid release tag '{tag}'"))?;
    if channel == Channel::Stable && !version.pre.is_empty() {
        bail!("pre-release tag '{tag}' cannot be signed for the stable channel");
    }
    if sequence == 0 {
        bail!("sequence must be greater than zero");
    }
    if expires_at <= issued_at {
        bail!("expiresAt must be after issuedAt");
    }
    if expires_at - issued_at > Duration::days(MAX_MANIFEST_LIFETIME_DAYS) {
        bail!("validity window exceeds {MAX_MANIFEST_LIFETIME_DAYS} days");
    }
    if artifacts.is_empty() {
        bail!("at least one artifact is required");
    }

    let mut signed_artifacts = Vec::with_capacity(artifacts.len());
    for (platform, file_path) in artifacts {
        let name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("invalid artifact filename {}", file_path.display()))?
            .to_string();
        let mut file = fs::File::open(file_path)
            .with_context(|| format!("Could not open artifact {}", file_path.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut size: u64 = 0;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            hasher.update(&buf[..n]);
        }
        let entry = SignedArtifact {
            platform: platform.clone(),
            name,
            size,
            sha256: hex::encode(hasher.finalize()),
        };
        validate_artifact_entry(&entry)?;
        signed_artifacts.push(entry);
    }

    Ok(ReleaseManifest {
        schema_version: SCHEMA_VERSION,
        repository: repository.to_string(),
        tag: tag.to_string(),
        version: version.to_string(),
        channel: channel.as_str().to_string(),
        sequence,
        issued_at: issued_at.to_rfc3339(),
        expires_at: expires_at.to_rfc3339(),
        artifacts: signed_artifacts,
    })
}

/// Write a file refusing to overwrite an existing target. Sets `0600` on Unix when `secret` is true.
pub fn write_new_file(path: &Path, bytes: &[u8], secret: bool) -> Result<()> {
    if path.exists() {
        bail!("refusing to overwrite existing file {}", path.display());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create {}", parent.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mode = if secret { 0o600 } else { 0o644 };
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .with_context(|| format!("Could not create {}", path.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = secret;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("Could not create {}", path.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-17T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn make_manifest(
        repo: &str,
        tag: &str,
        channel: &str,
        sequence: u64,
        issued: DateTime<Utc>,
        expires: DateTime<Utc>,
        archive_bytes: &[u8],
    ) -> ReleaseManifest {
        let ver = parse_tag(tag).unwrap().to_string();
        ReleaseManifest {
            schema_version: SCHEMA_VERSION,
            repository: repo.to_string(),
            tag: tag.to_string(),
            version: ver.clone(),
            channel: channel.to_string(),
            sequence,
            issued_at: issued.to_rfc3339(),
            expires_at: expires.to_rfc3339(),
            artifacts: vec![SignedArtifact {
                platform: "linux-x86_64".to_string(),
                name: format!("librarian-{ver}-linux-x86_64.tar.gz"),
                size: archive_bytes.len() as u64,
                sha256: sha256_hex(archive_bytes),
            }],
        }
    }

    fn sign(manifest: &ReleaseManifest, keys: &[SigningKeyFile]) -> (Vec<u8>, Vec<u8>) {
        let raw_manifest = serde_json::to_vec_pretty(manifest).unwrap();
        let envelope = sign_manifest_bytes(&raw_manifest, keys).unwrap();
        let raw_sig = serde_json::to_vec_pretty(&envelope).unwrap();
        (raw_manifest, raw_sig)
    }

    fn default_params<'a>(now: DateTime<Utc>, running: &'a Version) -> VerifyParams<'a> {
        VerifyParams {
            repository: "Dastari/librarian",
            platform: "linux-x86_64",
            expected_channel: Some(Channel::Stable),
            expected_tag: Some("v0.7.0"),
            expected_version: Some("0.7.0"),
            expected_manifest_sha256: None,
            running_version: Some(running),
            require_newer_than_running: false,
            now,
        }
    }

    #[test]
    fn valid_signed_manifest_and_exact_archive_bytes_verify() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let (priv_key, pub_key) = generate_signing_keypair("release-2026-q4", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };
        let archive = b"synthetic-archive-payload";
        let manifest = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(1),
            now + Duration::days(30),
            archive,
        );
        let (raw_manifest, raw_sig) = sign(&manifest, &[priv_key]);
        let verified = verify_manifest_bytes(
            &trust,
            &raw_manifest,
            &raw_sig,
            &default_params(now, &running),
            None,
        )
        .unwrap();
        assert_eq!(verified.signing_key_id, "release-2026-q4");
        assert_eq!(verified.version, Version::new(0, 7, 0));
        assert_eq!(verified.artifact.size, archive.len() as u64);

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join(&verified.artifact.name);
        fs::write(&archive_path, archive).unwrap();
        verify_archive_file(&archive_path, &verified.artifact).unwrap();

        // Tampered byte or wrong length fails before extraction.
        fs::write(&archive_path, b"synthetic-archive-payloaX").unwrap();
        let err = verify_archive_file(&archive_path, &verified.artifact).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");

        fs::write(&archive_path, b"short").unwrap();
        let err = verify_archive_file(&archive_path, &verified.artifact).unwrap_err();
        assert!(err.to_string().contains("length mismatch"), "{err}");
    }

    #[test]
    fn fails_closed_without_keys_or_with_revoked_keys() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-keys.json");
        assert!(load_trust_store(&missing).is_err());

        let (priv_key, mut pub_key) = generate_signing_keypair("k1", None, None).unwrap();
        let manifest = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload",
        );
        let (raw_manifest, raw_sig) = sign(&manifest, &[priv_key]);

        let empty_store = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![],
        };
        assert!(
            verify_manifest_bytes(
                &empty_store,
                &raw_manifest,
                &raw_sig,
                &default_params(now, &running),
                None,
            )
            .is_err()
        );

        pub_key.revoked = true;
        let revoked_store = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };
        assert!(
            verify_manifest_bytes(
                &revoked_store,
                &raw_manifest,
                &raw_sig,
                &default_params(now, &running),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_modified_metadata_fake_origins_and_wrong_keys() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let (priv_trusted, pub_trusted) = generate_signing_keypair("trusted", None, None).unwrap();
        let (priv_attacker, _) = generate_signing_keypair("trusted", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_trusted],
        };

        // Signed with an attacker's key pretending to have the same keyId.
        let manifest = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload",
        );
        let (raw_manifest, forged_sig) = sign(&manifest, &[priv_attacker]);
        assert!(
            verify_manifest_bytes(
                &trust,
                &raw_manifest,
                &forged_sig,
                &default_params(now, &running),
                None,
            )
            .is_err()
        );

        // Modified metadata after valid signing.
        let (raw_manifest, valid_sig) = sign(&manifest, std::slice::from_ref(&priv_trusted));
        let tampered = String::from_utf8(raw_manifest)
            .unwrap()
            .replace("0.7.0", "0.7.1");
        assert!(
            verify_manifest_bytes(
                &trust,
                tampered.as_bytes(),
                &valid_sig,
                &default_params(now, &running),
                None,
            )
            .is_err()
        );

        // Fake origin: manifest signed for another repo cannot verify for Dastari/librarian.
        let other_repo = make_manifest(
            "Attacker/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload",
        );
        let (raw_other, sig_other) = sign(&other_repo, &[priv_trusted]);
        let err = verify_manifest_bytes(
            &trust,
            &raw_other,
            &sig_other,
            &default_params(now, &running),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("repository"), "{err}");
    }

    #[test]
    fn rejects_expired_future_and_overlong_manifests() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let (priv_key, pub_key) = generate_signing_keypair("k1", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };

        // Expired manifest.
        let expired = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::days(31),
            now - Duration::seconds(1),
            b"payload",
        );
        let (raw, sig) = sign(&expired, std::slice::from_ref(&priv_key));
        let err = verify_manifest_bytes(&trust, &raw, &sig, &default_params(now, &running), None)
            .unwrap_err();
        assert!(err.to_string().contains("expired"), "{err}");

        // Future issuedAt beyond skew.
        let future = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now + Duration::hours(1),
            now + Duration::days(10),
            b"payload",
        );
        let (raw, sig) = sign(&future, std::slice::from_ref(&priv_key));
        assert!(
            verify_manifest_bytes(&trust, &raw, &sig, &default_params(now, &running), None)
                .is_err()
        );

        // Excessively long validity window (> 180 days).
        let long = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(1),
            now + Duration::days(365),
            b"payload",
        );
        let (raw, sig) = sign(&long, &[priv_key]);
        assert!(
            verify_manifest_bytes(&trust, &raw, &sig, &default_params(now, &running), None)
                .is_err()
        );
    }

    #[test]
    fn enforces_anti_rollback_and_replay_protection() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let (priv_key, pub_key) = generate_signing_keypair("k1", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };

        // Rollback below running version is rejected.
        let older_than_running = make_manifest(
            "Dastari/librarian",
            "v0.5.9",
            "stable",
            590,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload",
        );
        let (raw, sig) = sign(&older_than_running, std::slice::from_ref(&priv_key));
        let mut params = default_params(now, &running);
        params.expected_tag = Some("v0.5.9");
        params.expected_version = Some("0.5.9");
        assert!(verify_manifest_bytes(&trust, &raw, &sig, &params, None).is_err());

        // Accept 0.7.1 (seq 710), advance watermark.
        let v71 = make_manifest(
            "Dastari/librarian",
            "v0.7.1",
            "stable",
            710,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload-71",
        );
        let (raw71, sig71) = sign(&v71, std::slice::from_ref(&priv_key));
        let mut params71 = default_params(now, &running);
        params71.expected_tag = Some("v0.7.1");
        params71.expected_version = Some("0.7.1");
        let verified71 = verify_manifest_bytes(&trust, &raw71, &sig71, &params71, None).unwrap();
        let mut state = RollbackState::default();
        advance_watermark(&mut state, &verified71, Channel::Stable).unwrap();

        // Idempotent re-verification of the exact same manifest succeeds.
        verify_manifest_bytes(&trust, &raw71, &sig71, &params71, Some(&state)).unwrap();

        // Replay of older 0.7.0 (even unexpired & validly signed!) is rejected.
        let v70 = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(2),
            now + Duration::days(30),
            b"payload-70",
        );
        let (raw70, sig70) = sign(&v70, std::slice::from_ref(&priv_key));
        let err = verify_manifest_bytes(
            &trust,
            &raw70,
            &sig70,
            &default_params(now, &running),
            Some(&state),
        )
        .unwrap_err();
        assert!(err.to_string().contains("rollback/replay"), "{err}");

        // Higher version with a lower monotonic sequence is also rejected.
        let bad_seq = make_manifest(
            "Dastari/librarian",
            "v0.7.2",
            "stable",
            705,
            now - Duration::minutes(30),
            now + Duration::days(30),
            b"payload-72",
        );
        let (raw_bad_seq, sig_bad_seq) = sign(&bad_seq, std::slice::from_ref(&priv_key));
        let mut params72 = default_params(now, &running);
        params72.expected_tag = Some("v0.7.2");
        params72.expected_version = Some("0.7.2");
        let err =
            verify_manifest_bytes(&trust, &raw_bad_seq, &sig_bad_seq, &params72, Some(&state))
                .unwrap_err();
        assert!(err.to_string().contains("sequence"), "{err}");

        // Same version + sequence with different manifest content is rejected.
        let conflicting = make_manifest(
            "Dastari/librarian",
            "v0.7.1",
            "stable",
            710,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"different-payload",
        );
        let (raw_conf, sig_conf) = sign(&conflicting, &[priv_key]);
        let err = verify_manifest_bytes(&trust, &raw_conf, &sig_conf, &params71, Some(&state))
            .unwrap_err();
        assert!(err.to_string().contains("conflicting manifest"), "{err}");
    }

    #[test]
    fn supports_key_rotation_overlap_and_old_key_revocation() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let (priv_old, mut pub_old) = generate_signing_keypair(
            "key-2026-a",
            Some(now - Duration::days(60)),
            Some(now + Duration::days(60)),
        )
        .unwrap();
        let (priv_new, pub_new) = generate_signing_keypair(
            "key-2027-b",
            Some(now - Duration::days(1)),
            Some(now + Duration::days(365)),
        )
        .unwrap();

        let manifest = make_manifest(
            "Dastari/librarian",
            "v0.7.0",
            "stable",
            700,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload",
        );
        // Dual-signed release during rotation window.
        let (raw_dual, sig_dual) = sign(&manifest, &[priv_old.clone(), priv_new.clone()]);
        let (raw_old_only, sig_old_only) = sign(&manifest, &[priv_old]);
        let (raw_new_only, sig_new_only) = sign(&manifest, &[priv_new]);

        // Phase 1: host only trusts old key -> dual-signed verifies with old key.
        let store_old_only = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_old.clone()],
        };
        let v = verify_manifest_bytes(
            &store_old_only,
            &raw_dual,
            &sig_dual,
            &default_params(now, &running),
            None,
        )
        .unwrap();
        assert_eq!(v.signing_key_id, "key-2026-a");
        assert!(
            verify_manifest_bytes(
                &store_old_only,
                &raw_new_only,
                &sig_new_only,
                &default_params(now, &running),
                None,
            )
            .is_err()
        );

        // Phase 2: host trusts both keys -> old, dual, and new all verify.
        let store_both = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_old.clone(), pub_new.clone()],
        };
        verify_manifest_bytes(
            &store_both,
            &raw_old_only,
            &sig_old_only,
            &default_params(now, &running),
            None,
        )
        .unwrap();
        verify_manifest_bytes(
            &store_both,
            &raw_new_only,
            &sig_new_only,
            &default_params(now, &running),
            None,
        )
        .unwrap();

        // Phase 3: old key is revoked -> old-only fails, dual & new-only succeed with new key.
        pub_old.revoked = true;
        let store_rotated = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_old, pub_new],
        };
        assert!(
            verify_manifest_bytes(
                &store_rotated,
                &raw_old_only,
                &sig_old_only,
                &default_params(now, &running),
                None,
            )
            .is_err()
        );
        let v = verify_manifest_bytes(
            &store_rotated,
            &raw_dual,
            &sig_dual,
            &default_params(now, &running),
            None,
        )
        .unwrap();
        assert_eq!(v.signing_key_id, "key-2027-b");
    }

    #[test]
    fn rejects_channel_and_platform_mismatches() {
        let now = fixed_now();
        let running = Version::parse("0.6.0").unwrap();
        let (priv_key, pub_key) = generate_signing_keypair("k1", None, None).unwrap();
        let trust = TrustStore {
            schema_version: SCHEMA_VERSION,
            keys: vec![pub_key],
        };

        // Dev manifest cannot pass verification for Stable channel.
        let dev_manifest = make_manifest(
            "Dastari/librarian",
            "v0.7.0-dev.1",
            "dev",
            700,
            now - Duration::hours(1),
            now + Duration::days(30),
            b"payload",
        );
        let (raw, sig) = sign(&dev_manifest, std::slice::from_ref(&priv_key));
        let mut params = default_params(now, &running);
        params.expected_tag = Some("v0.7.0-dev.1");
        params.expected_version = Some("0.7.0-dev.1");
        assert!(verify_manifest_bytes(&trust, &raw, &sig, &params, None).is_err());

        // Same manifest passes when expected_channel is Dev.
        params.expected_channel = Some(Channel::Dev);
        verify_manifest_bytes(&trust, &raw, &sig, &params, None).unwrap();

        // Missing platform fails.
        params.platform = "windows-x86_64";
        assert!(verify_manifest_bytes(&trust, &raw, &sig, &params, None).is_err());
    }
}
