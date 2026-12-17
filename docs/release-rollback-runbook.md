# Release Rollback Runbook

Operational recovery procedures for a packaged Librarian systemd installation (`deploy/`, `#89`),
compatible with offline restore verification (`#100`, `docs/backup-and-recovery.md`) and explicit
schema migrations (`docs/schema-migrations.md`). Refs `Dastari/librarian#88`.

## Safety invariants

- **Never overwrite a live database or storage root in place.** `librarian backup restore` refuses
  existing targets; always restore into a brand-new staging directory, verify it with
  `backup check`, and publish database and object storage **together** only after verification passes.
- **Never delete the failed database or storage until rollback is confirmed healthy.** Move them
  aside (e.g. `*.failed-<timestamp>`) for post-mortem analysis.
- **Never log or attach secret material** (`/etc/librarian/librarian.env`,
  `/etc/librarian/credentials/source-credential-key`, JWTs, `v2:` ciphertext envelopes, or passkeys)
  in journals, tickets, or evidence artefacts.
- **Keep automatic organisation OFF and Explorer read-only** throughout rollback and verification.

## Pre-upgrade prerequisites (verify before upgrading)

Before running `librarian-release upgrade <new-version>`:

1. Confirm the current release and rollback target layout:
   ```bash
   librarian-release list
   ```
2. Confirm an off-host copy of `/etc/librarian/credentials/source-credential-key` (and any retired
   keys for older snapshots; see `docs/source-credential-rotation.md`) exists outside `BACKUP_PATH`.
3. Inspect pending schema changes (read-only) with the candidate release before committing to a
   non-additive upgrade:
   ```bash
   librarian-release run -- schema plan
   ```
4. Know where `librarian-release upgrade` records its pre-upgrade snapshot ID:
   ```bash
   journalctl -u librarian-backup -n 30 --no-pager
   ```

## Triage decision matrix

| Symptom | Root cause / scenario | Procedure |
| --- | --- | --- |
| `librarian-release upgrade` exits with `"the backup failed; nothing was switched"` | Pre-upgrade `librarian-backup.service` failed before symlinks changed | **Case A** — Restart existing release; fix backup failure before retrying |
| `librarian-release upgrade` exits with `"rolled back to <old>, which is healthy"` | New release failed `/api/healthz` within `LIBRARIAN_HEALTH_TIMEOUT`; symlinks already reverted automatically | **Case B** — Confirm health & inspect failed release journal |
| Upgrade succeeded, `/api/healthz` is up, no schema change occurred, but functional regression appears | Post-upgrade regression on compatible schema | **Case C** — Binary rollback (`librarian-release rollback`) |
| `librarian-release upgrade` or `rollback` reports old release is unhealthy after schema changed (additive or non-additive) | Database schema moved forward; old binary refuses the newer schema | **Case D** — Binary rollback + offline backup restore + `#100` `backup check` |
| `librarian backup restore` fails mid-run, reports missing/corrupt payloads, or `backup check` prints `NOT READY` | Interrupted restore, corrupt snapshot, or missing/rotated credential key | **Case E** — Clean staging / key recovery |
| Explicit `librarian schema apply --plan-hash <HASH> --backup-snapshot <ID>` failed | Non-additive migration aborted mid-apply | **Case F** — Do not restart new binary; recover with old binary + pre-upgrade snapshot |

---

## Case A: Pre-upgrade backup failed (nothing switched)

`librarian-release upgrade` stops `librarian.service` and runs `librarian-backup.service` before
touching `/opt/librarian/current`. When the backup fails, the old release is still active on disk.

```bash
librarian-release list                         # confirm current is still <old-version>
journalctl -u librarian-backup -n 50 --no-pager
systemctl start librarian
sudo -u librarian librarian-smoke
```

## Case B: Unhealthy new release (automatic rollback already completed)

`librarian-release upgrade` already stopped the failed release, pointed `current` back at
`<old-version>`, ran `systemctl reset-failed librarian.service`, started `<old-version>`, and
confirmed `/api/healthz`.

```bash
librarian-release list                         # current -> <old-version>, previous -> <bad-version>
journalctl -u librarian -n 100 --no-pager      # capture failure cause before retrying
sudo -u librarian librarian-smoke
```

## Case C: Manual rollback (no schema change)

Configuration (`/etc/librarian/librarian.env`) and state (`/var/lib/librarian`) are untouched by
`librarian-release`.

```bash
librarian-release rollback
sudo -u librarian librarian-smoke --nas <isolated-or-configured-nas-path> --require-mount
```

Confirm `/opt/librarian/current` points to the prior version and `/api/healthz` reports the expected
version string.

## Case D: Rollback with offline backup restore (schema changed)

Use this procedure whenever the failed or reverted release applied an additive or non-additive
schema change that prevents `<old-version>` from starting cleanly.

1. **Stop the service and find the pre-upgrade snapshot ID:**
   ```bash
   systemctl stop librarian
   journalctl -u librarian-backup -n 30 --no-pager
   ```
2. **Point `current` back at the release that created the snapshot** (no service start yet):
   ```bash
   librarian-release activate <old-version>
   ```
3. **Restore database and managed objects together into brand-new staging paths:**
   ```bash
   STAMP=$(date -u +%Y%m%dT%H%M%SZ)
   STAGE="/var/lib/librarian/restore-${STAMP}"
   librarian-release run -- backup restore \
     --snapshot <SNAPSHOT_ID> \
     --database "${STAGE}/librarian.db" \
     --objects "${STAGE}/storage"
   ```
4. **Run `#100` read-only recovery verification against the staged database** (exits non-zero until
   accounts, active admin, libraries, settings and encrypted secrets all verify under the installed
   credential key):
   ```bash
   librarian-release run -- backup check --database "${STAGE}/librarian.db"
   ```
   - On a binary that does not yet include `#100` (`backup check`), verify the `backup restore`
     summary and confirm `/etc/librarian/credentials/source-credential-key` matches the snapshot's
     key before publishing.
   - If `backup check` prints `NOT READY`, **do not publish**. Fix the reported condition (see Case E)
     and re-run until it exits `0`.
5. **Preserve failed state and publish the restored database and storage together:**
   ```bash
   mv /var/lib/librarian/librarian.db "/var/lib/librarian/librarian.db.failed-${STAMP}"
   mv /var/lib/librarian/storage "/var/lib/librarian/storage.failed-${STAMP}"
   mv "${STAGE}/librarian.db" /var/lib/librarian/librarian.db
   mv "${STAGE}/storage" /var/lib/librarian/storage
   chown -R librarian:librarian /var/lib/librarian/librarian.db /var/lib/librarian/storage
   ```
6. **Start the restored service and verify:**
   ```bash
   systemctl reset-failed librarian
   systemctl start librarian
   sudo -u librarian librarian-smoke --nas <nas-path> --require-mount
   ```
7. **Optionally record a sealed restore drill** (`#100`, read by `#102` Settings › Health) using a
   fresh offline staging copy (never pointing `--record-for` at the restored staging file itself):
   ```bash
   librarian-release run -- backup check \
     --database "/var/lib/librarian/restore-drill-${STAMP}/librarian.db" \
     --record-for /var/lib/librarian/librarian.db
   ```

## Case E: Interrupted restore, corrupt snapshot, or missing/rotated key

- **Interrupted restore** (power loss, crash, or disk full during `backup restore`):
  The staging directory is marked in-progress and must never be reused or published. Remove
  `${STAGE}` completely, verify free space on `/var/lib/librarian`, and run `backup restore` into a
  new staging path.
- **Incompatible schema version:**
  Restore using the exact release version that created the snapshot (`librarian-release activate <old-version>`).
  Never try to restore a snapshot across schema versions.
- **Corrupt or missing object payloads:**
  Every object payload is checked against its SHA-256 before the database is touched; select an
  earlier verified snapshot in `BACKUP_PATH/snapshots/`.
- **Missing or rotated credential key (`NOT READY` from `backup check`):**
  - If the key was missing, install `/etc/librarian/credentials/source-credential-key` (`0600`,
    `root:root`) and re-run `backup check`.
  - If the snapshot predates a `librarian credentials rotate`, temporarily install the retired key
    recorded for that snapshot's date range (`docs/source-credential-rotation.md`), verify with
    `backup check`, and rotate forward after recovery.
  - If the key is permanently lost, the database and catalogue still recover, but encrypted sign-ins
    (sources, feeds, file servers, Usenet passwords, two-factor secrets) must be re-entered after
    recovery.

## Case F: Failed explicit non-additive migration (`schema apply`)

Per `docs/schema-migrations.md`:

1. **Stop immediately — do not repeatedly start the new binary.**
2. Capture the sanitized plan error, plan hash, and journal output:
   ```bash
   journalctl -u librarian -n 100 --no-pager
   ```
3. Execute **Case D** using the pre-upgrade snapshot verified before `schema apply` and the
   previous release binary.
4. Once healthy on `<old-version>`, confirm `librarian-release run -- schema plan` reports no
   pending plan.

---

## Post-rollback verification checklist

Every rollback drill or production rollback must verify and record:

- [ ] `librarian-release list` shows the expected `<old-version> (current)`.
- [ ] `sudo -u librarian librarian-smoke` passes (health `/api/healthz` version matches `<old-version>`,
      `/api/readyz` ready, unit enabled/active/non-root/`Restart=on-failure`, HLS transcode check, NAS
      mounts readable).
- [ ] Admin sign-in succeeds and Settings › Health (`#102`, once integrated) reflects the expected
      service state and restore verification status.
- [ ] Library catalogue counts match pre-upgrade state; encrypted source/server credentials decrypt
      without re-entry (verified by `#100` `backup check`).
- [ ] **Automatic organisation** remains **OFF** on all libraries unless explicitly opted in.
- [ ] **Explorer** remains **read-only** (no file move, rename or delete actions present or executed).
- [ ] No stray `*.librarian-tmp-*` or partial restore staging directories remain active.
- [ ] Evidence bundle captured without secrets (redacted command outputs, snapshot ID, timestamps,
      pass/fail status).
