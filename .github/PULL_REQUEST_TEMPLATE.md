## Summary & Domain Batch

<!-- Group related issues from one domain into a single PR with one clear owner. -->

- **Domain / batch:** <!-- e.g. `PR · Account security`, `CI, tooling, workflow and documentation` -->
- **Owner:** <!-- single human or agent owner responsible for scoping, integration, and verification -->
- **Linked issues:** <!-- e.g. Closes #118, Refs #... -->

<!-- Concise summary of what changed and why. -->

## Base Branch & Dependencies

- **Target base branch:** <!-- `main` or stacked integration/prerequisite branch and why -->
- **Depends on:** <!-- e.g. #115, or None -->
- **Cross-domain / downstream impact:** <!-- shared contracts touched (GraphQL schema, entity sync, `.env.example`, `deploy/` scripts, UI primitives), or None -->

## Changes Included

- <!-- Concrete change 1 -->
- <!-- Concrete change 2 -->

<!-- Call out schema/entity changes, new env vars (and `.env.example` updates), or attach UI screenshots when applicable. -->

## Verification

<!-- Record exact commands run and truthful results. Never mark unexecuted clean-host, live-service, or physical-hardware checks as passed. -->

- [ ] **Commands run:**
  ```text
  # list exact test, lint, codegen, or YAML/diff validation commands and outcomes
  ```
- [ ] **Not run / pending (if any):** <!-- e.g. `None`, `Docs/templates only — code builds skipped`, or `Clean-host / hardware check pending release validation` -->

### Merge & Safety Checklist

- [ ] Scoped to one domain batch with one owner on an isolated branch/worktree (no unrelated edits or duplicate templates)
- [ ] Relevant checks run within the shared 80% aggregate CPU build budget (or docs/template validation only when no code changed)
- [ ] Backend entity/data-access rules respected (no new direct SQL outside allowed files) and GraphQL schema + generated web client in sync (if applicable)
- [ ] Merge/integration verified against the target base branch (clean `git diff <base>...HEAD`, no stray files or unintended churn)
- [ ] Deployments kept separate from development (no live services started/restarted, no live host/NAS/database touched)
- [ ] No credentials, API keys, cookies, tokens, `v2:` ciphertexts, or live host/user data committed or pasted in evidence

## Release & Follow-Up Notes

- **Operator / upgrade impact:** <!-- Migrations, env vars, rollback considerations, or None -->
- **Follow-up issues:** <!-- Scoped follow-up issue links for deferred work or unverified hardware, or None -->
