import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { TooltipProvider } from "glass-ux/tooltip";
import { expect, it, vi } from "vitest";

import { MatchManagement } from "../MatchManagement";

const mocks = vi.hoisted(() => ({ mutate: vi.fn(), refetch: vi.fn() }));
vi.mock("@apollo/client/react", () => ({ useMutation: () => [mocks.mutate, { loading: false }] }));
vi.mock("@/lib/graphql/live/hooks", () => ({
  useLiveQuery: () => ({
    refetch: mocks.refetch,
    data: { matchReview: {
      files: [{ fileId: "file", path: "/tv/Example/01.mkv", expected: "revision", episodeId: "ep", locked: true, suspect: true }],
      rules: [{ folder: "/tv/Example", expected: "head", showId: "show" }],
      shows: [{ showId: "show", name: "Example", episodes: [{ episodeId: "ep", season: 1, episode: 2 }] }],
      history: [{ batchId: "batch", actorId: "owner", recordedAt: "2026-12-01", subject: "file/file", reason: "Fixture", prior: null, result: "ep", locked: true, current: true }],
    } },
  }),
}));
vi.mock("glass-ux/toast", () => ({ toast: { success: vi.fn(), danger: vi.fn() } }));

it("reviews without writing and confirms undo against the selected batch", async () => {
  const user = userEvent.setup();
  render(<TooltipProvider><MatchManagement libraryId="tv" /></TooltipProvider>);
  expect(screen.getByText(/1 link.*review/)).toBeTruthy();
  expect(screen.getByText(/Actor owner/)).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Undo batch" }));
  expect(mocks.mutate).not.toHaveBeenCalled();
  const buttons = screen.getAllByRole("button", { name: "Undo batch" });
  await user.click(buttons[buttons.length - 1]!);
  expect(mocks.mutate).toHaveBeenCalledWith({ variables: { libraryId: "tv", batchId: "batch" } });
  expect(mocks.refetch).toHaveBeenCalled();
});
