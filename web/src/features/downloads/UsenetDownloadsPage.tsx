import { Badge } from "glass-ux/badge";
import { createDataTableColumns, DataTable, filters, NumericCell, RelativeTime, TextCell, type DataTableSearch, type DataTableState, type DataTableStateChange } from "glass-ux/data-table";
import { IconRefresh } from "glass-ux/icons";
import { MeterCell } from "glass-ux/meter-cell";
import { Segmented } from "glass-ux/segmented";
import { Tooltip } from "glass-ux/tooltip";
import { parseAsStringEnum, useQueryState } from "nuqs";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { EntityChip } from "@/components/entities/EntityChip";
import { Button } from "@/components/ui";
import { useDialogReturnFocus } from "@/components/ui/Dialog";
import { TableBulkActions } from "@/components/ui/TableBulkActions";
import { TableToolbar } from "@/components/ui/TableToolbar";
import { useCompleteConnection } from "@/features/libraries/browser/useCompleteConnection";
import { EntityLibraryListDocument } from "@/graphql/generated/graphql";
import { usePrintMode } from "@/hooks/usePrintMode";
import { tableUrlFilters, useTableUrlState } from "@/hooks/useTableUrlState";
import { useIsAdmin, useSession } from "@/lib/auth/useSession";
import { libraryRef } from "@/lib/entities/linked";
import { refCellEntity } from "@/lib/entities/resolver";
import { TORRENT_IMPORT_STATES, torrentImport } from "@/lib/entities/torrent";
import { isUsenetCancellable, USENET_STATES, usenetProgress, usenetStatus, usenetTarget } from "@/lib/entities/usenet";
import { formatBytes, formatSpeed } from "@/lib/format";

import { UsenetDetail } from "./UsenetDetail";
import { UsenetIdentity } from "./UsenetIdentity";
import { useUsenetActions } from "./useUsenetActions";
import { USENET_PRESETS, useUsenetDownloads, type UsenetDownloadRow, type UsenetPreset } from "./useUsenetDownloads";

const PRESET_LABEL: Record<UsenetPreset, string> = {
  all: "All",
  active: "Active",
  completed: "Completed",
  failed: "Needs attention",
  cancelled: "Cancelled",
};

function columnsFor(libraries: Array<{ id: string; name: string }>) {
  const column = createDataTableColumns<UsenetDownloadRow>();
  return column.columns([
    column.accessor((row) => row.nzbName, {
      id: "name",
      header: "Download",
      width: 28,
      priority: 1,
      cardRole: "title",
      sortable: true,
      pin: true,
      cell: ({ row }) => <UsenetIdentity row={row.original} />,
    }),
    column.accessor((row) => row.state, {
      id: "state",
      header: "State",
      width: 9,
      priority: 2,
      cardRole: "hidden",
      sortable: true,
      filter: filters.options({ field: "state", nullable: false, operators: ["in"], options: USENET_STATES.map((value) => ({ value, label: usenetStatus(value).label })) }),
      cell: ({ row }) => {
        const status = usenetStatus(row.original.state);
        return <Badge size="sm" marker="dot" tone={status.tone}>{status.label}</Badge>;
      },
    }),
    column.display({
      id: "progress",
      header: "Progress",
      width: 11,
      priority: 2,
      align: "end",
      cell: ({ row }) => {
        const progress = usenetProgress(row.original);
        const size = row.original.sizeBytes;
        const text = progress >= 1 && size != null
          ? formatBytes(size)
          : size != null
            ? `${Math.round(progress * 100)}% of ${formatBytes(size)}`
            : `${Math.round(progress * 100)}%`;
        return <MeterCell label="Progress" value={progress} max={1} tone="data" warningAt={2} dangerAt={2} valueText={text} />;
      },
    }),
    column.display({
      id: "speed",
      header: "Speed",
      width: 8,
      priority: 3,
      align: "end",
      cell: ({ row }) => {
        const active = isUsenetCancellable(row.original.state);
        const speed = row.original.downloadSpeed;
        return active && speed != null && speed > 0 ? <span className="text-numeric tabular-nums">{formatSpeed(speed)}</span> : <TextCell muted>—</TextCell>;
      },
    }),
    column.display({
      id: "target",
      header: "For",
      width: 14,
      priority: 2,
      cardRole: "subtitle",
      entity: (row) => refCellEntity(usenetTarget(row)),
      cell: ({ row }) => {
        const target = usenetTarget(row.original);
        if (!target) return <TextCell muted>Not linked</TextCell>;
        return <EntityChip entity={target} />;
      },
    }),
    column.accessor((row) => row.postProcessStatus ?? "waiting", {
      id: "import",
      header: "Import",
      width: 10,
      priority: 2,
      cardRole: "status",
      filter: filters.options({
        field: "postProcessStatus",
        nullable: false,
        operators: ["in"],
        options: [...TORRENT_IMPORT_STATES, "waiting"].map((value) => ({ value, label: torrentImport(value === "waiting" ? null : value).label })),
      }),
      cell: ({ row }) => {
        const state = torrentImport(row.original.postProcessStatus);
        const badge = <Badge size="sm" marker="dot" tone={state.tone}>{state.label}</Badge>;
        return row.original.errorMessage ? <Tooltip content={row.original.errorMessage}><span>{badge}</span></Tooltip> : badge;
      },
    }),
    column.accessor((row) => row.retryCount, {
      id: "retries",
      header: "Retries",
      width: 6,
      priority: 4,
      align: "end",
      grow: false,
      cell: ({ row }) => <NumericCell value={row.original.retryCount} />,
    }),
    column.accessor((row) => row.libraryId ?? "none", {
      id: "library",
      header: "Library",
      width: 9,
      priority: 5,
      cardRole: "hidden",
      entity: (row) => refCellEntity(row.library ? libraryRef(row.library) : null),
      filter: filters.options({
        field: "libraryId",
        nullable: false,
        operators: ["in"],
        options: [{ value: "none", label: "Not linked" }, ...libraries.map((library) => ({ value: library.id, label: library.name }))],
      }),
      cell: ({ row }) => <TextCell muted>{row.original.library?.name ?? "Not linked"}</TextCell>,
    }),
    column.accessor((row) => row.sizeBytes ?? 0, {
      id: "size",
      header: "Size",
      width: 7,
      priority: 5,
      align: "end",
      sortable: true,
      sortDescFirst: true,
      cell: ({ row }) => <TextCell muted>{row.original.sizeBytes != null ? formatBytes(row.original.sizeBytes) : "—"}</TextCell>,
    }),
    column.accessor((row) => row.createdAt, {
      id: "added",
      header: "Added",
      width: 8,
      priority: 4,
      sortable: true,
      sortDescFirst: true,
      cell: ({ row }) => <RelativeTime value={row.original.createdAt} />,
    }),
  ]);
}

const search: DataTableSearch<UsenetDownloadRow> = {
  fields: [],
  placeholder: "Search Usenet downloads",
  toCondition: (query) => ({ nzbName: { contains: query } }),
};
const urlSchema = {
  sortableColumns: ["name", "state", "size", "added"],
  filters: {
    state: tableUrlFilters.options(USENET_STATES, ["in"]),
    import: tableUrlFilters.options([...TORRENT_IMPORT_STATES, "waiting"], ["in"]),
    library: tableUrlFilters.text(),
  },
};
const defaultSorting = [{ id: "added", desc: true }];
const hiddenColumns = ["retries", "library", "size"];
const noun = { one: "download", other: "downloads" };
const getRowId = (row: UsenetDownloadRow) => row.id;
const getRowLabel = (row: UsenetDownloadRow) => row.nzbName;

/**
 * Usenet downloads: bounded server-filtered table with persisted failure reasons and
 * explicit cancel / cancel-and-blocklist controls (design.md Q172, Q173).
 */
export function UsenetDownloadsPage() {
  const isAdmin = useIsAdmin();
  const { user } = useSession();
  const printing = usePrintMode();
  const [preset, setPreset] = useQueryState("show", parseAsStringEnum<UsenetPreset>([...USENET_PRESETS]).withDefault("all").withOptions({ history: "push" }));
  const libraries = useCompleteConnection(EntityLibraryListDocument, { orderBy: [{ name: "ASC" }] }, (data) => data.libraries);
  const libraryOptions = useMemo(() => libraries.rows.map((library) => ({ id: library.id, name: library.name })), [libraries.rows]);

  const columns = useMemo(() => columnsFor(libraryOptions), [libraryOptions]);
  const url = useTableUrlState({
    namespace: "usenet-downloads",
    columns,
    ...urlSchema,
    filters: { ...urlSchema.filters, library: tableUrlFilters.options(["none", ...libraryOptions.map((library) => library.id)]) },
    defaultSorting,
  });

  const selectionKey = JSON.stringify([user?.id, preset, url.state]);
  const [selection, setSelection] = useState<{ key: string; ids: DataTableState["selection"] }>({ key: selectionKey, ids: {} });
  useEffect(() => {
    setSelection((previous) => (previous.key === selectionKey ? previous : { key: selectionKey, ids: {} }));
  }, [selectionKey]);

  const state = useMemo<DataTableState>(
    () => ({ pagination: { pageIndex: 0, pageSize: 50 }, ...url.state, selection: selection.key === selectionKey ? selection.ids : {} }),
    [url.state, selection, selectionKey],
  );
  const onStateChange = (next: DataTableState, change: DataTableStateChange) => {
    if (change === "selection") setSelection({ key: selectionKey, ids: next.selection });
    else url.onStateChange(next, change);
  };

  const downloads = useUsenetDownloads(state, preset);
  useEffect(() => {
    if (downloads.list.loading || downloads.list.fetching) return;
    const loaded = new Set(downloads.rows.map((row) => row.id));
    setSelection((previous) => {
      if (previous.key !== selectionKey || Object.keys(previous.ids).every((id) => loaded.has(id))) return previous;
      return { key: selectionKey, ids: Object.fromEntries(Object.entries(previous.ids).filter(([id]) => loaded.has(id))) };
    });
  }, [downloads.rows, downloads.list.loading, downloads.list.fetching, selectionKey]);

  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selected = downloads.rows.find((row) => row.id === selectedId) ?? null;
  const refetch = downloads.refetch;
  const latestRefetch = useRef(refetch);
  latestRefetch.current = refetch;
  const onChanged = useCallback(() => latestRefetch.current(), []);
  const actions = useUsenetActions({ onChanged }, user, isAdmin);

  const detailsOpen = Boolean(selected);
  const finalFocus = useDialogReturnFocus(detailsOpen);

  return (
    <div data-print-flow className="flex min-h-0 min-w-0 flex-1 flex-col overflow-clip">
      <h1 className="sr-only">Usenet downloads</h1>
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <DataTable<UsenetDownloadRow>
          id={`librarian.${user?.id ?? "session"}.usenet-downloads`}
          label="Usenet downloads"
          queryKey={JSON.stringify([user?.id, downloads.variables])}
          height="fill"
          columns={columns}
          defaultHiddenColumns={hiddenColumns}
          rows={downloads.rows}
          getRowId={getRowId}
          getRowLabel={getRowLabel}
          loading={downloads.list.loading}
          refetching={downloads.list.fetching && !downloads.list.loading}
          rowCount={downloads.list.totalCount}
          state={state}
          onStateChange={onStateChange}
          infinite={{
            revision: downloads.list.revision,
            hasMore: !printing && downloads.list.hasMore,
            onLoadMore: downloads.list.loadMore,
            loadingMore: downloads.list.loadingMore,
            error: downloads.list.moreError?.message,
          }}
          search={search}
          actions={actions}
          renderBulkActions={(rows) => <TableBulkActions set={actions} rows={rows} noun={noun} />}
          selectable
          live
          noun={noun}
          onRowOpen={(row) => setSelectedId(row.id)}
          rowOpen="click"
          error={downloads.list.error && downloads.rows.length === 0 ? "Couldn't load Usenet downloads. Retry to reconnect." : undefined}
          onRetry={refetch}
          emptyMessage={preset === "all" ? "No Usenet downloads yet." : `Nothing ${PRESET_LABEL[preset].toLowerCase()}`}
          toolbar={
            <TableToolbar
              filter={
                <Segmented<UsenetPreset>
                  aria-label="Show Usenet downloads"
                  size="sm"
                  value={preset}
                  onValueChange={(value) => void setPreset(value === "all" ? null : value)}
                  options={USENET_PRESETS.map((value) => ({
                    value,
                    label: downloads.counts[value] !== undefined ? `${PRESET_LABEL[value]} ${downloads.counts[value]}` : PRESET_LABEL[value],
                  }))}
                />
              }
            >
              <Button size="sm" variant="ghost" isIconOnly aria-label="Refresh Usenet downloads" isPending={downloads.list.fetching} onPress={refetch}><IconRefresh /></Button>
            </TableToolbar>
          }
        />
      </div>
      {selected ? <UsenetDetail key={selected.id} open row={selected} actions={actions} onClose={() => setSelectedId(null)} finalFocus={finalFocus} /> : null}
    </div>
  );
}
