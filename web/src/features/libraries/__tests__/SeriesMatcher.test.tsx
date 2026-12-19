import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ActionProvider } from "glass-ux/actions";
import { TooltipProvider } from "glass-ux/tooltip";
import { expect, it, vi } from "vitest";

import { PreviewSeriesMatchDocument } from "@/graphql/generated/graphql";
import { SeriesMatcher, SeriesRows } from "../SeriesMatcher";

const apply = vi.hoisted(() => vi.fn());
const query = vi.hoisted(() => vi.fn());
vi.mock("@apollo/client/react", () => ({ useQuery: query, useMutation: () => [apply, { loading: false }] }));
Element.prototype.getAnimations ??= () => [];

function review(duplicate = false, multi = false, more: string[] = []) {
  const onMatched = vi.fn();
  const plan = {
    folder: "/Sample",
    folderRevision: "rule-token",
    rememberedNumbering: null,
    rows: ["one", "two", "three", ...more].map((id) => ({
      fileId: id,
      revision: id,
      path: `/Sample/${id}-${"x".repeat(80)}.mkv`,
      episodeIds: multi && id === "one" ? ["one", "two"] : [duplicate ? "one" : id],
      episodeId: duplicate ? "one" : id,
      reason: id === "three" ? "Protected" : "From path",
      excluded: id === "three",
    })),
    episodes: ["one", "two", ...more].map((id) => ({ episodeId: id, label: id, revision: id })),
  };
  render(
    <TooltipProvider>
      <ActionProvider>
        <div style={{ width: 320 }}>
          <SeriesRows
            plan={plan}
            numbering={{ order: "AIRED", seasonOffset: 0, episodeOffset: 0 }}
            fileId="one"
            show={{ id: "show", name: "Sample" }}
            onMatched={onMatched}
            back={vi.fn()}
            refresh={vi.fn()}
          />
        </div>
      </ActionProvider>
    </TooltipProvider>,
  );
  return onMatched;
}

it("offers siblings after a single link and keeps protected rows read only", async () => {
  const onMatched = review();
  apply.mockResolvedValueOnce({ data: { applySeriesMatch: [{ fileId: "one", success: true }] } });
  expect(screen.getByRole("combobox", { name: /Episode for one/ })).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Link selected (1)" }));
  expect(await screen.findByText("Linked")).toBeInTheDocument();
  expect(onMatched).toHaveBeenCalledOnce();
  await userEvent.click(screen.getByRole("button", { name: /Preview 2 siblings/ }));
  expect(screen.getByText("Protected")).toBeInTheDocument();
  expect(screen.getAllByRole("checkbox")).toHaveLength(1);
  expect(screen.getByRole("checkbox")).not.toBeChecked();
});

it("submits only selected revisions and reports a stale batch without claiming any links", async () => {
  review();
  apply.mockResolvedValueOnce({
    data: {
      applySeriesMatch: [
        { fileId: "one", success: false, error: "Preview changed" },
        { fileId: "two", success: false, error: "Preview changed" },
      ],
    },
  });
  await userEvent.click(screen.getByRole("button", { name: /Preview 2 siblings/ }));
  await userEvent.click(screen.getByRole("checkbox", { name: /two-/ }));
  await userEvent.click(screen.getByRole("button", { name: "Link selected (2)" }));
  expect(await screen.findByText("Preview changed")).toBeInTheDocument();
  expect(screen.queryByText("Linked")).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Refresh preview" })).toBeEnabled();
  expect(apply).toHaveBeenLastCalledWith({
    variables: {
      fileId: "one",
      showId: "show",
      rows: ["one", "two"].map((id) => ({ fileId: id, episodeId: id, revision: id, episodeRevision: id })),
    },
  });
});

it("blocks duplicate targets", async () => {
  review(true);
  await userEvent.click(screen.getByRole("button", { name: /Preview 2 siblings/ }));
  await userEvent.click(screen.getByRole("checkbox", { name: /two-/ }));
  expect(screen.getByRole("button", { name: "Link selected (2)" })).toBeDisabled();
  expect(screen.getByRole("alert")).toHaveTextContent("different episode");
});

it("keeps suggested searches local and reports unavailable providers on explicit online search", async () => {
  query.mockImplementation((_doc, { variables }) => ({
    data: {
      searchMatchSeries: {
        notices: variables.online ? ["TheTVDB · access denied"] : [],
        hits: variables.online
          ? [{ name: "Remote", tvmazeId: 27, country: "AU" }]
          : [{ name: "Sample", showId: "local" }],
      },
    },
  }));
  render(
    <TooltipProvider>
      <ActionProvider>
        <SeriesMatcher libraryId="library" fileId="one" suggestion="Sample" />
      </ActionProvider>
    </TooltipProvider>,
  );
  expect(screen.getByRole("button", { name: "Preview Sample" })).toBeEnabled();
  expect(query).toHaveBeenLastCalledWith(
    expect.anything(),
    expect.objectContaining({
      variables: { fileId: "one", query: "Sample", online: false },
    }),
  );
  const field = screen.getByLabelText("Series title or TVDB ID");
  await userEvent.clear(field);
  await userEvent.type(field, "tvdb:42");
  await userEvent.click(screen.getByRole("button", { name: "Include online" }));
  expect(query).toHaveBeenLastCalledWith(
    expect.anything(),
    expect.objectContaining({
      variables: { fileId: "one", query: "tvdb:42", online: true },
    }),
  );
  expect(screen.getByText(/access denied/)).toBeInTheDocument();
  expect(screen.getByText(/Online only/)).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: /Preview/ })).toBeNull();
  apply.mockResolvedValueOnce({ data: { addTvShow: { success: false, error: "Import unavailable" } } });
  await userEvent.click(screen.getByRole("button", { name: "Add Remote and preview" }));
  expect(apply).toHaveBeenLastCalledWith({
    variables: { libraryId: "library", input: { tvmazeId: 27, autoDownloadMode: "NONE" } },
  });
  expect(await screen.findByRole("alert")).toHaveTextContent("Import unavailable");
});

it("remembers a folder only with consent and includes every episode revision", async () => {
  review(false, true);
  apply.mockResolvedValueOnce({ data: { applySeriesMatch: [{ fileId: "one", success: true }] } });
  expect(screen.getByText("Also links two")).toBeInTheDocument();
  const remember = screen.getByRole("checkbox", { name: /Remember this folder/ });
  expect(remember).not.toBeChecked();
  await userEvent.click(remember);
  await userEvent.click(screen.getByRole("button", { name: "Link selected (1)" }));
  expect(apply).toHaveBeenLastCalledWith({
    variables: {
      fileId: "one",
      showId: "show",
      rememberFolderRevision: "rule-token",
      numbering: { order: "AIRED", seasonOffset: 0, episodeOffset: 0 },
      rows: [
        {
          fileId: "one",
          episodeId: "one",
          revision: "one",
          episodeRevision: "one",
          extraEpisodeIds: ["two"],
          extraEpisodeRevisions: ["two"],
        },
      ],
    },
  });
});

it("selects proposed siblings together and blocks overlapping ranges", async () => {
  review(false, true);
  await userEvent.click(screen.getByRole("button", { name: /Preview 2 siblings/ }));
  await userEvent.click(screen.getByRole("button", { name: "Select all proposed matches" }));
  expect(screen.getByRole("button", { name: "Link selected (2)" })).toBeDisabled();
  expect(screen.getByRole("alert")).toHaveTextContent("different episode");
});

it("allows removing a parsed extra episode before confirming the batch", async () => {
  review(false, true);
  await userEvent.click(screen.getByRole("button", { name: /Remove two from one/ }));
  expect(screen.queryByText("Also links two")).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: /Preview 2 siblings/ }));
  await userEvent.click(screen.getByRole("button", { name: "Select all proposed matches" }));
  expect(screen.getByRole("button", { name: "Link selected (2)" })).toBeEnabled();
});

it("opens a new show with saved numbering and requires a preview before applying changed offsets", async () => {
  const saved = { __typename: "RememberedNumbering", order: "AIRED", seasonOffset: 1, episodeOffset: 2 };
  query.mockImplementation((_doc, { variables }) => ({
    data: variables.showId
      ? {
          previewSeriesMatch: {
            folder: "/Sample",
            folderRevision: "rule-token",
            rememberedNumbering: saved,
            rows: [
              {
                fileId: "one",
                path: "/Sample/1.mkv",
                episodeId: "first",
                episodeIds: ["first"],
                revision: "file-rev",
                excluded: false,
                reason: "From path",
              },
            ],
            episodes: [{ episodeId: "first", label: "First", revision: "ep-rev" }],
          },
        }
      : { searchMatchSeries: { notices: [], hits: [{ name: "Sample", tvmazeId: 33 }] } },
  }));
  apply.mockResolvedValueOnce({ data: { addTvShow: { success: true, show: { id: "created" } } } });
  render(
    <TooltipProvider>
      <ActionProvider>
        <SeriesMatcher libraryId="library" fileId="one" suggestion="Sample" />
      </ActionProvider>
    </TooltipProvider>,
  );
  await userEvent.click(screen.getByRole("button", { name: "Add Sample and preview" }));
  expect(await screen.findByText(/Saved folder order/)).toHaveTextContent("Season offset 1");
  expect(query).toHaveBeenCalledWith(
    PreviewSeriesMatchDocument,
    expect.objectContaining({
      variables: { fileId: "one", showId: "created", numbering: null },
    }),
  );
  const offset = screen.getByLabelText("Episode offset");
  await userEvent.click(offset);
  await userEvent.keyboard("{ArrowUp}");
  expect(screen.getByRole("button", { name: "Link selected (1)" })).toBeDisabled();
  await userEvent.click(screen.getByRole("button", { name: "Update preview" }));
  expect(query).toHaveBeenCalledWith(
    PreviewSeriesMatchDocument,
    expect.objectContaining({
      variables: { fileId: "one", showId: "created", numbering: { order: "AIRED", seasonOffset: 1, episodeOffset: 3 } },
    }),
  );
});

it("preserves selected proposals across pages without rendering the entire folder", async () => {
  review(
    false,
    false,
    Array.from({ length: 12 }, (_, i) => `extra-${i}`),
  );
  await userEvent.click(screen.getByRole("button", { name: "Preview 14 siblings" }));
  expect(screen.getByRole("navigation", { name: "Series files" })).toBeInTheDocument();
  expect(screen.queryByRole("checkbox", { name: /extra-11-/ })).not.toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", { name: "Select all proposed matches" }));
  expect(screen.getByRole("button", { name: "Link selected (14)" })).toBeEnabled();
  await userEvent.click(screen.getByRole("button", { name: "Clear selection" }));
  expect(screen.getByRole("button", { name: "Link selected (0)" })).toBeDisabled();
});
