# Release Validation Plan and Evidence Matrix (#88)

Reproducible end-to-end validation plan, smoke harness guide, rollback reference, supported device
matrix, and release evidence log for **Dastari/librarian #88** (*Record production readiness with
end-to-end release checks*).

- **Packaging base:** `#89` (`deploy/`, `docs/deployment-systemd.md`)
- **Rollback runbook:** [`docs/release-rollback-runbook.md`](release-rollback-runbook.md)
- **Automated harness:** [`deploy/scripts/librarian-release-validate`](../deploy/scripts/librarian-release-validate)
- **Regression tests:** [`deploy/tests/test_release_validation.py`](../deploy/tests/test_release_validation.py)
  (executed automatically with `make test-deploy` / `python3 -m unittest discover -s deploy/tests -v`)

> [!IMPORTANT]
> **Current release gate status: NOT READY FOR SIGN-OFF.**
> No integrated release candidate binary and no clean Linux test host are available yet on this
> branch (stacked on `#89`). Only safe, isolated synthetic-fixture harness and unit regression tests
> have been executed. Clean-host install/upgrade/restore, isolated NAS, scheduled acquisition
> (`#108`), integrated browser playback (`#104`), and all physical hardware checks remain explicitly
> **PENDING** or **UNVERIFIED**.

---

## Mandatory safety invariants

Every validation run — synthetic fixture or clean host — must uphold these rules:

1. **Automatic organisation OFF:** Never enable per-library automatic file organisation or unattended
   duplicate resolution during release validation. Read-only organisation previews (`#101`) only.
2. **Explorer read-only:** Never move, rename, or delete media through Explorer (`#99` invariant).
3. **Isolated environments only:** Never install onto a developer workstation, never touch live
   production services, production databases, live NAS shares, real credentials, or external media
   downloads.
4. **No secrets in evidence:** Never capture `LIBRARIAN_JWT_SECRET`,
   `LIBRARIAN_SOURCE_CREDENTIAL_KEY`, `v2:` ciphertext envelopes, tokens, or passkeys in logs or
   evidence bundles. `librarian-release-validate` scans emitted evidence and fails closed on matches.
5. **Truthful status labels:** Never mark unexecuted clean-host, unintegrated, or physical-hardware
   checks as `PASS`. Use explicit statuses:
   - `PASS` — executed and verified with recorded evidence
   - `FAIL` — executed and failed
   - `PENDING_CLEAN_HOST` — requires a clean Linux host + packaged release artefact
   - `PENDING_INTEGRATION` — requires upstream PRs integrated into one candidate build
   - `UNVERIFIED_HARDWARE` — physical hardware or non-provisioned browser/device; must stay explicitly
     labelled unverified in release notes until manually tested

---

## Compatibility with release-track PRs

This harness and matrix are designed on `#89` (`origin/t3/production-service-hardening`) to slot
directly into the integrated release candidate without conflicting with sibling PRs:

| Domain | PR(s) | Integration point reused by `#88` |
| --- | --- | --- |
| Systemd hardening, release switching & smoke | `#89` | `deploy/scripts/librarian-release`, `deploy/scripts/librarian-smoke`, `deploy/systemd/*`, `make test-deploy` |
| Offline restore verification & storage safety | `#100` | `librarian backup restore`, `librarian backup check --database <staged> [--record-for <instance>]`, `LIBRARY_ROOT_EMPTY` mount-drop guard |
| Real-media browser playback acceptance | `#104` (on `#90`, `#97`) | `scripts/playback-acceptance.sh`, `web/e2e/playback-browser.mjs` -> `--playback-results <browser/results.json>` |
| Scheduled acquisition, recovery & import | `#108` (on `#95`, `#106`), `#103` | `backend/tests/acquisition_recovery_premiere.rs` (5 Torrent + NZB premiere/recovery tests) -> `--acquisition-log <log>` |
| Account hardening & Explorer read-only | `#92`, `#99` | One-time first admin setup, `librarian accounts recover-admin`, 2FA protected actions, Explorer read-only invariant |
| Scan reliability, ambiguity review & auto-org off | `#93`, `#96`, `#101` | Scan defaults off, ambiguity holds (`MATCH_AMBIGUOUS`), read-only organisation preview |
| Admin health & restore-drill surfacing | `#102` | Settings › Health displays sealed `backup.restore_verification` record from `#100` |
| Casting & DLNA playback | `#94`, `#105`, `#107`, `#109` | Physical LAN Cast & DLNA renderers tracked explicitly under `UNVERIFIED_HARDWARE` |

---

## Reproducible harness usage

### 1. Safe isolated synthetic-fixture run (runs anywhere, changes nothing on the host)

```bash
python3 -m unittest discover -s deploy/tests -v
./deploy/scripts/librarian-release-validate --mode fixture --output-dir /tmp/librarian-val-fixture
```

This creates disposable synthetic release tarballs (`v0.6.0-fixture.1`, `v0.6.0-fixture.2`, and
broken `v0.6.0-fixture.3`) + `SHA256SUMS` inside a private temporary directory, drives the real
`deploy/scripts/librarian-release` and `deploy/scripts/librarian-smoke` scripts against loopback
stand-ins, exercises `#100`-compatible `backup restore` / `backup check --record-for` contracts,
runs a real `ffmpeg` H.264/AAC HLS encode smoke check, verifies zero secret leaks, and writes
`evidence.json` + `evidence.md`.

Passing `--strict-release-gate` intentionally exits non-zero while any clean-host or integration
gate remains `PENDING_*`:

```bash
./deploy/scripts/librarian-release-validate --mode fixture --strict-release-gate
```

### 2. Clean-host packaged-release run (only when integrated candidate + clean host exist)

Run on a disposable clean Linux host (systemd 249+, `ffmpeg`/`ffprobe`, isolated disposable NAS
mount, automatic organisation OFF, Explorer read-only):

```bash
# 1. Verify artefact checksum and install per docs/deployment-systemd.md
sha256sum -c SHA256SUMS --ignore-missing
librarian-release install librarian-<V1>-linux-x86_64.tar.gz <V1> --sha256 <SHA_V1>
librarian-release activate <V1>
systemctl daemon-reload
systemctl enable --now librarian

# 2. Verify exposure score, first admin sign-in, reboot, crash recovery, SIGTERM drain
systemd-analyze security librarian
systemctl show librarian -p User -p Restart -p NRestarts
# (Create first admin via web UI, confirm automatic organisation OFF and Explorer read-only)
kill -9 "$(systemctl show librarian -p MainPID --value)" && sleep 8 && systemctl is-active librarian
systemctl stop librarian && journalctl -u librarian -n 10 --no-pager
systemctl start librarian && systemctl reboot
# (After reboot)
sudo -u librarian librarian-smoke --nas /mnt/isolated-nas/media --require-mount

# 3. Upgrade drill (V1 -> V2), offline backup verification, and rollback drill
librarian-release install librarian-<V2>-linux-x86_64.tar.gz <V2> --sha256 <SHA_V2>
librarian-release run -- schema plan
librarian-release upgrade <V2>
journalctl -u librarian-backup -n 20 --no-pager   # record SNAPSHOT_ID
librarian-release rollback
sudo -u librarian librarian-smoke --nas /mnt/isolated-nas/media --require-mount

# 4. #100 offline restore + sealed drill verification (against staging paths only)
librarian-release run -- backup restore --snapshot <SNAPSHOT_ID> \
  --database /var/lib/librarian/restore-drill/librarian.db \
  --objects /var/lib/librarian/restore-drill/storage
librarian-release run -- backup check \
  --database /var/lib/librarian/restore-drill/librarian.db \
  --record-for /var/lib/librarian/librarian.db

# 5. Collect combined evidence bundle (ingesting #104 browser results and #108 acquisition log)
./deploy/scripts/librarian-release-validate \
  --mode host --confirm-host-changes \
  --tarball librarian-<V2>-linux-x86_64.tar.gz \
  --sha256sums SHA256SUMS \
  --version <V2> \
  --nas /mnt/isolated-nas/media \
  --restore-check-db /var/lib/librarian/restore-drill/librarian.db \
  --restore-record-for /var/lib/librarian/librarian.db \
  --playback-results /tmp/playback-acceptance-<id>/browser/results.json \
  --acquisition-log /tmp/acquisition-premiere.log \
  --output-dir /tmp/librarian-release-evidence-<V2>
```

---

## Release validation evidence matrix

### A. Executed now (isolated synthetic fixtures — no host changes)

| Check ID | Area | Status | What was verified | Command / Evidence |
| --- | --- | --- | --- | --- |
| `packaging.systemd_units` | Systemd hardening (`#89`) | **PASS (Synthetic)** | Dedicated `librarian` user, empty capability bounding set, `ProtectSystem=strict`, `StateDirectory`/`CacheDirectory`, `@system-service`, `Restart=on-failure` (exit 75), `SIGTERM` drain, backup unit sandbox parity, `systemd-analyze verify`, drop-ins & env var validation | `python3 -m unittest discover -s deploy/tests -v` (`test_deploy.py` + `test_release_validation.py`) |
| `artefact.checksum_and_tarball` | Release artefact packaging | **PASS (Synthetic)** | `SHA256SUMS` parsing, digest verification, mismatch/duplicate/malformed rejection, top-level `librarian` regular-file check, path traversal & symlink rejection | `deploy/scripts/librarian-release-validate --mode fixture` |
| `lifecycle.install_activate_smoke` | Install, activate & smoke (`#89`) | **PASS (Synthetic)** | Immutable `--sha256` install, duplicate-version refusal, `activate`, `librarian-smoke` (`/api/healthz`, `/api/readyz`, non-root unit, real `ffmpeg` H.264/AAC HLS encode probed by `ffprobe`, synthetic NAS read + self-cleaning write probe) | `deploy/scripts/librarian-release-validate --mode fixture` |
| `lifecycle.upgrade_and_auto_rollback` | Upgrade & recovery (`#89`) | **PASS (Synthetic)** | Failed backup aborts before switching; healthy upgrade stops -> backs up with old binary -> switches -> starts -> verifies `/api/healthz` while preserving `librarian.env`; unhealthy candidate automatically rolls back | `deploy/scripts/librarian-release-validate --mode fixture` |
| `lifecycle.manual_rollback` | Rollback drill (`#89`) | **PASS (Synthetic)** | Explicit `librarian-release rollback` swaps `current`/`previous`, restarts, verifies `/api/healthz`; schema-incompatible rollback fails closed with restore guidance | `deploy/scripts/librarian-release-validate --mode fixture` + `test_release_validation.py` |
| `backup.offline_restore_and_check` | Offline restore & `#100` contract | **PASS (Synthetic stub)** | Offline staging restore refuses existing targets; `#100` `backup check` fails closed (`NOT READY`) without credential key, refuses `--record-for` pointing at restored file, succeeds with matching key and seals record without printing secrets | `deploy/scripts/librarian-release-validate --mode fixture` (synthetic `#100`-compatible binary stub) |
| `safety.invariants` | Release safety invariants | **PASS (Synthetic)** | Automatic organisation OFF, Explorer read-only, synthetic NAS directory unchanged after probe cleanup, zero secret patterns/literals in logs or emitted JSON/Markdown; `--mode host` refused without `--confirm-host-changes`; `--enable-auto-organisation` refused | `deploy/scripts/librarian-release-validate --mode fixture` + `test_release_validation.py` |

### B. Pending clean-host & integrated-candidate gates (required before closing `#88`)

| Check ID | `#88` Criterion | Status | Exact steps & required evidence | Blocker |
| --- | --- | --- | --- | --- |
| `host.clean_install_boot_crash_sigterm` | Build & install on clean host; verify first sign-in, upgrade, recovery, backup & restore | **PENDING_CLEAN_HOST** | Build integrated candidate (`make build` or release workflow `librarian-<ver>-linux-x86_64.tar.gz` + `SHA256SUMS`); install per `docs/deployment-systemd.md`; verify `systemd-analyze security librarian` score, 0400 runtime key and cleanup on stop, first admin sign-in (`#92`), `systemctl reboot` auto-start, `kill -9` crash recovery, `SIGTERM` graceful drain log, real `V1 -> V2` upgrade, `librarian-release rollback`, and `#100` offline `backup restore` + `backup check --record-for` reflected in `#102` Settings › Health. **Evidence:** `evidence.json`, `evidence.md`, sanitized `journalctl` excerpts, `systemd-analyze security` output, snapshot ID, Settings › Health screenshot/JSON. | Integrated candidate tarball + clean Linux systemd host |
| `nas.isolated_scan_auto_org_off` | Isolated NAS scan with automatic organisation off | **PENDING_CLEAN_HOST** | Mount an isolated disposable SMB/NFS share via `nas-mount.conf` (`RequiresMountsFor=`), run `sudo -u librarian librarian-smoke --nas <mount> --require-mount`, scan synthetic media with **automatic organisation OFF** and **Explorer read-only** (`#96`, `#99`, `#101`), confirm zero unintended renames/deletes, unmount share and confirm `LIBRARY_ROOT_EMPTY` preserves catalogue records (`#100`), remount and confirm clean recovery. **Evidence:** `librarian-smoke` output, scan report JSON/log, library before/after file list (`find`), `LIBRARY_ROOT_EMPTY` event log. | Clean host + isolated disposable NAS share + `#93`/`#96`/`#100`/`#101` integrated |
| `acquisition.scheduled_premiere_and_recovery` | Scheduled acquisition & import smoke test | **PENDING_INTEGRATION** | Run `~/.local/bin/librarian-build rust cargo test --locked --test acquisition_recovery_premiere` (`#108`) and verify clean-host synthetic premiere enrolment -> timed hunt -> download -> import -> playback with automatic organisation OFF, plus failed-release blocklist/retry and restart dedup. Ingest log via `--acquisition-log`. **Evidence:** full Cargo test summary (all 5 tests `ok`), sanitized import/playback log, zero duplicate grabs across restart. | PRs `#95`, `#103`, `#106`, `#108` integrated into candidate |
| `playback.chromium_acceptance` | Browser playback smoke test | **PENDING_INTEGRATION** | Run `./scripts/playback-acceptance.sh <leaf-build-cgroup> /tmp/playback-acceptance-<run>` (`#104`) against integrated build and smoke-play an imported title from the packaged service in Chromium. Ingest `browser/results.json` via `--playback-results`. **Evidence:** `browser/results.json` (30/30 PASS), zero leftover `ffmpeg`/`vite`/backend processes, packaged-service playback screenshot/HAR summary. | PRs `#90`, `#97`, `#104` integrated into candidate |

### C. Untested hardware & devices (explicitly UNVERIFIED)

Per `#88` acceptance criterion 3, untested hardware and browsers **must remain explicitly unverified**
until physical evidence is recorded:

| Platform / Hardware / Capability | Status | Required manual check & evidence to promote |
| --- | --- | --- |
| Hardware video transcoding — **VAAPI** (Intel/AMD), **Intel QSV**, **NVIDIA NVENC** (`media-devices.conf`, `#90`) | **UNVERIFIED_HARDWARE** | Enable `media-devices.conf` on real GPU host, run hardware transcode + software fallback drill, attach `ffmpeg` encoder log & decoded frame verification |
| Desktop **Firefox (Gecko)** & **Safari (WebKit / macOS)** (`#104`) | **UNVERIFIED_HARDWARE** | Manual playback pass (direct, remux, HLS, paused reattach, subtitle offset, unknown-duration PGS burn-in, autoplay refusal) on target browsers |
| Physical **iOS / iPadOS Safari** (`#104`) | **UNVERIFIED_HARDWARE** | Physical device native HLS, touch scrubber, fullscreen/notch safe areas, background/lock-screen resume, AirPlay |
| Physical **Android Chrome** & **Android TV WebView app** (`android-tv/`, `#104`) | **UNVERIFIED_HARDWARE** | Physical device hardware decode, D-pad remote focus/scrubbing, native volume binding |
| Physical **Google Cast LAN receiver** (`#94`, `#105`) | **UNVERIFIED_HARDWARE** | Run `--serve --lan-ip <RFC1918>` or packaged service against a confirmed awake TV; verify discovery, LOAD metadata, seek, subtitles, quality limits |
| Physical **DLNA renderer** (`#107`, `#109`) | **UNVERIFIED_HARDWARE** | Test progressive DLNA delivery, SOAP transport controls, and mixed HLS+DLNA concurrency against a physical renderer |
| **Long-form / 4K / HDR** transcodes & audible multi-track verification | **UNVERIFIED_HARDWARE** | Multi-minute real-world media soak with audible audio-track switching and cache/slot bounds observation |
| **Windows portable server** (`librarian-<ver>-windows-server-x86_64.zip`) | **UNVERIFIED_HARDWARE** | Clean Windows host extraction, `SHA256SUMS` verification, server start, first sign-in and playback |

---

## Supported devices & outstanding limitations

### Supported (subject to completing Section B on integrated candidate)
- **Server:** Linux `x86_64` single binary with embedded web UI (`web/dist`), running under hardened
  systemd (`deploy/systemd/librarian.service`, non-root `librarian` user, software `ffmpeg`/`ffprobe`).
- **Browser client (automated on synthetic fixtures in `#104`, pending integrated candidate):**
  Desktop Chromium (`1440×900`, default + strict autoplay) and Chromium touch viewport emulation
  (`390×844`, `834×1112`).

### Outstanding known limitations (must be carried into release notes)
1. **Docker image runs as root (`#89`):** `Dockerfile` / `docker-compose.dist.yml` is unchanged and
   not covered by the systemd least-privilege hardening.
2. **In-app CIFS mount action unavailable under hardened systemd (`#89`):** Because
   `CapabilityBoundingSet=` is empty, `mount -t cifs` cannot run in-process. Operators must use
   `smb://` libraries or host-managed mounts with `nas-mount.conf` (`RequiresMountsFor=`).
3. **`/api/readyz` is currently a static stub (`#89`):** `backend/src/api/health.rs` returns
   `{"ready":true,"database":true}` without probing SQLite; `librarian-release` relies on `/api/healthz`
   plus unit state (`is-active`).
4. **Schema-changing rollbacks require offline restore (`#89`, `#100`):** If a release alters the
   database schema, `librarian-release rollback` alone cannot downgrade the database; operators must
   follow Case D in [`docs/release-rollback-runbook.md`](release-rollback-runbook.md).
5. **Backup retention & object payload GC are manual (`#100`):** Snapshots are not auto-pruned and
   unused `objects/sha256/` payloads are not garbage-collected.
6. **SMB orphan-temp sweeping is not implemented (`#100`):** Automatic sweeping of stale
   `*.librarian-tmp-<uuid>` files applies to local libraries only.
7. **Untested hardware and browsers remain unverified:** All items in Section C above are explicitly
   unverified and unsupported until physical evidence is recorded.
