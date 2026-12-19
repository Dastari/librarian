# Manual TV matching

Open **Match manually** on one file in a TV library. Search the library by title or TVDB ID. **Include online** sends the search term to TVmaze and, when configured, TheTVDB. Search never adds a show. An online result with no local identity must be added separately before files can link to its episodes.

Choose **Preview**, check the proposed episode or change it in the episode picker, then link the selected file. **Preview siblings** is available before and after linking. It includes files in the same series folder and its immediate season and specials folders. A library root never acts as a series folder. Siblings start unchecked. Existing matches stay protected. To correct an existing match, explicitly unlink that file first.

The server returns one outcome per selection. Refresh the preview after a stale row or uncertain transport result. A successful link remains committed if another row fails. No operation here moves files, enrolls a show for downloads, sets wanted flags or remembers a folder.

## Provider configuration

Set `TVDB_API_KEY` on the server only when licensed for TheTVDB v4. Set `TVDB_PIN` if required by that key. Restart after changing credentials. Without a key, numeric IDs and numeric TVDB URLs still use TVmaze's lookup. For a slug URL without a direct resolution the UI discloses the fallback to title search. The adapter keeps up to 128 searches per provider in memory for five minutes, observes rate-limit backoff and keeps the login token server-side. Local results are queried afresh under the file owner's library scope.

## Integration under #72

- The typed operations in `web/src/graphql/documents/series-match.graphql` expose `SeriesHit` identities, notices, preview rows, available episodes and revision-bearing selections. An empty search returns the local title suggestion. A non-TV library returns null and uses the existing matcher.
- `library_scan/series_match/mod.rs` currently maps the existing filename parser's season and episode to unique local episodes. Replace that mapping with the numbering batch's preview and conflict reasons. The current file link stores one episode. Multi-episode, alternate-order and absolute numbering need that integration.
- Replace `commit_link` with the history batch's transaction-scoped `decisions::record_batch` and use its expected revisions. Revalidate episode occupancy inside that transaction. The current conditional generated file update guards the file and serializes this operation in-process. Independent writers can still claim a target between the occupancy check and the write. Keep issue closure after successful commit.
- Share the rules batch's canonical folder function. Supply a rule revision in the preview and send a rule only on an explicit, initially unchecked **Remember folder** choice. No independent rule or history store exists in this branch.
