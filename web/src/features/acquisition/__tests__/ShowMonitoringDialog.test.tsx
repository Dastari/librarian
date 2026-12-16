import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { TooltipProvider } from "glass-ux/tooltip";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { ShowMonitoringDialog, groupSeasons, initialSelection, monitoringSummary } from "../ShowMonitoringDialog";

const mocks = vi.hoisted(() => ({
  episodes: [] as Array<Record<string, unknown>>,
  save: vi.fn(),
}));

// Like Apollo, the same result object until the data changes.
let lastResult: { source: unknown; result: unknown } | undefined;
vi.mock("@/lib/graphql/live/hooks", () => ({
  useLiveQuery: () => {
    if (lastResult?.source !== mocks.episodes) {
      lastResult = { source: mocks.episodes, result: { loading: false, data: { episodes: { edges: mocks.episodes.map((node) => ({ node })) } } } };
    }
    return lastResult.result;
  },
}));
vi.mock("@apollo/client/react", () => ({
  useMutation: () => [mocks.save, { loading: false }],
}));

// jsdom has no Web Animations; Base UI waits on them when a dialog closes.
Element.prototype.getAnimations ??= () => [];

const episode = (id: string, season: number, number: number, extra: Record<string, unknown> = {}) => ({
  id, season, episode: number, title: `Episode ${number}`, airDate: "2026-01-01", airStamp: null, wanted: false, ignored: false, mediaFileId: null, ...extra,
});
const wrapper = ({ children }: { children: ReactNode }) => <TooltipProvider>{children}</TooltipProvider>;
const saved = (mode: string, aired: number, upcoming: number) => ({ data: { setShowMonitoring: { success: true, error: null, aired, upcoming, show: { id: "s1", autoDownloadMode: mode } } } });

describe("show monitoring choices", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.episodes = [
      episode("e11", 1, 1, { mediaFileId: "f1" }),
      episode("e12", 1, 2, { wanted: true }),
      episode("e13", 1, 3, { ignored: true }),
      episode("e21", 2, 1),
      episode("e22", 2, 2),
    ];
  });

  it("groups seasons and starts from the stored wanted flags, never files or ignored episodes", () => {
    const groups = groupSeasons(mocks.episodes as never);
    expect(groups.map((group) => [group.season, group.choosable.map((item) => item.id)])).toEqual([[1, ["e12"]], [2, ["e21", "e22"]]]);
    expect([...initialSelection(mocks.episodes as never)]).toEqual(["e12"]);
  });

  it("sends the chosen seasons and single episodes", async () => {
    mocks.save.mockResolvedValue(saved("WANTED", 3, 0));
    const onSaved = vi.fn();
    render(<ShowMonitoringDialog open onOpenChange={vi.fn()} showId="s1" showName="Show" mode="WANTED" onSaved={onSaved} />, { wrapper });
    await userEvent.click(screen.getByRole("checkbox", { name: /Season 2/ }));
    await userEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(mocks.save).toHaveBeenCalled());
    // Season 1's only missing episode is chosen, so season 1 goes whole too.
    expect(mocks.save).toHaveBeenCalledWith({ variables: { input: { showId: "s1", mode: "WANTED", seasons: [1, 2], episodeIds: [] } } });
    expect(onSaved).toHaveBeenCalled();
  });

  it("will not save chosen episodes with nothing chosen", async () => {
    mocks.episodes = mocks.episodes.map((item) => ({ ...item, wanted: false }));
    render(<ShowMonitoringDialog open onOpenChange={vi.fn()} showId="s1" showName="Show" mode="WANTED" />, { wrapper });
    await userEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(mocks.save).not.toHaveBeenCalled();
  });

  it("sends no selection for everything missing", async () => {
    mocks.save.mockResolvedValue(saved("ALL", 2, 0));
    render(<ShowMonitoringDialog open onOpenChange={vi.fn()} showId="s1" showName="Show" mode="ALL" />, { wrapper });
    expect(screen.queryByRole("checkbox", { name: /Season 2/ })).toBeNull();
    await userEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(mocks.save).toHaveBeenCalledWith({ variables: { input: { showId: "s1", mode: "ALL", seasons: [], episodeIds: [] } } }));
  });

  it("says what a choice will look for without promising a download", () => {
    expect(monitoringSummary("FUTURE", { aired: 0, upcoming: 2 })).toBe("Will look for 2 not aired yet");
    expect(monitoringSummary("FUTURE", { aired: 0, upcoming: 0 })).toBe("Will look for new episodes as they air");
    expect(monitoringSummary("WANTED", { aired: 1, upcoming: 0 })).toBe("Will look for 1 episode out now");
    expect(monitoringSummary("NONE", { aired: 0, upcoming: 0 })).toBe("Automatic downloads are off for this show");
  });
});
