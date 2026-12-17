import { useSyncExternalStore } from "react";

import type { ProtectedActionKind } from "@/graphql/generated/graphql";

/**
 * Recent two-factor proof for high-impact media actions (design.md Q168). An action asks with
 * `requestVerification`; the one `ProtectedActionDialogHost` in the shell asks the person for a
 * code (and, for several items, to type how many), and resolves with the `verification` to pass
 * to the mutation, once per target, from this session. The server enforces all of it: this only
 * collects the proof.
 */
export interface VerificationRequest {
  action: ProtectedActionKind;
  targetIds: readonly string[];
  /** The dialog's title, e.g. "Delete 3 files from disk?". */
  title: string;
  /** What happens, in a sentence or two. */
  body: string;
  /** The submit button, e.g. "Delete 3 files". */
  confirmLabel: string;
  /** Optional override for the recoverability sentence shown ahead of the 2FA code prompt. */
  recoveryNote?: string;
  /**
   * Ask to type the affected count back even for zero or one item: an explicit review for
   * actions whose count is not just "the items chosen" (turning on unattended settling).
   */
  countLabel?: (affectedCount: number) => string;
}

/** Thrown when the person closes the dialog: nothing was changed. */
export class VerificationCancelled extends Error {
  constructor() {
    super("Cancelled. Nothing was changed.");
    this.name = "VerificationCancelled";
  }
}

export interface PendingVerification {
  id: number;
  request: VerificationRequest;
  resolve: (verification: string) => void;
  reject: (error: Error) => void;
}

let current: PendingVerification | null = null;
let nextId = 1;
const listeners = new Set<() => void>();
const emit = () => { for (const listener of listeners) listener(); };

/** Ask for a verification; resolves with it, or rejects with `VerificationCancelled`. */
export function requestVerification(request: VerificationRequest): Promise<string> {
  current?.reject(new VerificationCancelled());
  return new Promise<string>((resolve, reject) => {
    const id = nextId++;
    const finish = () => { if (current?.id === id) { current = null; emit(); } };
    current = {
      id,
      request,
      resolve: (verification) => { finish(); resolve(verification); },
      reject: (error) => { finish(); reject(error); },
    };
    emit();
  });
}

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => listeners.delete(listener);
};

export function usePendingVerification(): PendingVerification | null {
  return useSyncExternalStore(subscribe, () => current, () => null);
}
