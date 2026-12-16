import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { TooltipProvider } from "glass-ux/tooltip";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { AfterAddDialog, type AddedTitle } from "../AfterAddDialog";

const mocks = vi.hoisted(() => ({
  setShowMonitoring: vi.fn(),
  searchMissing: vi.fn(),
  other: vi.fn(),
}));

vi.mock("@/features/downloads/ReleaseSearchDialog", () => ({ ReleaseSearchDialog: () => null }));
// Like Apollo, the same result object on every render.
const episodesResult = vi.hoisted(() => ({
  loading: false,
  data: { episodes: { edges: [
    { node: { id: "e1", season: 1, episode: 1, title: "Pilot", airDate: "2026-12-20", airStamp: null, wanted: false, ignored: false, mediaFileId: null } },
    { node: { id: "e2", season: 1, episode: 2, title: "Two", airDate: "2026-12-20", airStamp: null, wanted: false, ignored: false, mediaFileId: null } },
  ] } },
}));
vi.mock("@/lib/graphql/live/hooks", () => ({ useLiveQuery: () => episodesResult }));
vi.mock("@tanstack/react-router", async (original) => ({
  ...(await original<typeof import("@tanstack/react-router")>()),
  useNavigate: () => vi.fn(),
}));
vi.mock("@apollo/client/react", () => ({
  useQuery: () => ({
    data: { acquisitionReadiness: { schedulerEnabled: true, ready: true, usableSources: 1, watchedFeeds: 0, checks: [] } },
  }),
  useMutation: (document: { definitions: Array<{ name?: { value: string } }> }) => {
    const name = document.definitions[0]?.name?.value;
    return [name === "SetShowMonitoring" ? mocks.setShowMonitoring : name === "SearchMissing" ? mocks.searchMissing : mocks.other, { loading: false }];
  },
}));

Element.prototype.getAnimations ??= () => [];

const added: AddedTitle = { kind: "show", id: "s1", title: "New Show", libraryId: "l1", libraryName: "TV" };
const wrapper = ({ children }: { children: ReactNode }) => <TooltipProvider>{children}</TooltipProvider>;
const result = (mode: string, aired: number, upcoming: number) => ({ data: { setShowMonitoring: { success: true, error: null, aired, upcoming, show: { id: "s1", autoDownloadMode: mode } } } });

describe("AfterAddDialog for a show", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.searchMissing.mockResolvedValue({ data: { searchMissing: { success: true, searched: 2, queued: 1, outcome: "QUEUED", retryScheduled: false, upcoming: 0, blockers: [], error: null } } });
  });

  const choose = async () => {
    const onDone = vi.fn();
    render(<AfterAddDialog added={added} onDone={onDone} />, { wrapper });
    await userEvent.click(await screen.findByText("Download automatically"));
    expect(await screen.findByText("What of New Show downloads automatically")).toBeInTheDocument();
    return onDone;
  };

  it("asks which episodes instead of flagging the show wanted with nothing selected", async () => {
    await choose();
    // The old path wrote `autoDownloadMode: WANTED` straight away, which enrolled nothing.
    expect(mocks.other).not.toHaveBeenCalled();
    expect(mocks.setShowMonitoring).not.toHaveBeenCalled();
  });

  it("enrols the chosen scope and searches when episodes are out", async () => {
    mocks.setShowMonitoring.mockResolvedValue(result("ALL", 2, 0));
    const onDone = await choose();
    await userEvent.click(screen.getByRole("button", { name: "Download automatically" }));
    await waitFor(() => expect(mocks.setShowMonitoring).toHaveBeenCalledWith({ variables: { input: { showId: "s1", mode: "ALL", seasons: [], episodeIds: [] } } }));
    await waitFor(() => expect(mocks.searchMissing).toHaveBeenCalledWith({ variables: { input: { showId: "s1" } } }));
    await waitFor(() => expect(onDone).toHaveBeenCalled());
  });

  it("does not search when only future episodes were chosen", async () => {
    mocks.setShowMonitoring.mockResolvedValue(result("FUTURE", 0, 2));
    const onDone = await choose();
    await userEvent.click(screen.getByRole("button", { name: "Future episodes" }));
    await userEvent.click(screen.getByRole("button", { name: "Download automatically" }));
    await waitFor(() => expect(mocks.setShowMonitoring).toHaveBeenCalledWith({ variables: { input: { showId: "s1", mode: "FUTURE", seasons: [], episodeIds: [] } } }));
    await waitFor(() => expect(onDone).toHaveBeenCalled());
    expect(mocks.searchMissing).not.toHaveBeenCalled();
  });
});
