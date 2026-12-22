# Dependency Advisory Policy and Exceptions

## Policy

- Production dependencies fail CI on any high or critical npm advisory.
- Rust dependencies are checked in CI with `cargo audit`, `cargo deny`, and `cargo machete`.
- GitHub Actions and Git dependencies use immutable commit revisions.
- Dependabot tracks Cargo, npm, and GitHub Actions updates.
- A temporary exception must identify the dependency, affected scope, reason an immediate upgrade is
  unsafe, compensating controls, review trigger, and expiry. It may not weaken the production gate.

## Active exceptions

### RUSTSEC-2026-0543 — chrono 0.4.46 maintenance status

The backend/security maintainers own this exception through 2027-01-31. The advisory
covers every published version. Librarian uses chrono for GraphQL dates, SQLite values
and scheduling. The dependency also comes through async-graphql, sqlx and librqbit-dht.
Changing those types requires a coordinated migration with tests for existing stored
timestamps, API serialization and schedule boundaries.

Only cargo-deny's maintenance notice for this ID is excepted. Keep cargo audit reporting
the notice and retain all vulnerability checks. Reassess at the next ORM or async-graphql
upgrade or when a maintained compatible replacement becomes available, whichever comes first.

### RUSTSEC-2023-0071 — `rsa` 0.9.10 (lockfile-only)

- **Owner:** Librarian backend/security maintainers.
- **Affected scope:** `sqlx-mysql` 0.8.6 (an inactive optional feature of `sqlx` 0.8.6) retains
  `rsa` 0.9.10 in `backend/Cargo.lock`. It is not compiled or linked in any Librarian feature
  configuration; `agql-auth` 0.29.0 / `jsonwebtoken` 12.0.0 compile only the fixed `rsa` 0.10.0.
- **Librarian exposure:** none (`sqlx-mysql` is not enabled, and Librarian uses HS256 only).
- **Why not upgraded:** removing the lockfile-only edge requires upgrading `sqlx` to 0.9, which
  requires `graphql-orm` to adopt `sqlx` 0.9 first.
- **Compensating controls:** only listed in `backend/.cargo/audit.toml` (which scans the entire
  lockfile); removed from `backend/deny.toml` because `rsa` 0.9.10 is absent from the built graph.
- **Review trigger:** a `graphql-orm` release on `sqlx` 0.9.
- **Expiry:** 2027-01-31. Re-reviewed 2026-12-17: `agql-auth` v0.29.0 moved the built graph to
  `rsa` 0.10.0.

### RUSTSEC-2026-0293 — `ringbuf` 0.4.8

- **Owner:** Librarian backend maintainers.
- **Affected scope:** `librqbit-utp` 0.7.0 (via `librqbit` 9.1.0) uses `ringbuf` for uTP send buffers.
- **Librarian exposure:** none. The double free needs an element whose `Drop` panics during
  `Consumer::skip`/`clear`; `librqbit-utp`'s buffers are `SharedRb<Heap<u8>>`, and `u8` has no `Drop`.
- **Why not upgraded:** the fix is `ringbuf` 0.5, a breaking change only `librqbit-utp` can adopt; no
  newer `librqbit-utp` 0.7.x exists.
- **Review trigger:** a `librqbit`/`librqbit-utp` release on `ringbuf` 0.5+.
- **Expiry:** 2027-01-31. Re-reviewed 2026-12-17.

### RUSTSEC-2026-0459 — `libsqlite3-sys` 0.30.1 (bundled SQLite before 3.54)

- **Owner:** Librarian backend maintainers.
- **Affected scope:** `sqlx-sqlite` 0.8.6 (via `sqlx` 0.8.6 and `graphql-orm` 0.336.0) builds the
  bundled SQLite.
- **Librarian exposure:** very low. The bug returns stale page-cache memory only when a process opens a
  database together with a crafted `-wal` file of a different page size. Librarian opens only its own
  database under its data directory, which no less trusted party writes. Sandbox and backup restores
  read Librarian's own files too.
- **Why not upgraded:** the fix is `libsqlite3-sys` 0.39 (SQLite 3.54), which `sqlx` 0.8 cannot use.
  It needs the `sqlx` 0.9 upgrade that `graphql-orm` must adopt first.
- **Review trigger:** a `graphql-orm` release on a `sqlx` that accepts `libsqlite3-sys` 0.39.
- **Expiry:** 2027-01-31. Re-reviewed 2026-12-17.

## Resolved advisories and refresh history

The 2026-12-22 refresh (`graphql-orm` `workspace-2026.12.18.1` / 0.343.1 and direct/lockfile updates) resolved
GHSA-6cxv-w26w-mh9p and GHSA-4pxr-w5rj-5m3f, both fixed in `graphql-orm` 0.340.0. The exceptions above still apply.

The 2026-12-17 backend dependency refresh (`graphql-orm` `workspace-2026.12.16.3` / 0.336.0,
`agql-auth` v0.29.0, and direct/lockfile updates) resolved:
- **RUSTSEC-2026-0387** (`crypto-bigint` 0.5.5 -> 0.7.12 via `agql-auth` 0.29.0 / `jsonwebtoken` 12.0.0)
- **RUSTSEC-2026-0620** (`curve25519-dalek` 4.1.3 -> 5.1.0 via `agql-auth` 0.29.0 / `jsonwebtoken` 12.0.0)
- **RUSTSEC-2026-0391, 0395–0406** (`zstd` 0.13.6 / `zstd-safe` 7.4.2 and `zstd` 0.14.5 / `zstd-safe` 8.4.0)
- **RUSTSEC-2026-0594** (`cookie` 0.18.2 -> 0.18.4)
- **RUSTSEC-2026-0592** (`url` 2.5.8 -> 2.5.9)
- **RUSTSEC-2026-0649, 0650, 0659** (`serde_json` 1.0.154 -> 1.0.157)
- **RUSTSEC-2026-0574–0582** (`heapless` 0.6/0.7/0.8 removed when `graphql-orm` gated `geo*` behind the optional `spatial` feature) and **RUSTSEC-2023-0089** (`atomic-polyfill` removed with `heapless`)
- Yanked crates `serde` / `serde_core` / `serde_derive` 1.0.229 -> 1.0.230 and `pin-project-lite` 0.2.17 -> 0.2.19.

`async-graphql` 7.2.1 remains vendored with its `lru` requirement advanced to 0.18.4, removing
RUSTSEC-2026-0253 without an exception (latest published `async-graphql` 7.2.1 still pins `lru`
`^0.16.2`). See [`vendor/async-graphql/PATCH.md`](../vendor/async-graphql/PATCH.md) for provenance
and removal criteria. Rust unmaintained notices for `chrono`, `crypto-hash`, and `paste` remain
visible.
