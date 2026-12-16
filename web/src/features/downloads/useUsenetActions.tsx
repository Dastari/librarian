import { useMutation } from "@apollo/client/react";
import { defineActions, type ActionDefinition, type ActionSet } from "glass-ux/actions";
import { copyText } from "glass-ux/copy-button";
import { IconBan, IconCopy, IconExternalLink, IconStop } from "glass-ux/icons";
import { useMemo } from "react";

import { CancelUsenetDownloadDocument } from "@/graphql/generated/graphql";
import type { SessionUser } from "@/lib/auth/session";
import { canBlocklistUsenetDownload, canCancelUsenetDownload, usenetTarget } from "@/lib/entities/usenet";
import { assertSuccess, errorMessage } from "@/lib/graphql/errors";

import type { UsenetDownloadRow } from "./useUsenetDownloads";

const plural = (rows: readonly UsenetDownloadRow[], one: string, many: string) => (rows.length === 1 ? one : many.replace("{n}", String(rows.length)));

/**
 * Shared Usenet download actions for row menu, right-click, bulk bar, and detail dialog.
 * Respects server authorization (`require_member`, owner-or-admin) and cancellation semantics
 * (only active/queued rows can be cancelled; blocklisting requires a stored `sourceGuid`).
 */
export function useUsenetActions(
  { onChanged }: { onChanged: () => void },
  user: SessionUser | null,
  isAdmin: boolean,
): ActionSet<UsenetDownloadRow> {
  const [cancelMutation] = useMutation(CancelUsenetDownloadDocument);

  return useMemo(() => {
    const canCancel = (row: UsenetDownloadRow) => canCancelUsenetDownload(row, user, isAdmin);

    const cancelRows = async (rows: readonly UsenetDownloadRow[], blocklist: boolean) => {
      const targets = rows.filter(canCancel);
      const failures: string[] = [];
      try {
        for (const row of targets) {
          try {
            const payload = assertSuccess(
              (await cancelMutation({ variables: { id: row.id, blocklist } })).data?.cancelUsenetDownload,
              "Cancel failed",
            );
            if (blocklist && !payload.blocklisted) {
              failures.push(`${row.nzbName}: cancelled, but the release had no blocklistable identifier`);
            }
          } catch (error) {
            failures.push(`${row.nzbName}: ${errorMessage(error)}`);
          }
        }
      } finally {
        onChanged();
      }
      if (failures.length) {
        const verb = blocklist ? "Cancel and blocklist" : "Cancel";
        throw new Error(`${verb} succeeded for ${targets.length - failures.length} of ${targets.length} downloads. ${failures.length} failed. ${failures.join("; ")}`);
      }
    };

    const actions: ActionDefinition<UsenetDownloadRow>[] = [
      {
        id: "open-target",
        bulk: true,
        label: "Open linked item",
        icon: IconExternalLink,
        group: "open",
        priority: 2,
        visible: (rows) => rows.length === 1 && Boolean(usenetTarget(rows[0]!)?.href),
        run: (rows, context) => {
          const href = usenetTarget(rows[0]!)?.href;
          if (href) context.navigate(href);
        },
      },
      {
        id: "copy-names",
        label: "Copy download names",
        icon: IconCopy,
        group: "open",
        bulk: true,
        run: (rows) => copyText(rows.map((row) => row.nzbName).join("\n")),
        successMessage: () => "Download names copied",
      },
      {
        id: "cancel",
        label: (rows) => plural(rows.filter(canCancel), "Cancel", "Cancel {n} downloads"),
        icon: IconStop,
        group: "danger",
        priority: 1,
        bulk: true,
        visible: (rows) => rows.some(canCancel),
        confirm: (rows) => {
          const targets = rows.filter(canCancel);
          return {
            title: plural(targets, `Cancel ${targets[0]!.nzbName}?`, "Cancel {n} Usenet downloads?"),
            body: "Stops the download without importing and removes its temporary files. The release is not blocklisted.",
            confirmLabel: plural(targets, "Cancel download", "Cancel {n} downloads"),
            tone: "danger",
          };
        },
        run: (rows) => cancelRows(rows, false),
        successMessage: (rows) => plural(rows.filter(canCancel), "Download cancelled", "Cancelled {n} downloads"),
      },
      {
        id: "cancel-blocklist",
        label: (rows) => plural(rows.filter(canCancel), "Cancel and blocklist", "Cancel and blocklist {n} downloads"),
        icon: IconBan,
        group: "danger",
        priority: 2,
        bulk: true,
        visible: (rows) => rows.some(canCancel),
        disabledReason: (rows) => {
          const targets = rows.filter(canCancel);
          if (targets.every((row) => !canBlocklistUsenetDownload(row))) {
            return targets.length === 1
              ? "This release has no blocklistable identifier"
              : "None of the selected downloads have a blocklistable identifier";
          }
          if (targets.some((row) => !canBlocklistUsenetDownload(row))) {
            return "Some selected downloads have no blocklistable identifier. Deselect them or use Cancel.";
          }
          return false;
        },
        confirm: (rows) => {
          const targets = rows.filter(canCancel);
          return {
            title: plural(targets, `Cancel and blocklist ${targets[0]!.nzbName}?`, "Cancel and blocklist {n} Usenet downloads?"),
            body: "Stops the download without importing, removes its temporary files, and adds the release to the blocklist so automatic downloads will not pick it again.",
            confirmLabel: "Cancel and blocklist",
            tone: "danger",
          };
        },
        run: (rows) => cancelRows(rows, true),
        successMessage: (rows) => plural(rows.filter(canCancel), "Cancelled and blocklisted", "Cancelled and blocklisted {n} downloads"),
      },
    ];

    return defineActions("usenet-download", actions);
  }, [cancelMutation, isAdmin, onChanged, user]);
}
