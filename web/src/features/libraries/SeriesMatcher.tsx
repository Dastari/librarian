import { useMutation, useQuery } from "@apollo/client/react";
import { Checkbox } from "glass-ux/checkbox";
import { Combobox } from "glass-ux/combobox";
import { NumberField } from "glass-ux/number-field";
import { Pagination } from "glass-ux/pagination";
import { Select } from "glass-ux/select";
import { SearchField } from "glass-ux/input";
import { useState } from "react";

import { Button, Spinner } from "@/components/ui";
import {
  AddTvShowDocument,
  type NumberingOptions,
  ApplySeriesMatchDocument,
  PreviewSeriesMatchDocument,
  SearchMatchSeriesDocument,
  type ApplySeriesMatchMutation,
  type PreviewSeriesMatchQuery,
  type SeriesMatchSelection,
} from "@/graphql/generated/graphql";
import { showPoster } from "@/lib/artwork";
import { assertSuccess, errorMessage } from "@/lib/graphql/errors";

interface Props {
  fileId: string;
  suggestion: string;
  onMatched?: () => void;
}

export function SeriesMatcher({ libraryId, fileId, suggestion, onMatched }: Props & { libraryId: string }) {
  const [addShow, { loading: adding }] = useMutation(AddTvShowDocument);
  const [addError, setAddError] = useState("");
  const [term, setTerm] = useState(suggestion);
  const [search, setSearch] = useState({ query: suggestion, online: false });
  const [show, setShow] = useState<{ id: string; name: string } | null>(null);
  const { data, error, loading } = useQuery(SearchMatchSeriesDocument, {
    variables: { fileId, ...search },
    skip: !search.query,
    fetchPolicy: "no-cache",
  });
  const result = data?.searchMatchSeries;
  const add = async (tvmazeId: number, name: string) => {
    setAddError("");
    try {
      const { data } = await addShow({ variables: { libraryId, input: { tvmazeId, autoDownloadMode: "NONE" } } });
      const id = assertSuccess(data?.addTvShow, "Could not add show").show?.id;
      if (!id) throw new Error("Show ID unavailable. Search the library again.");
      setShow({ id, name });
      setSearch({ query: name, online: false });
      setTerm(name);
    } catch (error) {
      setAddError(errorMessage(error));
    }
  };
  if (show) return <Review fileId={fileId} show={show} back={() => setShow(null)} onMatched={onMatched} />;
  return (
    <div className="grid min-w-0 gap-3" data-nav-section="series-search">
      <form
        className="flex flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          setAddError("");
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
        <Button
          type="button"
          isDisabled={!term.trim()}
          onPress={() => {
            setAddError("");
            setSearch({ query: term.trim(), online: true });
          }}
        >
          Include online
        </Button>
      </form>
      {error && <p role="alert">{errorMessage(error)}</p>}
      {addError && <p role="alert">{addError}</p>}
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
              isDisabled={adding}
              aria-label={`Preview ${hit.name}`}
              onPress={() => setShow({ id: hit.showId!, name: hit.name })}
            >
              Preview
            </Button>
          ) : hit.tvmazeId ? (
            <div className="grid gap-1">
              <Button
                size="sm"
                isDisabled={adding}
                aria-label={`Add ${hit.name} and preview`}
                onPress={() => void add(hit.tvmazeId!, hit.name)}
              >
                Add and preview
              </Button>
              <p className="text-label-sm text-muted">Online only · Downloads off</p>
            </div>
          ) : hit.tvdbId && search.query !== `tvdb:${hit.tvdbId}` ? (
            <Button
              size="sm"
              isDisabled={adding}
              onPress={() => {
                const query = `tvdb:${hit.tvdbId}`;
                setTerm(query);
                setSearch({ query, online: true });
              }}
            >
              Find TVmaze ID
            </Button>
          ) : (
            <p className="basis-full text-label-sm text-muted">Online only · No TVmaze ID available for import.</p>
          )}
        </div>
      ))}
    </div>
  );
}

type Plan = PreviewSeriesMatchQuery["previewSeriesMatch"];
type ReviewProps = Omit<Props, "suggestion"> & { show: { id: string; name: string }; back: () => void };

function Review(props: ReviewProps) {
  const [numbering, setNumbering] = useState<NumberingOptions | null>(null);
  const { data, error, refetch, loading } = useQuery(PreviewSeriesMatchDocument, {
    variables: { fileId: props.fileId, showId: props.show.id, numbering },
    fetchPolicy: "no-cache",
  });
  const [version, setVersion] = useState(0);
  const saved = data?.previewSeriesMatch.rememberedNumbering;
  // Keep Apollo metadata out of the mutation input when restoring a saved rule.
  const effective = numbering ?? {
    order: saved?.order ?? "AIRED",
    seasonOffset: saved?.seasonOffset ?? 0,
    episodeOffset: saved?.episodeOffset ?? 0,
  };
  if (data && !loading)
    return (
      <SeriesRows
        key={version}
        numbering={effective}
        renumber={(next) => {
          setNumbering(next);
          setVersion((v) => v + 1);
        }}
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
  numbering,
  renumber,
}: ReviewProps & {
  numbering?: NumberingOptions;
  renumber?: (next: NumberingOptions) => void;
  plan: Plan;
  refresh: () => Promise<void>;
}) {
  const [remember, setRemember] = useState(false);
  const [draft, setDraft] = useState(numbering);
  const [page, setPage] = useState(0);
  const [folder, setFolder] = useState(false);
  const [choices, setChoices] = useState<Record<string, string | null>>({});
  const [extraChoices, setExtraChoices] = useState<Record<string, string[]>>({});
  const [selected, setSelected] = useState<string[]>([fileId]);
  const [outcomes, setOutcomes] = useState<ApplySeriesMatchMutation["applySeriesMatch"]>([]);
  const [failure, setFailure] = useState("");
  const [apply, { loading }] = useMutation(ApplySeriesMatchDocument);
  const linked = new Set(
    outcomes
      .filter((o) => o.success)
      .flatMap((o) => {
        const row = plan.rows.find((row) => row.fileId === o.fileId);
        return [
          choices[o.fileId] ?? row?.episodeId ?? null,
          ...(extraChoices[o.fileId] ?? row?.episodeIds.slice(1) ?? []),
        ];
      }),
  );
  const options = plan.episodes
    .filter((e) => !linked.has(e.episodeId))
    .map((e) => ({ value: e.episodeId, label: e.label }));
  const rows = plan.rows
    .filter((row) => folder || row.fileId === fileId)
    .map((row) => ({
      ...row,
      target: choices[row.fileId] === undefined ? row.episodeId : choices[row.fileId],
      extras: extraChoices[row.fileId] ?? row.episodeIds.slice(1),
      outcome: outcomes.find((o) => o.fileId === row.fileId),
    }));
  const pageSize = 12;
  const visible = rows.slice(page * pageSize, (page + 1) * pageSize);
  const proposed = rows
    .filter(
      (r) => !r.excluded && !r.outcome && r.target && !linked.has(r.target) && r.extras.every((id) => !linked.has(id)),
    )
    .map((r) => r.fileId);
  const input: SeriesMatchSelection[] = [];
  let unavailable = false;
  for (const row of rows) {
    const episode = plan.episodes.find((e) => e.episodeId === row.target);
    if (!row.excluded && !row.outcome && selected.includes(row.fileId) && episode) {
      const revisions = row.extras.map((id) => plan.episodes.find((e) => e.episodeId === id)?.revision);
      if (revisions.some((r) => !r) || row.extras.some((id) => linked.has(id))) unavailable = true;
      input.push({
        ...(row.extras.length
          ? { extraEpisodeIds: row.extras, extraEpisodeRevisions: revisions.filter((value) => value !== undefined) }
          : {}),
        fileId: row.fileId,
        revision: row.revision,
        episodeId: episode.episodeId,
        episodeRevision: episode.revision,
      });
    }
  }
  const missing =
    unavailable ||
    rows.some(
      (row) =>
        !row.excluded && !row.outcome && selected.includes(row.fileId) && (!row.target || linked.has(row.target)),
    );
  const targets = input.flatMap((r) => [r.episodeId, ...(r.extraEpisodeIds ?? [])]);
  const duplicate = new Set(targets).size !== targets.length;
  const changed =
    draft?.order !== numbering?.order ||
    draft?.seasonOffset !== numbering?.seasonOffset ||
    draft?.episodeOffset !== numbering?.episodeOffset;
  const submit = async () => {
    try {
      const { data } = await apply({
        variables: {
          fileId,
          showId: show.id,
          rows: input,
          ...(remember && plan.folderRevision ? { rememberFolderRevision: plan.folderRevision, numbering } : {}),
        },
      });
      if (!data) throw new Error("No response. Refresh before retrying.");
      const failed = data.applySeriesMatch.find((row) => !row.success);
      if (failed) throw new Error(failed.error || "Batch not saved. Refresh the preview.");
      if (data.applySeriesMatch.length !== input.length) throw new Error("Incomplete response. Refresh the preview.");
      setOutcomes((previous) => [...previous, ...data.applySeriesMatch]);
      setSelected([]);
      setRemember(false);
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
      {draft && renumber && (
        <div className="flex flex-wrap items-end gap-2">
          <div>
            <p className="text-label-sm">Episode order</p>
            <Select<NumberingOptions["order"]>
              aria-label="Episode order"
              disabled={loading}
              options={[
                { value: "AIRED", label: "Aired" },
                { value: "ABSOLUTE", label: "Absolute" },
              ]}
              value={draft.order}
              onValueChange={(order) =>
                order && setDraft({ ...draft, order, seasonOffset: order === "ABSOLUTE" ? 0 : draft.seasonOffset })
              }
            />
          </div>
          {(["seasonOffset", "episodeOffset"] as const).map((key) => {
            const label = key === "seasonOffset" ? "Season offset" : "Episode offset";
            return (
              <div key={key} className="w-36">
                <p className="text-label-sm">{label}</p>
                <NumberField
                  aria-label={label}
                  min={-9999}
                  max={9999}
                  step={1}
                  disabled={loading || (key === "seasonOffset" && draft.order === "ABSOLUTE")}
                  value={draft[key]}
                  onValueChange={(v) => setDraft({ ...draft, [key]: v ?? 0 })}
                />
              </div>
            );
          })}
          <Button size="sm" isDisabled={!changed || loading} onPress={() => renumber(draft)}>
            Update preview
          </Button>
        </div>
      )}
      {plan.rememberedNumbering && (
        <p className="text-label-sm text-muted">
          Saved folder order · {plan.rememberedNumbering.order.toLowerCase()} · Season offset{" "}
          {plan.rememberedNumbering.seasonOffset} · Episode offset {plan.rememberedNumbering.episodeOffset}
        </p>
      )}
      {changed && <p role="status">Updating the preview resets your selections.</p>}
      {(folder || plan.folderRevision) && <p className="text-label-sm text-muted">{plan.folder}</p>}
      {plan.folderRevision && !outcomes.length && (
        <Checkbox
          checked={remember}
          disabled={loading}
          onCheckedChange={(checked) => setRemember(Boolean(checked))}
          label={`Remember this folder for ${show.name} on future scans`}
        />
      )}
      {folder && (
        <div className="flex flex-wrap gap-2">
          <Button
            size="sm"
            isDisabled={loading || !proposed.length}
            onPress={() => setSelected(proposed.slice(0, 200))}
          >
            {proposed.length > 200 ? "Select first 200 proposed matches" : "Select all proposed matches"}
          </Button>
          <Button size="sm" isDisabled={loading || !selected.length} onPress={() => setSelected([])}>
            Clear selection
          </Button>
        </div>
      )}
      {rows.length > pageSize && (
        <Pagination
          compact
          label="Series files"
          pageSize={pageSize}
          pageRows={visible.length}
          rowCount={rows.length}
          pageIndex={page}
          onPageChange={setPage}
          disabled={loading}
        />
      )}
      {visible.map((row) => {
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
                  value={row.target && !linked.has(row.target) ? row.target : null}
                  disabled={loading}
                  onValueChange={(value) => setChoices((prev) => ({ ...prev, [row.fileId]: value }))}
                />
                {row.target && row.extras.length < 31 && selected.includes(row.fileId) && (
                  <Combobox<string>
                    aria-label={`Additional episode for ${name}`}
                    placeholder="Add another episode…"
                    options={options.filter(({ value }) => value !== row.target && !row.extras.includes(value))}
                    value={null}
                    disabled={loading}
                    onValueChange={(id) => {
                      if (id) setExtraChoices((prev) => ({ ...prev, [row.fileId]: [...row.extras, id] }));
                    }}
                  />
                )}
              </>
            )}
            {row.extras.map((id) => {
              const label = plan.episodes.find((episode) => episode.episodeId === id)?.label ?? id;
              return (
                <div key={id} className="flex flex-wrap items-center gap-1">
                  <p className="text-label-sm">
                    {row.outcome?.success ? "Also linked" : "Also links"} {label}
                  </p>
                  {!row.excluded && !row.outcome && (
                    <Button
                      size="sm"
                      isDisabled={loading}
                      aria-label={`Remove ${label} from ${name}`}
                      onPress={() =>
                        setExtraChoices((prev) => ({
                          ...prev,
                          [row.fileId]: row.extras.filter((value) => value !== id),
                        }))
                      }
                    >
                      Remove
                    </Button>
                  )}
                </div>
              );
            })}
            <p role="status" className="text-label-sm text-muted">
              {row.outcome
                ? row.outcome.success
                  ? "Linked"
                  : row.outcome.error
                : row.target && linked.has(row.target)
                  ? "Episode already linked"
                  : choices[row.fileId] !== undefined || extraChoices[row.fileId] !== undefined
                    ? "Manual selection"
                    : row.reason}
            </p>
          </div>
        );
      })}
      {rows.length > pageSize && <p role="status">{input.length} selected across all pages</p>}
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
          isDisabled={changed || !!failure || missing || !input.length || input.length > 200 || duplicate}
          onPress={() => void submit()}
        >
          Link selected ({input.length})
        </Button>
      </div>
    </div>
  );
}
