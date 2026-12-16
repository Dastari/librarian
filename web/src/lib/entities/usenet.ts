import type { EntityRef } from "glass-ux/ai";
import type { BadgeTone, StatusKind } from "glass-ux/badge";

import { entityPath } from "./kinds";

/** States a Usenet download worker is still actively working on or waiting to run. */
export const USENET_ACTIVE_STATES = ["queued", "downloading", "verifying", "repairing", "importing"] as const;

const STATE: Record<string, { label: string; status: StatusKind; tone: BadgeTone }> = {
  queued: { label: "Queued", status: "offline", tone: "neutral" },
  downloading: { label: "Downloading", status: "installing", tone: "info" },
  verifying: { label: "Verifying", status: "installing", tone: "info" },
  repairing: { label: "Repairing", status: "installing", tone: "warning" },
  importing: { label: "Importing", status: "installing", tone: "info" },
  completed: { label: "Completed", status: "online", tone: "success" },
  failed: { label: "Failed", status: "error", tone: "danger" },
  cancelled: { label: "Cancelled", status: "offline", tone: "neutral" },
};

export const USENET_STATES = Object.keys(STATE);

export function usenetStatus(state: string | null | undefined): { label: string; status: StatusKind; tone: BadgeTone } {
  return STATE[(state ?? "").toLowerCase()] ?? { label: state || "Unknown", status: "offline", tone: "neutral" };
}

/**
 * Only active or queued Usenet downloads may be cancelled (backend `cancelUsenetDownload`
 * stops the in-flight worker, cleans staging, and refuses completed rows; failed/cancelled
 * rows are already terminal and must keep their recorded state and error reason).
 */
export function isUsenetCancellable(state: string | null | undefined): boolean {
  const normalized = (state ?? "").toLowerCase();
  return (USENET_ACTIVE_STATES as readonly string[]).includes(normalized);
}

/**
 * Mirrors server authorization in `mutations/usenet.rs`:
 * - requires member or admin role
 * - admins can cancel any download; members can cancel only their own
 * - only active/queued states are cancellable
 */
export function canCancelUsenetDownload(
  row: { userId: string; state: string },
  user: { id: string; role?: string | null } | null | undefined,
  isAdmin: boolean,
): boolean {
  if (!isUsenetCancellable(row.state)) return false;
  if (isAdmin) return true;
  if (!user) return false;
  const role = (user.role ?? "").trim().toLowerCase();
  if (role !== "admin" && role !== "member" && role !== "user") return false;
  return row.userId === user.id;
}

/** Whether the release carries a blocklistable indexer GUID (the server only blocklists when present). */
export function canBlocklistUsenetDownload(row: { sourceGuid?: string | null }): boolean {
  return Boolean(row.sourceGuid && row.sourceGuid.trim().length > 0);
}

/**
 * Backend stores Usenet progress as a 0..100 percentage string (e.g. `"42.5"` or `"100"`).
 * Normalise to a 0..1 fraction for `MeterCell` and `Progress`.
 */
export function usenetProgress(row: {
  state: string;
  progress?: string | null;
  downloadedBytes?: number | null;
  sizeBytes?: number | null;
}): number {
  if (row.state.toLowerCase() === "completed") return 1;
  if (row.progress != null && row.progress.trim() !== "") {
    const parsed = Number(row.progress);
    if (Number.isFinite(parsed)) return Math.max(0, Math.min(1, parsed / 100));
  }
  if (row.sizeBytes && row.sizeBytes > 0 && row.downloadedBytes != null) {
    return Math.max(0, Math.min(1, row.downloadedBytes / row.sizeBytes));
  }
  return 0;
}

export interface UsenetLinks {
  showId?: string | null;
  season?: number | null;
  movie?: { id: string; title: string; year?: number | null } | null;
  episode?: { id: string; showId: string; season: number; episode: number; title?: string | null; show?: { id: string; name: string } | null } | null;
  album?: { id: string; name: string } | null;
  audiobook?: { id: string; title: string } | null;
}

/** What a Usenet download was grabbed for, as an entity chip reference. */
export function usenetTarget(row: UsenetLinks): (EntityRef & { href?: string }) | null {
  if (row.episode) {
    const code = `S${String(row.episode.season).padStart(2, "0")}E${String(row.episode.episode).padStart(2, "0")}`;
    const label = row.episode.show ? `${row.episode.show.name} · ${code}` : code;
    return { kind: "episode", id: row.episode.id, label, meta: row.episode.title ?? undefined, href: entityPath("episode", row.episode.id, row.episode.showId) };
  }
  if (row.movie) return { kind: "movie", id: row.movie.id, label: row.movie.title, meta: row.movie.year ? String(row.movie.year) : undefined, href: entityPath("movie", row.movie.id) };
  if (row.album) return { kind: "album", id: row.album.id, label: row.album.name, href: entityPath("album", row.album.id) };
  if (row.audiobook) return { kind: "audiobook", id: row.audiobook.id, label: row.audiobook.title, href: entityPath("audiobook", row.audiobook.id) };
  if (row.showId) {
    const label = row.season != null ? `Season ${row.season}` : "Show";
    return { kind: "show", id: row.showId, label, href: entityPath("show", row.showId) };
  }
  return null;
}

export function formatUsenetEta(seconds: number | null | undefined): string | null {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return null;
  const total = Math.round(seconds);
  if (total < 60) return `${total} s`;
  const minutes = Math.floor(total / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  const rem = minutes % 60;
  return rem > 0 ? `${hours} h ${rem} m` : `${hours} h`;
}
