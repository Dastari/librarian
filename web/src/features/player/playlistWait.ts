/**
 * A growing HLS playlist (a stream copy, an audio-only conversion, or a burn-in of a file of unknown
 * length) lists only what the server has packaged so far. Given a start position beyond that, hls.js
 * and native players start at the newest segment instead, and progress then records that earlier
 * position. So a resume there waits for the playlist to reach it first (design.md Q161).
 */

/** How often the playlist is read again while waiting. */
export const PLAYLIST_POLL_MS = 2000;
/** Give up when the playlist has not grown for this long: packaging has stalled or stopped. */
export const PLAYLIST_STALL_MS = 60_000;

export interface ListedPlaylist {
  /** Seconds the playlist lists. */
  end: number;
  /** `#EXT-X-ENDLIST`: nothing more will be added. */
  complete: boolean;
}

/** Sum a media playlist's segment lengths. */
export function readPlaylist(text: string): ListedPlaylist {
  let end = 0;
  for (const line of text.split(/\r?\n/)) {
    const match = /^#EXTINF:([\d.]+)/.exec(line.trim());
    if (match) end += Number(match[1]) || 0;
  }
  return { end, complete: /^#EXT-X-ENDLIST\s*$/m.test(text) };
}

export class PlaylistStalledError extends Error {
  constructor() {
    super("The server is still preparing this part of the file. Retry playback in a moment.");
    this.name = "PlaylistStalledError";
  }
}

function sleep(ms: number, signal: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    if (signal.aborted) { reject(signal.reason); return; }
    const timer = setTimeout(() => { signal.removeEventListener("abort", stop); resolve(); }, ms);
    const stop = () => { clearTimeout(timer); reject(signal.reason); };
    signal.addEventListener("abort", stop, { once: true });
  });
}

/**
 * Resolve once `url` lists media past `position`, or is complete. Returns at once for a start at
 * the beginning, or when the playlist can't be read (the player then reports that itself). Each
 * read is one small request, and the server does no extra work for it. Rejects with
 * {@link PlaylistStalledError} when the playlist stops growing for `stallMs`, and with the
 * signal's reason when the caller moves on (another file, track, or unmount).
 */
export async function waitForListedPosition(
  url: string,
  position: number,
  signal: AbortSignal,
  { pollMs = PLAYLIST_POLL_MS, stallMs = PLAYLIST_STALL_MS, onWaiting }: { pollMs?: number; stallMs?: number; onWaiting?: (listed: ListedPlaylist) => void } = {},
): Promise<void> {
  if (!(position > 0)) return;
  let lastEnd = -1;
  let grewAt = Date.now();
  for (;;) {
    let delay = pollMs;
    let response: Response;
    try {
      response = await fetch(url, { credentials: "include", signal, cache: "no-store" });
    } catch (error) {
      if (signal.aborted) throw signal.reason;
      return;
    }
    if (response.ok) {
      const listed = readPlaylist(await response.text());
      // A bit past the position, so there is something to play from it.
      if (listed.complete || listed.end >= position + 1) return;
      if (listed.end > lastEnd) {
        lastEnd = listed.end;
        grewAt = Date.now();
      }
      onWaiting?.(listed);
    } else if (response.status === 503) {
      // Busy (no transcode slot yet, or the playlist isn't written): ask again when told to.
      const after = Number(response.headers.get("Retry-After"));
      if (Number.isFinite(after) && after > 0) delay = Math.max(delay, after * 1000);
    } else {
      return;
    }
    if (Date.now() - grewAt >= stallMs) throw new PlaylistStalledError();
    await sleep(delay, signal);
  }
}
