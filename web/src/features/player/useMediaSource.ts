import { useCallback, useEffect, useRef, useState, type RefObject } from "react";

import { resolvePlaybackSource, type PlaybackSource } from "@/lib/api/urls";
import { isConstrainedDevice } from "@/lib/tv-app";

import { waitForListedPosition } from "./playlistWait";

type HlsModule = typeof import("hls.js");
type HlsInstance = import("hls.js").default;

export interface MediaSourceOptions {
  audioStreamIndex?: number;
  /** A picture subtitle to burn into the picture: the server encodes a variant with it. */
  burnSubtitleId?: string;
  retryKey?: number;
  /** A new playback activation restarts even when it uses the same file. */
  activationKey?: string | number;
}

export interface MediaSourceState {
  source: PlaybackSource | null;
  loading: boolean;
  error: string | null;
  /** Full file duration; growing HLS playlists under-report it. */
  duration: number | undefined;
  hls: HlsInstance | null;
  /** Waiting for a growing playlist to reach the start position (Q164): the seconds listed so far. */
  preparing?: number;
  retry: () => void;
  /** Synchronous guard for pause/time events emitted by source teardown and loading. */
  isTransitioning: () => boolean;
}

type SourceSnapshot = Omit<MediaSourceState, "retry" | "isTransitioning">;
const emptySource: SourceSnapshot = { source: null, loading: false, error: null, duration: undefined, hls: null };
const MAX_HLS_RECOVERIES = 2;
const MAX_HLS_BUSY_RECOVERIES = 5;
const DEFAULT_BUSY_RETRY_MS = 2000;
const MAX_BUSY_RETRY_MS = 15_000;

function hlsRetryAfterMs(data: { networkDetails?: unknown }): number {
  const details = data.networkDetails as
    | { getResponseHeader?: (name: string) => string | null; headers?: { get?: (name: string) => string | null } }
    | null
    | undefined;
  const raw =
    typeof details?.getResponseHeader === "function"
      ? details.getResponseHeader("Retry-After")
      : typeof details?.headers?.get === "function"
        ? details.headers.get("Retry-After")
        : null;
  const seconds = raw !== null ? Number(raw) : NaN;
  if (Number.isFinite(seconds) && seconds > 0) {
    return Math.min(MAX_BUSY_RETRY_MS, Math.max(1000, Math.round(seconds * 1000)));
  }
  return DEFAULT_BUSY_RETRY_MS;
}

/**
 * hls.js buffer sizes. Elsewhere: 60 s ahead and 90 s behind (hls.js caps the forward buffer at
 * 60 MB by default). In the TV app and on 2 GB devices the buffer lives in the same few hundred MB
 * as the page, so it is kept to 30 s ahead (60 s at most), 10 s behind and 30 MB (Q139).
 */
export function hlsBufferConfig(constrained: boolean) {
  return constrained
    ? { maxBufferLength: 30, maxMaxBufferLength: 60, backBufferLength: 10, maxBufferSize: 30 * 1000 * 1000 }
    : { maxBufferLength: 60, backBufferLength: 90 };
}

/** Attaches one source generation; late promises and media listeners belong only to it. */
export function useMediaSource(
  mediaFileId: string | null,
  element: RefObject<HTMLMediaElement | null>,
  startPosition?: number,
  options?: MediaSourceOptions,
): MediaSourceState {
  const [state, setState] = useState<SourceSnapshot>(emptySource);
  const [attempt, setAttempt] = useState(0);
  const startRef = useRef(startPosition);
  startRef.current = startPosition;
  const transition = useRef(true);
  const previous = useRef<{ fileId: string; activationKey?: string | number; position: number } | null>(null);
  const { audioStreamIndex, burnSubtitleId, retryKey, activationKey } = options ?? {};
  // Used as well as effect cancellation: a render for another item must never expose
  // the previous item's source or let its event handlers write the new transport.
  const key = JSON.stringify([mediaFileId, activationKey, audioStreamIndex, burnSubtitleId, retryKey, attempt]);
  const currentKey = useRef(key);
  currentKey.current = key;
  const attachedKey = useRef<string | null>(null);
  const retry = useCallback(() => {
    transition.current = true;
    setAttempt((value) => value + 1);
  }, []);
  const isTransitioning = useCallback(() => transition.current || attachedKey.current !== currentKey.current, []);

  useEffect(() => {
    const media = element.current;
    transition.current = true;
    attachedKey.current = key;
    if (!mediaFileId || !media) {
      previous.current = null;
      setState(emptySource);
      return;
    }
    const controller = new AbortController();
    let cancelled = false;
    let terminal = false;
    let hls: HlsInstance | null = null;
    let recoveries = 0;
    let busyRecoveries = 0;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    const clearRetryTimer = () => {
      if (retryTimer !== undefined) {
        clearTimeout(retryTimer);
        retryTimer = undefined;
      }
    };
    const saved = previous.current;
    const start = saved?.fileId === mediaFileId && saved.activationKey === activationKey ? saved.position : startRef.current;
    const position = typeof start === "number" && Number.isFinite(start) && start > 0 ? start : 0;
    let lastPosition = position;
    let metadataReady = false;
    const rememberPosition = () => {
      if (!terminal && metadataReady && Number.isFinite(media.currentTime)) lastPosition = media.currentTime;
    };
    const active = () => !cancelled && currentKey.current === key;
    setState({ ...emptySource, loading: true });

    const fail = (message: string) => {
      if (!active() || terminal) return;
      rememberPosition();
      terminal = true;
      // destroy() can call media.load(), emitting pause/timeupdate at zero. Keep
      // those events suppressed and the last real position frozen until Retry.
      transition.current = true;
      clearRetryTimer();
      hls?.destroy();
      hls = null;
      setState((snapshot) => ({ ...snapshot, error: message, loading: false, hls: null }));
    };
    const applyStart = () => {
      if (!active() || terminal) return;
      try {
        media.currentTime = position;
      } catch {
        fail("Playback could not resume at the saved position. Retry playback.");
        return;
      }
      metadataReady = true;
      lastPosition = position;
      transition.current = false;
      setState((snapshot) => ({ ...snapshot, loading: false }));
    };
    const ready = () => {
      if (!active() || terminal) return;
      transition.current = false;
      setState((snapshot) => snapshot.loading ? { ...snapshot, loading: false } : snapshot);
    };
    const onError = () => {
      fail("This media could not be played. Retry playback.");
    };
    media.addEventListener("loadedmetadata", applyStart, { once: true });
    media.addEventListener("canplay", ready);
    media.addEventListener("playing", ready);
    media.addEventListener("error", onError);
    media.addEventListener("timeupdate", rememberPosition);

    void (async () => {
      try {
        const source = await resolvePlaybackSource(mediaFileId, controller.signal, { audioStreamIndex, burnSubtitleId });
        if (!active() || terminal) return;
        if (source.isHls && position > 0) {
          // A growing playlist may not reach the start yet; players would start at its newest segment.
          await waitForListedPosition(source.url, position, controller.signal, {
            onWaiting: (listed) => { if (active() && !terminal) setState((snapshot) => ({ ...snapshot, preparing: listed.end })); },
          });
          if (!active() || terminal) return;
        }
        if (!source.isHls) {
          setState({ source, loading: true, error: null, duration: source.duration, hls: null });
          media.src = source.url;
          return;
        }

        // hls.js whenever it can run. Current Chrome also answers yes to native HLS, but its player
        // reads our growing playlist as a live stream of unknown length: no timeline, no seeking,
        // and a demuxer error on a segment hls.js plays. Native is for devices without Media Source.
        const hasMediaSource = "MediaSource" in window || "ManagedMediaSource" in window;
        const Hls: HlsModule["default"] | null = hasMediaSource ? (await import("hls.js")).default : null;
        if (!active() || terminal) return;
        if (!Hls?.isSupported()) {
          if (!media.canPlayType("application/vnd.apple.mpegurl")) {
            fail("This browser cannot play streamed media.");
            return;
          }
          setState({ source, loading: true, error: null, duration: source.duration, hls: null });
          media.src = source.url;
          return;
        }
        const instance = new Hls({
          lowLatencyMode: false,
          ...hlsBufferConfig(isConstrainedDevice()),
          enableWorker: true,
          // A stream copy's playlist stays open until it's finished, which hls.js treats as live:
          // without this it starts near the newest segment rather than at the beginning.
          startPosition: position,
          // Bound hls.js's own request attempts as well as our fatal recoveries.
          manifestLoadingMaxRetry: 2, levelLoadingMaxRetry: 2, fragLoadingMaxRetry: 2,
          // The server holds the first request until the transcode has written a playlist, and
          // can still answer "not yet" on a slow start.
          manifestLoadingRetryDelay: 1000,
          // After a seek the server has to start encoding from there, which can take a while.
          fragLoadingTimeOut: 45_000,
        });
        hls = instance;
        if (Hls.Events.FRAG_LOADED) {
          instance.on(Hls.Events.FRAG_LOADED, () => {
            if (!active() || terminal) return;
            busyRecoveries = 0;
            clearRetryTimer();
          });
        }
        instance.on(Hls.Events.ERROR, (_event, data) => {
          if (!active() || terminal || !data.fatal) return;
          const isManifest = data.details === Hls.ErrorDetails.MANIFEST_LOAD_ERROR || data.details === Hls.ErrorDetails.MANIFEST_LOAD_TIMEOUT;
          const isBusy = data.type === Hls.ErrorTypes.NETWORK_ERROR && data.response?.code === 503;
          if (isBusy) {
            if (busyRecoveries < MAX_HLS_BUSY_RECOVERIES) {
              busyRecoveries += 1;
              clearRetryTimer();
              const delay = hlsRetryAfterMs(data);
              retryTimer = setTimeout(() => {
                retryTimer = undefined;
                if (!active() || terminal) return;
                if (isManifest) instance.loadSource(source.url);
                else instance.startLoad();
              }, delay);
              return;
            }
            fail("The server is still preparing this part of the file. Retry playback in a moment.");
            return;
          }
          if (recoveries < MAX_HLS_RECOVERIES) {
            recoveries += 1;
            if (isManifest) {
              instance.loadSource(source.url);
              return;
            }
            if (data.type === Hls.ErrorTypes.NETWORK_ERROR) {
              instance.startLoad();
              return;
            }
            if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
              instance.recoverMediaError();
              return;
            }
          }
          fail("Playback failed. The server could not prepare this file. Retry playback.");
        });
        instance.on(Hls.Events.MEDIA_ATTACHED, () => {
          if (active() && !terminal) instance.loadSource(source.url);
        });
        setState({ source, loading: true, error: null, duration: source.duration, hls: instance });
        instance.attachMedia(media);
      } catch (error) {
        if (active() && !controller.signal.aborted) {
          fail(error instanceof Error ? error.message : "The media source could not be loaded. Retry playback.");
        }
      }
    })();

    return () => {
      cancelled = true;
      transition.current = true;
      if (!terminal) rememberPosition();
      previous.current = { fileId: mediaFileId, activationKey, position: lastPosition };
      controller.abort();
      clearRetryTimer();
      media.removeEventListener("loadedmetadata", applyStart);
      media.removeEventListener("canplay", ready);
      media.removeEventListener("playing", ready);
      media.removeEventListener("error", onError);
      media.removeEventListener("timeupdate", rememberPosition);
      hls?.destroy();
      hls = null;
      media.removeAttribute("src");
      media.load();
    };
  }, [mediaFileId, element, activationKey, audioStreamIndex, burnSubtitleId, retryKey, attempt, key]);

  const snapshot = attachedKey.current === key ? state : { ...emptySource, loading: Boolean(mediaFileId) };
  return { ...snapshot, retry, isTransitioning };
}
