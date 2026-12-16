import { act, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";

import { BeginProtectedActionDocument, CancelProtectedActionDocument, ConfirmProtectedActionDocument } from "@/graphql/generated/graphql";
import { renderWithProviders } from "@/test";

import { ProtectedActionDialogHost } from "../ProtectedActionDialog";
import { requestVerification, VerificationCancelled } from "../protectedAction";

const request = (targetIds: string[]) => ({
  action: "DELETE_MEDIA_FILE_FROM_DISK" as const,
  targetIds,
  title: `Delete ${targetIds.length} files from disk?`,
  body: "Permanently deletes these files.",
  confirmLabel: `Delete ${targetIds.length} files`,
});

const begun = (affectedCount: number) => ({
  request: { query: BeginProtectedActionDocument, variables: { input: { action: "DELETE_MEDIA_FILE_FROM_DISK", targetIds: affectedCount === 1 ? ["a"] : ["a", "b"] } } },
  result: { data: { beginProtectedAction: { __typename: "ProtectedActionChallengeResult", success: true, error: null, challengeToken: "challenge-1", action: "DELETE_MEDIA_FILE_FROM_DISK", targetCount: affectedCount, affectedCount, recoverable: false, expiresIn: 300 } } },
});

describe("ProtectedActionDialogHost", () => {
  it("asks for a code and the count typed back, then hands over the verification", async () => {
    await renderWithProviders(<ProtectedActionDialogHost />, {
      mocks: [
        begun(2),
        {
          request: { query: ConfirmProtectedActionDocument, variables: { input: { challengeToken: "challenge-1", code: "123456", confirmAffectedCount: 2 } } },
          result: { data: { confirmProtectedAction: { __typename: "ProtectedActionProofResult", success: true, error: null, verification: "proof-1", affectedCount: 2, expiresIn: 300 } } },
        },
      ],
    });
    let verification: Promise<string> = Promise.resolve("");
    act(() => { verification = requestVerification(request(["a", "b"])); });
    expect(await screen.findByText("Delete 2 files from disk?")).toBeInTheDocument();
    expect(await screen.findByText(/This can't be undone/)).toBeInTheDocument();
    // The count is required before anything is sent.
    const count = screen.getByLabelText(/Type 2 to confirm/);
    await userEvent.type(count, "3");
    await userEvent.click(screen.getAllByRole("textbox").find((input) => input !== count)!);
    await userEvent.keyboard("123456");
    await userEvent.click(screen.getByRole("button", { name: "Delete 2 files" }));
    expect(await screen.findByText("Type 2 to confirm")).toBeInTheDocument();
    await userEvent.clear(count);
    await userEvent.type(count, "2");
    await userEvent.click(screen.getByRole("button", { name: "Delete 2 files" }));
    await expect(verification).resolves.toBe("proof-1");
  });

  it("asks for the reviewed count even when it is zero", async () => {
    await renderWithProviders(<ProtectedActionDialogHost />, {
      mocks: [
        {
          request: { query: BeginProtectedActionDocument, variables: { input: { action: "ENABLE_AUTO_RESOLVE_DUPLICATES", targetIds: ["library-1"] } } },
          result: { data: { beginProtectedAction: { __typename: "ProtectedActionChallengeResult", success: true, error: null, challengeToken: "challenge-1", action: "ENABLE_AUTO_RESOLVE_DUPLICATES", targetCount: 1, affectedCount: 0, recoverable: true, expiresIn: 300 } } },
        },
        {
          request: { query: ConfirmProtectedActionDocument, variables: { input: { challengeToken: "challenge-1", code: "123456", confirmAffectedCount: 0 } } },
          result: { data: { confirmProtectedAction: { __typename: "ProtectedActionProofResult", success: true, error: null, verification: "proof-1", affectedCount: 0, expiresIn: 300 } } },
        },
      ],
    });
    let verification: Promise<string> = Promise.resolve("");
    act(() => {
      verification = requestVerification({
        action: "ENABLE_AUTO_RESOLVE_DUPLICATES",
        targetIds: ["library-1"],
        title: "Settle duplicates after every scan?",
        body: "Later scans move identical copies to the trash without asking.",
        confirmLabel: "Turn on settling",
        countLabel: (count) => `Type ${count} to confirm the open duplicates`,
      });
    });
    const count = await screen.findByLabelText(/Type 0 to confirm the open duplicates/);
    await userEvent.click(screen.getAllByRole("textbox").find((input) => input !== count)!);
    await userEvent.keyboard("123456");
    await userEvent.click(screen.getByRole("button", { name: "Turn on settling" }));
    expect(await screen.findByText("Type 0 to confirm")).toBeInTheDocument();
    await userEvent.type(count, "0");
    await userEvent.click(screen.getByRole("button", { name: "Turn on settling" }));
    await expect(verification).resolves.toBe("proof-1");
  });

  it("cancels the challenge on the server when closed", async () => {
    let cancelled = false;
    await renderWithProviders(<ProtectedActionDialogHost />, {
      mocks: [
        begun(1),
        {
          request: { query: CancelProtectedActionDocument, variables: { input: { token: "challenge-1" } } },
          result: () => { cancelled = true; return { data: { cancelProtectedAction: { __typename: "CancelProtectedActionResult", success: true, cancelled: true } } }; },
        },
      ],
    });
    let verification: Promise<string> = Promise.resolve("");
    act(() => { verification = requestVerification(request(["a"])); });
    const outcome = verification.then(() => null, (error: unknown) => error);
    await userEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    expect(await outcome).toBeInstanceOf(VerificationCancelled);
    await vi.waitFor(() => expect(cancelled).toBe(true));
  });

  it("sends an administrator without two-factor sign-in to set it up", async () => {
    await renderWithProviders(<ProtectedActionDialogHost />, {
      mocks: [{
        request: { query: BeginProtectedActionDocument, variables: { input: { action: "DELETE_MEDIA_FILE_FROM_DISK", targetIds: ["a"] } } },
        result: { data: { beginProtectedAction: { __typename: "ProtectedActionChallengeResult", success: false, error: "Turn on two-factor sign-in in your profile first: this action needs a code from your authenticator app.", challengeToken: null, action: null, targetCount: 0, affectedCount: 0, recoverable: false, expiresIn: 0 } } },
      }],
    });
    let verification: Promise<string> = Promise.resolve("");
    act(() => { verification = requestVerification(request(["a"])); });
    const outcome = verification.then(() => null, (error: unknown) => error);
    expect(await screen.findByRole("alert")).toHaveTextContent("Turn on two-factor sign-in");
    expect(screen.getByRole("button", { name: "Open Security" })).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Not now" }));
    expect(await outcome).toBeInstanceOf(VerificationCancelled);
  });
});
