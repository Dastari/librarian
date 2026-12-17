# Production service (systemd)

A repeatable way to run Librarian on a Linux host as a least-privilege systemd service, independent
of any development session. Everything referred to here is in `deploy/`:

| file | installs to | what it is |
| --- | --- | --- |
| `deploy/systemd/librarian.service` | `/etc/systemd/system/` | the hardened service unit |
| `deploy/systemd/librarian-backup.service` | `/etc/systemd/system/` | offline `librarian backup create`, same sandbox |
| `deploy/systemd/librarian-updater.service` | `/etc/systemd/system/` | least-privilege managed updater (oneshot, loopback-only) |
| `deploy/systemd/librarian-updater.path` | `/etc/systemd/system/` | activates `librarian-updater.service` on admin-approved handoff |
| `deploy/systemd/librarian.env.example` | `/etc/librarian/librarian.env` | settings and the JWT secret |
| `deploy/systemd/librarian-updater.env.example` | `/etc/librarian/updater.env` | optional root-owned updater overrides |
| `deploy/systemd/librarian.service.d.examples/*.conf` | `/etc/systemd/system/librarian.service.d/` | per-host grants: media paths, NAS mounts, GPU |
| `deploy/sysusers.d/librarian.conf` | `/etc/sysusers.d/` | the `librarian` system user |
| `deploy/tmpfiles.d/librarian.conf` | `/etc/tmpfiles.d/` | root-owned config, trust store, updater state, and release directories |
| `deploy/scripts/librarian-release` | `/usr/local/sbin/` | install, upgrade, roll back, run maintenance commands |
| `deploy/scripts/librarian-updater` | `/usr/local/sbin/` | privileged handoff verifier and managed update orchestrator |
| `deploy/scripts/librarian-smoke` | `/usr/local/sbin/` | read-only health, transcode and NAS checks |

The Docker image (`Dockerfile`, `docker-compose.dist.yml`) is a separate route and is not covered here.

## What the unit allows

- **Identity.** A dedicated system user `librarian` with no login shell. No capabilities
  (`CapabilityBoundingSet=` empty), `NoNewPrivileges`, no setuid/setgid, no new namespaces.
- **Writable directories.** Only `/var/lib/librarian` (`StateDirectory`: database, sessions,
  storage, downloads, backups) and `/var/cache/librarian` (`CacheDirectory`). The rest of the
  filesystem is read-only (`ProtectSystem=strict`), `/home` is hidden, `/tmp` is private and no
  device nodes are visible (`PrivateDevices`). Anything else is granted per host with a drop-in.
- **Kernel and system calls.** Kernel tunables, modules, logs, clock, hostname and cgroups are
  protected; system calls are limited to `@system-service`; sockets to IPv4, IPv6, Unix and netlink.
- **Secrets.** `/etc/librarian/librarian.env` and `/etc/librarian/credentials/` are `root:root`
  and read by systemd, never by the service user directly. The source credential key reaches the
  process through `LoadCredential`. Some hosts report mode 0440 for ACL-backed credentials.
  Each unit and offline command copies the key into its own 0700 runtime directory under
  `/run` with mode 0400. `LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE` points there. Systemd removes
  the directory when the unit stops.
- **Binary and managed updates.** `/opt/librarian/releases/<version>/librarian` and
  `/opt/librarian/trust/update-signing-keys.json` are root-owned, so `librarian.service` can never
  modify its own executable or trust keys. In-app updates from Settings › Updates require pinned
  Ed25519 trust keys, explicit administrator approval with recent 2FA, and handoff to the separate
  `librarian-updater.service` unit (see [`signed-updates.md`](signed-updates.md)). Manual CLI
  upgrades continue to use `librarian-release`.

### Behaviour

| event | what happens |
| --- | --- |
| boot | `WantedBy=multi-user.target`, after `network-online.target` and any `RequiresMountsFor=` mount |
| crash, signal, non-zero exit | restarted after 5 s (`Restart=on-failure`); five failures in ten minutes stop the loop so it stays visible in `systemctl status` |
| exit 75 | the server's "start me again" code after a self-upgrade (`LIBRARIAN_UPGRADE_RESTART=exit`); restarted like any failure |
| `systemctl stop` | SIGTERM to the server, which drains HTTP requests and stops its workers; anything left (ffmpeg children) is killed after 90 s |
| clean exit | not restarted |
| NAS mount disappears | with the `nas-mount.conf` drop-in, the service is stopped rather than scanning an empty folder |

## First install

Run as root on the target host.

```bash
# Identity and directories
install -m 0644 deploy/sysusers.d/librarian.conf /etc/sysusers.d/librarian.conf
install -m 0644 deploy/tmpfiles.d/librarian.conf /etc/tmpfiles.d/librarian.conf
systemd-sysusers && systemd-tmpfiles --create /etc/tmpfiles.d/librarian.conf

# Configuration (kept across every upgrade and rollback)
install -m 0600 deploy/systemd/librarian.env.example /etc/librarian/librarian.env
sed -i "s/^LIBRARIAN_JWT_SECRET=.*/LIBRARIAN_JWT_SECRET=$(openssl rand -hex 32)/" /etc/librarian/librarian.env
(umask 077; openssl rand -base64 32 > /etc/librarian/credentials/source-credential-key)

# Units and tools
install -m 0644 deploy/systemd/librarian.service deploy/systemd/librarian-backup.service /etc/systemd/system/
install -m 0755 deploy/scripts/librarian-release deploy/scripts/librarian-smoke /usr/local/sbin/

# Media and NAS grants for this host (edit the paths first)
mkdir -p /etc/systemd/system/librarian.service.d
cp deploy/systemd/librarian.service.d.examples/media-paths.conf /etc/systemd/system/librarian.service.d/

# The release
librarian-release install librarian-X.Y.Z-linux-x86_64.tar.gz X.Y.Z --sha256 <digest from the release page>
librarian-release activate X.Y.Z
systemctl daemon-reload
systemctl enable --now librarian
librarian-smoke --nas /srv/media/tv
```

Install `ffmpeg` (with `ffprobe`) from the distribution. `systemd-analyze security librarian` shows
the resulting exposure score.

### Moving an existing install

Stop the old process, copy its database and the `session`, `storage` and `backups` folders into
`/var/lib/librarian` (or point the paths in `librarian.env` at them and grant them in a drop-in),
then `chown -R librarian:librarian` what you copied. Library folders keep their paths; grant them
with `media-paths.conf`.

## Media, NAS and devices

**Local media.** `media-paths.conf`: `ReadWritePaths=` for libraries Librarian imports into,
renames in or deletes from, `ReadOnlyPaths=` for play-only folders. The `librarian` user also needs
ordinary Unix permission there (owner, group membership or ACL).

**NAS.** The unit has no capabilities, so the in-app "mount a network share" action (which runs
`mount -t cifs`) cannot work under it. Use one of:

- an `smb://` library, which Librarian reads in-process without any OS mount; or
- a host mount (fstab or a `.mount`/`.automount` unit) plus `nas-mount.conf`, which orders the
  service after the mount with `RequiresMountsFor=` and grants the path. Mount with
  `uid=librarian,gid=librarian` (CIFS) or matching NFS ownership.

**GPU devices (optional).** `media-devices.conf` lifts `PrivateDevices` for DRM render nodes only
(`DeviceAllow=char-drm rw`, `DevicePolicy=closed`) and adds the `render`/`video` groups. Librarian's
built-in transcode profiles use software encoders, so this only matters for a hardware-enabled
`FFMPEG_PATH`.

After changing a drop-in: `systemctl daemon-reload && systemctl restart librarian`.

## Upgrade

```bash
librarian-release install librarian-X.Y.Z-linux-x86_64.tar.gz X.Y.Z --sha256 <digest>
librarian-release run -- schema plan     # optional: what the new schema needs (read-only)
librarian-release upgrade X.Y.Z
```

`upgrade`:

1. stops `librarian.service` and runs `librarian-backup.service` with the **current** binary
   (`librarian backup create`, a full verified snapshot in `BACKUP_PATH`); if the backup fails,
   nothing is switched;
2. points `current` at the new release (`previous` at the old one) with an atomic rename;
3. starts the service and waits up to `LIBRARIAN_HEALTH_TIMEOUT` seconds (default 120) for the unit
   to be active and `/api/healthz` to report healthy;
4. if it does not become healthy, switches back to the old release, restarts it and exits non-zero.

Additive schema changes apply automatically on the first start. A non-additive change stops the new
release at startup (so step 4 switches back) and needs the explicit, backup-gated workflow in
[`schema-migrations.md`](schema-migrations.md): stop the service, take or reuse the backup, then
`librarian-release activate X.Y.Z` and
`librarian-release run -- schema apply --plan-hash <HASH> --backup-snapshot <ID>` before starting.

The backup step reads the snapshot ID from the journal:
`journalctl -u librarian-backup -n 20`.

## Rollback

```bash
librarian-release rollback
```

swaps `current` and `previous`, restarts and health-checks. Configuration and data stay where they are.

If the newer release changed the database schema (even additively), the older binary may refuse
to start against it. Then restore the backup taken before the upgrade:

```bash
systemctl stop librarian
librarian-release run -- backup restore --snapshot <ID> \
  --database /var/lib/librarian/restore/librarian.db --objects /var/lib/librarian/restore/storage
# swap the restored database and storage into place (keep the old ones until verified), then
systemctl start librarian && librarian-smoke
```

Before swapping, `librarian-release run -- backup check --database /var/lib/librarian/restore/librarian.db`
confirms accounts, libraries and that the encrypted sign-ins decrypt with the installed key. The full
recovery procedure (clean machine, key handling, retention, failed restores) is in
[`backup-and-recovery.md`](backup-and-recovery.md).

`librarian-release list` shows installed releases; delete old release directories by hand once
they are no longer needed as a rollback target.

## Smoke checks

`librarian-smoke` changes nothing unless `--nas-write-probe` is passed. Run it as the service user
to check that user's access:

```bash
sudo -u librarian librarian-smoke --nas /mnt/nas/media --require-mount --nas-write-probe
```

| check | passes when |
| --- | --- |
| health | `/api/healthz` reports `healthy` and `/api/readyz` reports `ready` |
| unit | enabled at boot, active, not running as root, `Restart=` on-failure or always; prints the restart count |
| transcode | `ffmpeg` encodes two seconds of generated video and audio to H.264/AAC HLS and `ffprobe` reads it back |
| nas | each path is a directory on its own mount (`--require-mount`), can be listed, and (with `--nas-write-probe`) a file can be created and removed |

Use `--no-unit` off systemd, `--no-transcode` to skip ffmpeg, `--url` for another address.

## Verifying a host by hand

These exercise the behaviour the unit promises; run them in a maintenance window.

```bash
systemctl show librarian -p User -p Restart -p NRestarts   # identity and recovery
kill -9 "$(systemctl show librarian -p MainPID --value)"; sleep 8; systemctl is-active librarian  # recovered
systemctl stop librarian; journalctl -u librarian -n 5      # "Received SIGTERM, shutting down gracefully"
systemctl start librarian; systemctl reboot                  # then librarian-smoke after boot
```

## Tests

`python3 -m unittest discover -s deploy/tests -v` (also `make test-deploy`) checks the unit and
drop-ins (identity, privileges, writable paths, restart and stop behaviour, backup-unit parity,
`systemd-analyze verify` where available), that every setting in the example environment is one
the server reads, and drives `librarian-release` and `librarian-smoke` against stand-ins for
systemd and the binary in temporary directories. Nothing is installed and no host setting changes.
