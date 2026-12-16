import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { TooltipProvider } from "glass-ux/tooltip";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { AutomaticDownloadScopeDialog, sizeSummary, titleDetail } from "../AutomaticDownloadScopeDialog";

const GB = 1024 ** 3;

const title = (id: string, name: string, extra: Record<string, unknown> = {}) => ({
  kind: "SHOW", id, name, libraryId: "l1", mode: "ALL", monitorFrom: null, targets: 0, seasons: [], ignored: 0, upcoming: 0, inFlight: 0, maxBytes: null, minBytes: null, excluded: false, ...extra,
});

const scope = (extra: Record<string, unknown> = {}) => ({
  enabled: false, targets: 241, maxBytes: 200 * GB, unsizedTargets: 1, upcoming: 1, ignored: 1, inFlight: 0,
  unmonitoredTitles: 12, unmonitoredItems: 72, sourcesEnabled: 1, sourcesDisabled: 0, token: "reviewed",
  libraries: [{ id: "l1", name: "TV", titles: 2, targets: 241, maxBytes: 200 * GB, unsizedTargets: 1 }],
  titles: [title("s1", "Long Runner", { targets: 240, seasons: [1, 2], maxBytes: 200 * GB }), { ...title("m1", "A Movie", { targets: 1 }), kind: "MOVIE", mode: "WANTED" }],
  ...extra,
});

const mocks = vi.hoisted(() => ({
  scope: null as unknown,
  previous: null as unknown,
  variables: [] as unknown[],
  refetch: vi.fn(),
  confirm: vi.fn(),
}));

vi.mock("@/lib/graphql/live/hooks", () => ({
  useLiveQuery: (_document: unknown, options: { variables: unknown }) => {
    mocks.variables.push(options.variables);
    if (mocks.scope === null) return { loading: true, data: undefined, previousData: { automaticDownloadScope: mocks.previous }, refetch: mocks.refetch };
    return { loading: false, data: { automaticDownloadScope: mocks.scope }, refetch: mocks.refetch };
  },
}));
vi.mock("@apollo/client/react", () => ({ useMutation: () => [mocks.confirm, { loading: false }] }));

Element.prototype.getAnimations ??= () => [];

const wrapper = ({ children }: { children: ReactNode }) => <TooltipProvider>{children}</TooltipProvider>;

describe("AutomaticDownloadScopeDialog", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.variables = [];
    mocks.scope = scope();
    mocks.previous = null;
  });

  it("describes sizes and each title's scope", () => {
    expect(sizeSummary(200 * GB, 1)).toBe("up to 200.0 GB, 1 item with no size limit");
    expect(sizeSummary(null, 0)).toBe("no size estimate");
    expect(titleDetail(title("s", "S", { targets: 3, seasons: [2], upcoming: 2, inFlight: 1, ignored: 1, mode: "FUTURE" }) as never))
      .toBe("3 episodes · season 2 · new episodes · 2 not out yet · 1 downloading · 1 ignored");
  });

  it("shows the backlog it would search for before turning anything on", async () => {
    render(<AutomaticDownloadScopeDialog open onOpenChange={vi.fn()} purpose="enable" />, { wrapper });
    expect(screen.getByText(/241 items would be searched for now/)).toBeInTheDocument();
    expect(screen.getByText(/72 items in 12 titles that are not monitored/)).toBeInTheDocument();
    expect(screen.getByRole("checkbox", { name: /Long Runner/ })).toBeChecked();
    expect(mocks.confirm).not.toHaveBeenCalled();
  });

  it("confirms the reviewed token with the titles left out", async () => {
    mocks.confirm.mockResolvedValue({ data: { confirmAutomaticDownloadScope: { success: true, changed: false, error: null, turnedOff: 1, scope: null } } });
    const onConfirmed = vi.fn();
    render(<AutomaticDownloadScopeDialog open onOpenChange={vi.fn()} purpose="enable" onConfirmed={onConfirmed} />, { wrapper });
    await userEvent.click(screen.getByRole("checkbox", { name: /Long Runner/ }));
    // The preview is asked again without the title.
    expect(mocks.variables.at(-1)).toEqual({ excludeTitles: [{ kind: "SHOW", id: "s1" }] });
    await userEvent.click(screen.getByRole("button", { name: "Turn off 1 title and turn on" }));
    await waitFor(() => expect(mocks.confirm).toHaveBeenCalledWith({ variables: { input: { token: "reviewed", excludeTitles: [{ kind: "SHOW", id: "s1" }], enable: true } } }));
    await waitFor(() => expect(onConfirmed).toHaveBeenCalled());
  });

  it("asks for a new review when the scope changed", async () => {
    mocks.confirm.mockResolvedValue({ data: { confirmAutomaticDownloadScope: { success: false, changed: true, error: "Changed", turnedOff: 0, scope: null } } });
    const onConfirmed = vi.fn();
    render(<AutomaticDownloadScopeDialog open onOpenChange={vi.fn()} purpose="enable" onConfirmed={onConfirmed} />, { wrapper });
    await userEvent.click(screen.getByRole("button", { name: "Turn on" }));
    await waitFor(() => expect(mocks.refetch).toHaveBeenCalled());
    expect(onConfirmed).not.toHaveBeenCalled();
  });

  it("does not confirm the previous scope while the changed selection is worked out", async () => {
    mocks.scope = null;
    mocks.previous = scope({ token: "previous" });
    render(<AutomaticDownloadScopeDialog open onOpenChange={vi.fn()} purpose="enable" />, { wrapper });
    // The previous scope stays on screen, but it is not what would be turned on.
    expect(screen.getByText(/241 items would be searched for now/)).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Turn on" }));
    expect(mocks.confirm).not.toHaveBeenCalled();
  });

  it("does not report success or close when the server refuses", async () => {
    mocks.confirm.mockResolvedValue({ data: { confirmAutomaticDownloadScope: { success: false, changed: false, error: "Refused", turnedOff: 0, scope: null } } });
    const onConfirmed = vi.fn();
    const onOpenChange = vi.fn();
    render(<AutomaticDownloadScopeDialog open onOpenChange={onOpenChange} purpose="enable" onConfirmed={onConfirmed} />, { wrapper });
    await userEvent.click(screen.getByRole("button", { name: "Turn on" }));
    await waitFor(() => expect(mocks.confirm).toHaveBeenCalled());
    expect(onConfirmed).not.toHaveBeenCalled();
    expect(onOpenChange).not.toHaveBeenCalledWith(false);
  });

  it("warns when no source is turned on", () => {
    mocks.scope = scope({ sourcesEnabled: 0, sourcesDisabled: 2 });
    render(<AutomaticDownloadScopeDialog open onOpenChange={vi.fn()} purpose="enable" />, { wrapper });
    expect(screen.getByText("No source is turned on")).toBeInTheDocument();
    expect(screen.getByText(/2 sources are turned off/)).toBeInTheDocument();
  });
});
