# Backup, recovery and storage safety

How to take a backup, restore it on a clean machine, and what protects media and the catalogue
when a transfer is interrupted, power is lost, a NAS goes away or a disk fills up. Issues #67,
#68 and #69; design notes in [`design.md`](design.md) Q166. Service packaging is in
[`deployment-systemd.md`](deployment-systemd.md).

## Keep the manifest signing key for restores

The service and offline commands need the same signing secret to verify a snapshot.
Set `LIBRARIAN_BACKUP_MANIFEST_KEY` to a random secret of at least 32 bytes before
creating backups. If it is absent or shorter than 32 bytes, Librarian uses
`LIBRARIAN_JWT_SECRET` or the legacy `JWT_SECRET` when sufficiently long.
Keep the signing secret in a separate secret store along with the source credential
key. The latter decrypts credentials after restore.

If you used the JWT secret for backups, preserve its old value as
`LIBRARIAN_BACKUP_MANIFEST_KEY` before rotating JWTs. Keep the original application
version and test a restore in isolation before retiring any older snapshots.

## What a backup holds, and what it does not

`librarian backup create` (or the `librarian-backup.service` unit, which stops the server first)
writes a full, verified snapshot into `BACKUP_PATH` (`/var/lib/librarian/backups` under systemd):

| Covered | Not covered |
| --- | --- |
| Every entity row: accounts and password hashes, roles, libraries and their paths, the catalogue (shows, movies, music, books, files), settings, sources and feeds, file-server and Usenet records, torrents, play history | **The credential key** (`LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE`): it is never in the database or the snapshot |
| Managed objects: artwork, avatars and other stored files (`STORAGE_PATH`), each checked against its SHA-256 | Media files in libraries and downloads (they live on your disks or NAS; back them up there) |
| Encrypted values, *as ciphertext*: source credentials, feed addresses with passkeys, file-server and Usenet passwords, two-factor secrets | `JWT_SECRET` and the rest of `/etc/librarian/librarian.env` |
| A schema identity, so a snapshot is only restored into the schema it was taken from | Caches (`CACHE_PATH`): rebuilt on demand |

The snapshot is consistent because it is taken offline. It is not encrypted as a whole; the
secrets in it are, under the credential key. Treat the backup folder as sensitive anyway (password
hashes and personal history are in it): keep it on storage only administrators can read.

## Key handling

- **Keep the key and the backups apart, and keep both.** A backup without its key restores
  everything except the encrypted sign-ins; a key without the backup protects nothing. Store a copy
  of `/etc/librarian/credentials/source-credential-key` (mode `0600`) in your password manager or
  an offline secret store, **not** next to the backups.
- **Never bundle an unprotected key.** Do not copy the key into `BACKUP_PATH`, into a tarball of
  it, or into a ticket. If backups leave the machine, encrypt the copy (for example
  `age -r <recipient>` or `gpg --encrypt`) with a key held elsewhere.
- **Rotation keeps old backups readable only with the old key.** After
  `librarian credentials rotate` (see [`source-credential-rotation.md`](source-credential-rotation.md)),
  snapshots taken earlier still need the previous key. Keep each retired key for as long as you keep
  backups made under it, labelled with the date range.
- **Nothing secret is logged.** Backup, restore and the recovery check print counts only: never a
  secret, an envelope or a key id.

## Retention

Librarian does not delete snapshots by itself. A sensible default is: the last 7 daily, 4 weekly
and the snapshot taken before each upgrade (`librarian-release upgrade` takes one; its ID is in
`journalctl -u librarian-backup`). The repository holds `snapshots/<id>/` (a manifest and the
table exports) and `objects/sha256/…` (object payloads, shared between snapshots by content). To
drop a snapshot, delete its `snapshots/<id>` folder while no backup or restore is running; the
remaining snapshots are unaffected. Payloads only it used stay in `objects/` (there is no garbage
collection of payloads yet), so never delete files under `objects/` by hand.

## Recovering on a clean machine

1. Install the service as in [`deployment-systemd.md`](deployment-systemd.md), but **do not start
   it**. Put `librarian.env` back, and the credential key at
   `/etc/librarian/credentials/source-credential-key` (`install -m 0600`).
2. Copy the backup folder to `/var/lib/librarian/backups` (owned by `librarian`).
3. Restore into **new** staging targets (existing files are refused, so a restore can never
   overwrite a live installation):

   ```bash
   librarian-release run -- backup restore --snapshot <ID> \
     --database /var/lib/librarian/restore/librarian.db \
     --objects /var/lib/librarian/restore/storage
   ```

   After restoring it prints a recovery report: accounts and administrators that can sign in,
   libraries, settings, and for each kind of encrypted value how many decrypt with the key
   configured here. `NOT READY` lines say what to fix (no key configured, a different key, damaged
   values, no administrator).
4. Fix what it reports, then check again; it exits non-zero until the restore is ready:

   ```bash
   librarian-release run -- backup check --database /var/lib/librarian/restore/librarian.db
   ```

5. Publish both targets together: move the restored database to `DATABASE_PATH` and the restored
   folder to `STORAGE_PATH` (keep any old ones aside until verified), then
   `systemctl start librarian && librarian-smoke`.
6. Mount the libraries' disks or shares at the paths the restored libraries name, then scan.

### Recording a restore drill for Settings › Health

A restore is only known to work once one has been tried. A **restore drill** restores a recent
snapshot into new staging targets beside the live installation (steps 3 and 4 above, with the
service still running), checks it, and records the outcome for the instance it is for. Recording
is opt-in: plain `backup check` never writes anything.

```bash
librarian-release run -- backup restore --snapshot <ID> \
  --database /var/lib/librarian/drill/librarian.db \
  --objects /var/lib/librarian/drill/storage
librarian-release run -- backup check \
  --database /var/lib/librarian/drill/librarian.db \
  --record-for /var/lib/librarian/librarian.db
rm -r /var/lib/librarian/drill    # the staging copy is not needed afterwards
```

- **What is recorded.** The instance's `backup.restore_verification` setting gets the time the
  check finished (this machine's clock, whole seconds, UTC), whether the restored copy was ready,
  and a counts-only summary or what was wrong. No secret, key, key id, envelope or path is stored.
- **Failures are recorded too.** A copy that is not ready, or one that could not be read at all,
  is recorded as a failed drill (and the command exits non-zero), so Settings › Health shows
  *The last restore check failed* until a later drill succeeds.
- **The intended instance only.** `--record-for` must name an existing database that is the
  `DATABASE_PATH` of the environment the command runs in (`librarian-release run --` loads the
  installed one), and must not be the restored copy. Anything else is refused before the check
  runs, and nothing is recorded.
- **Read-only checking.** The restored copy is opened read-only and the backup repository is not
  touched by `backup check`; the only write is that one setting in the instance database, through
  the generated `AppSetting` entity.
- **Sealed, so it cannot be faked.** The record is sealed (HMAC-SHA256) with a key derived from
  the instance's credential key, so the command needs `LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE`
  (installed services have it). Settings › Health counts only a record whose seal matches its own
  key: a value written by hand or through the generic settings API, an edited record, one from
  another installation, or one dated in the future is shown as untrusted, never as a verified
  restore. After rotating the credential key, run a new drill: older records no longer match.
- **Freshness.** Settings › Health treats a successful drill older than 90 days as stale. Run one
  at least quarterly, and after upgrades that change the schema.
- **If recording fails** (the instance database is locked or unwritable), the check's result is
  still printed and the command exits non-zero; run it again.

### When a restore fails

- **Incompatible version.** A snapshot from a different schema is refused before anything is
  written. Restore with the release that took it (`librarian-release activate <version>`), then
  upgrade normally.
- **Missing or corrupt payloads.** Every object is checked against its SHA-256 before the
  database is touched; a bad snapshot is refused and the staging targets stay empty.
- **Interrupted restore** (a crash, power loss, a full disk). The staging targets are marked
  in-progress and can never be reused or served. Delete `/var/lib/librarian/restore` and run the
  restore again. The live installation was never touched, so rolling back is simply not
  publishing the staging targets.
- **Missing key.** The restore completes and the report says how many values wait for a key.
  Configure the key and run `backup check`. If the key is lost, those sign-ins (sources, file
  servers, two-factor) must be entered again; everything else is intact.

## Interrupted imports, power loss and NAS outages

- **Nothing partial gets a real name.** A copy into a library goes to
  `<name>.librarian-tmp-<uuid>` beside its destination, is checked against the size the source
  reported (a share that drops mid-read, or a file still growing, fails the copy), flushed to disk,
  and only then linked or renamed into place without replacing anything. The download is never
  changed, so a retry starts from the same source.
- **Leftovers are swept.** A full scan of a local library removes `*.librarian-tmp-<uuid>` files
  over an hour old, which only an interrupted import leaves. Media files never match that name.
- **Extraction resumes cleanly.** An archive's staging folder is trusted only with a completion
  marker written after every file was synced, and each listed file must still have its recorded
  size. A folder without one (an extraction cut off by a crash) is discarded and unpacked again.
- **The catalogue survives outages.** A scan keeps every record when the storage stops answering,
  when a share's walk has errors, or when a full walk finds nothing at all in a library that has
  records: the classic case is a NAS mount that dropped and left its empty mount point behind. The
  scan raises `LIBRARY_ROOT_EMPTY` and asks to check the mount. Only a file the storage positively
  says is gone loses its record, and nothing on disk is ever deleted by reconciliation.
- **Imports retry.** An import that could not finish (storage gone, no room) is left `unmatched`
  and the retry sweep picks it up again within its retry window.

## Free-space reserves

Thresholds are in Settings › General › Storage (critical: below 5 % or 20 GB by default). On top
of the stored readings (Q146):

- **Every writer reserves first.** Extraction reserves the archive's declared size on the staging
  volume; a copy into a library on another volume (or within a share) reserves the file's size on
  the target. Reservations are per volume, so libraries, downloads and staging on one disk share a
  budget, and the check and the reservation are one atomic step, so overlapping jobs cannot both
  take the last of the room. A hard link or rename on the same volume writes nothing and reserves
  nothing.
- **The reserve stays free.** Work is admitted only while the volume keeps its critical floor
  after everything already promised (extraction staging keeps a fixed 1 GB margin, since it is
  removed after import). Work that would fit once others finish waits; work that can never fit is
  refused with the sizes involved.
- **Grabs count downloads in progress.** A release is refused when the download volume could not
  keep its reserve after the release, the bytes running downloads still have to fetch, and space
  reserved by other work there. A download folder that cannot be read refuses every grab, so a
  torrent never writes into an empty mount point on the system disk.
- **Running downloads pause, then resume.** When the download volume turns critical or cannot be
  read, active downloads are paused (their data is kept) and recorded; when it recovers, past the
  alert hysteresis, exactly those are resumed. Downloads a person paused are never touched.
- **Shares that do not report their size** are written by one job at a time.
- **Nothing is ever deleted to make room.** No reserve, pause or refusal removes media, downloads
  or staged files a job still needs.
