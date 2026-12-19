import { useMutation, useQuery } from "@apollo/client/react";
import { Checkbox } from "glass-ux/checkbox";
import { Combobox } from "glass-ux/combobox";
import { SearchField } from "glass-ux/input";
import { useState } from "react";

import { Button, Spinner } from "@/components/ui";
import {
  ApplySeriesMatchDocument,
  PreviewSeriesMatchDocument,
  SearchMatchSeriesDocument,
  type ApplySeriesMatchMutation,
  type PreviewSeriesMatchQuery,
  type SeriesMatchSelection,
} from "@/graphql/generated/graphql";
import { showPoster } from "@/lib/artwork";
import { errorMessage } from "@/lib/graphql/errors";

interface Props {
  fileId: string;
  suggestion: string;
  onMatched?: () => void;
}

export function SeriesMatcher({ fileId, suggestion, onMatched }: Props) {
  const [term, setTerm] = useState(suggestion);
  const [search, setSearch] = useState({ query: suggestion, online: false });
  const [show, setShow] = useState<{ id: string; name: string } | null>(null);
  const { data, error, loading } = useQuery(SearchMatchSeriesDocument, {
    variables: { fileId, ...search },
    skip: !search.query,
    fetchPolicy: "no-cache",
  });
  const result = data?.searchMatchSeries;
  if (show) return <Review fileId={fileId} show={show} back={() => setShow(null)} onMatched={onMatched} />;
  return (
    <div className="grid min-w-0 gap-3" data-nav-section="series-search">
      <form
        className="flex flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          setSearch({ query: term.trim(), online: false });
        }}
      >
        <SearchField
          aria-label="Series title or TVDB ID"
          placeholder="Title, TVDB ID or URL"
          value={term}
          onValueChange={setTerm}
          className="w-full min-w-0"
        />
        <Button type="submit" isDisabled={!term.trim()}>
          Search library
        </Button>
        <Button type="button" isDisabled={!term.trim()} onPress={() => setSearch({ query: term.trim(), online: true })}>
          Include online
        </Button>
      </form>
      {error && <p role="alert">{errorMessage(error)}</p>}
      {loading && <Spinner size={24} />}
      <div role="status" className="text-label-sm text-muted">
        {result?.notices.map((message) => (
          <p key={message}>{message}</p>
        ))}
        {result && !result.hits.length && <p>No results for “{search.query}”</p>}
      </div>
      {result?.hits.map((hit) => (
        <div
          key={hit.showId ?? [hit.tvmazeId, hit.tvdbId, hit.name].join("-")}
          className="flex min-w-0 flex-wrap items-center gap-2"
        >
          {(hit.showId || hit.artwork?.startsWith("https://")) && (
            <img
              loading="lazy"
              src={hit.showId ? showPoster({ id: hit.showId }) : hit.artwork!}
              referrerPolicy="no-referrer"
              alt=""
              className="h-16 w-11 rounded-sm object-cover"
            />
          )}
          <div className="min-w-0 flex-1 [overflow-wrap:anywhere]">
            <p className="text-title-sm">{[hit.name, hit.year].filter(Boolean).join(" · ")}</p>
            <p className="text-label-sm text-muted">
              {[
                hit.network,
                hit.country,
                hit.tvmazeId && `TVmaze ${hit.tvmazeId}`,
                hit.tvdbId && `TVDB ${hit.tvdbId}`,
                hit.imdbId,
              ]
                .filter(Boolean)
                .join(" · ")}
            </p>
          </div>
          {hit.showId ? (
            <Button
              size="sm"
              aria-label={`Preview ${hit.name}`}
              onPress={() => setShow({ id: hit.showId!, name: hit.name })}
            >
              Preview
            </Button>
          ) : (
            <p className="basis-full text-label-sm text-muted">Online only · Add this series to the library first.</p>
          )}
        </div>
      ))}
    </div>
  );
}

type Plan = PreviewSeriesMatchQuery["previewSeriesMatch"];
type ReviewProps = Omit<Props, "suggestion"> & { show: { id: string; name: string }; back: () => void };

function Review(props: ReviewProps) {
  const { data, error, refetch } = useQuery(PreviewSeriesMatchDocument, {
    variables: { fileId: props.fileId, showId: props.show.id },
    fetchPolicy: "no-cache",
  });
  const [version, setVersion] = useState(0);
  if (data)
    return (
      <SeriesRows
        key={version}
        {...props}
        plan={data.previewSeriesMatch}
        refresh={async () => {
          await refetch();
          setVersion((v) => v + 1);
        }}
      />
    );
  return error ? (
    <div role="alert">
      {errorMessage(error)} <Button onPress={props.back}>Back</Button>
    </div>
  ) : (
    <Spinner size={24} />
  );
}

export function SeriesRows({
  plan,
  fileId,
  show,
  onMatched,
  back,
  refresh,
}: ReviewProps & { plan: Plan; refresh: () => Promise<void> }) {
  const [folder, setFolder] = useState(false);
  const [choices, setChoices] = useState<Record<string, string | null>>({});
  const [selected, setSelected] = useState<string[]>([fileId]);
  const [outcomes, setOutcomes] = useState<ApplySeriesMatchMutation["applySeriesMatch"]>([]);
  const [failure, setFailure] = useState("");
  const [apply, { loading }] = useMutation(ApplySeriesMatchDocument);
  const linked = new Set(
    outcomes
      .filter((o) => o.success)
      .map((o) => choices[o.fileId] ?? plan.rows.find((row) => row.fileId === o.fileId)?.episodeId),
  );
  const options = plan.episodes.filter((e) => !linked.has(e.episodeId)).map((e) => ({ value: e.episodeId, label: e.label }));
  const rows = plan.rows
    .filter((row) => folder || row.fileId === fileId)
    .map((row) => ({
      ...row,
      target: choices[row.fileId] === undefined ? row.episodeId : choices[row.fileId],
      outcome: outcomes.find((o) => o.fileId === row.fileId),
    }));
  const input: SeriesMatchSelection[] = [];
  for (const row of rows) {
    const episode = plan.episodes.find((e) => e.episodeId === row.target);
    if (!row.excluded && !row.outcome && selected.includes(row.fileId) && episode) {
      input.push({
        fileId: row.fileId,
        revision: row.revision,
        episodeId: episode.episodeId,
        episodeRevision: episode.revision,
      });
    }
  }
  const missing = rows.some(
    (row) => !row.excluded && !row.outcome && selected.includes(row.fileId) && (!row.target || linked.has(row.target)),
  );
  const duplicate = new Set(input.map((r) => r.episodeId)).size !== input.length;
  const submit = async () => {
    try {
      const { data } = await apply({ variables: { fileId, showId: show.id, rows: input } });
      if (!data) throw new Error("No response. Refresh before retrying.");
      setOutcomes((previous) => [...previous, ...data.applySeriesMatch]);
      setSelected([]);
      if (data.applySeriesMatch.some((o) => o.success)) onMatched?.();
    } catch (error) {
      setFailure(errorMessage(error));
    }
  };
  return (
    <div className="grid min-w-0 gap-3 [overflow-wrap:anywhere]" data-nav-section="series-preview">
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" onPress={back} isDisabled={loading}>
          Back
        </Button>
        <p className="text-title-sm">{show.name}</p>
      </div>
      {folder && <p className="text-label-sm text-muted">{plan.folder}</p>}
      {rows.map((row) => {
        const name = row.path.slice(plan.folder.length).replace(/^[\\/]/, "");
        return (
          <div key={row.fileId} className="grid min-w-0 gap-1">
            {row.excluded || row.outcome ? (
              <p>{name}</p>
            ) : (
              <>
                <Checkbox
                  label={name}
                  disabled={loading}
                  checked={selected.includes(row.fileId)}
                  onCheckedChange={(checked) =>
                    setSelected((ids) => (checked ? [...ids, row.fileId] : ids.filter((id) => id !== row.fileId)))
                  }
                />
                <Combobox<string>
                  aria-label={`Episode for ${name}`}
                  options={options}
                  value={linked.has(row.target) ? null : (row.target ?? null)}
                  disabled={loading}
                  onValueChange={(value) => setChoices((prev) => ({ ...prev, [row.fileId]: value }))}
                />
              </>
            )}
            <p role="status" className="text-label-sm text-muted">
              {row.outcome
                ? row.outcome.success
                  ? "Linked"
                  : row.outcome.error
                : row.target && linked.has(row.target)
                  ? "Episode already linked"
                  : choices[row.fileId] !== undefined
                    ? "Manual selection"
                    : row.reason}
            </p>
          </div>
        );
      })}
      {missing && <p role="status">Choose an available episode for every selected file.</p>}
      {duplicate && <p role="alert">Choose a different episode for each selected file.</p>}
      {input.length > 200 && <p role="alert">Select up to 200 files at a time.</p>}
      {failure && <p role="alert">{failure}</p>}
      <div className="flex flex-wrap gap-2">
        {!folder && plan.rows.length > 1 && (
          <Button isDisabled={loading} onPress={() => setFolder(true)}>
            Preview {plan.rows.length - 1} siblings
          </Button>
        )}
        {Boolean(failure || outcomes.length) && (
          <Button isDisabled={loading} onPress={() => void refresh().catch((e) => setFailure(errorMessage(e)))}>
            Refresh preview
          </Button>
        )}
        <Button
          variant="primary"
          isPending={loading}
          isDisabled={!!failure || missing || !input.length || input.length > 200 || duplicate}
          onPress={() => void submit()}
        >
          Link selected ({input.length})
        </Button>
      </div>
    </div>
  );
}
