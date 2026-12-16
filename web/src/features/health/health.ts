import type { SystemHealthArea, SystemHealthState } from "@/graphql/generated/graphql";

/**
 * Words, tones and links for the system health report (design.md "System health"). The server
 * decides every state; this module only names them and checks that a fix link goes somewhere this
 * app has, so a report can never send someone to an arbitrary address.
 */

export type HealthTone = "success" | "neutral" | "info" | "warning" | "danger";

export const AREA_LABELS: Record<SystemHealthArea, string> = {
  NAS: "Network shares",
  CAPACITY: "Free space",
  DOWNLOADS: "Downloads",
  SOURCES: "Sources",
  SCHEDULER: "Automatic downloads",
  IMPORTS: "Imports",
  SCANS: "Library scans",
  PROBES: "Media analysis",
  TRANSCODES: "Transcoding",
  BACKUP: "Backup",
  RESTORE_VERIFICATION: "Restore verification",
};

export const STATE_LABELS: Record<SystemHealthState, string> = {
  HEALTHY: "Healthy",
  UNKNOWN: "Unknown",
  STALE: "Out of date",
  WARNING: "Needs attention",
  UNAVAILABLE: "Unavailable",
  FAILED: "Failed",
};

const SEVERITY: Record<SystemHealthState, number> = { HEALTHY: 0, UNKNOWN: 1, STALE: 2, WARNING: 3, UNAVAILABLE: 4, FAILED: 5 };

export function stateTone(state: SystemHealthState): HealthTone {
  switch (state) {
    case "HEALTHY": return "success";
    case "UNKNOWN": return "neutral";
    case "STALE": return "info";
    case "WARNING": return "warning";
    case "UNAVAILABLE":
    case "FAILED": return "danger";
  }
}

export function worstState(states: readonly SystemHealthState[]): SystemHealthState {
  return states.reduce<SystemHealthState>((worst, state) => (SEVERITY[state] > SEVERITY[worst] ? state : worst), states.length ? "HEALTHY" : "UNKNOWN");
}

/** Settings pages a check may link to. Anything else is dropped. */
export const HEALTH_FIX_PATHS = [
  "/settings/network-shares",
  "/settings/downloads",
  "/settings/sources",
  "/settings/libraries",
  "/settings/backup",
  "/settings/logs",
  "/downloads",
] as const;
export type HealthFixPath = (typeof HEALTH_FIX_PATHS)[number];

export type HealthFixTarget =
  | { to: HealthFixPath }
  | { to: "/libraries/$libraryId/settings"; params: { libraryId: string } };

const LIBRARY_SETTINGS = /^\/libraries\/([A-Za-z0-9_-]+)\/settings$/;

/** Where a check's fix link may navigate, or null for a path this app does not have. */
export function healthFixTarget(path: string | null | undefined): HealthFixTarget | null {
  if (!path) return null;
  const known = HEALTH_FIX_PATHS.find((candidate) => candidate === path);
  if (known) return { to: known };
  const library = LIBRARY_SETTINGS.exec(path);
  return library ? { to: "/libraries/$libraryId/settings", params: { libraryId: library[1]! } } : null;
}

export interface HealthCheckLike {
  area: SystemHealthArea;
  state: SystemHealthState;
  title: string;
}

export interface HealthGroup<T extends HealthCheckLike> {
  area: SystemHealthArea;
  state: SystemHealthState;
  checks: T[];
}

/** Checks by area, in the order the server sent them, each with its worst state. */
export function groupByArea<T extends HealthCheckLike>(checks: readonly T[]): Array<HealthGroup<T>> {
  const groups = new Map<SystemHealthArea, T[]>();
  for (const check of checks) groups.set(check.area, [...(groups.get(check.area) ?? []), check]);
  return [...groups].map(([area, items]) => ({ area, state: worstState(items.map((item) => item.state)), checks: items }));
}

/** The one-line summary at the top of the screen. */
export function overallSummary(checks: readonly HealthCheckLike[]): { tone: "success" | "info" | "warning" | "danger"; title: string; detail?: string } {
  const attention = checks.filter((check) => SEVERITY[check.state] >= SEVERITY.WARNING);
  const unsure = checks.filter((check) => check.state === "UNKNOWN" || check.state === "STALE");
  if (attention.length > 0) {
    const failing = attention.some((check) => check.state === "FAILED" || check.state === "UNAVAILABLE");
    const areas = [...new Set(attention.map((check) => AREA_LABELS[check.area]))];
    return {
      tone: failing ? "danger" : "warning",
      title: attention.length === 1 ? "1 problem needs attention" : `${attention.length} problems need attention`,
      detail: areas.join(", "),
    };
  }
  if (unsure.length > 0) {
    return { tone: "info", title: "Working, but not everything is known", detail: [...new Set(unsure.map((check) => AREA_LABELS[check.area]))].join(", ") };
  }
  return { tone: "success", title: "Everything is working" };
}
