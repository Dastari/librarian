import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ActionProvider } from "glass-ux/actions";
import { TooltipProvider } from "glass-ux/tooltip";
import { expect, it, vi } from "vitest";

import { SeriesMatcher, SeriesRows } from "../SeriesMatcher";

const apply = vi.hoisted(() => vi.fn());
const query = vi.hoisted(() => vi.fn());
vi.mock("@apollo/client/react", () => ({ useQuery: query, useMutation: () => [apply, { loading: false }] }));
Element.prototype.getAnimations ??= () => [];

function review(duplicate = false) {
  const onMatched = vi.fn();
  const plan = {
    folder: "/Sample",
    rows: ["one", "two", "three"].map((id) => ({
      fileId: id,
      revision: id,
      path: `/Sample/${id}-${"x".repeat(80)}.mkv`,
      episodeId: duplicate ? "one" : id,
      reason: id === "three" ? "Protected" : "From path",
      excluded: id === "three",
    })),
    episodes: ["one", "two"].map((id) => ({ episodeId: id, label: id, revision: id })),
  };
  render(
    <TooltipProvider>
      <ActionProvider>
        <div style={{ width: 320 }}>
          <SeriesRows
            plan={plan}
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

it("submits only selected revisions and reports a stale sibling independently", async () => {
  review();
  apply.mockResolvedValueOnce({
    data: {
      applySeriesMatch: [
        { fileId: "one", success: true },
        { fileId: "two", success: false, error: "Preview changed" },
      ],
    },
  });
  await userEvent.click(screen.getByRole("button", { name: /Preview 2 siblings/ }));
  await userEvent.click(screen.getByRole("checkbox", { name: /two-/ }));
  await userEvent.click(screen.getByRole("button", { name: "Link selected (2)" }));
  expect(await screen.findByText("Preview changed")).toBeInTheDocument();
  expect(screen.getByText("Linked")).toBeInTheDocument();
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
        hits: variables.online ? [{ name: "Remote", tvmazeId: 27, country: "AU" }] : [{ name: "Sample", showId: "local" }],
      },
    },
  }));
  render(
    <TooltipProvider>
      <ActionProvider>
        <SeriesMatcher fileId="one" suggestion="Sample" />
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
});
