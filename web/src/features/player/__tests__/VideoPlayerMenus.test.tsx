import { act, fireEvent, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { CastAdapter } from "glass-ux/media-player";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { MediaFilePreviewsDocument } from "@/graphql/generated/graphql";
import { readPref } from "@/lib/prefs";
import { renderWithProviders } from "@/test";

import { subtitleTracks, VideoPlayer } from "../VideoPlayer";

const mocks = vi.hoisted(() => ({
  retry: vi.fn(),
  source: vi.fn(),
  connect: vi.fn(),
  mediaSource: null as { url: string; isHls: boolean; duration: number; info: null } | null,
  mediaError: null as string | null,
  audio: [] as Array<{ streamIndex: number; title: string; language: string; isDefault: boolean }>,
  subtitles: [] as Array<{ id: string; title: string; language: string; codec: string; sourceType: string }>,
}));

vi.mock("@/features/settings/useSettingsConnection", () => ({
  useSettingsConnection: (_document: unknown, _variables: unknown, select: (data: Record<string, unknown>) => unknown) => {
    const probe = { audioStreams: "audio", subtitles: "subtitles", mediaChapters: "chapters" };
    const kind = select(probe);
    return { rows: kind === "audio" ? mocks.audio : kind === "subtitles" ? mocks.subtitles : [], error: null };
  },
}));
vi.mock("@/lib/input-mode", () => ({ useInputMode: () => ({ mode: "pointer" }) }));
vi.mock("../CastButton", () => ({ CastButton: () => null }));
vi.mock("../useMediaSource", () => ({
  useMediaSource: (fileId: string | null, _element: unknown, _start: unknown, options: { audioStreamIndex?: number; burnSubtitleId?: string }) => {
    mocks.source(fileId, options.audioStreamIndex, options.burnSubtitleId);
    return { source: mocks.mediaSource, loading: false, error: mocks.mediaError, duration: 300, hls: null, retry: mocks.retry, isTransitioning: () => false };
  },
}));
vi.mock("../useProgressSync", () => ({ useProgressSync: () => ({ loading: false, resumePosition: 0, report: vi.fn(), flush: vi.fn(), describe: vi.fn() }), playbackDetails: () => null }));
vi.mock("../useCastAdapter", () => ({
  useCastAdapter: () => {
    const adapter: CastAdapter = {
      getSession: () => ({ status: "available" }), subscribe: () => () => undefined, connect: mocks.connect, disconnect: vi.fn(),
      load: vi.fn(), play: vi.fn(), pause: vi.fn(), seek: vi.fn(), stop: vi.fn(), setVolume: vi.fn(),
    };
    return { adapter, pickerOpen: false, setPickerOpen: vi.fn(), refresh: vi.fn() };
  },
}));

const item = { mediaFileId: "file-1", title: "Film", entity: { kind: "movie" as const, id: "movie-1" } };

describe("VideoPlayer", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.mediaSource = null;
    mocks.mediaError = null;
    mocks.audio = [];
    mocks.subtitles = [];
  });

  it("offers the file's audio tracks and re-requests the source for the one chosen", async () => {
    mocks.audio = [{ streamIndex: 1, title: "English", language: "en", isDefault: true }, { streamIndex: 2, title: "French", language: "fr", isDefault: false }];
    const onBack = vi.fn();
    await renderWithProviders(<VideoPlayer item={item} onBack={onBack} />);
    await userEvent.click(screen.getByRole("button", { name: "Audio track" }));
    await userEvent.click(await screen.findByRole("menuitemradio", { name: "French" }));
    expect(mocks.source).toHaveBeenLastCalledWith("file-1", 2, undefined);
    expect(onBack).not.toHaveBeenCalled();
  });

  it("offers fill mode only for a file with black bars, and remembers it on this device", async () => {
    window.localStorage.clear();
    const previews = {
      request: { query: MediaFilePreviewsDocument, variables: { id: "file-1" } },
      result: { data: { mediaFile: { __typename: "MediaFile", id: "file-1", previewsCheckedAt: "2026-11-09T00:00:00Z", pictureCrop: { __typename: "PictureCrop", left: 0, top: 138, width: 1920, height: 804, frameWidth: 1920, frameHeight: 1080 }, storyboard: null } } },
    };
    await renderWithProviders(<VideoPlayer item={item} onBack={vi.fn()} />, { mocks: [previews] });
    await userEvent.click(await screen.findByRole("button", { name: "Picture size" }));
    await userEvent.click(await screen.findByRole("menuitemradio", { name: /Fill the screen/ }));
    expect(readPref("player.pictureMode", "fit")).toBe("fill");
  });

  it("has no picture size menu for a file without black bars", async () => {
    await renderWithProviders(<VideoPlayer item={item} onBack={vi.fn()} />);
    expect(screen.queryByRole("button", { name: "Picture size" })).not.toBeInTheDocument();
  });

  it("has no audio menu for a file with one track", async () => {
    mocks.audio = [{ streamIndex: 1, title: "English", language: "en", isDefault: true }];
    await renderWithProviders(<VideoPlayer item={item} onBack={vi.fn()} />);
    expect(screen.queryByRole("button", { name: "Audio track" })).not.toBeInTheDocument();
  });

  it("gives the player only the subtitles the server can deliver as WebVTT", () => {
    expect(subtitleTracks("file-1", [
      { id: "sub-1", title: "English", language: "en", codec: "subrip", sourceType: "embedded" },
      { id: "sub-2", title: "Signs", language: "en", codec: "hdmv_pgs_subtitle", sourceType: "embedded" },
    ])).toEqual([{ id: "sub-1", src: "/api/media/file-1/subtitles/sub-1.vtt", label: "English", language: "en", kind: "subtitles" }]);
  });

  it("burns a picture subtitle in by asking for a new stream, and offers the search", async () => {
    // jsdom has no text tracks, so only a picture subtitle is rendered here.
    mocks.subtitles = [{ id: "sub-2", title: "", language: "eng", codec: "hdmv_pgs_subtitle", sourceType: "embedded" }];
    await renderWithProviders(<VideoPlayer item={item} onBack={vi.fn()} />);
    await userEvent.click(screen.getByRole("button", { name: "Subtitle options" }));
    await userEvent.click(await screen.findByRole("menuitemradio", { name: "English" }));
    expect(mocks.source).toHaveBeenLastCalledWith("file-1", undefined, "sub-2");
    await userEvent.click(screen.getByRole("button", { name: "Subtitle options" }));
    expect(await screen.findByRole("menuitem", { name: /Find subtitles/ })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: /Later by/ })).toBeInTheDocument();
  });

  it("leaves on Back and Escape, but not from inside a menu", async () => {
    mocks.audio = [{ streamIndex: 1, title: "English", language: "en", isDefault: true }, { streamIndex: 2, title: "French", language: "fr", isDefault: false }];
    const onBack = vi.fn();
    await renderWithProviders(<VideoPlayer item={item} onBack={onBack} />);
    await userEvent.click(screen.getByRole("button", { name: "Audio track" }));
    await screen.findByRole("menu");
    await userEvent.keyboard("{Escape}");
    expect(onBack).not.toHaveBeenCalled();
    await act(async () => { fireEvent.keyDown(window, { key: "GoBack" }); });
    expect(onBack).toHaveBeenCalledTimes(1);
    await userEvent.click(screen.getByRole("button", { name: "Back" }));
    expect(onBack).toHaveBeenCalledTimes(2);
  });

  it("opens the receiver picker from the player's cast button", async () => {
    await renderWithProviders(<VideoPlayer item={item} onBack={vi.fn()} />);
    await userEvent.click(screen.getByRole("button", { name: "Cast to a device" }));
    expect(mocks.connect).toHaveBeenCalledTimes(1);
  });

  it("stays paused when subtitle tracks update and trigger a controller re-attach", async () => {
    const { useState } = await import("react");
    // jsdom has no HTMLTrackElement.track; provide a minimal TextTrack stub so Glass's writeTracks completes.
    const originalTrack = Object.getOwnPropertyDescriptor(HTMLTrackElement.prototype, "track");
    const tracksMap = new WeakMap<HTMLTrackElement, { mode: string; activeCues: null; addEventListener: () => void; removeEventListener: () => void }>();
    Object.defineProperty(HTMLTrackElement.prototype, "track", {
      configurable: true,
      get(this: HTMLTrackElement) {
        let track = tracksMap.get(this);
        if (!track) {
          track = { mode: "disabled", activeCues: null, addEventListener: () => {}, removeEventListener: () => {} };
          tracksMap.set(this, track);
        }
        return track;
      },
    });
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
    try {
      mocks.mediaSource = { url: "/api/media/file-1/stream", isHls: false, duration: 300, info: null };
      let triggerUpdate!: () => void;
      function Harness() {
        const [, setTick] = useState(0);
        triggerUpdate = () => setTick((value) => value + 1);
        return <VideoPlayer item={item} onBack={vi.fn()} />;
      }
      const { container } = await renderWithProviders(<Harness />);
      const video = container.querySelector("video")!;
      expect(play).toHaveBeenCalledTimes(1);

      // Pause playback, then simulate a background scan adding a subtitle track (changing Glass's track signature).
      fireEvent.pause(video);
      play.mockClear();
      mocks.retry.mockClear();
      mocks.subtitles = [{ id: "sub-1", title: "English", language: "en", codec: "subrip", sourceType: "sidecar" }];
      mocks.mediaSource = { url: "/api/media/file-1/stream", isHls: false, duration: 300, info: null };
      await act(async () => { triggerUpdate(); });

      expect(mocks.retry).toHaveBeenCalledTimes(1);
      expect(play).not.toHaveBeenCalled();

      // An explicit Retry after a stream error still resumes playback.
      mocks.mediaError = "Stream dropped";
      await act(async () => { triggerUpdate(); });
      mocks.retry.mockClear();
      await userEvent.click(await screen.findByRole("button", { name: "Retry" }));
      expect(mocks.retry).toHaveBeenCalledTimes(1);
      mocks.mediaError = null;
      mocks.mediaSource = { url: "/api/media/file-1/stream", isHls: false, duration: 300, info: null };
      await act(async () => { triggerUpdate(); });
      expect(play).toHaveBeenCalledTimes(1);
    } finally {
      play.mockRestore();
      if (originalTrack) Object.defineProperty(HTMLTrackElement.prototype, "track", originalTrack);
      else delete (HTMLTrackElement.prototype as { track?: unknown }).track;
    }
  });

  it("stays paused on streamed HLS subtitle offset re-attach and after autoplay refusal", async () => {
    const { useState } = await import("react");
    const originalTrack = Object.getOwnPropertyDescriptor(HTMLTrackElement.prototype, "track");
    const tracksMap = new WeakMap<HTMLTrackElement, { mode: string; activeCues: null; addEventListener: () => void; removeEventListener: () => void }>();
    Object.defineProperty(HTMLTrackElement.prototype, "track", {
      configurable: true,
      get(this: HTMLTrackElement) {
        let track = tracksMap.get(this);
        if (!track) {
          track = { mode: "disabled", activeCues: null, addEventListener: () => {}, removeEventListener: () => {} };
          tracksMap.set(this, track);
        }
        return track;
      },
    });
    const refused = new DOMException("Autoplay blocked", "NotAllowedError");
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockRejectedValueOnce(refused).mockResolvedValue(undefined);
    try {
      mocks.subtitles = [{ id: "sub-1", title: "English", language: "en", codec: "subrip", sourceType: "sidecar" }];
      mocks.mediaSource = { url: "/api/media/file-1/hls/playlist.m3u8", isHls: true, duration: 300, info: null };
      let triggerUpdate!: () => void;
      function Harness() {
        const [, setTick] = useState(0);
        triggerUpdate = () => setTick((value) => value + 1);
        return <VideoPlayer item={item} onBack={vi.fn()} />;
      }
      await renderWithProviders(<Harness />);
      // Initial autoplay was refused; settle its rejection before changing subtitle timing.
      await act(async () => { await Promise.resolve(); });
      expect(play).toHaveBeenCalledTimes(1);
      play.mockClear();
      mocks.retry.mockClear();

      // Adjusting subtitle timing reloads tracks (re-attaching the HLS source) without auto-resuming.
      await userEvent.click(screen.getByRole("button", { name: "Subtitle options" }));
      await userEvent.click(await screen.findByRole("menuitem", { name: /Earlier by/ }));
      mocks.mediaSource = { url: "/api/media/file-1/hls/playlist.m3u8", isHls: true, duration: 300, info: null };
      await act(async () => { triggerUpdate(); });
      expect(mocks.retry).toHaveBeenCalledTimes(1);
      expect(play).not.toHaveBeenCalled();
    } finally {
      play.mockRestore();
      if (originalTrack) Object.defineProperty(HTMLTrackElement.prototype, "track", originalTrack);
      else delete (HTMLTrackElement.prototype as { track?: unknown }).track;
    }
  });

  it("keeps player controls shown on touch pointerout so taps reach buttons", async () => {
    const { container } = await renderWithProviders(<VideoPlayer item={item} onBack={vi.fn()} />);
    const stage = container.querySelector(".fa-media-stage") as HTMLElement;
    const video = container.querySelector("video")!;
    Object.defineProperty(video, "paused", { value: false, configurable: true });
    fireEvent.play(video);
    expect(stage.getAttribute("data-controls")).toBeNull();

    // Touch lift fires pointerout before click; controls must stay shown so the tap hits the button.
    const touchOut = new Event("pointerout", { bubbles: true });
    Object.defineProperty(touchOut, "pointerType", { value: "touch" });
    await act(async () => { stage.dispatchEvent(touchOut); });
    expect(stage.getAttribute("data-controls")).toBeNull();

    // Mouse leaving the stage still hides controls normally while playing.
    const mouseOut = new Event("pointerout", { bubbles: true });
    Object.defineProperty(mouseOut, "pointerType", { value: "mouse" });
    await act(async () => { stage.dispatchEvent(mouseOut); });
    expect(stage.getAttribute("data-controls")).toBe("hidden");
  });
});
