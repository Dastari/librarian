import { describe, expect, it } from "vitest";

import { issueLabel, scanStageCosts, scanStageProgress } from "../scan";

describe("scan progress", () => {
  it("reports position within a sized stage and the time since the last activity", () => {
    const now = Date.parse("2026-12-16T10:00:30Z");
    expect(scanStageProgress({ currentStage: "RECONCILIATION", stageProcessed: 30, stageTotal: 120, lastActivityAt: "2026-12-16T10:00:00Z" }, now)).toEqual({
      stage: "Reconciliation",
      processed: 30,
      total: 120,
      fraction: 0.25,
      idleSeconds: 30,
    });
  });

  it("has no fraction for an open-ended stage and no idle time for an old run", () => {
    const progress = scanStageProgress({ currentStage: "DISCOVERY", stageProcessed: 4000, stageTotal: null, lastActivityAt: null });
    expect(progress.fraction).toBeNull();
    expect(progress.idleSeconds).toBeNull();
    expect(progress.processed).toBe(4000);
    expect(scanStageProgress({ currentStage: "DUPLICATE_REVIEW", stageProcessed: 9, stageTotal: 3 }).fraction).toBe(1);
  });

  it("lists stage costs slowest first and tolerates bad JSON", () => {
    const costs = scanStageCosts(JSON.stringify({ DISCOVERY: { ms: 1200, items: 500 }, RECONCILIATION: { ms: 9000, items: 40, reads: 3 }, COMPLETE: { ms: 0 } }));
    expect(costs.map((cost) => cost.stage)).toEqual(["RECONCILIATION", "DISCOVERY", "COMPLETE"]);
    expect(costs[0]).toEqual({ stage: "RECONCILIATION", label: "Reconciliation", ms: 9000, items: 40, reads: 3 });
    expect(scanStageCosts("not json")).toEqual([]);
    expect(scanStageCosts(null)).toEqual([]);
  });

  it("names the storage and retry issue codes", () => {
    expect(issueLabel("ANALYSIS_RETRY_SCHEDULED")).toBe("Analysis retry scheduled");
    expect(issueLabel("STORAGE_SLOW")).toBe("Storage too slow");
  });
  it("names the match review issue codes", () => {
    expect(issueLabel("MATCH_AMBIGUOUS")).toBe("Needs a match: several titles fit");
    expect(issueLabel("MATCH_LOW_CONFIDENCE")).toBe("Needs a match: no confident title");
    expect(issueLabel("MATCH_DUPLICATE_COPY")).toBe("Another file is already linked");
  });
});
