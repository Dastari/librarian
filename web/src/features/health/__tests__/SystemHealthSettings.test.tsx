import { act, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { SystemHealthDocument, type SystemHealthQuery } from "@/graphql/generated/graphql";
import { renderWithProviders } from "@/test";

import { SystemHealthSettings } from "../SystemHealthSettings";

// The signed-in person's role, switchable mid-test the way a session reconciliation changes it.
const role = vi.hoisted(() => {
  let admin = true;
  const listeners = new Set<() => void>();
  return {
    isAdmin: () => admin,
    set(next: boolean) {
      admin = next;
      listeners.forEach((listener) => listener());
    },
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
});
vi.mock("@/lib/auth/useSession", async () => {
  const { useSyncExternalStore } = await import("react");
  return { useIsAdmin: () => useSyncExternalStore(role.subscribe, role.isAdmin, role.isAdmin) };
});

type Check = SystemHealthQuery["systemHealth"]["checks"][number];

const check = (overrides: Partial<Check>) => ({
  __typename: "SystemHealthCheck" as const,
  area: "NAS",
  state: "HEALTHY",
  title: "NAS is reachable",
  detail: null,
  observedAt: null,
  fixPath: null,
  fixLabel: null,
  ...overrides,
});

const report = (checks: Array<ReturnType<typeof check>>, refresh: boolean, fromCache = false) => ({
  request: { query: SystemHealthDocument, variables: { refresh } },
  result: {
    data: {
      systemHealth: {
        __typename: "SystemHealthReport" as const,
        overall: "HEALTHY" as const,
        generatedAt: "2026-12-16T12:00:00+00:00",
        fromCache,
        refreshAfterSeconds: fromCache ? 7 : 10,
        checks,
      },
    },
  },
});

describe("SystemHealthSettings", () => {
  beforeEach(() => role.set(true));
  it("lists problems by area with their state, detail and a scoped fix link", async () => {
    const failing: Array<ReturnType<typeof check>> = [
      check({ area: "NAS", state: "FAILED", title: "NAS could not be reached", detail: "connection timed out", fixPath: "/settings/network-shares", fixLabel: "Test the connection" }),
      check({ area: "SCANS", state: "WARNING", title: "Scan of Movies looks stalled", fixPath: "/libraries/lib-1/settings", fixLabel: "Open library settings" }),
      check({ area: "RESTORE_VERIFICATION", state: "UNKNOWN", title: "No restore has been verified", fixPath: "https://evil.example", fixLabel: "Bad link" }),
    ];
    const { router } = await renderWithProviders(<SystemHealthSettings />, { mocks: [report(failing, false)] });

    expect(await screen.findByText("2 problems need attention")).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Network shares" })).toBeInTheDocument();
    expect(screen.getByText("Failed")).toBeInTheDocument();
    expect(screen.getByText("connection timed out")).toBeInTheDocument();
    expect(screen.getByText("Unknown")).toBeInTheDocument();
    // A link to somewhere the app does not have is dropped.
    expect(screen.queryByRole("button", { name: "Bad link" })).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "Open library settings" }));
    expect(router?.state.location.pathname).toBe("/libraries/lib-1/settings");
  });

  it("shows a recovered server after checking again", async () => {
    const refreshed = vi.fn(() => report([check({ state: "HEALTHY" })], true).result);
    await renderWithProviders(<SystemHealthSettings />, {
      mocks: [
        report([check({ state: "UNAVAILABLE", title: "media on nas could not be read" })], false),
        { request: { query: SystemHealthDocument, variables: { refresh: true } }, result: refreshed },
      ],
    });
    expect(await screen.findByText("1 problem needs attention")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Check again" }));
    expect(await screen.findByText("Everything is working")).toBeInTheDocument();
    expect(refreshed).toHaveBeenCalledTimes(1);
  });

  it("never asks for or shows the report to a signed-in member", async () => {
    role.set(false);
    const asked = vi.fn(() => report([check({ title: "NAS is reachable" })], false).result);
    await renderWithProviders(<SystemHealthSettings />, {
      mocks: [
        { request: { query: SystemHealthDocument, variables: { refresh: false } }, result: asked },
        { request: { query: SystemHealthDocument, variables: { refresh: true } }, result: asked },
      ],
    });
    expect(await screen.findByText("Only administrators can see system health")).toBeInTheDocument();
    expect(screen.queryByText("NAS is reachable")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Check again" })).not.toBeInTheDocument();
    expect(asked).not.toHaveBeenCalled();
  });

  it("drops a report already on screen once the person is no longer an administrator", async () => {
    await renderWithProviders(<SystemHealthSettings />, { mocks: [report([check({ title: "NAS is reachable" })], false)] });
    expect(await screen.findByText("NAS is reachable")).toBeInTheDocument();
    act(() => role.set(false));
    expect(await screen.findByText("Only administrators can see system health")).toBeInTheDocument();
    expect(screen.queryByText("NAS is reachable")).not.toBeInTheDocument();
  });

  it("drops the report when the server refuses a refresh", async () => {
    await renderWithProviders(<SystemHealthSettings />, {
      mocks: [
        report([check({ title: "NAS is reachable" })], false),
        {
          request: { query: SystemHealthDocument, variables: { refresh: true } },
          result: { errors: [{ message: "Role 'admin' required", extensions: { code: "FORBIDDEN" } }] as never },
        },
      ],
    });
    expect(await screen.findByText("NAS is reachable")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Check again" }));
    expect(await screen.findByText("Only administrators can see system health")).toBeInTheDocument();
    expect(screen.queryByText("NAS is reachable")).not.toBeInTheDocument();
  });

  it("tells missing, stale, failed and untrusted restore checks apart", async () => {
    // The states the server gives the shared restore verification fixtures
    // (backend/src/services/restore_verification_fixtures.json).
    const restore: Array<ReturnType<typeof check>> = [
      check({ area: "RESTORE_VERIFICATION", state: "UNKNOWN", title: "No restore has been verified" }),
      check({ area: "RESTORE_VERIFICATION", state: "STALE", title: "A restore was last verified 4 months ago" }),
      check({ area: "RESTORE_VERIFICATION", state: "FAILED", title: "The last restore check failed 28 hours ago" }),
      check({ area: "RESTORE_VERIFICATION", state: "WARNING", title: "The recorded restore check cannot be trusted" }),
    ];
    await renderWithProviders(<SystemHealthSettings />, { mocks: [report(restore, false)] });
    expect(await screen.findByRole("heading", { name: "Restore verification" })).toBeInTheDocument();
    for (const [title, label] of [
      ["No restore has been verified", "Unknown"],
      ["A restore was last verified 4 months ago", "Out of date"],
      ["The last restore check failed 28 hours ago", "Failed"],
      ["The recorded restore check cannot be trusted", "Needs attention"],
    ] as const) {
      const row = screen.getByText(title).closest("[data-health-state]");
      expect(row?.textContent).toContain(label);
    }
    expect(screen.queryByText("Healthy")).not.toBeInTheDocument();
  });
});
