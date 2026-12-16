# Isolated real-media playback acceptance

`scripts/playback-acceptance.sh` compiles the real acceptance fixture, starts its
disposable backend, builds the copied production UI under the CPU quota, serves
it with Vite preview on `127.0.0.1:3003`, runs the Chromium
acceptance script, then shuts down its own processes. `--serve` holds the fixture
and UI for manual inspection instead of running the browser checks. Only the
explicit combination `--serve --lan-ip <assigned-RFC1918-IPv4>` exposes this
disposable fixture on the physical LAN and registers the real Cast service.
Default invocations remain loopback-only, with no Cast service or discovery.

Run only after the parent releases the compilation/browser lane. Physical
devices require their own checks regardless of a Chromium run's result.

## Prerequisites and exclusive lane

- Linux with cgroup v2, Python 3.9+, Bash, Cargo, Node, FFmpeg and FFprobe.
  FFmpeg needs the fixture's `libx264`, AAC, MPEG-4 and `libmp3lame` encoders.
- Existing locked/offline Rust dependency caches and installed `web/node_modules`
  with Vite. Automated runs also need Playwright and a compatible Chromium browser
  already provisioned; manual `--serve` runs do not require a browser.
  The launcher never installs dependencies or downloads a browser. It preserves
  `PLAYWRIGHT_BROWSERS_PATH` for an existing nondefault browser installation.
- A parent-provisioned, writable **leaf** build cgroup with a finite `cpu.max`.
  The launcher does not create, configure or delete cgroups. Its aggregate quota
  must be at most 80% of available CPUs, including compiler/linker descendants.
  Four available CPUs permit `320000 100000`; a smaller quota is also accepted.
  Availability is bounded by process affinity, the build group's effective
  cpuset and visible ancestor CPU quotas of both the launcher and build group.
  The launcher itself must start outside the build group.
- Exclusive use of that cgroup for the whole run, including the manual hold.
  The launcher takes a nonblocking advisory lock on the cgroup directory inode
  and rejects a populated group, including descendants, before compiling. This
  coordinates other copies of this launcher. Other build tools must honor the
  same lock or be kept out of the lane by the parent: a cgroup is not itself a
  scheduler, and an uncooperative concurrent writer cannot be excluded by this
  script. It never waits for or stops another compiler. Do not run another build
  against its Cargo target directory concurrently either. Keep backend and web
  source unchanged during compilation/snapshotting so a run represents one set
  of inputs.
- A free TCP port 3003 and an absolute **nonexistent** run-directory path whose
  parent exists. Every invocation needs a new path; even a failed run is retained.
  Do not use a live media/data directory. The run contains test credentials and
  is created private to the invoking user.
- LAN mode additionally requires iproute2's `ip` command. It inspects the local
  interface address list without DNS, discovery or a network connection. The
  supplied IPv4 literal must belong to `10/8`, `172.16/12` or `192.168/16` and be
  assigned to an UP interface on this machine. Public, wildcard, loopback,
  link-local, hostname, IPv6, CIDR, port-suffixed and foreign-host values fail
  before compilation. A successful bind alone is not proof of assignment when
  `ip_nonlocal_bind` is enabled, so the backend also checks its interface list.

## Invocation

Run from the parent shell with the same exported test-profile/build settings
that produced the existing dependency artifacts. For example, if the parent
used `CARGO_PROFILE_TEST_DEBUG=0`, `CARGO_PROFILE_TEST_CODEGEN_UNITS=256` and
`CARGO_INCREMENTAL=0`, keep those exact values exported. These are examples,
not settings imposed by the launcher. It inherits the parent's build environment,
including `CARGO_PROFILE_TEST_*`, `CARGO_TARGET_DIR`, allocator and ordinary
compiler settings; it forces only `SQLX_OFFLINE=true`. Review custom compiler
wrappers before use. Known schema-export/rehearsal wrappers or flags are refused.

```bash
# Substitute the EXISTING idle group assigned by the parent; this does not create it.
./scripts/playback-acceptance.sh /sys/fs/cgroup/librarian-builds /tmp/playback-acceptance-001

# A separate invocation always gets a new directory.
./scripts/playback-acceptance.sh /sys/fs/cgroup/librarian-builds /tmp/playback-acceptance-002 --serve

# Opt-in physical LAN serving; 10.0.1.203 is the user-confirmed VM address.
# The launcher still verifies that it is actually assigned at invocation time.
./scripts/playback-acceptance.sh /sys/fs/cgroup/librarian-builds /tmp/playback-acceptance-003 --serve --lan-ip 10.0.1.203
```

`--lan-ip` requires `--serve`. It never launches the automated browser, discovers
receivers or loads a clip onto a TV. An inherited `LIBRARIAN_PLAYBACK_LAN_IP`
does not enable LAN mode in the launcher; only the explicit flag does.

Optional `--build-timeout SECONDS`, `--ready-timeout SECONDS` and
`--browser-timeout SECONDS` default to 7200, 300 and 900. The readiness timeout
applies separately to fixture generation and Vite startup. Manual hold ends on
Ctrl-C, a `stop` marker or the fixture's own two-hour limit after readiness. From
another shell, `touch /tmp/playback-acceptance-002/stop` requests normal shutdown.
Read login credentials from that run's `ready.json`; do not publish that file.
LAN runs generate a new random password rather than exposing the known loopback
test password.
Ctrl-C returns 130 even when cleanup succeeds.

## Exact execution contract

The build runs from `backend/` inside the supplied cgroup:

```text
cargo test --locked --offline --no-default-features --features sqlite \
  --test playback_acceptance --no-run --message-format=json-render-diagnostics -j 1
```

This builds the normal SQLite runtime without `schema-export-only`. There is no
schema-export command. Serial Cargo jobs help memory use; the cgroup's aggregate
quota is the CPU limit. Cargo JSON is retained and parsed for exactly one
`playback_acceptance` test artifact from `backend/Cargo.toml`, with the SQLite
feature and a successful build-finished event. The executable is copied to the
run directory, avoiding filename guesses and later target-directory replacement.

The launcher executes that binary directly, **outside** the build cgroup:

```text
playback_acceptance --exact real_media_fixture_and_stream_contract --nocapture --test-threads=1
```

`LIBRARIAN_PLAYBACK_ACCEPTANCE_DIR` points to the exclusively reserved run directory.
`TMPDIR` points inside the run. The current `TestApp` creates its own ephemeral
SQLite database, media, cache, storage and signing/encryption state there; it does
not load production configuration or start the torrent/acquisition workers. All
fixture catalogue writes use generated GraphQL operations. No live database is
copied, queried, migrated or modified by this launcher, and it issues no raw SQL.

Only in LAN mode does the launcher set `LIBRARIAN_PLAYBACK_LAN_IP`. Only
`backend/tests/playback_acceptance.rs` reads that variable and supplies explicit
`TestAppOptions { bind_ip: Some(ip), with_cast: true, ... }`. The shared harness
does not read it: its defaults remain `bind_ip: None`, `with_cast: false`.
The LAN listener binds exactly that assigned private address on port zero and
keeps the resulting ephemeral port reserved throughout startup. Config's host,
origin, advertised media URL and CastService's media base URL all use
`http://<LAN-IP>:<ephemeral-backend-port>`. Cast auto-discovery is false, including
the fixture's persisted settings row (updated through generated entity mutations).
There is no startup discovery or receiver LOAD.

`LIBRARIAN_ACCEPTANCE_FFMPEG` points to a generated wrapper that moves only its own
process into the supplied cgroup and execs the real FFmpeg. Fixture generation
and backend HLS packaging therefore share the same aggregate encoder/build cap.
Runtime `PATH` also starts with that wrapper's directory for bare `ffmpeg` calls.
The frontend production build also runs inside that group. The test server,
launcher, preview server and browser stay outside it.

The fixture generates real media and checks unauthorized stream rejection,
FFprobe-backed media info, an authenticated byte range, and actual HLS playlists
and segments for remux/transcode. Only then does it create `ready.json` with
`create_new`, writing version 1, its ephemeral `backendUrl`, fixture paths, IDs
and test credentials. The launcher tolerates the brief partially written JSON
window, validates the expected backend host (loopback by default, the exact
validated IP in LAN mode) and run-local fixture root, and monitors
server exits while waiting. The fixture polls for `stop` every 250 ms, holds for
at most two hours, and calls `app.shutdown()` afterward.

Vite builds and previews a copy of the web source/public assets/config in the
run directory. This avoids cold development-module discovery and HMR disrupting
an acceptance interaction. Installed dependencies are linked from
`web/node_modules`; no install, codegen script, `pnpm dev` or managed live-server
command runs. The copied generated documents are built as-is; the parent must
complete codegen/typechecking before acceptance. Router-generated files and Vite caches
belong to the disposable copy. Configuration uses the runner loader to avoid
bundled-config output in the shared dependency directory. Web `.env*` files are
not copied. The process explicitly receives:

```text
PORT=3003
BACKEND_PROXY_TARGET=<ready.json backendUrl>
DEV_SERVER_PUBLIC_URL=
```

Vite binds `127.0.0.1:3003` with `strictPort`; an occupied port causes failure,
never eviction or port fallback. A read-only GraphQL request verifies its proxy.
With `--serve --lan-ip`, preview instead binds exactly `<LAN-IP>:3003`. Its explicit
allowed host and HTTP CORS origin use that same
LAN address and port 3003; `DEV_SERVER_PUBLIC_URL` remains empty. Backend CORS
also allows `http://<LAN-IP>:3003`. No wildcard interface or public origin is used.
The browser runner is a snapshot of `web/e2e/playback-browser.mjs`, invoked with
this run's `ready.json` and `PLAYBACK_UI_URL=http://127.0.0.1:3003`. Runtime
environments exclude inherited production configuration and `PLAYBACK_CASE`, so
the default run attempts the complete runner rather than a parent-selected subset.

## Evidence and shutdown

The run retains `resources.json`, `build-command.json`, `binary-sha256.txt`, the
copied binary/web inputs, `logs/build.log`, `logs/cargo.jsonl`, `logs/fixture.log`,
`logs/vite.log` and `logs/browser.log`. A browser run also writes
`browser/results.json` and screenshots. Build diagnostics may be in both Cargo
stderr and JSON messages. Check the exit status and all result rows; a ready
manifest alone proves neither browser decode nor completed acceptance. `--serve`
produces no automatic browser verdict.

The current runner exercises real video frames/audio readiness, direct/remux/
transcode playback, seek, captions/audio selection, episode continuation and
identity, music queues, audiobook resume, missing files, retry recovery and
390/834-pixel layouts. Successful playback uses real UI/API/media. Its retry case
deliberately injects a temporary 503 for one media-info request and removes it
before verifying real decode; this is fault injection, not a media substitute.
Read the current runner and its recorded results when interpreting coverage.

Normal exit, startup failure, browser failure, timeout, SIGINT, SIGTERM and SIGHUP
all request fixture shutdown with `stop`, allow up to 30 seconds for graceful
completion, then terminate/wait only process sessions created by the launcher.
Their leader PIDs remain reserved until group cleanup to avoid signaling a reused
PID. Cleanup never kills by executable name or port, never writes `cgroup.kill`,
and never stops production or a foreign process. SIGKILL, machine loss and tools
that deliberately detach from their process sessions cannot receive this graceful
cleanup guarantee. Temporary fixture state normally disappears when TestApp is
dropped; forced termination can leave it under the retained run's `tmp/`.
The launcher retains its cgroup advisory lock through cleanup and preserves logs
and evidence. Remove an old run manually only after reviewing it and confirming
its processes have ended.

## Physical LAN receiver handoff (runtime acceptance pending)

Chromium layout emulation and decoded frames do not qualify iPhone/iPad Safari,
native HLS, native AirPlay, Android TV hardware, Google Cast receiver playback,
remote controls, audible language selection or actual device fullscreen behavior.
Record device model, OS/browser version, media path, observed decode/audio,
controls, resume and failures separately. Simulated DLNA playback is verified in-process,
while physical DLNA TV/speaker hardware validation remains an explicit LAN gate below;
Librarian has no first-party AirPlay controller.

The user has confirmed a TV with built-in Google Cast on `10.0.1.0/24`; the VM's
observed address is `10.0.1.203`. The suggested TV address is `10.0.1.223`, which
refused TCP connections on ports 8009 and 8008 during initial checks. Its awake
state and actual Cast endpoint still need confirmation. This launcher does
not guess a receiver, discover one automatically or select a target. After the
parent releases its serial validation lane, start the explicit LAN command above
and open `http://10.0.1.203:3003` manually. Authenticate with the disposable
credentials in that run's `ready.json`. The existing manual Discover action in
Settings → Casting can be used later to identify the confirmed TV. Discovery
itself does not request playback; select/verify the TV before manually casting.

The receiver must fetch the backend's authenticated/scoped `/api/media/...`
stream, playlist and segment URLs **directly** at the LAN backend origin printed
by the launcher and recorded as `backendUrl` in `ready.json`. Port 3003 is the UI
and GraphQL/browser proxy, not the advertised receiver media endpoint. A browser's
localhost URL, public UI origin or workstation-only SSH tunnel cannot supply
receiver reachability. The parent must separately establish LAN routing/firewall
and mDNS reachability; address assignment does not prove the TV can reach the VM.
`LIBRARIAN_ADVERTISED_MEDIA_URL` does not reconfigure this explicit test fixture.

Direct media requests retain the real socket peer IP via Axum ConnectInfo and
the existing receiver-bound Cast grants. `trusted_proxies` remains empty. The
launcher adds no media relay, forwarded-header trust or relaxed receiver-IP
binding. Do not route Cast receiver fetches through Vite or another proxy to
make a failed peer-IP check pass.

This is a **plain HTTP, no-TLS local test** on a trusted private LAN. The login
(`admin@example.test` / `Test-Password-123!`) and signing secrets are public,
known fixture values, solely for disposable generated content. Never reuse them
for a real account or include personal media, production data or secrets in this
fixture. LAN clients can reach the temporary UI/backend while it is serving.
Stop with Ctrl-C or the run's `stop` marker; the normal two-hour limit and owned
process cleanup still apply. Review retained evidence, confirm those processes
have ended, then destroy that exact run directory, including `ready.json`, copied
inputs and any leftover `tmp/` state. Do not reuse a run directory or credentials.

Launcher syntax and embedded Python can be statically checked without running
Cargo, tests, servers, browsers or network probes. A ready fixture does not prove TV discovery,
receiver authentication, decode, controls or completed physical acceptance.

### Physical Chromecast delivery checks (design.md Q157)

The receiver-side contract is covered in-process by `api/media_cast_tests.rs`
(synthetic RFC 1918 peer, generated bytes, Default Media Receiver origin) and
`services/cast/media_origin.rs`. What only a real receiver can show, to record per
model and firmware during a LAN run:

1. **Reachable address.** With `LIBRARIAN_ADVERTISED_MEDIA_URL` unset and the
   backend on a multi-homed host, cast to a receiver on each subnet. Each LOAD
   must name the interface address on that receiver's subnet (receiver logs or a
   packet capture on the server; Librarian's own logs only say `route`). With
   `HOST` set to one address, every receiver gets that address. An unreachable
   receiver is refused in the cast picker with an explanation, not a blank TV.
2. **Direct file and seek.** Cast an MP4 (H.264/AAC) and seek forwards, backwards
   and near the end: the receiver sends `Range` requests, receives 206 with
   `Content-Range`, and resumes within a few seconds. Repeat after pausing for
   longer than a segment.
3. **HLS.** Cast an MKV (remux) and a title the receiver cannot decode
   (transcode); both start, scrub end to end (transcode) and show no CORS errors
   in the receiver's remote-debugging console (`chrome://inspect`, developer
   mode receivers only).
4. **Audio.** Cast an M4B audiobook, an Ogg Vorbis, an Opus and a WAV track to a
   video receiver and to an audio-only receiver (Cast Audio or a speaker group).
   The receiver shows the audio UI, never a black video frame.
5. **Grant scope.** From another LAN machine, fetch a copied receiver URL: 401
   and no `Access-Control-Allow-Origin`. Stop the cast: the receiver's next fetch
   fails with 401.

Record model, firmware, network layout (single subnet, VLAN, IPv6 ULA) and each
outcome with the run's evidence. Until then the physical behaviour is unverified.

### Physical Chromecast session checks (design.md Q158)

The pool, failure kinds and LOAD payload are covered in-process with a
synthetic receiver and wire fixtures (`services/cast/connection.rs`,
`services/cast/error.rs`, `graphql/entities/cast_tests.rs`). On real receivers:

1. **One connection.** Cast, then play, pause, seek, change volume and stop
   while counting TLS connections to port 8009 on the server (`ss -tn`): one per
   receiver, closed about 30 seconds after the last use.
2. **Receiver loss.** Power the receiver off mid-title: controls answer "did not
   answer" and then "retrying"; the session ends DISCONNECTED within about 15
   seconds. Power it back on and cast again without restarting Librarian.
3. **Another app takes over.** Start YouTube on the receiver during a cast: the
   next control or poll ends the session with "another app took it over".
4. **Metadata.** The receiver shows the title, poster (movie, episode's show,
   album or audiobook cover) and the length; a file with no analysed length
   plays with the receiver's own length.
5. **Subtitles.** Cast with a text subtitle chosen, switch to another and off;
   a sidecar ASS and an embedded SRT both show. PGS subtitles are not offered.
6. **Quality.** With Cast quality 720p and transcoding on, cast a 1080p or 4K
   title: the receiver gets a 720p transcode (check the segment's resolution);
   a 1080p receiver never receives a 4K direct stream.

### Physical DLNA renderer checks (design.md Q161)

Discovery description parsing, `URLBase`/relative endpoint scoping, SOAP
namespace/fault handling, DIDL-Lite generation, grant-scoped `HEAD`/range/DLNA
headers, progressive remux/transcode fallback, and capability UI are verified
in-process using synthetic media and mock HTTP renderers (`services/cast/dlna.rs`,
`services/cast/service.rs`, `api/media_cast_tests.rs`,
`graphql/entities/cast_tests.rs`, `web/src/features/casting/__tests__/castDevice.test.tsx`,
`web/src/features/player/__tests__/CastButton.test.tsx`).

**Hardware limitations (not verified in VM/CI):** no physical DLNA TV, AVR, or
speaker (e.g. Samsung Tizen/AllShare, LG webOS, Sony Bravia, Sonos, Kodi) and no
physical LAN SSDP multicast were used. Before marking a specific hardware model
qualified during a `--serve --lan-ip` run, record per model and firmware:

1. **SSDP and service resolution.** Trigger Settings → Casting → Look now on the
   LAN and open *How it was found*: confirm `URLBase`, `AVTransport`, optional
   `RenderingControl`, `ConnectionManager` endpoints and `Sink` count appear and
   remain scoped to the device's IP.
2. **Direct play and byte-range seek.** Cast an H.264/AAC MP4 and an MP3/FLAC
   track: verify the renderer accepts `SetAVTransportURI` + DIDL-Lite, issues
   `HEAD` + `Range` with `getcontentFeatures.dlna.org: 1`, plays audio/video
   cleanly, and responds to Pause, Play, Seek, Volume, Mute and Stop.
3. **Progressive fallback and seek.** Cast an MKV (progressive MPEG-TS remux)
   and an HEVC/DTS title with transcoding enabled (progressive transcode):
   verify playback starts without HLS, respects the configured quality limit,
   handles Seek (either native `TimeSeekRange.dlna.org` or `startSeconds`
   reload), and releases the `ffmpeg` slot immediately on Stop or TV power-off.
4. **Missing optional services and takeover.** On a renderer without
   `RenderingControl`, verify Play/Pause/Seek/Stop remain usable while Volume
   and Mute show disabled reasons. Switch inputs or start another app on the TV
   during playback and confirm the session retires as `DISCONNECTED` and the
   revoked grant fails subsequent media fetches with `401`.

## Recorded VM qualification — 2026-10-27

- Normal SQLite backend: 497 library tests passed, one existing ignored test.
  All 29 selected integration tests passed across acquisition pipeline/API,
  authorization, generated entity API and real media delivery. Formatting passed;
  no schema-export/runtime-stubbing feature was enabled. Audio selection was
  verified by decoding delivered audio and distinguishing the fixture tones.
- Full frontend suite: 586 passed, one existing skip, 76 files; TypeScript and
  production build passed. The build retains its chunk-size advisory.
- Production browser run `/tmp/librarian-playback-20261027-h`: all 17 real-media
  cases passed, including caption cues, audio-language delivery, episode identity,
  queue replacement, persisted checkpoints, error recovery and 390/834px controls.
  The launcher built the copied UI, started the actual backend, then cleaned up
  all its processes successfully. Per-case times were below four seconds.
- Twelve separate production navigation probes passed. Earlier cold-development
  runs were disrupted during module loading; the launcher now serves a production
  bundle. One earlier production run also observed an incomplete refresh request
  during navigation. Its cause was not proven; source review found no concrete
  database/progress lock cycle. The runner now waits for the authenticated shell
  before fixture mutations and further reloads. Two subsequent full production
  runs passed. This is not a claim of exhaustive session/network qualification.
- Physical iPhone/iPad, TV, receiver decoding, audible language selection,
  long-form media and reconnect behavior remain separate acceptance gates. The
  synthetic fixtures are short, low-resolution samples, not a performance claim
  for HDR/4K or multi-hour transcodes.
- Builds used the shared `320000 100000` CPU quota and 14 GiB memory limit, one
  Rust compiler at a time. The cgroup OOM-kill counter remained unchanged. No
  live database was copied, migrated or reset; normal application services stayed
  stopped. Superseded copied test binaries were removed while evidence was retained.

## Supported playback matrix — 2026-12-17

This matrix records the playback behaviors verified by automated synthetic-media
suites on this host alongside the browser engines and physical devices that
still require manual verification. All automated runs used disposable synthetic
FFmpeg fixtures (no live library, NAS, credentials or running production
services) with `Google Chrome for Testing 160.0.8195.19` and
`ffmpeg 4.4.2-0ubuntu0.22.04.1`.

### Verified automated playback coverage

| Capability | Delivery / path | Verification layer | Actual result (2026-12-17) |
| --- | --- | --- | --- |
| Direct play & byte-range seek | MP4 `GET /api/media/:id/stream` (`206 Partial Content`) | Rust `playback_acceptance` + Chromium desktop (`1440×900`) | **PASS** — real decode, keyboard seek, 3× `206` byte-range responses (`1.65s`, `1.99s`) |
| Remux HLS playback & seek | Packaged HLS (`copy` video/audio) | Rust `playback_acceptance` + Chromium desktop | **PASS** — real decode and keyboard seek (`1.97s`) |
| Audio-only conversion & slow packaged resume | Packaged HLS (`copy` video, AAC audio, `-re` real-time FFmpeg) | Rust `transcode_plans` + `burn_in_playback` + Chromium desktop | **PASS** — 21.2× lower CPU than full encode (`0.25` vs `5.36` CPU-s on 30s 720p); saved `36s` resume waits across 20 playlist polls without overwriting progress (`36s`), fetches `seg_006.ts` at `43.6s`, plays from `36.52s` (`44.47s`) |
| Full transcode VOD HLS & progress resume | On-demand segmented HLS (`libx264` + AAC) | Rust `playback_acceptance` + Chromium desktop | **PASS** — decode, keyboard seek (`1.94s`), progress resume at `15s` (`1.64s`) |
| Slow seek `503 Retry-After` recovery | Backend `503 Retry-After: 2` on slow segment/playlist waits + frontend bounded HLS retry (`playlistWait` / `useMediaSource`) | Rust `burn_in_playback` + Vitest (`useMediaSource`, `playlistWait`) + Chromium desktop | **PASS** — Rust slow packaged seg 6 recovered in 3 attempts (`503/2s`, `503/2s`, `200`, peak 1 FFmpeg); Chromium recovered paused seek at `25s` after 5× `503` then `200`, playing `195` frames (`11.08s`); persistent `404` terminates cleanly and manual `Retry` recovers (`10.02s`) |
| Paused subtitle offset & track reattachment | Direct play & transcoded HLS + WebVTT (`?offsetMs=`) | Rust `burn_in_playback` + Vitest (`VideoPlayerMenus`) + Chromium desktop | **PASS** — offset (`±250ms`) and simulated scan track reattachment keep `paused: true` and `position: 5s` on both direct (`5.60s`) and transcoded HLS (`5.67s`), then decode on explicit Play |
| Paused audio track replacement | Remux, transcoded HLS, and slow packaged beyond packaged frontier | Chromium desktop | **PASS** — audio language switch keeps pause and position (`10s` on transcode in `2.50s`; `30.46s` after `37.96s` wait on slow packaged in `40.35s`) |
| Burned-in picture subtitles (known duration) | On-demand HLS with `BURN_LOOKBACK_SECONDS = 10` (`hdmv_pgs_subtitle`) | Rust `burn_in_playback` + Chromium desktop | **PASS** — 392/392 frames matched expected cues across seeks (`seg 3/2/0/1/4/5`), peak 1 FFmpeg; Chromium draws cue while paused at `10s` (`before: false` → drawn) then plays `50` frames (`3.85s`) |
| Burned-in picture subtitles (unknown duration: `0` or `None`) | Packaged growing event HLS (`build_packaged_burn_args`) | Rust `burn_in_playback` + Chromium desktop | **PASS** — both `duration=0` (`733.8ms`) and `duration=None` (`738.6ms`) grow to `#EXT-X-ENDLIST` with 392/392 cue-matched frames; Chromium starts during growth (`duration: 12.17s`) and plays to `ended: true` at `36.20s` (`16.05s`); shutdown cancels FFmpeg within `594.2ms` (`0` children left); bitmap `.vtt` and text `burnSubtitle` return `415` |
| Autoplay refusal & focus | Strict Chromium `--autoplay-policy=document-user-activation-required` | Vitest (`VideoPlayerMenus`) + Chromium desktop | **PASS** — refused autoplay leaves focused paused player at `0s` with Play button; clicking Play decodes (`3.62s`) |
| Explicit error & `Retry` recovery | Direct video `503`, audio `503`, missing file, persistent HLS `404` | Chromium desktop | **PASS** — actionable missing-file status (`1.32s`); `Retry` restores decode on video (`1.98s`), audio (`1.00s`), and HLS (`10.02s`) |
| Episode / audio / audiobook continuity | Home resume, natural next, audio queue, rapid replacement checkpoints | Chromium desktop | **PASS** — all 4 continuity cases passed (`1.79s`–`2.46s`) |
| Touch viewports (`390×844` & `834×1112`) | Chromium touch emulation on transcoded HLS + controls fit + audio sheet/dock | Vitest (`VideoPlayerMenus` touch `pointerout`) + Chromium touch | **PASS** — tap Pause, tap seek bar (`18.12s`, stayed paused), tap Play (`116` / `119` frames), zero control overflow, audio sheet/dock transport (`1.78s`–`2.77s`) |

### Browser engine & platform status (automated vs manual)

| Engine / Platform | Status | Scope & limitations |
| --- | --- | --- |
| Desktop Chromium (`160.0.8195.19`, `1440×900`, default + strict autoplay) | **Automated — PASS (30/30)** | Full real-media suite via `web/e2e/playback-browser.mjs` against production `web/dist` and real backend (`3m16s`, `0` leftover processes). Logs archived under `~/.cache/librarian/verification/playback/`. |
| Mobile/Tablet Chromium touch emulation (`390×844`, `834×1112`, `hasTouch: true`) | **Automated — PASS (6/6)** | Touch decode, pause, seek bar tap, control fit, and Now Playing sheet/dock included in the 30/30 run above. Emulation only; does not replace physical mobile browsers. |
| Backend Rust HTTP & FFmpeg suites | **Automated — PASS (64/64)** | `cargo test --lib -- transcode api::media` (54), `burn_in_playback` (3), `media_playback` (1), `transcode_plans` (6), `cargo fmt --check` clean. |
| Frontend Vitest + TypeScript + Vite build | **Automated — PASS (178 files)** | `1,291 passed` (`1` existing skipped) across 178 Vitest files (`VideoPlayerMenus`, `useMediaSource`, `playlistWait`, and existing suites), `tsc --noEmit` clean, and `vite build` clean. |
| Desktop Firefox (Gecko) | **Manual check required — NOT RUN** | No Firefox Playwright binary provisioned on this host. Verify MSE/hls.js playback, paused reattach, subtitle offset, and autoplay policy manually. |
| Desktop Safari (WebKit / macOS) | **Manual check required — NOT RUN** | No WebKit binary or macOS host available here. Verify native HLS vs `hls.js`, unknown-duration event playlist EOS, and WebVTT cue rendering manually. |
| iOS / iPadOS Safari | **Manual check required — NOT RUN** | Native HLS, touch scrubber, fullscreen/notch safe areas, background/lock-screen resume, and AirPlay require physical device testing. |
| Android Chrome / Android TV WebView | **Manual check required — NOT RUN** | Hardware codec decode, D-pad remote scrubbing, and native volume binding require physical device testing. |
| Physical Google Cast receiver (LAN) | **Manual check required — NOT RUN** | Requires `--serve --lan-ip <RFC1918>` with a confirmed awake LAN TV; see the physical LAN receiver handoff section above. |
| Long-form / 4K / HDR / audible multi-track | **Manual check required — NOT RUN** | Synthetic fixtures are short low-resolution streams; audible language clarity and multi-hour transcodes require real-world manual checks. |
