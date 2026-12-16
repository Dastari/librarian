import { describe, expect, it } from "vitest";

import {
  canBlocklistUsenetDownload,
  canCancelUsenetDownload,
  formatUsenetEta,
  isUsenetCancellable,
  usenetProgress,
  usenetStatus,
  usenetTarget,
} from "../usenet";

describe("usenet helpers", () => {
  it("allows cancellation only for active or queued states", () => {
    for (const active of ["queued", "downloading", "verifying", "repairing", "importing"]) {
      expect(isUsenetCancellable(active)).toBe(true);
    }
    for (const terminal of ["completed", "failed", "cancelled", ""]) {
      expect(isUsenetCancellable(terminal)).toBe(false);
    }
  });

  it("enforces owner-or-admin cancellation permissions matching the server", () => {
    const owned = { userId: "member-1", state: "downloading" };
    const other = { userId: "member-2", state: "downloading" };
    const completed = { userId: "member-1", state: "completed" };

    expect(canCancelUsenetDownload(owned, { id: "member-1", role: "member" }, false)).toBe(true);
    expect(canCancelUsenetDownload(other, { id: "member-1", role: "member" }, false)).toBe(false);
    expect(canCancelUsenetDownload(other, { id: "admin-1", role: "admin" }, true)).toBe(true);
    expect(canCancelUsenetDownload(completed, { id: "admin-1", role: "admin" }, true)).toBe(false);
    expect(canCancelUsenetDownload(owned, null, false)).toBe(false);
    expect(canCancelUsenetDownload(owned, { id: "member-1", role: "guest" }, false)).toBe(false);
  });

  it("checks whether a release carries a blocklistable sourceGuid", () => {
    expect(canBlocklistUsenetDownload({ sourceGuid: "nzb-guid-1" })).toBe(true);
    expect(canBlocklistUsenetDownload({ sourceGuid: "   " })).toBe(false);
    expect(canBlocklistUsenetDownload({ sourceGuid: null })).toBe(false);
  });

  it("normalises percentage progress strings and byte fallback into 0..1", () => {
    expect(usenetProgress({ state: "completed", progress: "0" })).toBe(1);
    expect(usenetProgress({ state: "downloading", progress: "42.5" })).toBeCloseTo(0.425);
    expect(usenetProgress({ state: "downloading", progress: null, downloadedBytes: 250, sizeBytes: 1000 })).toBeCloseTo(0.25);
    expect(usenetProgress({ state: "queued", progress: null, downloadedBytes: null, sizeBytes: null })).toBe(0);
  });

  it("resolves linked media targets and formats ETA values", () => {
    expect(usenetTarget({
      episode: { id: "e1", showId: "s1", season: 2, episode: 4, title: "Pilot", show: { id: "s1", name: "Silo" } },
    })).toMatchObject({ kind: "episode", label: "Silo · S02E04", href: "/shows/s1" });
    expect(usenetTarget({ showId: "s1", season: 2 })).toMatchObject({ kind: "show", label: "Season 2", href: "/shows/s1" });
    expect(usenetStatus("cancelled")).toMatchObject({ label: "Cancelled", tone: "neutral" });
    expect(formatUsenetEta(45)).toBe("45 s");
    expect(formatUsenetEta(180)).toBe("3 min");
    expect(formatUsenetEta(5400)).toBe("1 h 30 m");
    expect(formatUsenetEta(null)).toBeNull();
  });
});
