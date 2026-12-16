import { useMutation } from "@apollo/client/react";
import { Button } from "glass-ux/button";
import { Dialog } from "glass-ux/dialog";
import { IconCheck, IconSearch, IconSparkle } from "glass-ux/icons";
import { ListRow } from "glass-ux/list-row";
import { toast } from "glass-ux/toast";
import { useState } from "react";

import { Artwork } from "@/components/ui";
import { AcquisitionReadinessPanel } from "@/features/acquisition/AcquisitionReadinessPanel";
import { useSearchOutcomeToast } from "@/features/acquisition/useSearchOutcomeToast";
import { ShowMonitoringDialog, monitoringSummary, type ShowMonitoringResult } from "@/features/acquisition/ShowMonitoringDialog";
import { ReleaseSearchDialog, type ReleaseTarget } from "@/features/downloads/ReleaseSearchDialog";
import {
  EntityAlbumUpdateDocument, EntityAudiobookUpdateDocument, EntityChapterUpdateManyDocument, EntityMovieUpdateDocument,
  SearchMissingDocument,
} from "@/graphql/generated/graphql";
import { assertSuccess, errorMessage } from "@/lib/graphql/errors";

export type AddedKind = "movie" | "show" | "audiobook" | "album";

/** A title that has just gone into a library, and what a release search needs to find it. */
export interface AddedTitle {
  kind: AddedKind;
  id: string;
  title: string;
  /** Its poster or cover, where the question is asked. */
  image?: string | null;
  libraryId: string;
  libraryName?: string;
  year?: number | null;
  imdbId?: string | null;
  author?: string | null;
  artist?: string | null;
}

const AUTOMATIC: Record<AddedKind, string> = {
  movie: "Grabs the best match as soon as one turns up.",
  show: "Choose seasons, episodes or new episodes as they air.",
  audiobook: "Grabs the best match as soon as one turns up.",
  album: "Grabs the best match as soon as one turns up.",
};

function scope(added: AddedTitle): ReleaseTarget {
  switch (added.kind) {
    case "movie": return { movieId: added.id };
    case "show": return { showId: added.id };
    case "album": return { albumId: added.id };
    default: return { audiobookId: added.id };
  }
}

/**
 * The one question left once a title is in a library: how to get a copy. Nothing downloads until
 * someone answers, and `onDone` runs whichever way they answer.
 */
export function AfterAddDialog({ added, onDone }: { added: AddedTitle | null; onDone: () => void }) {
  const [finding, setFinding] = useState(false);
  const [automating, setAutomating] = useState(false);
  // A show asks which episodes first (design.md Q157), then searches for those that are out.
  const [choosingEpisodes, setChoosingEpisodes] = useState(false);
  const [updateMovie] = useMutation(EntityMovieUpdateDocument);
  const [updateBook] = useMutation(EntityAudiobookUpdateDocument);
  const [updateAlbum] = useMutation(EntityAlbumUpdateDocument);
  const [updateChapters] = useMutation(EntityChapterUpdateManyDocument);
  const [searchMissing] = useMutation(SearchMissingDocument);
  const showOutcome = useSearchOutcomeToast();

  const searchNow = async (title: AddedTitle) => {
    const { data } = await searchMissing({ variables: { input: scope(title) } });
    const result = data?.searchMissing;
    if (result) showOutcome(result, title.title);
    else toast.warning("Automatic downloads are on, but the first search did not run");
  };

  const showChosen = async (result: ShowMonitoringResult) => {
    if (!added) return;
    const mode = result.show?.autoDownloadMode ?? "NONE";
    if (mode !== "NONE" && result.aired > 0) await searchNow(added);
    else toast.success(monitoringSummary(mode, result));
    onDone();
  };

  const automate = async () => {
    if (!added) return;
    if (added.kind === "show") {
      setChoosingEpisodes(true);
      return;
    }
    setAutomating(true);
    try {
      const { id } = added;
      if (added.kind === "movie") assertSuccess((await updateMovie({ variables: { id, input: { monitored: true, wanted: true } } })).data?.updateMovie, "Could not turn on downloads");
      else if (added.kind === "album") assertSuccess((await updateAlbum({ variables: { id, input: { autoDownload: true, autoDownloadMode: "WANTED" } } })).data?.updateAlbum, "Could not turn on downloads");
      else {
        assertSuccess((await updateBook({ variables: { id, input: { autoDownload: true, autoDownloadMode: "WANTED" } } })).data?.updateAudiobook, "Could not turn on downloads");
        // The grabber looks for chapters that are wanted. A book without any is searched as a whole.
        assertSuccess((await updateChapters({ variables: { where: { audiobookId: { eq: id } }, input: { wanted: true } } })).data?.updateChapters, "Could not turn on downloads");
      }
      await searchNow(added);
      onDone();
    } catch (error) {
      toast.danger(errorMessage(error));
    } finally {
      setAutomating(false);
    }
  };

  return (
    <>
      <Dialog.Root open={Boolean(added) && !finding && !choosingEpisodes} onOpenChange={(open) => { if (!open && added) onDone(); }}>
        <Dialog.Popup size="md">
          <Dialog.Header title={`${added?.title} is in your library`} icon={added?.image ? undefined : <IconCheck />} media={added?.image ? <Artwork src={added.image} alt="" aspect={added.kind === "album" ? "square" : "poster"} displayWidth={96} className="w-12 shrink-0 rounded-md" /> : undefined} subtitle={`Added to ${added?.libraryName ?? "your library"}. Nothing has downloaded yet.`} />
          <Dialog.Body className="flex flex-col gap-3">
            <p className="text-body-sm text-muted">Do you want to download it now?</p>
            <div className="flex flex-col gap-1">
              <ListRow icon={<IconSearch />} title="Choose a release" meta="See what's available and pick one yourself." disabled={automating} onClick={() => setFinding(true)} />
              <ListRow icon={<IconSparkle />} title="Download automatically" meta={added ? AUTOMATIC[added.kind] : undefined} disabled={automating} onClick={() => void automate()} />
            </div>
            <AcquisitionReadinessPanel input={added ? scope(added) : undefined} skip={!added} />
          </Dialog.Body>
          <Dialog.Footer>
            <Button variant="ghost" disabledReason={automating ? "Turning on downloads" : undefined} onClick={onDone}>Not now</Button>
          </Dialog.Footer>
        </Dialog.Popup>
      </Dialog.Root>

      {added?.kind === "show" ? (
        <ShowMonitoringDialog
          open={choosingEpisodes}
          onOpenChange={(open) => { if (!open) setChoosingEpisodes(false); }}
          showId={added.id}
          showName={added.title}
          mode="ALL"
          confirmLabel="Download automatically"
          onSaved={showChosen}
        />
      ) : null}

      {added ? (
        <ReleaseSearchDialog
          isOpen={finding}
          onOpenChange={(open) => { if (!open) { setFinding(false); onDone(); } }}
          query={added.title}
          year={added.year}
          imdbId={added.imdbId}
          author={added.author}
          artist={added.artist}
          album={added.kind === "album" ? added.title : undefined}
          libraryId={added.libraryId}
          target={scope(added)}
        />
      ) : null}
    </>
  );
}
