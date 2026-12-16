import { ActionBar, type ActionSet } from "glass-ux/actions";
import { Badge } from "glass-ux/badge";
import { CopyButton } from "glass-ux/copy-button";
import { Dialog } from "glass-ux/dialog";
import { FactList } from "glass-ux/fact-list";
import { IconArrowDown, IconDisk } from "glass-ux/icons";
import { Notice } from "glass-ux/notice";
import { Progress } from "glass-ux/progress";
import { ScrollArea } from "glass-ux/scroll-area";
import { TruncatedText } from "glass-ux/truncated-text";
import type { ComponentProps } from "react";

import { EntityChip } from "@/components/entities/EntityChip";
import { torrentImport } from "@/lib/entities/torrent";
import { formatUsenetEta, isUsenetCancellable, usenetProgress, usenetStatus, usenetTarget } from "@/lib/entities/usenet";
import { formatBytes, formatDateTime, formatSpeed } from "@/lib/format";

import { Stat } from "./TransferStat";
import { UsenetIdentity } from "./UsenetIdentity";
import type { UsenetDownloadRow } from "./useUsenetDownloads";

function Copyable({ value, label }: { value: string; label: string }) {
  return (
    <span className="flex min-w-0 items-center gap-1">
      <TruncatedText middle numeric className="min-w-0 flex-1 font-mono text-label-sm">{value}</TruncatedText>
      <CopyButton value={value} label={label} size="sm" variant="ghost" />
    </span>
  );
}

/** Detail dialog for one Usenet download, exposing persisted failure/cancellation reasons and actions. */
export function UsenetDetail({ row, actions, open, onClose, finalFocus }: {
  row: UsenetDownloadRow;
  actions: ActionSet<UsenetDownloadRow>;
  open: boolean;
  onClose: () => void;
  finalFocus?: ComponentProps<typeof Dialog.Popup>["finalFocus"];
}) {
  const status = usenetStatus(row.state);
  const imported = torrentImport(row.postProcessStatus);
  const progress = usenetProgress(row);
  const active = isUsenetCancellable(row.state);
  const target = usenetTarget(row);
  const eta = active ? formatUsenetEta(row.etaSeconds) : null;
  const reason = row.errorMessage?.trim() || null;
  const noticeTone = row.state.toLowerCase() === "failed" || row.postProcessStatus === "failed"
    ? "danger"
    : row.postProcessStatus === "needs_review" || row.postProcessStatus === "unmatched"
      ? "warning"
      : "info";
  const noticeTitle = row.state.toLowerCase() === "cancelled"
    ? "Cancelled"
    : row.postProcessStatus === "needs_review" || row.postProcessStatus === "unmatched" || row.postProcessStatus === "failed"
      ? imported.label
      : status.label;

  const transferFacts = (
    <div role="group" aria-label="Transfer" className="flex min-w-0 flex-wrap items-center gap-x-4 gap-y-0.5 text-body-sm text-foreground">
      <Stat icon={<IconDisk size="sm" />} label="Size">
        <span className="text-numeric">{row.sizeBytes != null ? formatBytes(row.sizeBytes) : "Unknown"}</span>
      </Stat>
      {active && row.downloadSpeed ? (
        <Stat icon={<IconArrowDown size="sm" />} label="Download">
          <span className="text-numeric">{formatSpeed(row.downloadSpeed)}</span>
        </Stat>
      ) : null}
    </div>
  );

  const summaryFacts = [
    { label: "State", value: <Badge size="sm" marker="dot" tone={status.tone}>{status.label}</Badge> },
    { label: "Import", value: <Badge size="sm" marker="dot" tone={imported.tone}>{imported.label}</Badge> },
    { label: "Library", value: row.library?.name ?? "Not linked" },
    ...(target ? [{ label: "For", value: <EntityChip entity={target} /> }] : []),
    ...(row.season != null ? [{ label: "Pack", value: row.season === 0 ? "Specials" : `Season ${row.season}` }] : []),
    { label: "Retry attempts", value: String(row.retryCount) },
    ...(eta ? [{ label: "Remaining", value: eta }] : []),
  ];

  const historyFacts = [
    { label: "Added", value: formatDateTime(row.createdAt) },
    { label: "Updated", value: formatDateTime(row.updatedAt) },
    ...(row.completedAt ? [{ label: "Completed", value: formatDateTime(row.completedAt) }] : []),
  ];

  const provenanceFacts = [
    ...(row.sourceGuid ? [{ label: "Release GUID", value: <Copyable value={row.sourceGuid} label="Copy release GUID" /> }] : []),
    ...(row.sourceUrl ? [{ label: "Source details", value: <Copyable value={row.sourceUrl} label="Copy source details" /> }] : []),
    ...(row.nzbHash ? [{ label: "NZB SHA-256", value: <Copyable value={row.nzbHash} label="Copy NZB hash" /> }] : []),
  ];

  return (
    <Dialog.Root open={open} onOpenChange={(next) => { if (!next) onClose(); }}>
      <Dialog.Popup size="lg" kind="settings" aria-label="Usenet download details" finalFocus={finalFocus} className="mx-auto max-w-[64rem]">
        <Dialog.Header
          identity={<UsenetIdentity tier="header" row={row} facts={transferFacts} className="min-w-0" />}
          className="entity-detail-header"
        >
          <ActionBar set={actions} targets={[row]} label={`Actions for ${row.nzbName}`} maxButtons={0} />
        </Dialog.Header>
        <Dialog.Body flush className="flex min-h-0 flex-1 flex-col gap-3 px-(--inset-panel) pb-(--inset-panel)">
          {reason ? (
            <Notice tone={noticeTone} title={noticeTitle} className="min-w-0 shrink-0">
              <p className="whitespace-pre-wrap break-words [overflow-wrap:anywhere]">{reason}</p>
            </Notice>
          ) : null}
          {active ? (
            <div className="flex min-w-0 shrink-0 flex-col gap-1.5">
              <div className="flex items-baseline justify-between gap-3 text-label-sm">
                <span className="text-muted">
                  {row.sizeBytes != null
                    ? `${formatBytes(row.downloadedBytes ?? 0)} of ${formatBytes(row.sizeBytes)}`
                    : `${formatBytes(row.downloadedBytes ?? 0)} downloaded`}
                </span>
                <span className="text-numeric text-foreground">{Math.round(progress * 100)}%</span>
              </div>
              <Progress value={progress} max={1} size="sm" showValue={false} aria-label="Download progress" />
            </div>
          ) : null}
          <ScrollArea aria-label="Details" className="min-h-0 flex-1">
            <div className="grid max-w-4xl grid-cols-[repeat(auto-fit,minmax(16rem,1fr))] gap-x-10 gap-y-6">
              <section className="flex min-w-0 flex-col gap-2">
                <h3 className="text-title-sm text-foreground">Status</h3>
                <FactList facts={summaryFacts} />
              </section>
              <section className="flex min-w-0 flex-col gap-2">
                <h3 className="text-title-sm text-foreground">History</h3>
                <FactList facts={historyFacts} />
              </section>
              {provenanceFacts.length > 0 ? (
                <section className="col-span-full flex min-w-0 flex-col gap-2">
                  <h3 className="text-title-sm text-foreground">Release</h3>
                  <FactList facts={provenanceFacts} />
                </section>
              ) : null}
            </div>
          </ScrollArea>
        </Dialog.Body>
      </Dialog.Popup>
    </Dialog.Root>
  );
}
