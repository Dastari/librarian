import "@testing-library/jest-dom/vitest";

import { afterEach, vi } from "vitest";

/*
 * jsdom leaves out most of the layout and observer APIs the UI kit relies on. These are the
 * smallest stand-ins that let components mount and behave deterministically in tests; nothing
 * here changes what the components do in a browser. Pure modules opt out of jsdom with a
 * `// @vitest-environment node` docblock, so everything below is guarded.
 */

class MockObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
  takeRecords(): [] {
    return [];
  }
}

if (typeof window !== "undefined") {
  if (!("ResizeObserver" in globalThis)) {
    Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, writable: true, value: MockObserver });
  }

  if (!("IntersectionObserver" in globalThis)) {
    Object.defineProperty(globalThis, "IntersectionObserver", {
      configurable: true,
      writable: true,
      value: class extends MockObserver {
        readonly root = null;
        readonly rootMargin = "";
        readonly thresholds: number[] = [];
      },
    });
  }

  if (typeof window.matchMedia !== "function") {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      writable: true,
      value: (query: string) => ({
        matches: false,
        media: query,
        onchange: null,
        addEventListener: () => {},
        removeEventListener: () => {},
        addListener: () => {},
        removeListener: () => {},
        dispatchEvent: () => false,
      }),
    });
  }

  if (!Element.prototype.scrollIntoView) Element.prototype.scrollIntoView = () => {};
  if (!Element.prototype.hasPointerCapture) Element.prototype.hasPointerCapture = () => false;
  if (!Element.prototype.setPointerCapture) Element.prototype.setPointerCapture = () => {};
  if (!Element.prototype.releasePointerCapture) Element.prototype.releasePointerCapture = () => {};
  // jsdom logs "Not implemented" for these; the components only use them for polish.
  Object.defineProperty(window, "scrollTo", { configurable: true, writable: true, value: () => {} });
  if (!("PointerEvent" in window)) Object.defineProperty(window, "PointerEvent", { writable: true, value: MouseEvent });

  // Vitest 5.1.2 looks up jsdom Blob bytes in `jsdom/lib/generated/idl/utils.js`, which
  // jsdom 31.3 moved to `webidl2js-internals.js`. Bridge `URL.createObjectURL` for jsdom Blobs
  // when needed; becomes a no-op once Vitest adds `webidl2js-internals.js`.
  try {
    URL.revokeObjectURL(URL.createObjectURL(new window.Blob()));
  } catch {
    const originalCreateObjectURL = URL.createObjectURL.bind(URL);
    const { createRequire } = await import("node:module");
    const { Blob: NodeBlob } = await import("node:buffer");
    const require = createRequire(import.meta.url);
    const { implForWrapper } = require("jsdom/lib/generated/idl/webidl2js-internals.js") as {
      implForWrapper?: (wrapper: unknown) => { _bytes?: Uint8Array<ArrayBuffer>; _buffer?: Uint8Array<ArrayBuffer> } | undefined;
    };
    URL.createObjectURL = (obj: Blob | MediaSource) => {
      if (obj instanceof window.Blob && implForWrapper) {
        const impl = implForWrapper(obj);
        if (impl) {
          const bytes = impl._bytes ?? impl._buffer ?? new Uint8Array(new ArrayBuffer(0));
          return originalCreateObjectURL(
            new NodeBlob([bytes], { type: obj.type }) as unknown as Blob,
          );
        }
      }
      return originalCreateObjectURL(obj);
    };
  }
}

afterEach(async () => {
  if (typeof window !== "undefined") {
    const { cleanup } = await import("@testing-library/react");
    cleanup();
    window.localStorage.clear();
    window.sessionStorage.clear();
  }
  vi.clearAllMocks();
});
