import type { LibraryScanRunFieldsFragment } from "@/graphql/generated/graphql";

type Progress = Pick<LibraryScanRunFieldsFragment,
  "currentStage" | "discoveredCount" | "matchedCount" | "analysisSucceededCount" | "analysisFailedCount" | "providerBlockedCount"
>;

const stages: Record<string, string> = {
  DISCOVERY: "Finding files",
  PROVIDER_MATCH: "Matching titles",
  RECONCILIATION: "Checking files",
  ANALYSIS_SETTLE: "Analysing files",
};

export function LibraryScanProgress({ run }: { run: Progress }) {
  return (
    <div role="group" aria-label="Scan progress" className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted tabular-nums">
      <span>{stages[run.currentStage] ?? "Scanning"}</span>
      <span>{run.discoveredCount.toLocaleString()} {run.discoveredCount === 1 ? "file" : "files"} found</span>
      <span>{run.matchedCount.toLocaleString()} matched</span>
      <span>{run.analysisSucceededCount.toLocaleString()} analysed this scan</span>
      {run.analysisFailedCount > 0 && <span>{run.analysisFailedCount.toLocaleString()} failed analysis</span>}
      {run.providerBlockedCount > 0 && <span>{run.providerBlockedCount.toLocaleString()} awaiting provider setup</span>}
    </div>
  );
}
