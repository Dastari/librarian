import type { ActionSet } from "glass-ux/actions";
import { EntityIdentity } from "glass-ux/entity";
import { IconCloudDownload } from "glass-ux/icons";
import type { ReactNode } from "react";

import { usenetStatus } from "@/lib/entities/usenet";
import { formatBytes } from "@/lib/format";

import type { UsenetDownloadRow } from "./useUsenetDownloads";

/** One identity for a Usenet download: table row and detail dialog header. */
export function UsenetIdentity({ row, actions, tier = "row", facts, className }: {
  row: UsenetDownloadRow;
  actions?: ActionSet<UsenetDownloadRow>;
  tier?: "row" | "header";
  facts?: ReactNode;
  className?: string;
}) {
  const rawState = row.state.toLowerCase();
  const state = usenetStatus(rawState);
  const shown = {
    id: rawState,
    label: state.label,
    tone: state.tone,
    paused: rawState === "queued",
  };
  const reason = row.errorMessage?.trim() || null;
  const showReason = Boolean(reason) && (
    rawState === "failed"
    || rawState === "cancelled"
    || row.postProcessStatus === "failed"
    || row.postProcessStatus === "needs_review"
    || row.postProcessStatus === "unmatched"
  );
  const defaultFacts = showReason
    ? [reason!]
    : [
        ...(tier === "row" ? [shown.label] : []),
        row.sizeBytes != null ? formatBytes(row.sizeBytes) : "Size unknown",
        row.library?.name ?? "No library",
      ];

  return (
    <EntityIdentity
      tier={tier}
      heading="h2"
      className={className ?? "min-w-0 flex-1"}
      kind="Usenet download"
      name={row.nzbName}
      icon={<IconCloudDownload />}
      state={shown}
      facts={facts ?? defaultFacts}
      target={row}
      actions={actions}
    />
  );
}
