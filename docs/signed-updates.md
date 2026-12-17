# Signed Releases and Managed Systemd Updates

Issues `#116` and `#117` harden Librarian's release verification and production upgrade path so an
attacker who controls DNS, HTTP redirects, GitHub API responses, or both a release archive and its
`SHA256SUMS` file cannot advertise a fake release or execute untrusted code.

## Security Model

1. **Out-of-band trust (fail closed).**
   - Verification public keys are provisioned outside the download channel in a root-owned trust
     store (`/opt/librarian/trust/update-signing-keys.json`, configurable via
     `LIBRARIAN_UPDATE_TRUST_KEYS_FILE`).
   - If the trust store is missing, unreadable, malformed, or contains zero active unrevoked keys,
     both `librarian.service` and `librarian-updater` fail closed: no release is advertised,
     notified, staged, or installed, and `Settings › Updates` explains why.
   - No signing private keys or production trust keys are committed to this repository.
2. **Signed metadata and freshness before advertising.**
   - Every release publishes `librarian-release-manifest.json` and
     `librarian-release-manifest.json.sig`.
   - The Ed25519 signature (`verify_strict`) covers the domain-separated payload
     `librarian-release-manifest-v1\n` concatenated with the exact raw manifest bytes.
   - Signed fields: `schemaVersion`, `repository`, `tag`, `version`, `channel`, monotonic
     `sequence`, `issuedAt`, `expiresAt`, and `artifacts[]` (`platform`, `name`, exact `size`,
     exact `sha256`).
   - Unsigned, expired, future-dated, overlong (`> 180` days), wrong-repository, wrong-channel,
     wrong-platform, rolled-back, replayed, or modified metadata is rejected **before** caching or
     notifying administrators.
3. **Exact byte verification before extraction or execution.**
   - Downloaded archives are streamed and verified against both the signed byte length and the
     signed SHA-256 digest before extraction or preflight execution.
4. **No writable application executables & no unattended install.**
   - In-process self-replacement is disabled. `librarian.service` runs unprivileged
     (`User=librarian`, `ProtectSystem=strict`, `NoNewPrivileges=yes`, empty capability set) with
     `/opt/librarian` strictly root-owned and read-only. Managed mode refuses to run if the running
     executable or its directory is writable by the service user.
   - Background checks only verify and notify. Upgrades and rollbacks require explicit
     administrator approval and recent session-bound 2FA proof (`UPGRADE_SERVER` bound to
     `<version>@<manifestSha256>`, or `ROLLBACK_SERVER` bound to the installed `<previousVersion>`).
5. **Least-privilege managed systemd boundary.**
   - `librarian.service` writes verified files only to fixed filenames inside its state handoff
     folder (`/var/lib/librarian/updates/handoff/request.json`, `manifest.json`,
     `manifest.json.sig`, `archive.tar.gz`). `request.json` carries a strict allowlisted schema
     with **no shell commands, no URLs, and no file paths**.
   - `librarian-updater.path` activates `librarian-updater.service` (oneshot, `IPAddressDeny=any`,
     `IPAddressAllow=localhost`, `ProtectSystem=strict`, `/etc/librarian` strictly read-only).
   - `librarian-updater` holds an exclusive lock (`flock`), copies handoff files with `O_NOFOLLOW`
     into a `0700` root-owned temporary directory (defeating symlink and TOCTOU attacks),
     **independently reverifies** the signed manifest, pinned trust store, its own root-owned
     anti-rollback state (`/var/lib/librarian-updater/rollback-state.json`), and exact archive
     bytes via the currently installed `/opt/librarian/current/librarian update verify-manifest`,
     preflights `--version`, takes an offline backup via `librarian-backup.service`, switches
     releases atomically via `librarian-release`, restarts `librarian.service`, checks `/api/healthz`,
     and rolls back automatically if startup is unhealthy.

---

## Manifest and Trust Store Schemas

### Trust store (`/opt/librarian/trust/update-signing-keys.json`)

```json
{
  "schemaVersion": 1,
  "keys": [
    {
      "keyId": "release-2026-q4",
      "algorithm": "ed25519",
      "publicKey": "<base64 of 32-byte Ed25519 verifying key>",
      "notBefore": "2026-10-01T00:00:00Z",
      "notAfter": "2028-01-01T00:00:00Z",
      "revoked": false
    }
  ]
}
```

### Signed release manifest (`librarian-release-manifest.json`)

```json
{
  "schemaVersion": 1,
  "repository": "Dastari/librarian",
  "tag": "v0.7.0",
  "version": "0.7.0",
  "channel": "stable",
  "sequence": 1797465600,
  "issuedAt": "2026-12-17T00:00:00Z",
  "expiresAt": "2027-01-16T00:00:00Z",
  "artifacts": [
    {
      "platform": "linux-x86_64",
      "name": "librarian-0.7.0-linux-x86_64.tar.gz",
      "size": 32371327,
      "sha256": "<64 lowercase hex>"
    }
  ]
}
```

### Signature envelope (`librarian-release-manifest.json.sig`)

```json
{
  "schemaVersion": 1,
  "manifestSha256": "<64 lowercase hex of exact manifest bytes>",
  "signatures": [
    {
      "keyId": "release-2026-q4",
      "algorithm": "ed25519",
      "signature": "<base64 of 64-byte Ed25519 signature>"
    }
  ]
}
```

---

## Key Generation and Custody

Generate signing keys **offline** on an operator-controlled machine (never commit the private key):

```bash
librarian update keygen \
  --key-id release-2027-q1 \
  --private-out ./release-2027-q1.private.json \
  --public-out ./update-signing-keys.json \
  --not-before 2027-01-01T00:00:00Z \
  --not-after 2028-06-01T00:00:00Z
```

- `release-2027-q1.private.json` is created with mode `0600`. Store an encrypted offline backup in
  your password manager / HSM vault and upload its JSON contents to the GitHub Actions repository
  secret `LIBRARIAN_RELEASE_SIGNING_KEY` (restricted to protected release tags/environments).
- Record the SHA-256 fingerprint of `update-signing-keys.json` out of band:
  ```bash
  sha256sum update-signing-keys.json
  ```
- `.github/workflows/release.yml` fails closed if `LIBRARIAN_RELEASE_SIGNING_KEY` is missing so an
  unsigned release cannot be published accidentally.

---

## Provisioning a Managed Systemd Host

Run as `root` on the target host (see also [`deployment-systemd.md`](deployment-systemd.md)):

```bash
# 1. Create root-owned trust, updater state, and handoff directories
install -m 0644 deploy/tmpfiles.d/librarian.conf /etc/tmpfiles.d/librarian.conf
systemd-tmpfiles --create /etc/tmpfiles.d/librarian.conf

# 2. Provision the pinned public key trust store out of band (verify its SHA-256 first)
install -o root -g root -m 0644 ./update-signing-keys.json \
  /opt/librarian/trust/update-signing-keys.json

# 3. Install the managed updater script and systemd units
install -o root -g root -m 0755 deploy/scripts/librarian-updater /usr/local/sbin/librarian-updater
install -o root -g root -m 0644 \
  deploy/systemd/librarian-updater.service \
  deploy/systemd/librarian-updater.path \
  /etc/systemd/system/

# Optional: customize updater environment overrides (defaults work for standard installs)
install -o root -g root -m 0600 \
  deploy/systemd/librarian-updater.env.example \
  /etc/librarian/updater.env

# 4. Confirm /etc/librarian/librarian.env enables managed mode and points at the trust store:
#    LIBRARIAN_UPDATE_TRUST_KEYS_FILE=/opt/librarian/trust/update-signing-keys.json
#    LIBRARIAN_MANAGED_UPDATER=systemd
#    LIBRARIAN_UPDATE_HANDOFF_DIR=/var/lib/librarian/updates
#    LIBRARIAN_PREFIX=/opt/librarian

# 5. Reload systemd and enable the path watcher
systemctl daemon-reload
systemctl enable --now librarian-updater.path
systemctl restart librarian.service
```

Verify in **Settings › Updates**:
- **Installer** displays `Managed systemd installer`.
- **Signing trust** displays `Pinned (<keyId>)`.
- Pressing **Check now** verifies the signed release manifest before displaying it.

---

## Key Rotation and Emergency Revocation

### Planned rotation (zero downtime)

1. Generate the new keypair offline (`librarian update keygen --key-id release-2027-q3 ...`).
2. Add the new public key entry alongside the existing key in `/opt/librarian/trust/update-signing-keys.json`
   on managed hosts (both keys active simultaneously).
3. In GitHub Actions secrets:
   - Move the existing secret to `LIBRARIAN_RELEASE_SIGNING_KEY_PREVIOUS`.
   - Set the new private key JSON as `LIBRARIAN_RELEASE_SIGNING_KEY`.
4. Subsequent releases are dual-signed by both keys, so both upgraded and not-yet-rotated hosts
   verify cleanly.
5. After all hosts carry the new public key, clear `LIBRARIAN_RELEASE_SIGNING_KEY_PREVIOUS` and
   mark the old key `"revoked": true` (or remove it) in `/opt/librarian/trust/update-signing-keys.json`.

### Emergency revocation (suspected key compromise)

1. Immediately set `"revoked": true` on the compromised `keyId` in
   `/opt/librarian/trust/update-signing-keys.json` on every host (and add a freshly generated
   replacement public key). Hosts immediately reject any release signed only by the revoked key.
2. Replace `LIBRARIAN_RELEASE_SIGNING_KEY` (and clear `LIBRARIAN_RELEASE_SIGNING_KEY_PREVIOUS`)
   in GitHub Actions secrets.
3. Publish a fresh signed release with a strictly higher version and monotonic `sequence`.
4. If an attacker poisoned a host's rollback watermark, inspect
   `/var/lib/librarian-updater/rollback-state.json` (root-owned) and the `updates.state` setting
   only after verifying the host was not compromised.

---

## Recovery and Troubleshooting

- **Pre-upgrade backup failed:** `librarian-updater` never switches releases when
  `librarian-backup.service` fails and restarts the existing release. Inspect
  `journalctl -u librarian-backup -n 50`.
- **New release failed `/api/healthz`:** `librarian-release upgrade` automatically reverts
  `/opt/librarian/current` to the previous release, restarts it, checks `/api/healthz`, and writes a
  `rolled_back` status with recovery guidance. Inspect `journalctl -u librarian -n 100`.
- **Interrupted update (power loss / crash mid-run):** Run `librarian-updater reconcile` (also run
  automatically on the next activation) to remove leftover `.install-*` staging directories, ensure
  the active service is started, and publish an `interrupted` status.
- **Schema changed and old release cannot start:** Follow **Case D** in
  [`release-rollback-runbook.md`](release-rollback-runbook.md) to restore the pre-upgrade snapshot
  and verify it with `librarian backup check`.
