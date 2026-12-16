import { LoadedDataTable } from "@/components/ui/LoadedDataTable";
import { copyText } from "glass-ux/copy-button";
import { useMutation } from "@apollo/client/react";
import { defineActions } from "glass-ux/actions";
import { Badge, type BadgeTone } from "glass-ux/badge";
import { createDataTableColumns, filters, RelativeTime } from "glass-ux/data-table";
import { IconCopy, IconExternalLink } from "glass-ux/icons";
import { TruncatedText } from "glass-ux/truncated-text";
import { IconRotate } from "@tabler/icons-react";
import { useMemo } from "react";

import {
  EntityReleaseBlocklistDeleteDocument,
  EntityReleaseBlocklistListDocument,
  type ReleaseBlocklistFieldsFragment,
} from "@/graphql/generated/graphql";
import { useIsAdmin, useSession } from "@/lib/auth/useSession";
import { entityPath, glyph, type EntityKindName } from "@/lib/entities/kinds";
import { parseTimestamp } from "@/lib/format";
import { assertSuccess } from "@/lib/graphql/errors";

import { TableBulkActions } from "@/components/ui/TableBulkActions";
import { ReleaseIdentity } from "./ReleaseIdentity";
import { runSettingsSelection } from "./runSettingsSelection";

import { SettingsLoadError } from "./SettingsLoadError";
import { SettingsSection } from "./SettingsSection";
import { useSettingsConnection } from "./useSettingsConnection";

type Row = ReleaseBlocklistFieldsFragment;

/** Human wording for the categories the backend records (both plain codes and `code: detail`). */
const REASON: Record<string, { label: string; tone: BadgeTone }> = {
  import_failed: { label: "Import failed", tone: "danger" },
  download_failed: { label: "Download failed", tone: "danger" },
  grab_failed: { label: "Grab failed", tone: "danger" },
  usenet_failed: { label: "Usenet failed", tone: "danger" },
  stalled: { label: "Stalled", tone: "warning" },
  rejected: { label: "Rejected", tone: "warning" },
  cancelled: { label: "Cancelled", tone: "neutral" },
  manual: { label: "Blocked by hand", tone: "neutral" },
};

export function parseBlocklistReason(raw: string): { code: string; label: string; tone: BadgeTone; detail: string | null } {
  const trimmed = raw.trim();
  const usenetPrefix = "Usenet download failed:";
  if (trimmed.startsWith(usenetPrefix)) {
    const detail = trimmed.slice(usenetPrefix.length).trim() || null;
    if (detail?.toLowerCase() === "cancelled by user") {
      return { code: "cancelled", ...REASON.cancelled!, detail };
    }
    return { code: "usenet_failed", ...REASON.usenet_failed!, detail };
  }
  const sep = trimmed.indexOf(":");
  if (sep > 0) {
    const prefix = trimmed.slice(0, sep).trim();
    const spec = REASON[prefix];
    if (spec) {
      const detail = trimmed.slice(sep + 1).trim() || null;
      return { code: prefix, ...spec, detail };
    }
  }
  const direct = REASON[trimmed];
  if (direct) return { code: trimmed, ...direct, detail: null };
  return { code: trimmed, label: trimmed, tone: "warning", detail: null };
}
const UnblockIcon = glyph(IconRotate, "rotate");

/** What the release was for, as a kind and id for its page. */
function blockedFor(row: Row): { kind: EntityKindName; id: string; noun: string } | null {
  if (row.movieId) return { kind: "movie", id: row.movieId, noun: "movie" };
  if (row.showId) return { kind: "show", id: row.showId, noun: "show" };
  if (row.albumId) return { kind: "album", id: row.albumId, noun: "album" };
  if (row.audiobookId) return { kind: "audiobook", id: row.audiobookId, noun: "audiobook" };
  return null;
}

const column = createDataTableColumns<Row>();
const columns = column.columns([
  column.accessor("title", {
    header: "Release", width: 30, priority: 1, cardRole: "title", sortable: true,
    cell: ({ row }) => <ReleaseIdentity title={row.original.title} facts={row.original.infoHash ?? row.original.guid ?? undefined} />,
  }),
  column.accessor((row) => parseBlocklistReason(row.reason).code, {
    id: "reason",
    header: "Reason",
    width: 22,
    priority: 2,
    cardRole: "status",
    sortable: true,
    filter: filters.options({ field: "reason", nullable: false, operators: ["in"], options: Object.entries(REASON).map(([value, spec]) => ({ value, label: spec.label })) }),
    cell: ({ row }) => {
      const parsed = parseBlocklistReason(row.original.reason);
      return (
        <div className="flex min-w-0 flex-col items-start gap-1 py-1">
          <Badge size="sm" marker="dot" tone={parsed.tone}>{parsed.label}</Badge>
          {parsed.detail ? <TruncatedText className="block min-w-0 max-w-full text-label-sm text-muted">{parsed.detail}</TruncatedText> : null}
        </div>
      );
    },
  }),
  column.accessor("createdAt", { header: "Blocked", width: 9, priority: 3, sortable: true, sortDescFirst: true, cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.createdAt)} /> }),
  column.accessor((row) => row.expiresAt ?? "", { id: "expiresAt", header: "Until", width: 9, priority: 4, sortable: true, cell: ({ row }) => <RelativeTime value={parseTimestamp(row.original.expiresAt)} fallback="Permanent" /> }),
]);

/**
 * Releases the importer parked so auto-download stops grabbing them again. Removing an entry
 * makes the release eligible on the next search.
 */
export function BlockedReleases() {
  const isAdmin = useIsAdmin();
  const { user } = useSession();
  const list = useSettingsConnection(EntityReleaseBlocklistListDocument, { orderBy: [{ createdAt: "DESC" }] }, (data) => data.releaseBlocklists);
  const { rows, loading, refetch } = list;
  const [remove] = useMutation(EntityReleaseBlocklistDeleteDocument);

  const actions = useMemo(() => defineActions<Row>("blocked-release", [
    { id: "copy-titles", label: (targets) => targets.length === 1 ? "Copy release title" : "Copy release titles", icon: IconCopy, group: "open", bulk: true,
      run: (targets) => copyText(targets.map((target) => target.title).join("\n")), successMessage: () => "Release titles copied",
    },
    {
      id: "open-item", bulk: true, label: (targets) => `Open ${blockedFor(targets[0]!)?.noun ?? "item"}`, icon: IconExternalLink, group: "open", priority: 2,
      visible: (targets) => targets.length === 1 && Boolean(blockedFor(targets[0]!)),
      run: (targets, context) => { const item = blockedFor(targets[0]!); const href = item ? entityPath(item.kind, item.id) : undefined; if (href) context.navigate(href); },
    },
    ...(isAdmin ? [{
      id: "unblock", label: (targets: readonly Row[]) => (targets.length === 1 ? "Unblock" : `Unblock ${targets.length}`), icon: UnblockIcon, group: "manage" as const, priority: 1, bulk: true,
      run: (targets: readonly Row[]) => runSettingsSelection(targets, "Unblock", (row) => row.title, async (row) => assertSuccess((await remove({ variables: { id: row.id } })).data?.deleteReleaseBlocklist, "Could not unblock"), refetch),
      successMessage: (targets: readonly Row[]) => (targets.length === 1 ? "Release unblocked" : `Unblocked ${targets.length} releases`),
    }] : []),
  ]), [isAdmin, refetch, remove]);

  return (
    <SettingsSection title="Blocked releases" description="Releases that failed to import or stalled. They are skipped until you unblock them.">
      <SettingsLoadError error={list.error} retry={list.refetch} hasRows={rows.length > 0} />
      <LoadedDataTable<Row> complete={!list.loading && !list.error} height="auto" selectable queryKey={user?.id}
        id={`librarian.${user?.id ?? "session"}.settings.blocked-releases`}
        label="Blocked releases"
        columns={columns}
        rows={rows}
        getRowId={(row) => row.id}
        getRowLabel={(row) => row.title}
        loading={loading && rows.length === 0}
        actions={actions} renderBulkActions={(rows) => <TableBulkActions set={actions} rows={rows} noun={{ one: "release", other: "releases" }} />}

        noun={{ one: "release", other: "releases" }}
        emptyMessage="Nothing is blocked."
      />
    </SettingsSection>
  );
}
