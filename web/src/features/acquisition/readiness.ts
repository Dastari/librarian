import type { AcquisitionOutcome, AcquisitionReadinessLevel } from "@/graphql/generated/graphql";

/**
 * Words for what a search really did and what a request depends on (design.md Q157). The server
 * decides the outcome; this module is the only place that turns it into a message, so no screen
 * can promise a download the server did not schedule.
 */

/** Where the server may send someone to fix a problem. Any other path is ignored. */
export const FIX_PATHS = ["/settings/downloads", "/settings/sources", "/settings/network-shares", "/settings/quality"] as const;
export type FixPath = (typeof FIX_PATHS)[number];

export function fixPath(path: string | null | undefined): FixPath | null {
  return FIX_PATHS.find((known) => known === path) ?? null;
}

export interface ReadinessCheckLike {
  area: string;
  level: AcquisitionReadinessLevel;
  title: string;
  detail?: string | null;
  fixPath?: string | null;
  fixLabel?: string | null;
}

export interface SearchOutcomeLike {
  success: boolean;
  error?: string | null;
  queued: number;
  searched: number;
  outcome: AcquisitionOutcome;
  retryScheduled: boolean;
  detail?: string | null;
  upcoming: number;
  blockers: ReadinessCheckLike[];
}

export interface OutcomeMessage {
  tone: "success" | "info" | "warning" | "danger";
  title: string;
  description?: string;
  fix?: { label: string; path: FixPath };
}

const SCHEDULER_OFF = "Automatic downloads are off, so it will not be searched again on its own.";
const TURN_ON = { label: "Turn on automatic downloads", path: "/settings/downloads" as const };

function fixOf(check: ReadinessCheckLike | undefined): OutcomeMessage["fix"] {
  const path = fixPath(check?.fixPath);
  return path ? { label: check?.fixLabel ?? "Fix it", path } : undefined;
}

function sentence(...parts: Array<string | null | undefined>): string | undefined {
  const text = parts.filter((part): part is string => Boolean(part && part.trim())).join(" ");
  return text || undefined;
}

/** The message for one search of `subject` ("Severance", "this season"). */
export function describeSearchOutcome(result: SearchOutcomeLike, subject: string): OutcomeMessage {
  const retry = result.retryScheduled;
  switch (result.outcome) {
    case "QUEUED":
      return {
        tone: "success",
        title: result.queued > 1 ? `Downloading ${result.queued} releases for ${subject}` : `Downloading ${subject}`,
        description: retry ? "Anything still missing is searched for again automatically." : undefined,
      };
    case "SCHEDULED":
      return { tone: "info", title: `${subject} will be searched on the next automatic pass`, description: result.detail ?? undefined };
    case "WAITING_FOR_RELEASE": {
      const count = result.upcoming === 1 ? "1 item has" : `${result.upcoming} items have`;
      return retry
        ? { tone: "info", title: `${subject} will be searched once it is out`, description: `${count} not aired or been released yet.` }
        : { tone: "warning", title: `${subject} is not out yet`, description: sentence(`${count} not aired or been released yet.`, SCHEDULER_OFF), fix: TURN_ON };
    }
    case "FILTERED":
      return {
        tone: "warning",
        title: `No acceptable release for ${subject} yet`,
        description: sentence(result.detail, retry ? "It is searched for again automatically." : SCHEDULER_OFF),
        fix: retry ? { label: "Edit quality profiles", path: "/settings/quality" } : TURN_ON,
      };
    case "UNAVAILABLE":
      return {
        tone: "warning",
        title: `No release found for ${subject}`,
        description: retry ? "It is searched for again automatically." : SCHEDULER_OFF,
        fix: retry ? { label: "Open sources", path: "/settings/sources" } : TURN_ON,
      };
    case "BLOCKED": {
      const blocker = result.blockers[0];
      return {
        tone: "danger",
        title: `${subject} cannot download yet`,
        description: blocker ? sentence(`${blocker.title}.`, blocker.detail) : (result.detail ?? result.error ?? undefined),
        fix: fixOf(blocker) ?? (result.retryScheduled ? undefined : TURN_ON),
      };
    }
    case "FAILED":
      return { tone: "danger", title: `Could not send ${subject} to the download client`, description: result.error ?? result.detail ?? undefined };
    case "NOTHING_MISSING":
      return { tone: "info", title: `Nothing is missing for ${subject}`, description: "Nothing wanted is missing, so nothing was searched." };
  }
}

/** The checks a person has to act on, worst first. */
export function attentionChecks<T extends ReadinessCheckLike>(checks: readonly T[]): T[] {
  const rank = (check: T) => (check.level === "BLOCKED" ? 0 : 1);
  return checks.filter((check) => check.level !== "READY").sort((a, b) => rank(a) - rank(b));
}
