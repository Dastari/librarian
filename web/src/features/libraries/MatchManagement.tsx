import { useMutation } from "@apollo/client/react";
import { Combobox } from "glass-ux/combobox";
import { Surface } from "glass-ux/surface";
import { toast } from "glass-ux/toast";
import { useState } from "react";

import { Button, ConfirmDialog } from "@/components/ui";
import {
  EditMatchesDocument, SeriesMatchReviewDocument, UndoMatchesDocument,
  type EpisodeDecisionInput, type SeriesMatchReviewQuery, type SeriesRuleInput,
} from "@/graphql/generated/graphql";
import { errorMessage } from "@/lib/graphql/errors";
import { useLiveQuery } from "@/lib/graphql/live/hooks";

type Review = SeriesMatchReviewQuery["matchReview"];
type Option = { value: string; label: string };

function Choice({ label, options, initial, busy, save }: {
  label: string; options: Option[]; initial: string | null; busy: boolean;
  save: (value: string) => void;
}) {
  const [value, setValue] = useState(initial);
  return (
    <div className="flex flex-wrap items-center gap-2">
      <Combobox<string> aria-label={label} placeholder={label} className="min-w-0 flex-1"
        options={options} value={value} onValueChange={setValue} />
      <Button isDisabled={busy || !value || value === initial} onPress={() => value && save(value)}>Save</Button>
    </div>
  );
}

export function MatchManagement({ libraryId }: { libraryId: string }) {
  const { data, loading, error, refetch } = useLiveQuery(SeriesMatchReviewDocument, {
    variables: { libraryId }, fetchPolicy: "no-cache",
  });
  const [edit, editing] = useMutation(EditMatchesDocument);
  const [undo, undoing] = useMutation(UndoMatchesDocument);
  const [fileId, setFile] = useState<string | null>(null);
  const [folder, setFolder] = useState<string | null>(null);
  const [batch, setBatch] = useState<string | null>(null);
  const [limit, setLimit] = useState(20);
  const busy = editing.loading || undoing.loading || loading;

  async function apply(action: () => Promise<unknown>) {
    try {
      await action();
      toast.success("Matches updated");
      setBatch(null);
      await refetch();
    } catch (e) {
      toast.danger(errorMessage(e));
    }
  }
  function save(links: EpisodeDecisionInput[], rules: SeriesRuleInput[]) {
    return apply(() => edit({ variables: { libraryId, links, rules } }));
  }
  if (error) return <div role="alert">{errorMessage(error)} <Button onPress={() => void refetch()}>Retry</Button></div>;
  if (!data) return <p role="status">Loading matches…</p>;
  const review: Review = data.matchReview;
  const shows = review.shows.map((s) => ({ value: s.showId, label: s.name }));
  const episodes = review.shows.flatMap((s) => s.episodes.map((e) => ({
    value: e.episodeId, label: `${s.name} · S${e.season} E${e.episode}`,
  })));
  const names = new Map([...episodes, ...shows].map((item) => [item.value, item.label]));
  const title = (id: string | null) => id ? names.get(id) ?? "Unavailable" : "None";
  const rule = review.rules.find((r) => r.folder === folder);
  const file = review.files.find((f) => f.fileId === fileId);
  const suspect = review.files.filter((f) => f.suspect);
  const paths = new Map(review.files.map((f) => [`file/${f.fileId}`, f.path]));
  function change(episodeId: string | null, lock: boolean, reason: string) {
    if (file) void save([{ fileId: file.fileId, expected: file.expected, episodeId, lock, reason }], []);
  }
  return (
    <div className="flex min-w-0 flex-col gap-4">
      <Surface material="inset" padding="tile" radius="tile" className="flex flex-col gap-2">
        <h3>Series folders</h3>
        <p>Use a series for numbered files in this folder and its season folders. Forgetting it leaves existing links intact.</p>
        <Combobox<string> aria-label="Folder" placeholder="Choose a folder" value={folder} onValueChange={setFolder}
          options={review.rules.map((r) => ({ value: r.folder, label: r.showId ? `${title(r.showId)} · ${r.folder}` : r.folder }))} />
        {rule && <>
          <Choice key={rule.folder + rule.expected} label="Series" options={shows} initial={rule.showId} busy={busy}
            save={(showId) => void save([], [{ folder: rule.folder, expected: rule.expected, showId }])} />
          {rule.showId && <Button isDisabled={busy} onPress={() => void save([], [{ folder: rule.folder, expected: rule.expected, showId: null }])}>Forget folder</Button>}
        </>}
      </Surface>
      <Surface material="inset" padding="tile" radius="tile" className="flex flex-col gap-2">
        <h3>File exceptions and corrections</h3>
        <p>{suspect.length} {suspect.length === 1 ? "link needs" : "links need"} review. Checking episode numbers makes no changes.</p>
        <Combobox<string> aria-label="File" placeholder="Choose a file" value={fileId} onValueChange={setFile}
          options={review.files.map((f) => ({ value: f.fileId, label: f.suspect ? `Review · ${f.path}` : f.path }))} />
        {file && <>
          <p>{file.episodeId ? title(file.episodeId) : "Unmatched"} · {file.locked ? "Locked" : "Automatic"}</p>
          <Choice key={file.fileId + file.expected} label="Episode" options={episodes} initial={file.episodeId} busy={busy}
            save={(id) => change(id, true, "Correct and lock episode")} />
          <div className="flex flex-wrap gap-2">
            <Button isDisabled={busy} onPress={() => change(file.episodeId, !file.locked, file.locked ? "Unlock" : "Manual exception")}>
              {file.locked ? "Unlock" : file.episodeId ? "Lock match" : "Keep unmatched"}
            </Button>
            {file.episodeId && <Button isDisabled={busy} onPress={() => change(null, true, "Unmatch and keep excluded")}>Unmatch and lock</Button>}
          </div>
        </>}
      </Surface>
      <div className="flex items-center justify-between"><h3>Match history</h3><Button isDisabled={busy} onPress={() => void refetch()}>Refresh</Button></div>
      {!review.history.length && <p>No decisions yet.</p>}
      {review.history.slice(0, limit).map((d) => (
        <Surface key={d.batchId + d.subject} material="inset" padding="tile" radius="tile" className="flex flex-col items-start gap-1 break-all">
          <strong>{paths.get(d.subject) ?? d.subject.replace(/^folder\//, "")}</strong>
          <p>{title(d.prior)} → {title(d.result)} {d.locked && "· Locked"}</p>
          <p>{d.reason} · {new Date(d.recordedAt).toLocaleString()}</p>
          <small>Actor {d.actorId} · Batch {d.batchId}</small>
          {d.current && <Button isDisabled={busy} onPress={() => setBatch(d.batchId)}>Undo batch</Button>}
        </Surface>
      ))}
      {review.history.length > limit && <Button onPress={() => setLimit(limit + 20)}>More history</Button>}
      <ConfirmDialog isOpen={!!batch} onOpenChange={(open) => !open && setBatch(null)} title="Undo this batch?"
        description={`Restore all ${review.history.filter((d) => d.batchId === batch).length} decisions together. Later edits block the entire undo.`}
        confirmLabel="Undo batch" isPending={undoing.loading}
        onConfirm={() => batch ? apply(() => undo({ variables: { libraryId, batchId: batch } })) : undefined} />
    </div>
  );
}
