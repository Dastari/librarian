import { isRedirect } from "@tanstack/react-router";
import { describe, expect, it, vi } from "vitest";

const snapshot = vi.hoisted(() => ({ user: null as { role: string } | null }));
vi.mock("@/lib/auth/session", () => ({ session: { getSnapshot: () => snapshot } }));

const { Route } = await import("@/routes/_app/settings/health");

/** Run the route's guard the way the router does before showing the screen. */
function enter(): unknown {
  try {
    (Route.options.beforeLoad as unknown as () => void)();
    return null;
  } catch (thrown) {
    return thrown;
  }
}

describe("Settings › Health route", () => {
  it("sends anyone but an administrator back to settings", () => {
    for (const user of [null, { role: "member" }, { role: "guest" }]) {
      snapshot.user = user;
      const thrown = enter();
      expect(isRedirect(thrown), JSON.stringify(user)).toBe(true);
      expect((thrown as { options: { href: string } }).options.href).toBe("/settings");
    }
  });

  it("lets an administrator in", () => {
    snapshot.user = { role: "admin" };
    expect(enter()).toBeNull();
  });
});
