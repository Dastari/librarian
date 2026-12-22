import { toast } from "glass-ux/toast";
import { copyText } from "glass-ux/copy-button";
import { useMutation } from "@apollo/client/react";
import { defineActions, type ActionDefinition, type ActionSet } from "glass-ux/actions";
import { IconCheck, IconCopy, IconExternalLink, IconFile, IconRefresh, IconTrash } from "glass-ux/icons";
import { useMemo } from "react";

import { EntityLibraryScanIssueUpdateDocument, RetryScanIssueDocument, TrashDuplicateScanIssueDocument } from "@/graphql/generated/graphql";
import { ENTITY_KINDS, type EntityKindName } from "@/lib/entities/kinds";
import { linkedItem, mediaFileRef } from "@/lib/entities/linked";

import { requestVerification } from "@/features/auth/protectedAction";
import { runSelectionAction } from "@/lib/actions/runSelectionAction";

import type { IssueRow } from "./useScans";

const plural = (rows: readonly IssueRow[], one: string, many: string) => (rows.length === 1 ? one : many.replace("{n}", String(rows.length)));
const open = (row: IssueRow) => !row.resolvedAt;

/** Throws the server's message when a pipeline action reports it did not happen. */
function check(result: { success: boolean; message: string } | undefined, fallback: string) {
  if (!result?.success) throw new Error(result?.message || fallback);
}

/**
 * A scan issue's actions for its row menu, right-click, the bulk bar and the detail pane.
 * Retry re-runs analysis; trashing a duplicate moves the redundant copy to the trash.
 */
export function useScanIssueActions(onChanged: () => void, isAdmin: boolean): ActionSet<IssueRow> {
  const [retry] = useMutation(RetryScanIssueDocument);
  const [resolve] = useMutation(EntityLibraryScanIssueUpdateDocument);
  const [trash] = useMutation(TrashDuplicateScanIssueDocument);

  return useMemo(() => {
    const item = (row: IssueRow) => (row.mediaFile ? linkedItem(row.mediaFile) : null);
    const actions: ActionDefinition<IssueRow>[] = [
      {
        id: "open-item", bulk: true, label: (rows) => `Open ${ENTITY_KINDS[item(rows[0]!)?.kind as EntityKindName]?.noun.toLowerCase() ?? "item"}`, icon: IconExternalLink, group: "open", priority: 2,
        visible: (rows) => rows.length === 1 && Boolean(item(rows[0]!)?.href),
        run: (rows, context) => { const href = item(rows[0]!)?.href; if (href) context.navigate(href); },
      },
      {
        id: "open-file", bulk: true, label: "Show file", icon: IconFile, group: "open", priority: 3,
        visible: (rows) => rows.length === 1 && Boolean(rows[0]!.mediaFile),
        run: (rows, context) => { const href = rows[0]!.mediaFile ? mediaFileRef(rows[0]!.mediaFile).href : undefined; if (href) context.navigate(href); },
      },
    ];
    actions.push({
      id: "copy-details", label: "Copy issue details", icon: IconCopy, group: "open", bulk: true,
      run: (rows) => copyText(rows.map((row) => `${row.issueCode} · ${row.stage} · ${row.message}${row.mediaFile ? ` · ${row.mediaFile.path}` : ""}`).join("\n")),
      successMessage: () => "Issue details copied",
    });
    if (isAdmin) {
      actions.push(
        {
          id: "retry", primary: true, label: (rows) => plural(rows, "Retry analysis", "Retry {n}"), icon: IconRefresh, group: "manage", priority: 1, bulk: true,
          visible: (rows) => rows.every((row) => open(row) && row.stage === "ANALYSIS" && Boolean(row.mediaFile)),
          run: async (rows) => {
            let queued = 0;
            let message = "";
            await runSelectionAction(rows, "Retry analysis", (row) => row.issueCode, async (row) => {
              const result = (await retry({ variables: { issueId: row.id } })).data?.retryScanIssue;
              check(result, "Retry failed");
              if (result?.queued) queued++;
              message = result?.message ?? "";
            }, onChanged);
            if (rows.length === 1) {
              if (queued) toast.success(message || "Analysis retry queued");
              else toast.info(message || "No new retry queued");
            } else if (queued) {
              toast.success(`Queued analysis for ${queued} of ${rows.length} files`);
            } else {
              toast.info("No new retries queued");
            }
          },
        },
        {
          id: "keep-best", label: (rows) => plural(rows, "Keep the better copy", "Keep the better copy of {n}"), icon: IconCheck, group: "manage", priority: 0, bulk: true,
          visible: (rows) => rows.every((row) => open(row) && row.issueCode === "BYTE_IDENTICAL_DUPLICATE"),
          // The verification dialog is the one confirmation (design.md Q168).
          run: async (rows) => {
            const verification = await requestVerification({ action: "TRASH_DUPLICATE", targetIds: rows.map((row) => row.id), title: plural(rows, "Keep the better copy?", "Keep the better copy of {n} duplicates?"), body: "For each pair, the copy a title plays stays and the other moves to the library's .librarian-trash folder. Pairs where both copies are played are left for you.", confirmLabel: "Keep better copies" });
            return runSelectionAction(rows, "Keep the better copy", (row) => row.mediaFile?.path.split("/").pop() ?? row.issueCode, async (row) => check((await trash({ variables: { issueId: row.id, keep: "best", verification } })).data?.trashDuplicateScanIssue, "Could not settle the duplicate"), onChanged);
          },
          successMessage: (rows) => plural(rows, "Kept the better copy", "Kept the better copy of {n} duplicates"),
        },
        {
          id: "trash-duplicate", label: (rows) => plural(rows, "Move duplicate to trash", "Move {n} duplicates to trash"), icon: IconTrash, group: "danger", priority: 1, bulk: true,
          visible: (rows) => rows.every((row) => open(row) && row.issueCode === "BYTE_IDENTICAL_DUPLICATE"),
          run: async (rows) => {
            const verification = await requestVerification({ action: "TRASH_DUPLICATE", targetIds: rows.map((row) => row.id), title: plural(rows, "Move the duplicate copy to the trash?", "Move {n} duplicate copies to the trash?"), body: "Only the duplicate moves, into the library's .librarian-trash folder. The copy the library uses stays where it is.", confirmLabel: "Move to trash" });
            return runSelectionAction(rows, "Trash duplicates", (row) => row.issueCode, async (row) => check((await trash({ variables: { issueId: row.id, verification } })).data?.trashDuplicateScanIssue, "Could not move the duplicate"), onChanged);
          },
          successMessage: (rows) => plural(rows, "Duplicate moved to trash", "Moved {n} duplicates to trash"),
        },
        {
          id: "resolve", label: (rows) => plural(rows, "Mark resolved", "Mark {n} resolved"), icon: IconCheck, group: "manage", priority: 2, bulk: true,
          visible: (rows) => rows.some(open),
          run: (rows) => runSelectionAction(rows.filter(open), "Resolve", (row) => row.issueCode, async (row) => { const result = (await resolve({ variables: { id: row.id, input: { resolvedAt: new Date().toISOString(), resolution: "reviewed" } } })).data?.updateLibraryScanIssue; check(result && { success: result.success, message: result.error ?? "" }, "Could not resolve"); }, onChanged),
          successMessage: (rows) => plural(rows.filter(open), "Resolved", "Resolved {n} issues"),
        },
      );
    }
    return defineActions("scan-issue", actions);
  }, [isAdmin, onChanged, resolve, retry, trash]);
}
