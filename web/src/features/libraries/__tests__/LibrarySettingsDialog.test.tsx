import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ActionProvider } from "glass-ux/actions";
import { TooltipProvider } from "glass-ux/tooltip";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { LibraryFieldsFragment } from "@/graphql/generated/graphql";

import { LibrarySettingsDialog } from "../LibrarySettingsDialog";

const mocks = vi.hoisted(() => ({
  update: vi.fn(),
  enableSettling: vi.fn(),
  remove: vi.fn(),
  requestVerification: vi.fn(),
  success: vi.fn(),
  info: vi.fn(),
  danger: vi.fn(),
}));

vi.mock("@tanstack/react-router", () => ({ useNavigate: () => vi.fn(), useRouter: () => undefined }));
vi.mock("@/lib/auth/useSession", () => ({ useIsAdmin: () => true, useSession: () => ({ user: { id: "admin-1" } }) }));
vi.mock("@/lib/graphql/live/hooks", () => ({
  useLiveQuery: () => ({ data: undefined, loading: false, refetch: vi.fn() }),
}));
vi.mock("@apollo/client/react", () => ({
  useMutation: (document: { definitions?: Array<{ name?: { value: string } }> }) => {
    const name = document?.definitions?.[0]?.name?.value;
    if (name === "EntityLibraryUpdate") return [mocks.update, { loading: false }];
    if (name === "EnableLibraryAutoResolveDuplicates") return [mocks.enableSettling, { loading: false }];
    if (name === "EntityLibraryDelete") return [mocks.remove, { loading: false }];
    return [vi.fn(), { loading: false }];
  },
}));
vi.mock("@/features/auth/protectedAction", () => {
  class VerificationCancelled extends Error {
    constructor() {
      super("Cancelled. Nothing was changed.");
      this.name = "VerificationCancelled";
    }
  }
  return {
    VerificationCancelled,
    requestVerification: mocks.requestVerification,
  };
});
vi.mock("../LibraryLocationField", () => ({ LibraryLocationField: () => null }));
vi.mock("../browser/FilesBrowser", () => ({ FilesBrowser: () => null }));
vi.mock("../MoveLibraryPanel", () => ({ MoveLibraryPanel: () => null }));
vi.mock("../ScansPanel", () => ({ ScansPanel: () => null }));
vi.mock("../useLibraryActions", () => ({ useLibraryActions: () => ({ actions: [] }) }));
vi.mock("glass-ux/toast", async (original) => ({
  ...(await original<typeof import("glass-ux/toast")>()),
  toast: { success: mocks.success, info: mocks.info, danger: mocks.danger },
}));

Element.prototype.getAnimations ??= () => [];

const wrapper = ({ children }: { children: ReactNode }) => (
  <TooltipProvider>
    <ActionProvider>{children}</ActionProvider>
  </TooltipProvider>
);

function makeLibrary(overrides: Partial<LibraryFieldsFragment> = {}): LibraryFieldsFragment {
  return {
    id: "lib-1",
    userId: "admin-1",
    name: "Movies",
    path: "/data/media/Movies",
    libraryType: "movies",
    icon: null,
    color: null,
    autoScan: true,
    autoOrganize: false,
    autoResolveDuplicates: false,
    namingPattern: "",
    scanIntervalMinutes: 60,
    watchForChanges: false,
    watchStatus: null,
    watchDetail: null,
    watchStatusSince: null,
    scanning: false,
    lastScannedAt: null,
    qualityProfileId: null,
    storageVolumeId: null,
    createdAt: "2026-12-01T00:00:00Z",
    updatedAt: "2026-12-01T00:00:00Z",
    ...overrides,
  };
}

describe("LibrarySettingsDialog duplicate settling verification", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.update.mockResolvedValue({ data: { updateLibrary: { success: true, error: null } } });
    mocks.enableSettling.mockResolvedValue({
      data: { enableLibraryAutoResolveDuplicates: { id: "lib-1", autoResolveDuplicates: true } },
    });
  });

  it("saves other settings with settling off, then verifies and calls enableLibraryAutoResolveDuplicates", async () => {
    mocks.requestVerification.mockResolvedValue("proof-enable-1");
    render(
      <LibrarySettingsDialog
        library={makeLibrary({ autoResolveDuplicates: false })}
        open
        onOpenChange={vi.fn()}
        tab="organization"
        onTabChange={vi.fn()}
      />,
      { wrapper },
    );

    await userEvent.click(screen.getByRole("switch", { name: /Settle duplicates/i }));
    await userEvent.click(screen.getByRole("button", { name: /^Save/i }));

    await waitFor(() => expect(mocks.update).toHaveBeenCalledOnce());
    expect(mocks.update).toHaveBeenCalledWith({
      variables: {
        id: "lib-1",
        input: expect.objectContaining({ autoResolveDuplicates: false }),
      },
    });
    expect(mocks.requestVerification).toHaveBeenCalledWith(expect.objectContaining({
      action: "ENABLE_AUTO_RESOLVE_DUPLICATES",
      targetIds: ["lib-1"],
      confirmLabel: "Turn on settling",
    }));
    await waitFor(() => expect(mocks.enableSettling).toHaveBeenCalledWith({
      variables: { libraryId: "lib-1", verification: "proof-enable-1" },
    }));
    expect(mocks.success).toHaveBeenCalledWith("Duplicate settling is on.");
  });

  it("keeps duplicate settling off when verification is cancelled", async () => {
    const { VerificationCancelled } = await import("@/features/auth/protectedAction");
    mocks.requestVerification.mockRejectedValue(new VerificationCancelled());

    render(
      <LibrarySettingsDialog
        library={makeLibrary({ autoResolveDuplicates: false })}
        open
        onOpenChange={vi.fn()}
        tab="organization"
        onTabChange={vi.fn()}
      />,
      { wrapper },
    );

    await userEvent.click(screen.getByRole("switch", { name: /Settle duplicates/i }));
    await userEvent.click(screen.getByRole("button", { name: /^Save/i }));

    await waitFor(() => expect(mocks.update).toHaveBeenCalledOnce());
    await waitFor(() => expect(mocks.info).toHaveBeenCalledWith("Settings saved. Duplicate settling is still off."));
    expect(mocks.enableSettling).not.toHaveBeenCalled();
  });

  it("turns duplicate settling off directly without requesting verification", async () => {
    render(
      <LibrarySettingsDialog
        library={makeLibrary({ autoResolveDuplicates: true })}
        open
        onOpenChange={vi.fn()}
        tab="organization"
        onTabChange={vi.fn()}
      />,
      { wrapper },
    );

    await userEvent.click(screen.getByRole("switch", { name: /Settle duplicates/i }));
    await userEvent.click(screen.getByRole("button", { name: /^Save/i }));

    await waitFor(() => expect(mocks.update).toHaveBeenCalledOnce());
    expect(mocks.update).toHaveBeenCalledWith({
      variables: {
        id: "lib-1",
        input: expect.objectContaining({ autoResolveDuplicates: false }),
      },
    });
    expect(mocks.requestVerification).not.toHaveBeenCalled();
    expect(mocks.enableSettling).not.toHaveBeenCalled();
  });

  it("keeps existing duplicate settling on when saving another field without re-verifying", async () => {
    render(
      <LibrarySettingsDialog
        library={makeLibrary({ autoResolveDuplicates: true, autoOrganize: false })}
        open
        onOpenChange={vi.fn()}
        tab="organization"
        onTabChange={vi.fn()}
      />,
      { wrapper },
    );

    await userEvent.click(screen.getByRole("switch", { name: /Organize files/i }));
    await userEvent.click(screen.getByRole("button", { name: /^Save/i }));

    await waitFor(() => expect(mocks.update).toHaveBeenCalledOnce());
    expect(mocks.update).toHaveBeenCalledWith({
      variables: {
        id: "lib-1",
        input: expect.objectContaining({ autoOrganize: true, autoResolveDuplicates: true }),
      },
    });
    expect(mocks.requestVerification).not.toHaveBeenCalled();
    expect(mocks.enableSettling).not.toHaveBeenCalled();
  });
});
