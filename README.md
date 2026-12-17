# Librarian

Librarian is a local‑first media library that downloads, organizes, and streams your movies, shows, music, and audiobooks from a single machine or NAS. It runs privately on your hardware and provides a modern web UI for browsing and playback.

## What It Does
- Manages **Movies, TV Shows, Music, and Audiobooks** in one place
- Downloads through the built-in **torrent client** and organizes media into clean folder structures
- Streams in your browser with **persistent video and music players**
- Supports **Chromecast/Google Cast** playback; DLNA devices are discovery-only
- Works offline and keeps your library **local and private**

## How It Runs
- Distributed as a **single binary** with the frontend bundled inside
- Runs in server mode on Linux, macOS, and Windows
- Linux/NAS friendly; a hardened systemd service with upgrade, rollback and smoke checks is in `deploy/` ([docs/deployment-systemd.md](docs/deployment-systemd.md))
- No nginx required

Usenet/NNTP acquisition, first-party AirPlay control, DLNA playback, automated archive extraction,
and Windows service/tray lifecycle are not currently supported.

## Getting Started (Users)
### Windows
1. Download or build the server binary
2. Run it in the supported server mode
3. Open the web UI from the configured URL

### Linux / NAS
1. Download the binary release for your platform
2. Run it directly or install it as a systemd service
3. Open the web UI from the provided URL

## For Developers
- Design and architecture: `docs/design.md`
- Contributing and domain PR workflow: [`CONTRIBUTING.md`](CONTRIBUTING.md)
- Security reporting (no credentials in issues/PRs): [`SECURITY.md`](SECURITY.md)
- Development commands: `make dev`, `make test`, `make lint`
- Releases: pushing a `v*` tag runs `.github/workflows/release.yml`. A plain tag (`v0.4.0`) is a production release: Linux and Windows binaries plus the multi-arch Docker image (about three hours). A tag with a suffix (`v0.4.0-dev.1`, `v0.4.0-rc.1`) is a test build: binaries only, published as a GitHub pre-release. Either way the tag must match the version in `backend/Cargo.toml`, ignoring the suffix.

### Organisation preview

A local administrator can preview movie and TV libraries by exact name without changing them.
Build the example under the normal build CPU limit and run it from the backend directory (the
binary is under your Cargo target directory, `target/` by default).

```sh
cd backend
cargo build --locked --example organization-preview
umask 077
target/debug/examples/organization-preview "Movies" "TV Shows" > data/organisation.html
```

Open the HTML locally to search paths or filter by library and outcome. Use `--json` before the
library names for machine-readable output. Keep the report private because it lists media paths.
The command opens `DATABASE_PATH` (default `./data/librarian.db`) read-only and starts no service.
For SMB, run it with the same credential key configuration as the server. It reads saved sign-ins
without exporting them, and only lists the share.

Only **Move** rows predict a rename or move of an existing matched video. Review subtitle paths,
conflicts, blocked, changed, missing and stale rows before turning on automatic organisation, which
stays off until you enable it per library. Filename estimates for unindexed or unmatched videos
never count as moves. Rerun after scans finish and matches are corrected. The report checks names
and occupancy, but cannot prove write permissions, predict later matches or list empty folders that
a real scan could remove. There is no apply option (`docs/design.md` Q157).

---

If you want to contribute or extend Librarian, start with the design document to understand the full intended scope and rules.
