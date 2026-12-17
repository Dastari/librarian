import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import {
  CancelServerUpgradeDocument,
  RollbackServerDocument,
  ServerUpdateStatusDocument,
  UpgradeServerDocument,
  type ServerUpdateStatusFieldsFragment,
} from "@/graphql/generated/graphql";
import { renderWithProviders } from "@/test";

import { UpdatesSettings } from "../UpdatesSettings";
import { buildKindLabel, managedModeLabel, serverUpdateDetails, summary, upgradeRunning } from "../serverUpdate";

const settings = vi.hoisted(() => ({ values: new Map<string, string>(), loading: false, save: vi.fn() }));
const verifyMock = vi.hoisted(() => vi.fn());
vi.mock("../useAppSettings", async (importOriginal) => ({
  ...await importOriginal<typeof import("../useAppSettings")>(),
  useAppSettings: () => settings,
}));
vi.mock("@/features/auth/protectedAction", async (importOriginal) => ({
  ...await importOriginal<typeof import("@/features/auth/protectedAction")>(),
  requestVerification: verifyMock,
}));
vi.mock("@/lib/auth/useSession", () => ({ useSession: () => ({ user: { id: "admin-1", role: "admin" } }), useIsAdmin: () => true }));

const MANIFEST_SHA = "a".repeat(64);
const ARTIFACT_SHA = "b".repeat(64);

function status(overrides: Partial<ServerUpdateStatusFieldsFragment> = {}): ServerUpdateStatusFieldsFragment {
  return {
    currentVersion: "0.6.0",
    buildKind: "release",
    platform: "linux-x86_64",
    repository: "Dastari/librarian",
    channel: "stable",
    channelIsDefault: true,
    autoCheck: true,
    trustConfigured: true,
    trustError: null,
    trustKeyIds: ["release-2026-q4"],
    managedMode: "systemd",
    lastCheckedAt: "2026-11-09T12:00:00Z",
    lastError: null,
    nextCheckAt: null,
    updateAvailable: true,
    canSelfUpgrade: true,
    selfUpgradeBlockedReason: null,
    selfUpgradeInstructions: null,
    previousVersion: "0.5.0",
    canRollback: true,
    canCancel: false,
    recoveryHint: null,
    latest: {
      version: "0.7.0",
      tag: "v0.7.0",
      name: "v0.7.0",
      publishedAt: "2026-11-09T10:00:00Z",
      url: "https://github.com/Dastari/librarian/releases/tag/v0.7.0",
      notes: "## What's Changed\n* Things",
      prerelease: false,
      assetName: "librarian-0.7.0-linux-x86_64.tar.gz",
      assetSize: 32_000_000,
      hasChecksums: true,
      verified: true,
      manifestSha256: MANIFEST_SHA,
      signingKeyId: "release-2026-q4",
      manifestExpiresAt: "2027-01-01T00:00:00Z",
      artifactSha256: ARTIFACT_SHA,
    },
    progress: null,
    history: [],
    tvApp: null,
    ...overrides,
  };
}

/** The cache needs every object's `__typename`, which the fragment type leaves out. */
function typed(value: ServerUpdateStatusFieldsFragment) {
  return {
    __typename: "ServerUpdateStatus",
    ...value,
    latest: value.latest ? { __typename: "ServerRelease", ...value.latest } : null,
    progress: value.progress ? { __typename: "ServerUpgradeProgress", ...value.progress } : null,
    history: value.history.map((row) => ({ __typename: "ServerUpgradeRecord", ...row })),
    tvApp: value.tvApp ? { __typename: "TvAppRelease", ...value.tvApp } : null,
  };
}
const mockStatus = (value: ServerUpdateStatusFieldsFragment) => ({
  request: { query: ServerUpdateStatusDocument },
  result: { data: { serverUpdateStatus: typed(value) } },
});

beforeAll(() => {
  if (!("getAnimations" in Element.prototype)) {
    Object.defineProperty(Element.prototype, "getAnimations", { configurable: true, value: () => [] });
  }
});

beforeEach(() => {
  settings.save.mockReset().mockResolvedValue(undefined);
  verifyMock.mockReset();
});

describe("serverUpdate helpers", () => {
  it("names build kinds, managed modes, and summarises verified checks", () => {
    expect(buildKindLabel("docker")).toBe("Docker image");
    expect(buildKindLabel("other")).toBe("other");
    expect(managedModeLabel("systemd")).toBe("Managed systemd installer");
    expect(summary(status())).toBe("Librarian 0.7.0 is available (verified)");
    expect(summary(status({ updateAvailable: false }))).toBe("Up to date (0.6.0)");
    expect(summary(status({ trustConfigured: false }))).toBe("Signing trust not configured (fail-closed)");
    expect(summary(status({ lastCheckedAt: null }))).toBe("Not checked yet");
    expect(summary(status({ latest: null }))).toBe("No verified stable releases found");
  });

  it("treats only active non-terminal stages as running", () => {
    expect(upgradeRunning(status())).toBe(false);
    const progress = {
      requestId: "req-1",
      operation: "upgrade",
      targetVersion: "0.7.0",
      stage: "downloading",
      message: "Downloading",
      recoveryHint: null,
      canCancel: true,
      startedAt: "",
      updatedAt: "",
      failed: false,
    };
    expect(upgradeRunning(status({ progress }))).toBe(true);
    expect(upgradeRunning(status({ progress: { ...progress, stage: "failed", failed: true } }))).toBe(false);
    expect(upgradeRunning(status({ progress: { ...progress, stage: "rolled_back", failed: false } }))).toBe(false);
    expect(upgradeRunning(status({ progress: { ...progress, stage: "completed", failed: false } }))).toBe(false);
  });

  it("reads a release notification and links only to GitHub", () => {
    expect(serverUpdateDetails(JSON.stringify({ version: "0.7.0", url: "https://github.com/Dastari/librarian/releases/tag/v0.7.0", canUpgrade: true }))).toEqual({
      version: "0.7.0",
      url: "https://github.com/Dastari/librarian/releases/tag/v0.7.0",
      canUpgrade: true,
    });
    expect(serverUpdateDetails(JSON.stringify({ version: "0.7.0", url: "javascript:alert(1)" }))?.url).toBeUndefined();
    expect(serverUpdateDetails("{nope")).toBeNull();
    expect(serverUpdateDetails(null)).toBeNull();
  });
});

describe("UpdatesSettings", () => {
  it("requires 2FA step-up bound to the exact verified version and manifest digest before upgrading", async () => {
    verifyMock.mockResolvedValue("proof-token-123");
    const upgrade = vi.fn(() => ({ data: { upgradeServer: { __typename: "UpgradeServerResult", success: true, error: null } } }));
    await renderWithProviders(<UpdatesSettings />, {
      mocks: [
        mockStatus(status()),
        {
          request: {
            query: UpgradeServerDocument,
            variables: { version: "0.7.0", manifestSha256: MANIFEST_SHA, verification: "proof-token-123" },
          },
          result: upgrade,
        },
        mockStatus(status()),
      ],
    });
    expect(await screen.findByText("Release build")).toBeInTheDocument();
    expect(screen.getByText("0.6.0")).toBeInTheDocument();
    expect(screen.getByText(/Pinned \(release-2026-q4\)/)).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: /Upgrade to 0\.7\.0/ }));
    await waitFor(() => expect(verifyMock).toHaveBeenCalledTimes(1));
    expect(verifyMock).toHaveBeenCalledWith(expect.objectContaining({
      action: "UPGRADE_SERVER",
      targetIds: [`0.7.0@${MANIFEST_SHA}`],
    }));
    await waitFor(() => expect(upgrade).toHaveBeenCalledTimes(1));
  });

  it("requires 2FA step-up for managed rollback to the installed previous release", async () => {
    verifyMock.mockResolvedValue("rollback-proof-456");
    const rb = vi.fn(() => ({ data: { rollbackServer: { __typename: "UpgradeServerResult", success: true, error: null } } }));
    await renderWithProviders(<UpdatesSettings />, {
      mocks: [
        mockStatus(status()),
        {
          request: {
            query: RollbackServerDocument,
            variables: { targetVersion: "0.5.0", verification: "rollback-proof-456" },
          },
          result: rb,
        },
        mockStatus(status()),
      ],
    });
    await screen.findByText("Release build");
    await userEvent.click(screen.getByRole("button", { name: /Roll back to 0\.5\.0/ }));
    await waitFor(() => expect(verifyMock).toHaveBeenCalledWith(expect.objectContaining({
      action: "ROLLBACK_SERVER",
      targetIds: ["0.5.0"],
    })));
    await waitFor(() => expect(rb).toHaveBeenCalledTimes(1));
  });

  it("fails closed with an admin explanation when signing trust keys are not configured", async () => {
    await renderWithProviders(<UpdatesSettings />, {
      mocks: [mockStatus(status({
        trustConfigured: false,
        trustKeyIds: [],
        trustError: "Update verification trust keys are not provisioned at /opt/librarian/trust/update-signing-keys.json.",
        latest: null,
        updateAvailable: false,
        canSelfUpgrade: false,
      }))],
    });
    expect(await screen.findByText(/Update verification is failing closed/)).toBeInTheDocument();
    expect(screen.getByText(/not provisioned/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Upgrade to/ })).not.toBeInTheDocument();
  });

  it("shows progress, recovery hints, and allows cancelling pre-switch updates", async () => {
    const cancel = vi.fn(() => ({ data: { cancelServerUpgrade: { __typename: "UpgradeServerResult", success: true, error: null } } }));
    await renderWithProviders(<UpdatesSettings />, {
      mocks: [
        mockStatus(status({
          canSelfUpgrade: false,
          canRollback: false,
          canCancel: true,
          progress: {
            requestId: "req-1",
            operation: "upgrade",
            targetVersion: "0.7.0",
            stage: "queued",
            message: "Queued for managed systemd updater",
            recoveryHint: "No release has been switched yet.",
            canCancel: true,
            startedAt: "2026-11-09T12:00:00Z",
            updatedAt: "2026-11-09T12:00:05Z",
            failed: false,
          },
        })),
        { request: { query: CancelServerUpgradeDocument }, result: cancel },
        mockStatus(status()),
      ],
    });
    expect(await screen.findByText(/Queued for managed systemd updater/)).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Cancel update" }));
    await waitFor(() => expect(cancel).toHaveBeenCalledTimes(1));
  });

  it("explains why a Docker install can't upgrade itself and offers no button", async () => {
    await renderWithProviders(<UpdatesSettings />, {
      mocks: [mockStatus(status({
        buildKind: "docker",
        managedMode: "unmanaged",
        canSelfUpgrade: false,
        canRollback: false,
        previousVersion: null,
        selfUpgradeBlockedReason: "Librarian is running in a container, which is replaced, not upgraded in place.",
        selfUpgradeInstructions: "Pull the new image and recreate the container: docker compose pull && docker compose up -d.",
      }))],
    });
    expect(await screen.findByText("Docker image")).toBeInTheDocument();
    expect(screen.getByText(/docker compose pull/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Upgrade to/ })).not.toBeInTheDocument();
  });

  it("saves the channel as an app setting", async () => {
    await renderWithProviders(<UpdatesSettings />, { mocks: [mockStatus(status())] });
    await screen.findByText("Release build");
    await userEvent.click(screen.getByRole("button", { name: "Dev" }));
    expect(settings.save).toHaveBeenCalledWith({ "updates.channel": "dev" });
  });
});
