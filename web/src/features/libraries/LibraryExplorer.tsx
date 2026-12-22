import { defineActions } from "glass-ux/actions";
import { copyText } from "glass-ux/copy-button";
import { createDataTableColumns, IdentityCell, TextCell } from "glass-ux/data-table";
import { IconArrowUp, IconChevronLeft, IconChevronRight, IconCopy, IconEdit, IconEye, IconEyeOff, IconFile, IconFolder, IconInfo, IconRefresh } from "glass-ux/icons";
import { Input, SearchField } from "glass-ux/input";
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";

import { Button, Dialog, KeyValueList, ViewToggle, type ViewMode } from "@/components/ui";
import { LoadedDataTable } from "@/components/ui/LoadedDataTable";
import { TableToolbar } from "@/components/ui/TableToolbar";
import { openFileDialog } from "@/features/files/fileDialog";
import { BrowseDirectoryDocument, DuplicateCopyDocument, type BrowseDirectoryQuery } from "@/graphql/generated/graphql";
import { formatBytes, formatDateTime } from "@/lib/format";
import { useLiveQuery } from "@/lib/graphql/live/hooks";

type Entry = BrowseDirectoryQuery["browseDirectory"]["entries"][number];
type Library = { id: string; name: string; path: string };

const clean = (path: string) => path.replace(/\/+$/, "") || "/";
const child = (path: string, name: string) => path === "/" ? "/" + name : path + "/" + name;

// The directory picker can return the closest existing ancestor. Never display
// that listing as the requested folder or navigate above this library.
export function libraryFolder(root: string, path: string) {
  if (!path) return null;
  const target = clean(path);
  if (target !== root && !target.startsWith(child(root, ""))) return null;
  if (target.split("/").some((part) => part === ".." || part === ".") || target.includes("\\")) return null;
  return target;
}

function kind(entry: Entry) {
  if (entry.isDir) return "Folder";
  const extension = entry.name.lastIndexOf(".") > 0 && entry.name.split(".").at(-1);
  return extension ? `${extension.toUpperCase()} file` : "File";
}

const column = createDataTableColumns<Entry>();
const columns = column.columns([
  column.accessor("name", {
    header: "Name", width: 25, priority: 1, sortable: true, cardRole: "title",
    cell: ({ row: { original: entry } }) => (
      <IdentityCell icon={entry.isDir ? <IconFolder className="text-accent" /> : <IconFile />} title={entry.name} subtitle={entry.readable ? undefined : "Unavailable"} />
    ),
  }),
  column.accessor("modifiedAt", {
    header: "Modified", width: 15, priority: 3, sortable: true,
    cell: ({ row }) => <TextCell muted>{row.original.modifiedAt ? formatDateTime(row.original.modifiedAt) : "—"}</TextCell>,
  }),
  column.accessor(kind, { id: "type", header: "Type", width: 10, priority: 4, sortable: true, cell: ({ row }) => <TextCell muted>{kind(row.original)}</TextCell> }),
  column.accessor("size", {
    header: "Size", width: 8, priority: 2, sortable: true, align: "end", cardRole: "subtitle",
    cell: ({ row }) => <TextCell>{row.original.isDir ? "—" : formatBytes(row.original.size)}</TextCell>,
  }),
]);

function EntryDetails({ entry, libraryId, onClose }: { entry: Entry; libraryId: string; onClose: () => void }) {
  const { data, loading, error } = useLiveQuery(DuplicateCopyDocument, {
    variables: { libraryId, path: entry.path }, skip: entry.isDir, fetchPolicy: "network-only",
  });
  const file = data?.mediaFiles.edges[0]?.node;
  return (
    <Dialog isOpen onOpenChange={(open) => !open && onClose()} title="Properties" size="sm"
      footer={<>
        <Button variant="secondary" onPress={() => copyText(entry.path)}><IconCopy /> Copy path</Button>
        {file ? <Button variant="primary" onPress={() => { onClose(); openFileDialog(file.id); }}>Open file details</Button> : null}
      </>}>
      <p className="font-medium [overflow-wrap:anywhere]">{entry.name}</p>
      <p className="mt-1 select-text font-mono text-label-sm text-muted [overflow-wrap:anywhere]">{entry.path}</p>
      <KeyValueList className="mt-4" items={[
        { label: "Type", value: kind(entry) },
        { label: "Size", value: entry.isDir ? undefined : formatBytes(entry.size) },
        { label: "Modified", value: entry.modifiedAt ? formatDateTime(entry.modifiedAt) : undefined },
        { label: "Catalogue", value: entry.isDir ? undefined : loading ? "Checking…" : error ? "Unavailable" : file ? "Indexed" : "Not indexed" },
      ]} />
    </Dialog>
  );
}

export function LibraryExplorer({ library }: { library: Library }) {
  const root = clean(library.path);
  const [history, setHistory] = useState({ paths: [root], index: 0 });
  const path = history.paths[history.index]!;
  const [address, setAddress] = useState<string | null>(null);
  const trail = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    if (trail.current) trail.current.scrollLeft = trail.current.scrollWidth;
  }, [path, address === null]);
  const [search, setSearch] = useState("");
  const [hidden, setHidden] = useState(false);
  const [view, setView] = useState<ViewMode>("table");
  const [details, setDetails] = useState<Entry | null>(null);
  const { data, error, loading, refetch } = useLiveQuery(BrowseDirectoryDocument, {
    variables: { input: { path, dirsOnly: false, showHidden: hidden } },
    fetchPolicy: "network-only", notifyOnNetworkStatusChange: true,
  });
  const listing = data?.browseDirectory;
  const unavailable = Boolean(error || (listing && clean(listing.currentPath) !== path));
  const entries = useMemo(() => {
    if (!listing || unavailable) return [];
    const query = search.trim().toLocaleLowerCase();
    return listing.entries.filter((entry) => entry.name.toLocaleLowerCase().includes(query));
  }, [listing, unavailable, search]);
  const crumbs = [{ name: library.name, path: root }];
  for (const part of path.slice(root.length).split("/").filter(Boolean)) {
    crumbs.push({ name: part, path: child(crumbs.at(-1)!.path, part) });
  }
  const go = useCallback((destination: string) => {
    const next = libraryFolder(root, destination);
    if (!next) return;
    setAddress(null);
    setSearch("");
    setHistory((old) => old.paths[old.index] === next ? old : { paths: [...old.paths.slice(0, old.index + 1), next], index: old.index + 1 });
  }, [root]);
  const step = (delta: number) => {
    setSearch("");
    setAddress(null);
    setHistory((old) => ({ ...old, index: old.index + delta }));
  };
  const open = useCallback((entry: Entry) => {
    if (entry.isDir && entry.readable) go(entry.path);
    else setDetails(entry);
  }, [go]);
  const actions = useMemo(() => defineActions<Entry>("storage-entry", [
    { id: "open", label: "Open folder", icon: IconFolder, group: "open", visible: (rows) => rows.length === 1 && rows[0]!.isDir && rows[0]!.readable, run: (rows) => open(rows[0]!) },
    { id: "details", label: "Properties", icon: IconInfo, group: "open", visible: (rows) => rows.length === 1, run: (rows) => setDetails(rows[0]!) },
    { id: "copy", label: (rows) => rows.length === 1 ? "Copy path" : "Copy paths", icon: IconCopy, group: "open", bulk: true,
      run: (rows) => copyText(rows.map((entry) => entry.path).join("\n")), successMessage: () => "Copied to clipboard" },
  ]), [open]);
  const parent = crumbs.at(-2);
  const toggleLabel = hidden ? "Hide hidden files" : "Show hidden files";
  const invalid = address !== null && !libraryFolder(root, address);
  return (
    <div className="@container flex min-h-0 min-w-0 flex-1 flex-col gap-2">
      <div className="flex flex-wrap items-center gap-1">
        <Button size="sm" variant="ghost" isIconOnly aria-label="Back" isDisabled={!history.index} onPress={() => step(-1)}><IconChevronLeft /></Button>
        <Button size="sm" variant="ghost" isIconOnly aria-label="Forward" isDisabled={history.index === history.paths.length - 1} onPress={() => step(1)}><IconChevronRight /></Button>
        <Button size="sm" variant="ghost" isIconOnly aria-label="Up one folder" isDisabled={!parent} onPress={() => parent && go(parent.path)}><IconArrowUp /></Button>
        <Button size="sm" variant="ghost" isIconOnly aria-label="Refresh folder" isPending={loading} onPress={() => void refetch().catch(() => {})}><IconRefresh /></Button>
        {address === null ? (
          <nav aria-label="Folder path" className="flex min-w-0 flex-1 items-center rounded-control border border-separator">
            <div className="flex min-w-0 flex-1 items-center overflow-x-auto" ref={trail}>
              {crumbs.map((crumb, index) => (
                <div className="flex shrink-0 items-center" key={crumb.path}>
                  {index > 0 ? <IconChevronRight size="sm" className="text-muted" /> : null}
                  <Button variant="ghost" size="sm" aria-current={crumb.path === path ? "page" : undefined} onPress={() => go(crumb.path)}>{crumb.name}</Button>
                </div>
              ))}
            </div>
            <Button variant="ghost" size="sm" isIconOnly aria-label="Edit folder path" onPress={() => setAddress(path)}><IconEdit /></Button>
          </nav>
        ) : (
          <form className="flex min-w-0 basis-full gap-1 @min-[42rem]:flex-1" onSubmit={(event) => { event.preventDefault(); go(address); }}>
            <Input className="min-w-0 flex-1" aria-label="Folder path" autoFocus value={address} onChange={(event) => setAddress(event.target.value)}
              invalid={invalid} onKeyDown={(event) => { if (event.key === "Escape") setAddress(null); }} />
            <Button size="sm" type="submit" isDisabled={invalid}>Go</Button>
            <Button size="sm" type="button" variant="ghost" onPress={() => setAddress(null)}>Cancel</Button>
          </form>
        )}
        <SearchField aria-label="Search this folder" className="w-full @min-[42rem]:w-56" placeholder="Search this folder" value={search} onValueChange={setSearch} />
      </div>
      {invalid ? <p role="alert" className="text-label-sm text-danger [overflow-wrap:anywhere]">Enter a folder within {root}</p> : null}
      <LoadedDataTable<Entry>
        id={`library-explorer-${library.id}`} label="Folder contents" queryKey={[path, hidden, search]}
        height="fill" rows={entries} columns={columns} loading={loading && !listing} refetching={loading && Boolean(listing)}
        getRowId={(entry) => entry.path} getRowLabel={(entry) => entry.name}
        view={view === "card" ? "cards" : "auto"} cardMinWidth={12}
        rowOpen="click" onRowOpen={open} actions={actions} noun={{ one: "item", other: "items" }}
        error={unavailable ? "This folder is unavailable. Check the path or storage connection." : undefined}
        onRetry={() => void refetch().catch(() => {})} emptyMessage={search ? "No matching items in this folder" : "This folder is empty"}
        toolbar={<TableToolbar before={<ViewToggle value={view} onChange={setView} />}>
          <Button size="sm" variant="ghost" isIconOnly aria-label={toggleLabel} aria-pressed={hidden} onPress={() => setHidden(!hidden)}>
            {hidden ? <IconEyeOff /> : <IconEye />}
          </Button>
          <Button size="sm" variant="ghost" isIconOnly aria-label="Copy folder path" onPress={() => copyText(path)}><IconCopy /></Button>
        </TableToolbar>}
      />
      {details ? <EntryDetails entry={details} libraryId={library.id} onClose={() => setDetails(null)} /> : null}
    </div>
  );
}
