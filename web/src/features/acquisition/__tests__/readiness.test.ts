import { describe, expect, it } from "vitest";

import { attentionChecks, describeSearchOutcome, fixPath, type SearchOutcomeLike } from "../readiness";

const base: SearchOutcomeLike = { success: true, error: null, queued: 0, searched: 1, outcome: "UNAVAILABLE", retryScheduled: false, detail: null, upcoming: 0, blockers: [] };
const result = (patch: Partial<SearchOutcomeLike>): SearchOutcomeLike => ({ ...base, ...patch });

describe("describeSearchOutcome", () => {
  it("never promises a later download while automatic downloads are off", () => {
    for (const outcome of ["UNAVAILABLE", "FILTERED", "WAITING_FOR_RELEASE"] as const) {
      const message = describeSearchOutcome(result({ outcome, upcoming: 1 }), "Severance");
      expect(message.tone).toBe("warning");
      expect(message.description).toMatch(/will not be searched again/);
      expect(`${message.title} ${message.description}`).not.toMatch(/as soon as|will download/);
      expect(message.fix).toEqual({ label: "Turn on automatic downloads", path: "/settings/downloads" });
    }
  });

  it("says it is searched again only when the scheduler will", () => {
    const message = describeSearchOutcome(result({ outcome: "UNAVAILABLE", retryScheduled: true }), "Severance");
    expect(message.title).toBe("No release found for Severance");
    expect(message.description).toBe("It is searched for again automatically.");
  });

  it("explains a blocked request with the blocker's own fix", () => {
    const message = describeSearchOutcome(result({
      success: false,
      outcome: "BLOCKED",
      blockers: [{ area: "SOURCES", level: "BLOCKED", title: "No source can search for TV", detail: "No source is enabled.", fixPath: "/settings/sources", fixLabel: "Set up a source" }],
    }), "Severance");
    expect(message.tone).toBe("danger");
    expect(message.title).toBe("Severance cannot download yet");
    expect(message.description).toBe("No source can search for TV. No source is enabled.");
    expect(message.fix).toEqual({ label: "Set up a source", path: "/settings/sources" });
  });

  it("distinguishes queued, filtered, waiting, failed and nothing missing", () => {
    expect(describeSearchOutcome(result({ outcome: "QUEUED", queued: 1 }), "Dune").title).toBe("Downloading Dune");
    expect(describeSearchOutcome(result({ outcome: "QUEUED", queued: 3 }), "Dune").title).toBe("Downloading 3 releases for Dune");
    const filtered = describeSearchOutcome(result({ outcome: "FILTERED", retryScheduled: true, detail: "2 release(s) found, none usable" }), "Dune");
    expect(filtered.fix?.path).toBe("/settings/quality");
    expect(filtered.description).toContain("none usable");
    expect(describeSearchOutcome(result({ outcome: "WAITING_FOR_RELEASE", retryScheduled: true, upcoming: 2 }), "Dune").title).toBe("Dune will be searched once it is out");
    expect(describeSearchOutcome(result({ outcome: "FAILED", success: false, error: "client refused" }), "Dune")).toMatchObject({ tone: "danger", description: "client refused" });
    expect(describeSearchOutcome(result({ outcome: "NOTHING_MISSING", searched: 0 }), "Dune").tone).toBe("info");
  });
});

describe("readiness helpers", () => {
  it("only links to known settings pages", () => {
    expect(fixPath("/settings/sources")).toBe("/settings/sources");
    expect(fixPath("https://example.com")).toBeNull();
    expect(fixPath(null)).toBeNull();
  });

  it("lists blockers before warnings and drops ready checks", () => {
    const checks = attentionChecks([
      { area: "SCHEDULER", level: "WARNING" as const, title: "off" },
      { area: "CLIENT", level: "READY" as const, title: "running" },
      { area: "SOURCES", level: "BLOCKED" as const, title: "none" },
    ]);
    expect(checks.map((check) => check.title)).toEqual(["none", "off"]);
  });
});
