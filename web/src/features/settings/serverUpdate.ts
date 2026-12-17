import type { ServerUpdateStatusFieldsFragment } from "@/graphql/generated/graphql";

export type ServerUpdate = ServerUpdateStatusFieldsFragment;
export type UpgradeOutcome = ServerUpdate["history"][number];

const BUILD_KINDS: Record<string, string> = {
  release: "Release build",
  debug: "Debug build",
  docker: "Docker image",
  dev: "Release build in dev mode",
  source: "Built from source",
};

/** `buildKind` as words. */
export function buildKindLabel(kind: string): string {
  return BUILD_KINDS[kind] ?? kind;
}

const MANAGED_MODES: Record<string, string> = {
  systemd: "Managed systemd installer",
  unmanaged: "Unmanaged (manual updates only)",
};

export function managedModeLabel(mode: string): string {
  return MANAGED_MODES[mode] ?? mode;
}

const STAGES: Record<string, string> = {
  downloading: "Downloading",
  verifying: "Verifying",
  staging: "Staging",
  queued: "Queued for managed updater",
  backing_up: "Backing up & switching",
  installing: "Installing",
  restarting: "Restarting",
  rolling_back: "Rolling back",
  completed: "Completed",
  rolled_back: "Rolled back",
  cancelled: "Cancelled",
  interrupted: "Interrupted",
  failed: "Failed",
};

const TERMINAL_STAGES = new Set(["completed", "rolled_back", "cancelled", "interrupted", "failed"]);

export function stageLabel(stage: string): string {
  return STAGES[stage] ?? stage;
}

/** An upgrade or rollback is actively running: the page polls while it is. */
export function upgradeRunning(status: Pick<ServerUpdate, "progress"> | null | undefined): boolean {
  return Boolean(status?.progress && !status.progress.failed && !TERMINAL_STAGES.has(status.progress.stage));
}

const OUTCOMES: Record<string, { label: string; tone: "success" | "danger" | "warning" | "neutral" }> = {
  upgraded: { label: "Upgraded", tone: "success" },
  rolled_back: { label: "Rolled back", tone: "warning" },
  cancelled: { label: "Cancelled", tone: "neutral" },
  interrupted: { label: "Interrupted", tone: "danger" },
  failed: { label: "Failed", tone: "danger" },
};

export function outcomeLabel(outcome: string): { label: string; tone: "success" | "danger" | "warning" | "neutral" } {
  return OUTCOMES[outcome] ?? { label: outcome, tone: "neutral" };
}

/** The one-line answer to "am I up to date?". */
export function summary(status: Pick<ServerUpdate, "currentVersion" | "updateAvailable" | "latest" | "lastCheckedAt" | "channel" | "trustConfigured">): string {
  if (!status.trustConfigured) return "Signing trust not configured (fail-closed)";
  if (!status.lastCheckedAt) return "Not checked yet";
  if (!status.latest) return `No verified ${status.channel === "dev" ? "" : "stable "}releases found`;
  if (status.updateAvailable) return `Librarian ${status.latest.version} is available (verified)`;
  return `Up to date (${status.currentVersion})`;
}

/** Format the first 12 hex characters of a SHA-256 digest for display. */
export function shortDigest(sha256: string | null | undefined): string | null {
  if (!sha256) return null;
  return sha256.slice(0, 12);
}

/** The release notes from a `server_update` notification's `actionData`. */
export function serverUpdateDetails(actionData: string | null | undefined): { version?: string; url?: string; canUpgrade: boolean } | null {
  if (!actionData) return null;
  try {
    const data = JSON.parse(actionData) as Record<string, unknown>;
    const text = (value: unknown) => (typeof value === "string" && value ? value : undefined);
    const url = text(data.url);
    // Only GitHub release pages are offered as links.
    return { version: text(data.version), url: url && /^https:\/\/github\.com\//.test(url) ? url : undefined, canUpgrade: data.canUpgrade === true };
  } catch {
    return null;
  }
}
