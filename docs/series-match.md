# Manual TV matching

Open **Match manually** on one file in a TV library. Search the library by title or TVDB ID. **Include online** sends the search term to TVmaze and, when configured, TheTVDB. Search never adds a show. For an online-only result, confirm adding the show before linking files. Import requires a TVmaze identity and leaves automatic downloads off. Adding the show is separate from the link batch and survives undo.

Choose **Preview**, check the proposed episode or change it in the episode picker, then link the selected file. **Preview siblings** is available before and after linking. It includes files in the same series folder and its immediate season and specials folders. A library root never acts as a series folder. Siblings start unchecked. Existing matches stay protected. To correct an existing match, explicitly unlink that file first.

The server returns one outcome per selection. Refresh the preview after a stale row or uncertain transport result. All selected links and any folder rule commit together. A stale selection, occupied episode or changed folder rule rolls back the whole batch. Matching does not move files. Use **Library settings → Series matches** to review history and undo a batch.

## Provider configuration

Set `TVDB_API_KEY` on the server only when licensed for TheTVDB v4. Set `TVDB_PIN` if required by that key. Restart after changing credentials. Without a key, numeric IDs and numeric TVDB URLs still use TVmaze's lookup. For a slug URL without a direct resolution the UI discloses the fallback to title search. The adapter keeps up to 128 searches per provider in memory for five minutes, observes rate-limit backoff and keeps the login token server-side. Local results are queried afresh under the file owner's library scope.

## Numbering and folder memory

Preview uses aired order by default. Choose absolute order only if the catalogue has absolute episode numbers. A single file may map to up to 32 episodes. Check the proposed links before applying them. Missing data, collisions and unsupported DVD order require review.

**Remember this folder** is opt-in. The rule remembers the series and numbering preferences, including offsets. Subsequent scans use the rule for a single unambiguous, available episode. A conflicting title, unavailable target or range stays open for review. Change or remove a conflicting existing rule in **Series matches**. A manual file link alone creates no rule.

The server uses the same canonical folder and revision tokens as [Series matches](series-match-decisions.md). It rechecks ownership, episode occupancy and revisions in the same transaction that records the links and history. Issue closure follows a successful commit.
