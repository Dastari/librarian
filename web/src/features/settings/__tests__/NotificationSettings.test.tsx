import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { renderWithProviders } from "@/test";
import { NotificationSettings } from "../NotificationSettings";

const state = vi.hoisted(() => ({ row: null as Record<string, unknown> | null, create: vi.fn(), update: vi.fn(), test: vi.fn(), refetch: vi.fn() }));
vi.mock("@/lib/graphql/live/hooks", async (original) => ({
  ...await original<typeof import("@/lib/graphql/live/hooks")>(),
  useLiveQuery: () => ({ data: { emailSettingsRows: { edges: state.row ? [{ node: state.row }] : [] } }, refetch: state.refetch }),
}));
vi.mock("@apollo/client/react", async (original) => {
  const docs = await import("@/graphql/generated/graphql");
  return {
    ...await original<typeof import("@apollo/client/react")>(),
    useMutation: (document: unknown) => [document === docs.SendTestEmailDocument ? state.test : document === docs.EntityEmailSettingsCreateDocument ? state.create : state.update, { loading: false }],
  };
});

const mount = () => renderWithProviders(<NotificationSettings />, { router: false });
const input = (label: string) => screen.getAllByLabelText(label).find((node) => node.tagName === "INPUT")!;
const save = () => userEvent.click(screen.getByRole("button", { name: "Save" }));

beforeEach(() => {
  state.row = null;
  state.refetch.mockReset().mockResolvedValue(undefined);
  state.create.mockReset().mockResolvedValue({ data: { createEmailSettings: { success: true } } });
  state.update.mockReset().mockResolvedValue({ data: { updateEmailSettings: { success: true } } });
  state.test.mockReset().mockResolvedValue({ data: { sendTestEmail: { sentTo: "me@example.test", error: null } } });
});

describe("NotificationSettings", () => {
  it("creates the settings with the typed key", async () => {
    await mount();
    await userEvent.type(input("Sender"), " library@example.test ");
    await userEvent.type(input("API key"), "new-key");
    await userEvent.click(screen.getByRole("switch", { name: "Enable" }));
    await save();
    await waitFor(() => expect(state.create).toHaveBeenCalledWith({ variables: { input: { enabled: true, sender: "library@example.test", notifyReady: true, notifyAttention: true, apiKey: "new-key", hasApiKey: false } } }));
    await waitFor(() => expect(input("API key")).toHaveValue(""));
  });

  it("asks for a sender and a key before it can be turned on", async () => {
    await mount();
    await userEvent.click(screen.getByRole("switch", { name: "Enable" }));
    await save();
    expect(await screen.findByText("Enter an API key")).toBeInTheDocument();
    expect(screen.getByText("Enter the address email is sent from")).toBeInTheDocument();
    expect(state.create).not.toHaveBeenCalled();
  });

  it("keeps a saved key when none is typed, and shows the last failure", async () => {
    state.row = { id: "1", enabled: true, sender: "library@example.test", hasApiKey: true, notifyReady: true, notifyAttention: true, lastError: "bad sender", lastSentAt: null };
    await mount();
    expect(input("API key")).toHaveValue("");
    expect(screen.getByText("Last email failed: bad sender")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("switch", { name: "Something needs attention" }));
    await save();
    await waitFor(() => expect(state.update).toHaveBeenCalledWith({ variables: { id: "1", input: { enabled: true, sender: "library@example.test", notifyReady: true, notifyAttention: false } } }));
    await userEvent.click(screen.getByRole("button", { name: "Send test" }));
    await waitFor(() => expect(state.test).toHaveBeenCalledWith({ variables: { apiKey: null, sender: "library@example.test" } }));
  });
});
