import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ActionProvider } from "glass-ux/actions";
import type { DataTableState } from "glass-ux/data-table";
import { TooltipProvider } from "glass-ux/tooltip";
import { NuqsTestingAdapter } from "nuqs/adapters/testing";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { CancelUsenetDownloadDocument } from "@/graphql/generated/graphql";

import { UsenetDownloadsPage } from "../UsenetDownloadsPage";
import { usenetDownloadsVariables, type UsenetDownloadRow } from "../useUsenetDownloads";

const fixture = vi.hoisted(() => ({
  admin: false,
  userId: "member-1",
  role: "member",
  rows: [] as UsenetDownloadRow[],
  cancel: vi.fn(),
  refetch: vi.fn(),
}));

vi.mock("@apollo/client/react", () => ({
  useMutation: (doc: unknown) => {
    if (doc === CancelUsenetDownloadDocument) return [fixture.cancel];
    throw new Error("Unexpected mutation");
  },
}));
vi.mock("@/lib/auth/useSession", () => ({
  useIsAdmin: () => fixture.admin,
  useSession: () => ({ user: { id: fixture.userId, role: fixture.role } }),
}));
vi.mock("@/features/libraries/browser/useCompleteConnection", () => ({
  useCompleteConnection: () => ({ rows: [] }),
}));
vi.mock("../useUsenetDownloads", async (original) => ({
  ...(await original<typeof import("../useUsenetDownloads")>()),
  useUsenetDownloads: (state: { search?: string }) => {
    const rows = fixture.rows.filter((row) => row.nzbName.includes(state.search ?? ""));
    return {
      rows,
      counts: { all: rows.length },
      variables: { search: state.search },
      refetch: fixture.refetch,
      list: { loading: false, fetching: false, totalCount: rows.length, revision: 0, hasMore: false, loadMore: vi.fn() },
    };
  },
}));

const usenetFixture = (id: string, overrides: Partial<UsenetDownloadRow> = {}): UsenetDownloadRow => ({
  id,
  userId: "member-1",
  nzbName: `Show.S01E0${id}.1080p.NZB`,
  nzbHash: `sha-${id}`,
  nzbUrl: null,
  nzbData: null,
  state: "downloading",
  progress: "40.0",
  sizeBytes: 2048,
  downloadedBytes: 820,
  downloadSpeed: 256,
  etaSeconds: 5,
  errorMessage: null,
  retryCount: 0,
  downloadPath: null,
  libraryId: null,
  episodeId: null,
  movieId: null,
  albumId: null,
  audiobookId: null,
  indexerId: "idx-1",
  showId: null,
  season: null,
  trackId: null,
  chapterId: null,
  sourceUrl: "https://indexer.example/details/1",
  sourceGuid: `guid-${id}`,
  postProcessStatus: null,
  createdAt: "2026-11-08T12:00:00Z",
  updatedAt: "2026-11-08T12:01:00Z",
  completedAt: null,
  library: null,
  movie: null,
  episode: null,
  album: null,
  audiobook: null,
  ...overrides,
});

if (!HTMLElement.prototype.getAnimations) {
  Object.defineProperty(HTMLElement.prototype, "getAnimations", { configurable: true, value: () => [] });
}

const mount = () => render(
  <NuqsTestingAdapter>
    <TooltipProvider>
      <ActionProvider>
        <UsenetDownloadsPage />
      </ActionProvider>
    </TooltipProvider>
  </NuqsTestingAdapter>,
);

beforeEach(() => {
  vi.clearAllMocks();
  fixture.admin = false;
  fixture.userId = "member-1";
  fixture.role = "member";
  fixture.rows = [
    usenetFixture("1", { state: "downloading" }),
    usenetFixture("2", { state: "failed", errorMessage: "PAR2 verification failed: missing 4 recovery blocks", retryCount: 2 }),
  ];
  fixture.cancel.mockResolvedValue({ data: { cancelUsenetDownload: { success: true, error: null, blocklisted: false } } });
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({ width: 1400, height: 800, x: 0, y: 0, top: 0, left: 0, right: 1400, bottom: 800, toJSON: () => ({}) });
  vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(1400);
  vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(1400);
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(800);
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(800);
});
afterEach(() => vi.restoreAllMocks());

describe("UsenetDownloadsPage", () => {
  it("shows persisted failure reasons in both the table row and detail dialog", async () => {
    mount();
    expect(screen.getByText(/PAR2 verification failed: missing 4 recovery blocks/)).toBeInTheDocument();

    await userEvent.click(screen.getByText("Show.S01E02.1080p.NZB"));
    const dialog = await screen.findByRole("dialog", { name: "Usenet download details" });
    expect(within(dialog).getByText("PAR2 verification failed: missing 4 recovery blocks")).toBeInTheDocument();
    expect(within(dialog).getByText("Retry attempts")).toBeInTheDocument();
    expect(within(dialog).getByText("2", { selector: "dd" })).toBeInTheDocument();
    expect(within(dialog).queryByRole("button", { name: "Cancel" })).toBeNull();
  });

  it("lets a member confirm and cancel their own active download from selection actions", async () => {
    mount();
    await userEvent.click(screen.getByRole("checkbox", { name: "Select Show.S01E01.1080p.NZB" }));
    await userEvent.click(screen.getByRole("button", { name: "Actions for 1 selected download" }));
    await userEvent.click(await screen.findByRole("menuitem", { name: "Cancel" }));

    const confirmation = within(await screen.findByRole("alertdialog"));
    expect(fixture.cancel).not.toHaveBeenCalled();
    await userEvent.click(confirmation.getByRole("button", { name: "Cancel download" }));

    await waitFor(() => expect(fixture.cancel).toHaveBeenCalledExactlyOnceWith({ variables: { id: "1", blocklist: false } }));
    expect(fixture.refetch).toHaveBeenCalled();
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull());
  });

  it("confirms cancel-and-blocklist from the detail dialog", async () => {
    fixture.cancel.mockResolvedValueOnce({ data: { cancelUsenetDownload: { success: true, error: null, blocklisted: true } } });
    mount();
    await userEvent.click(screen.getByText("Show.S01E01.1080p.NZB"));
    const dialog = await screen.findByRole("dialog", { name: "Usenet download details" });
    await userEvent.click(within(dialog).getByRole("button", { name: /More actions/ }));
    await userEvent.click(await screen.findByRole("menuitem", { name: "Cancel and blocklist" }));

    const confirmation = within(await screen.findByRole("alertdialog"));
    await userEvent.click(confirmation.getByRole("button", { name: "Cancel and blocklist" }));
    await waitFor(() => expect(fixture.cancel).toHaveBeenCalledExactlyOnceWith({ variables: { id: "1", blocklist: true } }));
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull());
  });

  it("maps Usenet table filters, presets, search and sorting into server variables", () => {
    const state = {
      pagination: { pageIndex: 0, pageSize: 50 },
      selection: {},
      sorting: [{ id: "size", desc: true }],
      filters: [{ id: "state", value: { op: "in", values: ["failed", "cancelled"] } }],
      search: "S01E01",
    } as unknown as DataTableState;
    expect(usenetDownloadsVariables(state, "failed")).toEqual({
      where: {
        and: [
          { or: [{ state: { eq: "failed" } }, { postProcessStatus: { inList: ["failed", "needs_review"] } }] },
          { state: { inList: ["failed", "cancelled"] } },
          { nzbName: { contains: "S01E01" } },
        ],
      },
      orderBy: [{ sizeBytes: "DESC" }],
    });
    expect(() => usenetDownloadsVariables({ ...state, filters: [{ id: "bogus", value: { op: "in", values: ["x"] } }] }, "all")).toThrow(/Unsupported/);
  });
});
