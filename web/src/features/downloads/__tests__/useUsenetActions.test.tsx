import { renderHook } from "@testing-library/react";
import type { ActionContext } from "glass-ux/actions";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { CancelUsenetDownloadDocument } from "@/graphql/generated/graphql";
import type { SessionUser } from "@/lib/auth/session";

import { useUsenetActions } from "../useUsenetActions";
import type { UsenetDownloadRow } from "../useUsenetDownloads";

const calls = vi.hoisted(() => ({ cancel: vi.fn(), changed: vi.fn() }));
vi.mock("@apollo/client/react", () => ({
  useMutation: (doc: unknown) => {
    if (doc === CancelUsenetDownloadDocument) return [calls.cancel];
    throw new Error("Unexpected mutation");
  },
}));

const row = (id: string, overrides: Partial<UsenetDownloadRow> = {}): UsenetDownloadRow => ({
  id,
  userId: "member-1",
  nzbName: `Release.${id}.1080p`,
  nzbHash: `hash-${id}`,
  nzbUrl: null,
  nzbData: null,
  state: "downloading",
  progress: "35.0",
  sizeBytes: 1024,
  downloadedBytes: 358,
  downloadSpeed: 128,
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
  sourceUrl: null,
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

const adminUser = { id: "admin-1", role: "admin" } as SessionUser;
const memberUser = { id: "member-1", role: "member" } as SessionUser;
const otherMember = { id: "member-2", role: "member" } as SessionUser;
const context = {} as ActionContext;

const setup = (user: SessionUser | null = adminUser, isAdmin = user?.role === "admin") =>
  renderHook(() => useUsenetActions({ onChanged: calls.changed }, user, isAdmin)).result.current.actions;

beforeEach(() => {
  vi.clearAllMocks();
  calls.cancel.mockResolvedValue({ data: { cancelUsenetDownload: { success: true, error: null, blocklisted: false } } });
});

describe("useUsenetActions", () => {
  it("cancels an active download without blocklisting when Cancel is chosen", async () => {
    const cancel = setup(memberUser, false).find((action) => action.id === "cancel")!;
    const target = row("1");
    expect(cancel.visible?.([target])).toBe(true);
    expect(cancel.confirm?.([target])).toMatchObject({ tone: "danger" });

    await cancel.run!([target], context);
    expect(calls.cancel).toHaveBeenCalledExactlyOnceWith({ variables: { id: "1", blocklist: false } });
    expect(calls.changed).toHaveBeenCalledOnce();
  });

  it("cancels and blocklists when sourceGuid is present, and verifies server blocklisted response", async () => {
    calls.cancel.mockResolvedValueOnce({ data: { cancelUsenetDownload: { success: true, error: null, blocklisted: true } } });
    const action = setup(adminUser, true).find((item) => item.id === "cancel-blocklist")!;
    const target = row("1", { userId: "member-2" });

    expect(action.visible?.([target])).toBe(true);
    expect(action.disabledReason?.([target])).toBe(false);
    await action.run!([target], context);
    expect(calls.cancel).toHaveBeenCalledExactlyOnceWith({ variables: { id: "1", blocklist: true } });
    expect(calls.changed).toHaveBeenCalledOnce();
  });

  it("reports honestly if the server could not blocklist despite blocklist=true", async () => {
    calls.cancel.mockResolvedValueOnce({ data: { cancelUsenetDownload: { success: true, error: null, blocklisted: false } } });
    const action = setup(adminUser, true).find((item) => item.id === "cancel-blocklist")!;
    await expect(action.run!([row("1")], context)).rejects.toThrow(/no blocklistable identifier/);
    expect(calls.changed).toHaveBeenCalledOnce();
  });

  it("disables cancel-and-blocklist with a reason when sourceGuid is missing", () => {
    const action = setup(memberUser, false).find((item) => item.id === "cancel-blocklist")!;
    const withoutGuid = row("1", { sourceGuid: null });
    expect(action.visible?.([withoutGuid])).toBe(true);
    expect(action.disabledReason?.([withoutGuid])).toBe("This release has no blocklistable identifier");
  });

  it("withholds cancel actions for completed, failed, cancelled, or another member's downloads", () => {
    const adminActions = setup(adminUser, true);
    const adminCancel = adminActions.find((item) => item.id === "cancel")!;
    expect(adminCancel.visible?.([row("1", { state: "completed" })])).toBe(false);
    expect(adminCancel.visible?.([row("1", { state: "failed", errorMessage: "PAR2 unrepairable" })])).toBe(false);
    expect(adminCancel.visible?.([row("1", { state: "cancelled" })])).toBe(false);

    const otherActions = setup(otherMember, false);
    const otherCancel = otherActions.find((item) => item.id === "cancel")!;
    expect(otherCancel.visible?.([row("1", { userId: "member-1", state: "downloading" })])).toBe(false);
    expect(otherCancel.visible?.([row("2", { userId: "member-2", state: "queued" })])).toBe(true);
  });

  it("cancels only applicable rows in a mixed bulk selection and reports partial failures", async () => {
    calls.cancel
      .mockResolvedValueOnce({ data: { cancelUsenetDownload: { success: true, error: null, blocklisted: false } } })
      .mockResolvedValueOnce({ data: { cancelUsenetDownload: { success: false, error: "Completed Usenet download cannot be cancelled", blocklisted: false } } });
    const cancel = setup(adminUser, true).find((item) => item.id === "cancel")!;
    const rows = [row("1", { state: "downloading" }), row("2", { state: "verifying" }), row("3", { state: "completed" })];

    await expect(cancel.run!(rows, context)).rejects.toThrow(/succeeded for 1 of 2 downloads/);
    expect(calls.cancel).toHaveBeenCalledTimes(2);
    expect(calls.cancel).toHaveBeenNthCalledWith(1, { variables: { id: "1", blocklist: false } });
    expect(calls.cancel).toHaveBeenNthCalledWith(2, { variables: { id: "2", blocklist: false } });
    expect(calls.changed).toHaveBeenCalledOnce();
  });
});
