import { useMutation } from "@apollo/client/react";
import { Button } from "glass-ux/button";
import { Checkbox } from "glass-ux/checkbox";
import { Dialog } from "glass-ux/dialog";
import { Notice } from "glass-ux/notice";
import { toast } from "glass-ux/toast";
import { useEffect, useMemo, useState } from "react";

import {
  AutomaticDownloadScopeDocument, ConfirmAutomaticDownloadScopeDocument,
  type AutomaticDownloadScopeFieldsFragment, type MonitoredTitleInput, type MonitoredTitleKind,
} from "@/graphql/generated/graphql";
import { formatBytes } from "@/lib/format";
import { errorMessage } from "@/lib/graphql/errors";
import { useLiveQuery as useQuery } from "@/lib/graphql/live/hooks";

type Scope = AutomaticDownloadScopeFieldsFragment;
type Title = Scope["titles"][number];

const NOUN: Record<MonitoredTitleKind, [string, string]> = {
  SHOW: ["episode", "episodes"],
  MOVIE: ["movie", "movies"],
  ALBUM: ["track", "tracks"],
  AUDIOBOOK: ["book", "books"],
};
const MODE_WORDS: Record<string, string> = { WANTED: "chosen", FUTURE: "new episodes", ALL: "everything missing" };

const key = (title: Pick<Title, "kind" | "id">) => `${title.kind}:${title.id}`;
const plural = (count: number, one: string, many: string) => `${count.toLocaleString()} ${count === 1 ? one : many}`;

/** "Up to 40 GB" from the quality profiles' maximum sizes, and what had none. */
export function sizeSummary(maxBytes: number | null | undefined, unsized: number): string {
  const known = maxBytes != null && maxBytes > 0 ? `up to ${formatBytes(maxBytes)}` : null;
  const unknown = unsized > 0 ? `${plural(unsized, "item", "items")} with no size limit` : null;
  return [known, unknown].filter(Boolean).join(", ") || "no size estimate";
}

/** One title's line: how many items, which seasons, and what is held back. */
export function titleDetail(title: Title): string {
  const [one, many] = NOUN[title.kind];
  const parts = [title.targets > 0 ? plural(title.targets, one, many) : "nothing to search now"];
  if (title.seasons.length > 0) parts.push(`season${title.seasons.length === 1 ? "" : "s"} ${title.seasons.join(", ")}`);
  if (title.kind !== "MOVIE" && MODE_WORDS[title.mode]) parts.push(MODE_WORDS[title.mode]!);
  if (title.upcoming > 0) parts.push(`${title.upcoming} not out yet`);
  if (title.inFlight > 0) parts.push(`${title.inFlight} downloading`);
  if (title.ignored > 0) parts.push(`${title.ignored} ignored`);
  if (title.maxBytes != null && title.targets > 0) parts.push(`up to ${formatBytes(title.maxBytes)}`);
  return parts.join(" · ");
}

/**
 * What automatic downloads would search for right now, by library and title, using the scheduler's
 * own rules (design.md Q159). Opening it changes nothing. Titles can be left out; confirming turns
 * those off and, for `purpose="enable"`, turns automatic downloads on. The server checks that the
 * scope is still the one shown, and shows the new one instead if it is not.
 */
export function AutomaticDownloadScopeDialog({ open, onOpenChange, purpose, onConfirmed }: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  purpose: "enable" | "review";
  onConfirmed?: () => void | Promise<void>;
}) {
  const [excluded, setExcluded] = useState<Map<string, MonitoredTitleInput>>(new Map());
  useEffect(() => { if (open) setExcluded(new Map()); }, [open]);
  const excludeTitles = useMemo(() => [...excluded.values()], [excluded]);
  const { data, previousData, loading, refetch } = useQuery(AutomaticDownloadScopeDocument, { variables: { excludeTitles }, skip: !open });
  // While a changed selection is being worked out the previous scope stays on screen, but it is not
  // the one that would be confirmed: submitting waits for the scope of what is ticked now.
  const current = data?.automaticDownloadScope;
  const scope = current ?? previousData?.automaticDownloadScope;
  const refreshing = !current && scope != null;
  const [confirm, { loading: confirming }] = useMutation(ConfirmAutomaticDownloadScopeDocument);

  const toggle = (title: Title, include: boolean) => setExcluded((current) => {
    const next = new Map(current);
    if (include) next.delete(key(title));
    else next.set(key(title), { kind: title.kind, id: title.id });
    return next;
  });

  const submit = async () => {
    if (!current) return;
    try {
      const { data: result } = await confirm({ variables: { input: { token: current.token, excludeTitles, enable: purpose === "enable" } } });
      const payload = result?.confirmAutomaticDownloadScope;
      if (payload?.changed) {
        toast.warning(payload.error ?? "What would be downloaded has changed. Review it again.");
        await refetch();
        return;
      }
      if (!payload?.success) {
        toast.danger(payload?.error ?? "Could not save");
        return;
      }
      const off = payload.turnedOff > 0 ? `${plural(payload.turnedOff, "title", "titles")} turned off. ` : "";
      toast.success(purpose === "enable" ? `${off}Automatic downloads are on` : `${off}Saved`);
      await onConfirmed?.();
      onOpenChange(false);
    } catch (error) {
      toast.danger(errorMessage(error));
    }
  };

  const busy = loading && !scope;
  const disabledReason = confirming ? "Saving" : busy ? "Working out what would download" : refreshing ? "Updating what would download" : purpose === "review" && excluded.size === 0 ? "Untick a title to turn it off" : undefined;
  const titles = scope?.titles ?? [];

  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Popup size="lg">
        <Dialog.Header title={purpose === "enable" ? "Turn on automatic downloads" : "Monitored titles"} />
        <Dialog.Body className="flex min-h-0 flex-col gap-3" aria-busy={busy}>
          <p className="text-body-sm">{scope ? `${plural(scope.targets, "item", "items")} would be searched for now, ${sizeSummary(scope.maxBytes, scope.unsizedTargets)}.` : "Working out what would download…"}</p>
          {scope && scope.sourcesEnabled === 0 ? (
            <Notice tone="warning" title="No source is turned on">
              {scope.sourcesDisabled > 0 ? `${plural(scope.sourcesDisabled, "source is", "sources are")} turned off. ` : ""}Nothing can be searched until a source is turned on under Sources.
            </Notice>
          ) : null}
          {scope && scope.libraries.length > 0 ? (
            <ul className="flex flex-col gap-1 text-body-sm" aria-label="By library">
              {scope.libraries.map((library) => (
                <li key={library.id} className="flex min-w-0 justify-between gap-3">
                  <span className="truncate">{library.name}</span>
                  <span className="shrink-0 text-muted">{plural(library.titles, "title", "titles")} · {plural(library.targets, "item", "items")} · {sizeSummary(library.maxBytes, library.unsizedTargets)}</span>
                </li>
              ))}
            </ul>
          ) : null}
          {scope ? (
            <p className="text-label-sm text-muted">
              Not searched: {[
                `${scope.upcoming.toLocaleString()} not out yet`,
                `${scope.inFlight.toLocaleString()} already downloading`,
                `${scope.ignored.toLocaleString()} ignored`,
                `${plural(scope.unmonitoredItems, "item", "items")} in ${plural(scope.unmonitoredTitles, "title", "titles")} that ${scope.unmonitoredTitles === 1 ? "is" : "are"} not monitored`,
              ].join(", ")}.
            </p>
          ) : null}
          {titles.length > 0 ? (
            <fieldset className="flex max-h-[40vh] min-h-0 min-w-0 flex-col gap-1 overflow-y-auto">
              <legend className="mb-1 text-label-sm text-muted">Untick a title to turn it off</legend>
              {titles.map((title) => (
                <Checkbox
                  key={key(title)}
                  label={title.name}
                  description={titleDetail(title)}
                  checked={!excluded.has(key(title))}
                  onCheckedChange={(checked) => toggle(title, Boolean(checked))}
                />
              ))}
            </fieldset>
          ) : scope ? (
            <p className="text-body-sm text-muted">No title is monitored, so nothing would be searched for. Choose what downloads on each show, movie, album or book.</p>
          ) : null}
        </Dialog.Body>
        <Dialog.Footer>
          <Button variant="ghost" onClick={() => onOpenChange(false)}>Cancel</Button>
          <Button variant="primary" disabledReason={disabledReason} onClick={() => void submit()}>
            {purpose === "enable" ? (excluded.size > 0 ? `Turn off ${plural(excluded.size, "title", "titles")} and turn on` : "Turn on") : `Turn off ${plural(excluded.size, "title", "titles")}`}
          </Button>
        </Dialog.Footer>
      </Dialog.Popup>
    </Dialog.Root>
  );
}
