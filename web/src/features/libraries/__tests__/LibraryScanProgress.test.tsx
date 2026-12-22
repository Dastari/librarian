import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { LibraryScanProgress } from "../LibraryScanProgress";
import { activeScan } from "../useLibraryScan";

describe("live library scans", () => {
  it("keeps a running scan visible ahead of its queued follow-up", () => {
    const queued = { libraryId: "tv", status: "QUEUED" };
    const running = { libraryId: "tv", status: "RUNNING" };
    expect(activeScan([queued, running], "tv")).toBe(running);
    expect(activeScan([queued], "tv")).toBe(queued);
    expect(activeScan([running], "movies")).toBeNull();
    expect(activeScan([{ ...running, status: "COMPLETE" }], "tv")).toBeNull();
  });

  it("distinguishes file matches from analysis and updates in place", () => {
    const run = { currentStage: "DISCOVERY", discoveredCount: 1, matchedCount: 0, analysisSucceededCount: 0, analysisFailedCount: 0, providerBlockedCount: 0 };
    const { rerender } = render(<LibraryScanProgress run={run} />);
    expect(screen.getByText("1 file found")).toBeTruthy();
    rerender(<LibraryScanProgress run={{ ...run, discoveredCount: 12, matchedCount: 9, analysisSucceededCount: 3, analysisFailedCount: 1 }} />);
    expect(screen.getByText("12 files found")).toBeTruthy();
    expect(screen.getByText("9 matched")).toBeTruthy();
    expect(screen.getByText("3 analysed this scan")).toBeTruthy();
    expect(screen.getByText("1 failed analysis")).toBeTruthy();
  });
});
