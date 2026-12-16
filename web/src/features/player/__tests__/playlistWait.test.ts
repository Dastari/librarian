import { afterEach, describe, expect, it, vi } from "vitest";

import { PlaylistStalledError, readPlaylist, waitForListedPosition } from "../playlistWait";

const playlist = (segments: number, complete = false) =>
  `#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-PLAYLIST-TYPE:EVENT\n${Array.from({ length: segments }, (_, n) => `#EXTINF:6.000000,\nseg_${String(n).padStart(3, "0")}.ts?audioStream=2\n`).join("")}${complete ? "#EXT-X-ENDLIST\n" : ""}`;
const reply = (body: string, status = 200, headers: Record<string, string> = {}) => new Response(status === 200 ? body : null, { status, headers });

afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); vi.restoreAllMocks(); });

describe("readPlaylist", () => {
  it("adds up what a growing playlist lists and sees its end", () => {
    expect(readPlaylist(playlist(3))).toEqual({ end: 18, complete: false });
    expect(readPlaylist(playlist(2, true))).toEqual({ end: 12, complete: true });
    expect(readPlaylist("#EXTM3U\n")).toEqual({ end: 0, complete: false });
  });
});

describe("waitForListedPosition", () => {
  it("does not ask at all for a start at the beginning", async () => {
    const fetch = vi.fn();
    vi.stubGlobal("fetch", fetch);
    await waitForListedPosition("/p.m3u8", 0, new AbortController().signal);
    expect(fetch).not.toHaveBeenCalled();
  });

  it("waits until the playlist lists past the position, honouring Retry-After while busy", async () => {
    vi.useFakeTimers();
    const replies = [reply("", 503, { "Retry-After": "5" }), reply(playlist(2)), reply(playlist(6)), reply(playlist(7))];
    const fetch = vi.fn(async () => replies.shift()!);
    vi.stubGlobal("fetch", fetch);
    const seen: number[] = [];
    let done = false;
    const wait = waitForListedPosition("/p.m3u8", 36, new AbortController().signal, { pollMs: 1000, onWaiting: (listed) => seen.push(listed.end) }).then(() => { done = true; });
    await vi.advanceTimersByTimeAsync(4000);
    expect(fetch).toHaveBeenCalledTimes(1); // Retry-After: 5 outranks the 1 s poll.
    await vi.advanceTimersByTimeAsync(1000);
    await vi.advanceTimersByTimeAsync(1000);
    await vi.advanceTimersByTimeAsync(1000);
    await wait;
    expect(done).toBe(true);
    expect(fetch).toHaveBeenCalledTimes(4);
    // Exactly at the position isn't enough: something must follow it.
    expect(seen).toEqual([12, 36]);
  });

  it("returns at once for a finished playlist, or one it cannot read", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => reply(playlist(2, true))));
    await waitForListedPosition("/p.m3u8", 500, new AbortController().signal);
    vi.stubGlobal("fetch", vi.fn(async () => reply("", 404)));
    await waitForListedPosition("/p.m3u8", 500, new AbortController().signal);
    vi.stubGlobal("fetch", vi.fn(async () => { throw new TypeError("offline"); }));
    await waitForListedPosition("/p.m3u8", 500, new AbortController().signal);
  });

  it("gives up when packaging stops growing, and stops at once when the caller moves on", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("fetch", vi.fn(async () => reply(playlist(2))));
    const stalled = waitForListedPosition("/p.m3u8", 36, new AbortController().signal, { pollMs: 1000, stallMs: 5000 });
    const outcome = stalled.catch((error: unknown) => error);
    await vi.advanceTimersByTimeAsync(6000);
    expect(await outcome).toBeInstanceOf(PlaylistStalledError);

    const controller = new AbortController();
    const fetch = vi.fn(async () => reply(playlist(1)));
    vi.stubGlobal("fetch", fetch);
    const aborted = waitForListedPosition("/p.m3u8", 36, controller.signal, { pollMs: 1000 }).catch((error: unknown) => error);
    await vi.advanceTimersByTimeAsync(10);
    controller.abort(new DOMException("moved on", "AbortError"));
    expect(await aborted).toMatchObject({ name: "AbortError" });
    await vi.advanceTimersByTimeAsync(5000);
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});
