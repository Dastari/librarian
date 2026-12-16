import { describe, expect, it } from "vitest";

import { groupByArea, healthFixTarget, overallSummary, stateTone, worstState } from "../health";

describe("system health words", () => {
  it("allows only known settings pages and scoped library settings as fixes", () => {
    expect(healthFixTarget("/settings/backup")).toEqual({ to: "/settings/backup" });
    expect(healthFixTarget("/downloads")).toEqual({ to: "/downloads" });
    expect(healthFixTarget("/libraries/lib-1/settings")).toEqual({ to: "/libraries/$libraryId/settings", params: { libraryId: "lib-1" } });
    expect(healthFixTarget("https://evil.example/settings")).toBeNull();
    expect(healthFixTarget("/libraries/../admin/settings")).toBeNull();
    expect(healthFixTarget("//evil.example")).toBeNull();
    expect(healthFixTarget(null)).toBeNull();
  });

  it("ranks states and gives each a tone", () => {
    expect(worstState([])).toBe("UNKNOWN");
    expect(worstState(["HEALTHY", "STALE", "WARNING"])).toBe("WARNING");
    expect(worstState(["UNAVAILABLE", "FAILED", "HEALTHY"])).toBe("FAILED");
    expect(stateTone("HEALTHY")).toBe("success");
    expect(stateTone("STALE")).toBe("info");
    expect(stateTone("UNAVAILABLE")).toBe("danger");
    expect(stateTone("UNKNOWN")).toBe("neutral");
  });

  it("groups by area in server order", () => {
    const groups = groupByArea([
      { area: "NAS", state: "HEALTHY", title: "a" },
      { area: "BACKUP", state: "STALE", title: "b" },
      { area: "NAS", state: "FAILED", title: "c" },
    ] as const);
    expect(groups.map((group) => [group.area, group.state, group.checks.length])).toEqual([
      ["NAS", "FAILED", 2],
      ["BACKUP", "STALE", 1],
    ]);
  });

  it("summarises failures, unknowns and a healthy server", () => {
    expect(overallSummary([{ area: "NAS", state: "HEALTHY", title: "" }])).toEqual({ tone: "success", title: "Everything is working" });
    expect(overallSummary([{ area: "BACKUP", state: "STALE", title: "" }, { area: "RESTORE_VERIFICATION", state: "UNKNOWN", title: "" }])).toEqual({
      tone: "info",
      title: "Working, but not everything is known",
      detail: "Backup, Restore verification",
    });
    expect(overallSummary([{ area: "SCANS", state: "WARNING", title: "" }, { area: "NAS", state: "UNAVAILABLE", title: "" }])).toEqual({
      tone: "danger",
      title: "2 problems need attention",
      detail: "Library scans, Network shares",
    });
  });
});
