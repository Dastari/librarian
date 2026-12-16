import { useQuery } from "@apollo/client/react";
import { useNavigate } from "@tanstack/react-router";
import { Badge } from "glass-ux/badge";
import { Button } from "glass-ux/button";
import { RelativeTime } from "glass-ux/data-table";
import { Notice } from "glass-ux/notice";
import { useState } from "react";

import { SystemHealthDocument, type SystemHealthQuery } from "@/graphql/generated/graphql";
import { useIsAdmin } from "@/lib/auth/useSession";
import { isForbiddenError, isUnauthorizedError } from "@/lib/graphql/errors";

import { SettingsLoadError } from "../settings/SettingsLoadError";
import { SettingsPage, SettingsSection } from "../settings/SettingsSection";
import { AREA_LABELS, STATE_LABELS, groupByArea, healthFixTarget, overallSummary, stateTone } from "./health";

type Check = SystemHealthQuery["systemHealth"]["checks"][number];

/** Re-read while the screen is open. The server reuses a report for 30 seconds, so this is cheap. */
export const HEALTH_POLL_MS = 60_000;

function FixButton({ check }: { check: Check }) {
  const navigate = useNavigate();
  const target = healthFixTarget(check.fixPath);
  if (!target) return null;
  return (
    <Button size="sm" variant="ghost" onClick={() => void navigate(target)}>
      {check.fixLabel ?? "Open settings"}
    </Button>
  );
}

function CheckRow({ check }: { check: Check }) {
  return (
    <div className="flex min-w-0 flex-wrap items-start justify-between gap-x-3 gap-y-1" data-health-state={check.state}>
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <Badge size="sm" marker="dot" tone={stateTone(check.state)}>{STATE_LABELS[check.state]}</Badge>
          <span className="text-label-md text-foreground">{check.title}</span>
        </div>
        {check.detail ? <p className="text-label-sm text-muted">{check.detail}</p> : null}
        {check.observedAt ? (
          <span className="text-label-sm text-muted">
            Recorded <RelativeTime value={check.observedAt} />
          </span>
        ) : null}
      </div>
      <FixButton check={check} />
    </div>
  );
}

/**
 * What is wrong with the server and where to fix it: shares, free space, downloads, sources, the
 * scheduler, imports, scans, analysis, transcoding, backups and restore checks (design.md "System
 * health"). Administrators only; the server enforces it too. A report is shown only while the
 * signed-in person is an administrator and the server has not refused them: a cached or earlier
 * report is dropped as soon as either stops being true.
 */
export function SystemHealthSettings() {
  const isAdmin = useIsAdmin();
  const { data, previousData, error, refetch } = useQuery(SystemHealthDocument, {
    variables: { refresh: false },
    fetchPolicy: "cache-and-network",
    pollInterval: isAdmin ? HEALTH_POLL_MS : 0,
    notifyOnNetworkStatusChange: false,
    skip: !isAdmin,
  });
  const [refreshing, setRefreshing] = useState<"idle" | "pending" | "success" | "error">("idle");
  const [refused, setRefused] = useState(false);
  const denied = !isAdmin || refused || isForbiddenError(error) || isUnauthorizedError(error);
  const report = denied ? undefined : (data ?? previousData)?.systemHealth;

  const refresh = async () => {
    setRefreshing("pending");
    try {
      await refetch({ refresh: true });
      setRefreshing("success");
    } catch (failure) {
      if (isForbiddenError(failure as never) || isUnauthorizedError(failure as never)) setRefused(true);
      setRefreshing("error");
    }
  };

  if (denied) {
    return (
      <SettingsPage>
        <section aria-label="Overall health" className="settings-measure flex flex-col gap-2">
          <Notice tone="warning" title="Only administrators can see system health">
            Sign in with an administrator account to check the server.
          </Notice>
        </section>
      </SettingsPage>
    );
  }

  const summary = report ? overallSummary(report.checks) : null;
  return (
    <SettingsPage>
      <section aria-label="Overall health" className="settings-measure flex flex-col gap-2">
        {summary ? (
          <Notice
            tone={summary.tone}
            title={summary.title}
            action={
              <Button size="sm" variant="secondary" status={refreshing === "idle" ? undefined : refreshing} pendingLabel="Checking" successLabel="Checked" errorLabel="Failed" onClick={() => void refresh()}>
                Check again
              </Button>
            }
          >
            {summary.detail}
          </Notice>
        ) : (
          <div aria-busy="true" className="h-12" />
        )}
        <p className="min-h-5 text-label-sm text-muted">
          {report ? (
            <>
              Checked <RelativeTime value={report.generatedAt} />
              {report.fromCache && report.refreshAfterSeconds > 0 ? `. A new check is possible in ${report.refreshAfterSeconds} s.` : "."}
            </>
          ) : null}
        </p>
        <SettingsLoadError error={error} retry={() => refetch().catch(() => {})} hasRows={Boolean(report)} />
      </section>
      {report
        ? groupByArea(report.checks).map((group) => (
            <SettingsSection key={group.area} title={AREA_LABELS[group.area]} width="readable">
              {group.checks.map((check, index) => (
                <CheckRow key={`${check.title}:${index}`} check={check} />
              ))}
            </SettingsSection>
          ))
        : null}
    </SettingsPage>
  );
}
