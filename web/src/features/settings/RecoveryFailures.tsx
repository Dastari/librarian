import { defineActions } from "glass-ux/actions";
import { Badge } from "glass-ux/badge";
import { copyText } from "glass-ux/copy-button";
import { createDataTableColumns, RelativeTime } from "glass-ux/data-table";
import { IconCopy } from "glass-ux/icons";
import { TruncatedText } from "glass-ux/truncated-text";
import { createContext, useContext, useMemo } from "react";

import { LoadedDataTable } from "@/components/ui/LoadedDataTable";
import { TableBulkActions } from "@/components/ui/TableBulkActions";
import { useSession } from "@/lib/auth/useSession";
import { parseTimestamp } from "@/lib/format";

import { ReleaseIdentity } from "./ReleaseIdentity";
import { SettingsSection } from "./SettingsSection";

export interface RetryFailureRow {
  id: string;
  targetKey: string;
  targetLabel: string;
  release: string | null;
  attempts: number;
  lastReason: string;
  lastFailedAt: string;
  exhausted: boolean;
}

const MaxRetriesContext = createContext(3);

function formatTargetKey(key: string): string {
  const seasonMatch = /^show:([^:]+):s(\d+)$/.exec(key);
  if (seasonMatch) return `Show ${seasonMatch[1]} · Season ${seasonMatch[2]}`;
  const sep = key.indexOf(":");
  if (sep <= 0) return key;
  const kind = key.slice(0, sep);
  const id = key.slice(sep + 1);
  const label = kind.charAt(0).toUpperCase() + kind.slice(1);
  return `${label} · ${id}`;
}

/** Parses `auto_download.retry_state` safely, tolerating missing or damaged JSON. */
export function parseRetryState(raw: string | undefined): RetryFailureRow[] {
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return [];
    const entries = (parsed as { entries?: unknown }).entries;
    if (!entries || typeof entries !== "object" || Array.isArray(entries)) return [];
    const rows: RetryFailureRow[] = [];
    for (const [targetKey, value] of Object.entries(entries as Record<string, unknown>)) {
      if (!value || typeof value !== "object" || Array.isArray(value)) continue;
      const item = value as Record<string, unknown>;
      const attempts = typeof item.attempts === "number" && Number.isFinite(item.attempts) ? item.attempts : 0;
      const lastReason = typeof item.lastReason === "string" ? item.lastReason.trim() : "";
      const lastFailedAt = typeof item.lastFailedAt === "string" ? item.lastFailedAt : "";
      const release = typeof item.lastRelease === "string" && item.lastRelease.trim() ? item.lastRelease.trim() : null;
      const exhausted = Boolean(item.exhausted);
      if (!lastReason && attempts === 0) continue;
      rows.push({
        id: targetKey,
        targetKey,
        targetLabel: formatTargetKey(targetKey),
        release,
        attempts,
        lastReason: lastReason || "Failed without detail",
        lastFailedAt,
        exhausted,
      });
    }
    return rows.sort((a, b) => Number(b.exhausted) - Number(a.exhausted) || b.lastFailedAt.localeCompare(a.lastFailedAt));
  } catch {
    return [];
  }
}

function StatusCell({ row }: { row: RetryFailureRow }) {
  const maxRetries = useContext(MaxRetriesContext);
  const exhausted = row.exhausted || row.attempts >= maxRetries;
  return <Badge size="sm" marker="dot" tone={exhausted ? "danger" : "warning"}>{exhausted ? "Retries exhausted" : "Retrying"}</Badge>;
}

function AttemptsCell({ row }: { row: RetryFailureRow }) {
  const maxRetries = useContext(MaxRetriesContext);
  return <span className="text-numeric tabular-nums">{`${row.attempts} / ${maxRetries}`}</span>;
}

const column = createDataTableColumns<RetryFailureRow>();
const columns = column.columns([
  column.accessor((row) => row.release ?? row.targetLabel, {
    id: "release",
    header: "Release / Target",
    width: 20,
    priority: 1,
    cardRole: "title",
    sortable: true,
    cell: ({ row }) => <ReleaseIdentity title={row.original.release ?? row.original.targetLabel} facts={row.original.release ? row.original.targetLabel : undefined} />,
  }),
  column.display({
    id: "status",
    header: "Status",
    width: 10,
    priority: 1,
    cardRole: "status",
    cell: ({ row }) => <StatusCell row={row.original} />,
  }),
  column.accessor("attempts", {
    header: "Attempts",
    width: 7,
    priority: 2,
    align: "end",
    sortable: true,
    cell: ({ row }) => <AttemptsCell row={row.original} />,
  }),
  column.accessor("lastReason", {
    header: "Failure reason",
    width: 24,
    priority: 1,
    cardRole: "subtitle",
    cell: ({ row }) => <TruncatedText className="block min-w-0 max-w-full text-label-sm text-muted">{row.original.lastReason}</TruncatedText>,
  }),
  column.accessor("lastFailedAt", {
    header: "Last failed",
    width: 9,
    priority: 3,
    sortable: true,
    sortDescFirst: true,
    cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.lastFailedAt)} fallback="Unknown" />,
  }),
]);

const noun = { one: "failure", other: "failures" };
const getRowId = (row: RetryFailureRow) => row.id;
const getRowLabel = (row: RetryFailureRow) => row.release ?? row.targetLabel;

/**
 * Persisted automatic-download recovery failures (`auto_download.retry_state`, design.md Q173).
 * Shown only when the server has recorded failure reasons so a clean install stays uncluttered.
 */
export function RecoveryFailures({ settings, maxRetries }: { settings: Map<string, string>; maxRetries: number }) {
  const { user } = useSession();
  const rows = useMemo(() => parseRetryState(settings.get("auto_download.retry_state")), [settings]);
  const actions = useMemo(() => defineActions<RetryFailureRow>("recovery-failure", [
    {
      id: "copy-details",
      label: (targets) => (targets.length === 1 ? "Copy failure reason" : "Copy failure reasons"),
      icon: IconCopy,
      group: "open",
      bulk: true,
      run: (targets) => copyText(targets.map((row) => `${row.release ?? row.targetLabel}: ${row.lastReason}`).join("\n")),
      successMessage: () => "Failure details copied",
    },
  ]), []);

  if (rows.length === 0) return null;

  return (
    <SettingsSection
      title="Recovery failures"
      description="Persisted reasons from recent failed automatic grabs and downloads. Targets that reach the retry cap wait for a manual search."
    >
      <MaxRetriesContext.Provider value={maxRetries}>
        <LoadedDataTable<RetryFailureRow>
          complete
          height="auto"
          selectable
          queryKey={user?.id}
          id={`librarian.${user?.id ?? "session"}.settings.recovery-failures`}
          label="Recovery failures"
          columns={columns}
          rows={rows}
          getRowId={getRowId}
          getRowLabel={getRowLabel}
          actions={actions}
          renderBulkActions={(selected) => <TableBulkActions set={actions} rows={selected} noun={noun} />}
          noun={noun}
          emptyMessage="No recovery failures recorded."
        />
      </MaxRetriesContext.Provider>
    </SettingsSection>
  );
}
