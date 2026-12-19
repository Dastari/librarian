# Series match decisions

Open **Library settings → Series matches** as the TV library owner or an administrator.
Choose a folder and save a series to opt in. A manual episode choice alone never creates
a rule. A rule covers the exact folder and the immediately nested season or specials
folder. For example, `Example/Season 01/02.mkv` can select season 1 episode 2.
Conflicting series names, ranges and unknown numbering remain open for review while a rule is active.
Lock individual exceptions before saving a mixed folder. **Keep unmatched** prevents
automatic matching until you unlock the file. A renamed directory needs its own rule.
Forgetting the old rule leaves the existing episode links in place.

The review flags episode numbers that disagree with the filename or link to an
unavailable episode. It never writes corrections. Undo applies to the whole batch.
A changed file revision, newer decision, unavailable target or occupied episode
can block restoration. Review again before correcting a conflict. No match operation
moves media or changes monitoring.

## Preview and commit

- Read `matchReview(libraryId)` as the requesting member. Keep the opaque `expected`
  values for the selected files and folders. A server-side preview can call
  `library_scan::decisions::preview_link` for just one file.
- Submit `editMatches(libraryId, links, rules)` with only the reviewed choices. For an
  existing transaction call `library_scan::decisions::record_batch` with its
  `MutationContext`, authenticated actor, library ID, links and rules. Use
  `TransactionMode::StateMachine` and propagate failures. The function writes the
  links itself through the generated entity hooks. Do not write them a second time.
- Each link has a file ID, expected token, optional episode ID, optional lock and
  reason. An episode defaults to locked. A null episode clears the link, with
  `lock: true` keeping it excluded. Each folder choice has the reviewed folder,
  expected token and a show ID or null to forget. Pass an empty rule list unless
  the person explicitly confirmed folder scope.
- One batch accepts 1–500 distinct subjects and returns its ID. A stale replay
  fails without adding a duplicate event. `undoMatches(libraryId, batchId)` records
  a compensating batch. Each target must still belong to this library and be free
  or already point to this file. Swapping two occupied targets requires unlinking
  first.

Startup adds the private `match_decisions` table and indexes through entity
metadata. Existing media rows keep their current links and manual flags. There
is no inferred history or backfill. The journal stores historical identifiers,
paths and decision snapshots and is removed with its library.
