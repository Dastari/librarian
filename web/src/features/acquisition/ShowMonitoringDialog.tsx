import { useMutation } from "@apollo/client/react";
import { Button } from "glass-ux/button";
import { Checkbox } from "glass-ux/checkbox";
import { Dialog } from "glass-ux/dialog";
import { Segmented } from "glass-ux/segmented";
import { toast } from "glass-ux/toast";
import { useEffect, useMemo, useRef, useState } from "react";

import {
  SetShowMonitoringDocument, ShowMonitoringEpisodesDocument,
  type AutoDownloadMode, type SetShowMonitoringMutation, type ShowMonitoringEpisodesQuery,
} from "@/graphql/generated/graphql";
import { errorMessage } from "@/lib/graphql/errors";
import { useLiveQuery as useQuery } from "@/lib/graphql/live/hooks";

import { SHOW_MODES } from "./mode";

type Episode = ShowMonitoringEpisodesQuery["episodes"]["edges"][number]["node"];
export type ShowMonitoringResult = NonNullable<SetShowMonitoringMutation["setShowMonitoring"]>;

/** Episodes a choice can include: no file yet and not ignored. */
const choosable = (episode: Episode) => !episode.mediaFileId && !episode.ignored;
const seasonLabel = (season: number) => (season === 0 ? "Specials" : `Season ${season}`);
const SELECTABLE: AutoDownloadMode[] = ["WANTED", "FUTURE"];

interface SeasonGroup { season: number; episodes: Episode[]; choosable: Episode[] }

/** Seasons with their episodes, in order. */
export function groupSeasons(episodes: readonly Episode[]): SeasonGroup[] {
  const bySeason = new Map<number, Episode[]>();
  for (const episode of episodes) bySeason.set(episode.season, [...(bySeason.get(episode.season) ?? []), episode]);
  return [...bySeason.entries()].sort(([a], [b]) => a - b).map(([season, list]) => ({ season, episodes: list, choosable: list.filter(choosable) }));
}

/** What the dialog starts with: the stored choice, read back from the episodes' wanted flags. */
export function initialSelection(episodes: readonly Episode[]): Set<string> {
  return new Set(episodes.filter((episode) => choosable(episode) && episode.wanted).map((episode) => episode.id));
}

/**
 * Choose which of a show's episodes download by themselves (design.md Q157): off, chosen seasons
 * and episodes, every episode airing from now on, or everything missing. Episodes that already
 * have a file or are ignored are never included. Nothing is searched here; `onSaved` decides that.
 */
export function ShowMonitoringDialog({ open, onOpenChange, showId, showName, mode: currentMode, confirmLabel = "Save", onSaved }: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  showId: string;
  showName: string;
  mode: AutoDownloadMode;
  confirmLabel?: string;
  onSaved?: (result: ShowMonitoringResult) => void | Promise<void>;
}) {
  const { data, loading } = useQuery(ShowMonitoringEpisodesDocument, { variables: { showId }, skip: !open });
  const episodes = useMemo(() => data?.episodes.edges.map((edge) => edge.node) ?? [], [data]);
  const seasons = useMemo(() => groupSeasons(episodes), [episodes]);
  const [mode, setMode] = useState<AutoDownloadMode>(currentMode);
  const [chosen, setChosen] = useState<Set<string>>(new Set());
  const [expanded, setExpanded] = useState<number | null>(null);
  const [save, { loading: saving }] = useMutation(SetShowMonitoringDocument);

  useEffect(() => { if (open) setMode(currentMode); }, [open, currentMode]);
  // Seed the choice once per opening: a live refetch must not wipe what the user has picked.
  const seeded = useRef(false);
  useEffect(() => {
    if (!open) {
      seeded.current = false;
      return;
    }
    if (seeded.current || !data) return;
    seeded.current = true;
    setChosen(initialSelection(episodes));
  }, [open, data, episodes]);

  const selectable = SELECTABLE.includes(mode);
  const help = SHOW_MODES.find((item) => item.key === mode)?.help;
  const toggle = (ids: string[], on: boolean) => setChosen((current) => {
    const next = new Set(current);
    for (const id of ids) if (on) next.add(id); else next.delete(id);
    return next;
  });
  const disabledReason = saving ? "Saving" : loading && !data ? "Loading episodes" : mode === "WANTED" && chosen.size === 0 ? "Choose at least one season or episode" : undefined;

  const submit = async () => {
    // Whole seasons go as seasons, the rest as single episodes. Either way the server flags exactly
    // these episodes now; a choice does not grow when the provider lists more.
    const fullSeasons = seasons.filter((group) => group.choosable.length > 0 && group.choosable.every((episode) => chosen.has(episode.id))).map((group) => group.season);
    const episodeIds = selectable
      ? seasons.filter((group) => !fullSeasons.includes(group.season)).flatMap((group) => group.choosable.filter((episode) => chosen.has(episode.id)).map((episode) => episode.id))
      : [];
    try {
      const { data: result } = await save({ variables: { input: { showId, mode, seasons: selectable ? fullSeasons : [], episodeIds } } });
      const payload = result?.setShowMonitoring;
      if (!payload?.success) {
        toast.danger(payload?.error ?? "Could not save what downloads");
        return;
      }
      await onSaved?.(payload);
      onOpenChange(false);
    } catch (error) {
      toast.danger(errorMessage(error));
    }
  };

  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Popup size="md">
        <Dialog.Header title={`What of ${showName} downloads automatically`} />
        <Dialog.Body className="flex flex-col gap-3">
          <Segmented aria-label="Automatic downloads" value={mode} onValueChange={(value) => setMode(value as AutoDownloadMode)} options={SHOW_MODES.map(({ key, label }) => ({ value: key, label }))} />
          <p className="text-body-sm text-muted">{help}</p>
          {selectable ? (
            <fieldset className="flex min-w-0 flex-col gap-2" aria-busy={loading && !data}>
              <legend className="mb-1 text-label-sm text-muted">{mode === "FUTURE" ? "Also download" : "Download"}</legend>
              {seasons.length === 0 && !loading ? <p className="text-body-sm text-muted">This show has no episodes listed yet.</p> : null}
              {seasons.map((group) => {
                const picked = group.choosable.filter((episode) => chosen.has(episode.id)).length;
                const all = group.choosable.length > 0 && picked === group.choosable.length;
                return (
                  <div key={group.season} className="flex min-w-0 flex-col gap-1">
                    <div className="flex min-w-0 items-center justify-between gap-2">
                      <Checkbox
                        label={`${seasonLabel(group.season)} · ${group.choosable.length === 0 ? "nothing missing" : `${picked} of ${group.choosable.length} missing`}`}
                        checked={all}
                        indeterminate={picked > 0 && !all}
                        disabled={group.choosable.length === 0}
                        onCheckedChange={(checked) => toggle(group.choosable.map((episode) => episode.id), Boolean(checked))}
                      />
                      {group.choosable.length > 0 ? (
                        <Button size="sm" variant="ghost" aria-expanded={expanded === group.season} onClick={() => setExpanded((current) => (current === group.season ? null : group.season))}>
                          {expanded === group.season ? "Hide episodes" : "Episodes"}
                        </Button>
                      ) : null}
                    </div>
                    {expanded === group.season ? (
                      <div className="flex min-w-0 flex-col gap-1 pl-6">
                        {group.choosable.map((episode) => (
                          <Checkbox
                            key={episode.id}
                            label={`${episode.episode}. ${episode.title ?? `Episode ${episode.episode}`}${episode.airDate ? ` · ${episode.airDate}` : ""}`}
                            checked={chosen.has(episode.id)}
                            onCheckedChange={(checked) => toggle([episode.id], Boolean(checked))}
                          />
                        ))}
                      </div>
                    ) : null}
                  </div>
                );
              })}
            </fieldset>
          ) : null}
        </Dialog.Body>
        <Dialog.Footer>
          <Button variant="ghost" onClick={() => onOpenChange(false)}>Cancel</Button>
          <Button variant="primary" disabledReason={disabledReason} onClick={() => void submit()}>{confirmLabel}</Button>
        </Dialog.Footer>
      </Dialog.Popup>
    </Dialog.Root>
  );
}

/** Says what a saved choice will do, without promising a download. */
export function monitoringSummary(mode: AutoDownloadMode, result: Pick<ShowMonitoringResult, "aired" | "upcoming">): string {
  if (mode === "NONE") return "Automatic downloads are off for this show";
  const parts: string[] = [];
  if (result.aired > 0) parts.push(`${result.aired} episode${result.aired === 1 ? "" : "s"} out now`);
  if (result.upcoming > 0) parts.push(`${result.upcoming} not aired yet`);
  if (mode === "FUTURE" && result.upcoming === 0) parts.push("new episodes as they air");
  return parts.length > 0 ? `Will look for ${parts.join(" and ")}` : "Nothing to look for yet";
}
