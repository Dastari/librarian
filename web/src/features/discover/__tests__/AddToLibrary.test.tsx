import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ActionProvider } from "glass-ux/actions";
import { TooltipProvider } from "glass-ux/tooltip";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { AddToLibrary, type AddTarget } from "../AddToLibrary";

const mocks = vi.hoisted(() => ({
  admin: true,
  libraries: [] as Array<{ id: string; name: string; libraryType: string }>,
  navigate: vi.fn(),
  addMovie: vi.fn(),
  updateMovie: vi.fn(),
  searchMissing: vi.fn(),
  readiness: null as unknown,
  toast: { success: vi.fn(), info: vi.fn(), warning: vi.fn(), danger: vi.fn() },
}));

vi.mock("@tanstack/react-router", async (original) => ({ ...(await original<typeof import("@tanstack/react-router")>()), useNavigate: () => mocks.navigate }));
vi.mock("@/lib/auth/useSession", () => ({ useIsAdmin: () => mocks.admin }));
vi.mock("@/lib/graphql/live/hooks", () => ({
  useLiveQuery: () => ({ loading: false, data: { libraries: { edges: mocks.libraries.map((node) => ({ node })) } } }),
}));
vi.mock("@/features/downloads/ReleaseSearchDialog", () => ({
  ReleaseSearchDialog: ({ isOpen, target }: { isOpen: boolean; target?: { movieId?: string } }) => (isOpen ? <div>Releases for {target?.movieId}</div> : null),
}));
vi.mock("glass-ux/toast", async (original) => ({ ...(await original<typeof import("glass-ux/toast")>()), toast: mocks.toast }));
vi.mock("@apollo/client/react", () => ({
  useQuery: () => ({ data: mocks.readiness ? { acquisitionReadiness: mocks.readiness } : undefined, error: undefined }),
  useMutation: (document: { definitions: Array<{ name?: { value: string } }> }) => {
    const name = document.definitions[0]?.name?.value;
    return [name === "AddMovie" ? mocks.addMovie : name === "EntityMovieUpdate" ? mocks.updateMovie : name === "SearchMissing" ? mocks.searchMissing : vi.fn()];
  },
}));

const READY = {
  ready: true, schedulerEnabled: true, usableSources: 2, watchedFeeds: 0, qualityProfile: "HD", suggestedDownloadDir: null,
  checks: [{ area: "SCHEDULER", level: "READY", title: "Automatic downloads are on", detail: null, fixPath: null, fixLabel: null }],
};
const outcome = (patch: Record<string, unknown>) => ({
  success: true, error: null, queued: 0, searched: 1, outcome: "UNAVAILABLE", retryScheduled: false, detail: null, upcoming: 0, blockers: [], ...patch,
});

const movie: AddTarget = { kind: "movie", tmdbId: 27205, title: "Inception", year: 2010, imdbId: "tt1375666" };
const wrapper = ({ children }: { children: ReactNode }) => <TooltipProvider><ActionProvider navigate={vi.fn()}>{children}</ActionProvider></TooltipProvider>;
const films = { id: "l1", name: "Films", libraryType: "MOVIES" };

// jsdom has no Web Animations; Base UI waits on them when a dialog closes.
Element.prototype.getAnimations ??= () => [];

describe("AddToLibrary", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.admin = true;
    mocks.libraries = [films];
    mocks.addMovie.mockResolvedValue({ data: { addMovie: { success: true, error: null, movie: { id: "m1" } } } });
    mocks.updateMovie.mockResolvedValue({ data: { updateMovie: { success: true, error: null } } });
    mocks.readiness = READY;
    mocks.searchMissing.mockResolvedValue({ data: { searchMissing: outcome({ outcome: "QUEUED", queued: 1 }) } });
  });

  const add = async () => {
    render(<AddToLibrary target={movie} />, { wrapper });
    await userEvent.click(screen.getByRole("button", { name: "Add to library" }));
  };

  it("adds straight away, without downloading, then asks what to do next", async () => {
    await add();
    expect(mocks.addMovie).toHaveBeenCalledWith({ variables: { libraryId: "l1", input: { tmdbId: 27205, monitored: false } } });
    expect(await screen.findByText("Inception is in your library")).toBeInTheDocument();
    expect(screen.getByText("Added to Films. Nothing has downloaded yet.")).toBeInTheDocument();
    expect(mocks.searchMissing).not.toHaveBeenCalled();
  });

  it("goes to the real page on Not now", async () => {
    await add();
    await userEvent.click(await screen.findByRole("button", { name: "Not now" }));
    expect(mocks.navigate).toHaveBeenCalledWith({ to: "/movies/$movieId", params: { movieId: "m1" }, replace: true });
  });

  it("turns on downloads and searches when choosing automatic", async () => {
    await add();
    await userEvent.click(await screen.findByText("Download automatically"));
    await waitFor(() => expect(mocks.searchMissing).toHaveBeenCalledWith({ variables: { input: { movieId: "m1" } } }));
    expect(mocks.updateMovie).toHaveBeenCalledWith({ variables: { id: "m1", input: { monitored: true, wanted: true } } });
    await waitFor(() => expect(mocks.navigate).toHaveBeenCalled());
  });

  it("says what it will use when nothing needs fixing", async () => {
    await add();
    expect(await screen.findByText("2 sources, HD quality. Automatic downloads are on.")).toBeInTheDocument();
  });

  it("shows what blocks a download, with its fix, before anything is chosen", async () => {
    mocks.readiness = {
      ...READY, ready: false, usableSources: 0,
      checks: [{ area: "SOURCES", level: "BLOCKED", title: "No source can search for movies", detail: "No source is enabled.", fixPath: "/settings/sources", fixLabel: "Set up a source" }],
    };
    await add();
    expect(await screen.findByText("No source can search for movies")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Set up a source" }));
    expect(mocks.navigate).toHaveBeenCalledWith({ to: "/settings/sources" });
  });

  it("never promises a later download when nothing was found and automatic downloads are off", async () => {
    mocks.searchMissing.mockResolvedValue({ data: { searchMissing: outcome({ outcome: "UNAVAILABLE", retryScheduled: false }) } });
    await add();
    await userEvent.click(await screen.findByText("Download automatically"));
    await waitFor(() => expect(mocks.toast.warning).toHaveBeenCalled());
    const [title, options] = mocks.toast.warning.mock.calls[0] as [string, { description?: string; action?: { label: string } }];
    expect(title).toBe("No release found for Inception");
    expect(options.description).toMatch(/will not be searched again/);
    expect(options.action?.label).toBe("Turn on automatic downloads");
    expect(mocks.toast.success).not.toHaveBeenCalled();
  });

  it("reports a blocked request as blocked, not as success", async () => {
    mocks.searchMissing.mockResolvedValue({ data: { searchMissing: outcome({
      success: false, outcome: "BLOCKED", searched: 0,
      blockers: [{ area: "DOWNLOAD_FOLDER", level: "BLOCKED", title: "Librarian cannot write to the download folder", detail: "/data/downloads: Permission denied.", fixPath: "/settings/downloads", fixLabel: "Choose a download folder" }],
    }) } });
    await add();
    await userEvent.click(await screen.findByText("Download automatically"));
    await waitFor(() => expect(mocks.toast.danger).toHaveBeenCalled());
    expect(mocks.toast.danger.mock.calls[0]?.[0]).toBe("Inception cannot download yet");
    expect(mocks.toast.success).not.toHaveBeenCalled();
  });

  it("opens release search against the new title", async () => {
    await add();
    await userEvent.click(await screen.findByText("Choose a release"));
    expect(await screen.findByText("Releases for m1")).toBeInTheDocument();
  });

  it("asks which library first when there is more than one", async () => {
    mocks.libraries = [films, { id: "l2", name: "Kids", libraryType: "MOVIES" }];
    await add();
    expect(await screen.findByText("Which library should it go in?")).toBeInTheDocument();
    expect(mocks.addMovie).not.toHaveBeenCalled();
  });

  it("explains itself when no library of the kind exists", () => {
    mocks.libraries = [{ id: "l3", name: "Series", libraryType: "TV" }];
    render(<AddToLibrary target={movie} />, { wrapper });
    expect(screen.getByRole("button", { name: "Add to library" })).toHaveAttribute("aria-disabled", "true");
  });

  it("is not offered to someone who cannot add", () => {
    mocks.admin = false;
    render(<AddToLibrary target={movie} />, { wrapper });
    expect(screen.queryByRole("button", { name: "Add to library" })).toBeNull();
  });
});
