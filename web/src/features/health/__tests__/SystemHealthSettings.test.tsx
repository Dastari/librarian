import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";

import { SystemHealthDocument, type SystemHealthQuery } from "@/graphql/generated/graphql";
import { renderWithProviders } from "@/test";

import { SystemHealthSettings } from "../SystemHealthSettings";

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
});
