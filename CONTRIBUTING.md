# Contributing to Librarian

Librarian organises development around GitHub issues and scoped, domain-based pull request (PR) batches. Before making changes, consult the repository rule hierarchy:

1. Primary architecture and product rules: [`docs/design.md`](docs/design.md)
2. Repository workflow and build rules: [`AGENTS.md`](AGENTS.md)
3. Implementation rule packs: `.cursor/rules/*.mdc`

---

## 1. Start from a GitHub issue

All non-trivial changes should start from an issue filed with one of the structured issue forms in `.github/ISSUE_TEMPLATE/`:

- **Bug report** (`bug_report.yml`) — reproducible defects and regressions.
- **Feature request** (`feature_request.yml`) — new capabilities or user-facing enhancements.
- **Task or request** (`work_request.yml`) — engineering tasks, refactors, documentation, CI/tooling work, packaging/ops tasks, or review/release follow-ups.

Before opening an issue:
- Search open issues and [`docs/design.md`](docs/design.md) to avoid duplicates.
- Pick the **Primary domain** so triage can group related work cleanly.
- Never include credentials, tokens, cookies, encryption keys, `v2:` ciphertexts, or live host data. For security vulnerabilities, follow [`SECURITY.md`](SECURITY.md).

---

## 2. Group related issues into domain-based PR batches

Avoid opening fragmented PRs that touch the same subsystem or edit overlapping files in parallel. Instead, group related issues from one domain into a single scoped PR batch:

- **One domain per PR batch:** Combine tightly related issues for one subsystem (tagged with a `PR · <Domain>` label when used, such as `PR · Account security` or `PR · Release validation`) and reference every covered issue in the PR body (`Closes #...` / `Refs #...`).
- **One clear owner per batch:** Every domain PR has a single human or agent owner accountable for scoping, branch hygiene, integration, verification, and review follow-up. Do not run multiple uncoordinated owners against the same domain files in separate PRs.
- **Keep scope tight:** Unrelated refactors, drive-by formatting in other domains, or deferred polish should be split into separate scoped issues rather than piggybacking on an active domain PR.

### Ownership and cross-batch dependencies

When batches interact across domains (for example, shared GraphQL schema/codegen changes, `deploy/` contracts, auth/security primitives, or shared Glass UX components):

1. Declare upstream prerequisites explicitly in the issue and PR body (`Depends on #...`).
2. State the **target base branch** (`main` for independent work, or the agreed integration/prerequisite branch when stacking on an unmerged PR).
3. Call out shared contracts and downstream consumers in the PR description so dependent owners know when to rebase and re-verify.
4. Merge or rebase in dependency order instead of duplicating prerequisite commits across sibling PRs.

---

## 3. Isolated branches and agent worktrees

Every contributor and automated agent works on an isolated branch:

- Never commit directly to `main`.
- Use one branch (and one isolated Git worktree for concurrent agent runs) per domain PR batch, fast-forwarded or branched cleanly from its declared target base.
- Never reuse another batch's dirty checkout or carry unrelated commits from sibling branches.
- Keep commits small, sentence-case, and scoped to the batch; call out schema/entity sync changes, migrations, or `.env.example` updates explicitly.

---

## 4. Shared build budget and host safety

- **Aggregate CPU cap (80%):** Cap all local/container builds and test runs at **80% of available CPUs** using an aggregate CPU quota (cgroup `cpu.max` or systemd `CPUQuota`) that covers compiler, linker, and concurrent build children (see [`AGENTS.md`](AGENTS.md)). Passing `cargo -j 1` alone is not a CPU cap.
- **Coordinate concurrent runs:** Keep interactive tools and live application servers outside the build cgroup, and avoid launching competing heavy builds across multiple worktrees at once.
- **No live services or real data:** Automated tasks and dev verification must not run `cargo run`, `pnpm dev`, live production services, live databases, live NAS mounts, real credentials, or external media downloads.

---

## 5. Relevant tests, checks, and merge verification

Run verification proportional to the files touched and record exact commands and truthful results in the PR template:

| Area changed | Expected verification |
| --- | --- |
| `backend/` or `macros/` | `cargo fmt --check`, `cargo check --locked --all-targets`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`; grep to confirm no new direct SQL outside allowed files ([`AGENTS.md`](AGENTS.md)) |
| `web/` | `pnpm run lint`, `pnpm test`, `pnpm run build` (plus Playwright E2E for UI flows when applicable) |
| GraphQL schema / entities | Export schema, regenerate client (`pnpm codegen`), verify `pnpm run codegen:check` and zero drift on `web/schema.graphql` and `web/src/graphql/entities` (mirrors `.github/workflows/ci.yml`) |
| `deploy/` packaging | `make test-deploy` (stand-in fixture tests only; changes nothing on the host) |
| Docs / templates only | Validate YAML syntax, links, and `git diff`; skip unnecessary code builds and services |

### Merge verification

Before merging a domain PR (and after any rebase onto its base branch):

1. Inspect `git diff <base>...HEAD --stat` to confirm only intended domain files changed and no duplicate templates, stray files, or secrets were introduced.
2. Confirm all required CI jobs pass (`.github/workflows/ci.yml`: `Backend`, `Web`, `GraphQL schema and generated types`, `Supply-chain and secret policy`, `Windows compile`).
3. When multiple domain batches converge on an integration branch before `main`, verify their combined integration and schema/test health together on that integration branch.
4. Report verification status truthfully: never mark unexecuted clean-host, live-service, or physical-hardware checks as passed.

---

## 6. Keep deployments separate from development

Development branches and PRs must stay strictly separated from host deployment:

- Development PRs modify source code, tests, packaging definitions, or docs only. They **never** run `librarian-release` against a live host, modify `/etc/librarian` or `/var/lib/librarian`, restart live systemd units, or rotate live credentials.
- Test and production deployments happen only from tagged, checksummed release artefacts using the documented deployment and rollback guides:
  - Systemd service packaging & install: [`docs/deployment-systemd.md`](docs/deployment-systemd.md)
  - Release validation harness & evidence matrix: [`docs/release-validation.md`](docs/release-validation.md)
  - Rollback procedures: [`docs/release-rollback-runbook.md`](docs/release-rollback-runbook.md)

---

## 7. Release and follow-up process

### Cutting a release

1. **Integrate and verify:** Land the target domain PR batches on the release/integration branch and confirm CI is green.
2. **Align versions:** Ensure `backend/Cargo.toml` matches the planned `vX.Y.Z` tag (ignoring any `-dev.N` / `-rc.N` pre-release suffix).
3. **Run release validation:** Follow [`docs/release-validation.md`](docs/release-validation.md) and record truthful statuses (`PASS`, `FAIL`, `PENDING_CLEAN_HOST`, `PENDING_INTEGRATION`, `UNVERIFIED_HARDWARE`).
4. **Tag and publish (`.github/workflows/release.yml`):**
   - **Pre-release / test tag** (`vX.Y.Z-dev.1`, `vX.Y.Z-rc.1`): builds portable Linux and Windows binaries plus `SHA256SUMS` as a GitHub pre-release (no Docker image).
   - **Production tag** (`vX.Y.Z`): builds portable Linux and Windows binaries, `SHA256SUMS`, and the Docker image for amd64 and arm64, each built and started on a runner of its own platform (`ghcr.io/dastari/librarian`).

### Post-release verification and follow-ups

- Verify host upgrades using `SHA256SUMS`, `librarian-release`, and `librarian-smoke`; if health or schema checks fail, follow [`docs/release-rollback-runbook.md`](docs/release-rollback-runbook.md).
- Keep unverified hardware or deferred scope explicitly noted in release notes until tested.
- Open scoped follow-up issues (using the **Task or request** or **Bug report** form) for deferred review items, post-release regressions, or pending validation tasks, and link them back to the originating PR or release so they can be scheduled cleanly into a future domain PR batch.

---

## 8. Security reports

Never post secrets, credentials, tokens, or live host data in public issues, PRs, or logs. Follow [`SECURITY.md`](SECURITY.md) for reporting vulnerabilities and handling sensitive findings.
