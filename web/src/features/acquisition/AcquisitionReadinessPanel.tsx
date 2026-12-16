import { useQuery } from "@apollo/client/react";
import { useNavigate } from "@tanstack/react-router";
import { Button } from "glass-ux/button";
import { Notice } from "glass-ux/notice";

import {
  AcquisitionReadinessDocument,
  type AcquisitionReadinessArea,
  type AcquisitionReadinessInput,
} from "@/graphql/generated/graphql";

import { attentionChecks, fixPath, type ReadinessCheckLike } from "./readiness";

function FixLink({ check }: { check: ReadinessCheckLike }) {
  const navigate = useNavigate();
  const path = fixPath(check.fixPath);
  if (!path) return null;
  return <Button size="sm" variant="ghost" onClick={() => void navigate({ to: path })}>{check.fixLabel ?? "Fix it"}</Button>;
}

/** One line for a report with nothing to act on: what a request will use. */
function readySummary(report: { schedulerEnabled: boolean; usableSources: number; watchedFeeds: number; qualityProfile?: string | null }): string {
  const sources = report.usableSources === 1 ? "1 source" : `${report.usableSources} sources`;
  const feeds = report.watchedFeeds ? `, ${report.watchedFeeds === 1 ? "1 feed" : `${report.watchedFeeds} feeds`}` : "";
  const profile = report.qualityProfile ? `, ${report.qualityProfile} quality` : "";
  return `${sources}${feeds}${profile}. ${report.schedulerEnabled ? "Automatic downloads are on." : "Automatic downloads are off."}`;
}

/**
 * Whether a request can really download: the scheduler, sources and their sign-ins, the download
 * client, its folders and free space, and the quality profile (design.md Q157). Blockers and
 * warnings are listed with a link to the fix; with nothing to act on it is one line. Read once
 * when shown: readiness is a check, not live data.
 */
export function AcquisitionReadinessPanel({ input, areas, skip = false, hideWhenReady = false }: {
  input?: AcquisitionReadinessInput;
  /** Only these checks (and only their blockers count). Default: all. */
  areas?: readonly AcquisitionReadinessArea[];
  skip?: boolean;
  hideWhenReady?: boolean;
}) {
  const { data, error } = useQuery(AcquisitionReadinessDocument, { variables: { input }, skip, fetchPolicy: "network-only" });
  const report = data?.acquisitionReadiness;
  if (skip) return null;
  if (error) return <Notice tone="warning" compact>Could not check whether downloads are ready.</Notice>;
  if (!report) return <div aria-busy="true" className="h-10" />;

  const checks = areas ? report.checks.filter((check) => areas.includes(check.area)) : report.checks;
  const attention = attentionChecks(checks);
  if (attention.length === 0) {
    return hideWhenReady ? null : <Notice tone="success" compact title="Ready to download">{areas ? (checks[0]?.detail ?? checks[0]?.title) : readySummary(report)}</Notice>;
  }
  return (
    <div className="flex flex-col gap-2" aria-label="Download readiness">
      {attention.map((check) => (
        <Notice key={`${check.area}:${check.title}`} tone={check.level === "BLOCKED" ? "danger" : "warning"} title={check.title} action={<FixLink check={check} />}>
          {check.detail}
        </Notice>
      ))}
    </div>
  );
}
