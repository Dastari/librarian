# Read-only scan reconciliation

This is the diagnostic pass for #135 under #72. Combined acceptance for #142 and live reconciliation remain pending. Use only an isolated synthetic sandbox for this batch. The audit makes generated GraphQL queries with the caller's permissions. It never queues a scan, contacts a metadata provider, previews a change, writes an entity or touches media.

## Collect a baseline

1. Choose one accessible library and its latest completed **whole-library** run. Use an idle sandbox without concurrent writers. The run does not store a complete membership snapshot. A change scan, later edits, disappearing files or a subsequent scan can all cause drift. Repeated issues can move to a newer run.
2. Use Node 24.2+ and the installed web dependencies. Supply a short-lived, read-scoped sandbox bearer token through the environment variable `LIBRARIAN_AUDIT_TOKEN`. Use the same independent random key for both reports. Keep both secrets private and disable shell tracing. The token goes only to a loopback HTTP endpoint at `/graphql`. Redirects are refused.
3. From the repository root, with `LIBRARY_ID` and `RUN_ID` already set, run the following in a private shell.

```sh
umask 077
export LIBRARIAN_AUDIT_KEY="$(openssl rand -hex 32)"
node web/scripts/scan-audit.mjs http://127.0.0.1:4000/graphql "$LIBRARY_ID" "$RUN_ID" > before.json
```

4. Repeat the last command for each library. Keep a separate report for each run. For a later authorized comparison, use the new completed run ID and write to `after.json` with the same key. Unset both secrets when finished. Share only aggregate counts and the build revision. Keep keyed identifiers, reports and raw responses local.

Exit 0 means counts agree and the structural checks found no suspect links. Exit 2 includes a report with a discrepancy or suspect group. Exit 1 means the audit could not verify its inputs or finish reading. Discard partial output. Check the sandbox, permissions and selected run before retrying. Recheck the baseline if a writer was active. The before/after scope checks cannot provide snapshot isolation.

## Read the evidence

- `recorded` contains terminal scan counters. `current` counts distinct persisted media files. A non-null episode, movie, track or chapter link counts once, including a manual link. `delta` is current minus recorded. Confirm discovered equals linked plus unmatched for each side. Count each file once regardless of issue occurrences or retries. Unrelated files in a change scan never enter its terminal counters.
- Each group represents a library-relative parent folder with a final season or specials folder stripped. `ROOT` and `UNKNOWN` are separate buckets. Compare keyed file and target IDs across runs, including files that move folders. Folder grouping supplies context only.
- Manual or confirmed files count toward `excluded`. Preserve them even when flagged. Multiple targets or a missing or out-of-library episode parent mark a file suspect. Multiple series in a single folder mark the group for inspection. A valid foreign key does not establish the right episode number or title.
- A persisted link wins over old issues. Otherwise the first open reason in the table wins. The audit never infers a specific failure from a filename or a library-wide error.

| Code | Evidence |
| --- | --- |
| EXISTING_LINK | A persisted target is present |
| MATCH_AMBIGUOUS | A tie or conflicting series identity requires review |
| MATCH_LOW_CONFIDENCE | A candidate fell below the matching threshold |
| MATCH_DUPLICATE_COPY | The film or episode already has another file |
| MATCH_MISSING_HINT | Missing title or numbering information |
| MATCH_MISSING_EPISODE | Selected series lacks a matching episode |
| TMDB_NOT_CONFIGURED | Movie provider unavailable by configuration |
| PROVIDER_REQUEST_FAILED | Provider matching failed or a sibling waited after failure |
| MATCH_PIPELINE_FAILED | File evaluation failed |
| MATCH_NO_RESULT | No provider series result |
| UNCLASSIFIED | No supported open per-file diagnostic on this run |

## Synthetic evidence and remaining gates

Run from the indicated directories using the shared build wrapper.

```sh
(cd web && ~/.local/bin/librarian-build web pnpm exec node --test scripts/scan-audit.test.mjs)
(cd backend && ~/.local/bin/librarian-build rust cargo +1.97.1 test --lib -- organize_tests::match_review movie_scan_without_tmdb provider_fallback_summary_preserves_issue_counts entity_paging_tests)
```

The audit fixture executes the documents against the checked-in schema with in-memory resolvers and a loopback HTTP stub. It caps pages at 37 and supplies 105 issues. Its expected counts are below.

| Snapshot | Files | Linked | Unmatched | Suspect | Manual |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline and unchanged repeat | 103 | 97 | 6 | 0 | 1 |
| Retry with missing episode relation | 103 | 98 | 5 | 1 | 1 |
| Relation present | 103 | 98 | 5 | 0 | 1 |
| Simulated rollback | 103 | 97 | 6 | 0 | 1 |

The Rust fixtures use temporary libraries and a local TVMaze stand-in. Check the two-file outage and retry (0 to 2 links), missing hint and missing episode on two scans (0 of 2), TMDB configuration recovery (0 to 1), review holds and manual correction, and 120 local links across page boundaries.

Keep #142 open. On the integrated batches 1–7, use disposable fixtures and record commit, run, reason counts, excluded IDs and target differences for each step.

- [ ] Exercise local and mock remote matching with alternate names, specials, season folders, multi-episode files and similarly named series. Verify ambiguous and low-confidence holds, outage recovery, refreshed caches and repeat scans without duplicate titles.
- [ ] Preview a folder containing a corrected episode, an eligible sibling, a manual sibling and a conflicting title. Check the exact affected IDs and exclusions, repeat the preview and compare unchanged catalogue and filesystem evidence.
- [ ] In the isolated integration suite, verify the approved change, history and actual rollback restore the original links and preserve manual targets. Compare reports by keyed file ID. A simulated rollback only checks the audit.
- [ ] Review suspect links individually and explain every counter difference. Stop on scope drift, unexpected writes or unresolved differences. Never auto-correct from this report.
- [ ] Live reconciliation needs separate authorization and remains outside this batch.
