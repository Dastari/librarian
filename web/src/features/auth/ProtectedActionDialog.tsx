import { useMutation } from "@apollo/client/react";
import { Form, FormActions, formBehaviour, useAppForm } from "glass-ux/form";
import { otpSchema } from "glass-ux/otp-field";
import { useEffect, useRef, useState } from "react";
import { z } from "zod";

import { Button, Dialog } from "@/components/ui";
import { BeginProtectedActionDocument, CancelProtectedActionDocument, ConfirmProtectedActionDocument } from "@/graphql/generated/graphql";
import { assertSuccess, errorMessage } from "@/lib/graphql/errors";
import { useOpenProfile } from "@/features/users/profileDialog";

import { usePendingVerification, VerificationCancelled, type PendingVerification } from "./protectedAction";

type Challenge = { token: string; affectedCount: number; recoverable: boolean };
type Phase = { state: "starting" } | { state: "ready"; challenge: Challenge } | { state: "failed"; message: string; needsTwoFactor: boolean };

const NEEDS_TWO_FACTOR = "Turn on two-factor sign-in";

/** The code step for one pending verification. */
function VerifyForm({ pending, challenge, onCancel }: { pending: PendingVerification; challenge: Challenge; onCancel: () => void }) {
  const [confirm] = useMutation(ConfirmProtectedActionDocument);
  const [recovery, setRecovery] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const review = pending.request.countLabel;
  const bulk = review !== undefined || challenge.affectedCount > 1;
  const schema = z.object({
    code: recovery ? otpSchema({ length: 10, characters: "alphanumeric" }) : otpSchema({ length: 6 }),
    count: bulk ? z.string().refine((value) => value.trim() === String(challenge.affectedCount), `Type ${challenge.affectedCount} to confirm`) : z.string(),
  });
  const form = useAppForm({
    ...formBehaviour,
    defaultValues: { code: "", count: "" },
    validators: { onDynamic: schema },
    onSubmit: async ({ value, formApi }) => {
      setError(null);
      try {
        const result = assertSuccess((await confirm({ variables: { input: { challengeToken: challenge.token, code: value.code, confirmAffectedCount: bulk ? Number(value.count.trim()) : challenge.affectedCount } } })).data?.confirmProtectedAction, "That code didn't work");
        if (!result.verification) throw new Error("That code didn't work");
        pending.resolve(result.verification);
      } catch (failure) {
        formApi.setFieldValue("code", "");
        throw failure;
      }
    },
  });
  return (
    <Form form={form} onError={(failure) => setError(errorMessage(failure, "That code didn't work"))}>
      <p className="text-body-sm text-foreground">{pending.request.body}</p>
      <p className="text-body-sm text-muted">
        {pending.request.recoveryNote
          ? `${pending.request.recoveryNote} `
          : challenge.recoverable
            ? "It can be restored from the library's .librarian-trash folder. "
            : "This can't be undone. "}
        {recovery ? "Enter one of your recovery codes. Each works once." : "Enter the 6-digit code from your authenticator app to confirm."}
      </p>
      {error ? <p role="alert" className="text-body-sm text-danger">{error}</p> : null}
      {bulk ? (
        <form.AppField name="count">{(field) => <field.TextField label={review ? review(challenge.affectedCount) : `Type ${challenge.affectedCount} to confirm how many items this affects`} inputMode="numeric" autoComplete="off" required />}</form.AppField>
      ) : null}
      <form.AppField name="code" key={recovery ? "recovery" : "totp"}>
        {(field) => (recovery
          ? <field.OtpField label="Recovery code" length={10} characters="alphanumeric" groups={[5, 5]} required />
          : <field.OtpField label="Code" length={6} autoSubmit={!bulk} required />)}
      </form.AppField>
      <Button variant="ghost" size="sm" className="self-start" onPress={() => { setRecovery((value) => !value); form.setFieldValue("code", ""); }}>
        {recovery ? "Use the authenticator app" : "Use a recovery code"}
      </Button>
      <FormActions>
        <form.CancelButton onCancel={onCancel}>Cancel</form.CancelButton>
        <form.SubmitButton>{pending.request.confirmLabel}</form.SubmitButton>
      </FormActions>
    </Form>
  );
}

/**
 * The one dialog that collects recent two-factor proof for a high-impact media action
 * (design.md Q168). It is the action's only confirmation: it says what happens, asks for a
 * code, and for several items asks to type how many. Closing it cancels the challenge.
 */
export function ProtectedActionDialogHost() {
  const pending = usePendingVerification();
  const [begin] = useMutation(BeginProtectedActionDocument);
  const [cancel] = useMutation(CancelProtectedActionDocument);
  const openProfile = useOpenProfile();
  const [phase, setPhase] = useState<Phase>({ state: "starting" });
  const challengeToken = useRef<string | null>(null);

  useEffect(() => {
    if (!pending) return;
    let live = true;
    challengeToken.current = null;
    setPhase({ state: "starting" });
    void (async () => {
      try {
        const result = (await begin({ variables: { input: { action: pending.request.action, targetIds: [...pending.request.targetIds] } } })).data?.beginProtectedAction;
        if (!live) return;
        if (!result?.success || !result.challengeToken) {
          const message = result?.error || "This action could not be verified";
          setPhase({ state: "failed", message, needsTwoFactor: message.startsWith(NEEDS_TWO_FACTOR) });
          return;
        }
        challengeToken.current = result.challengeToken;
        setPhase({ state: "ready", challenge: { token: result.challengeToken, affectedCount: result.affectedCount, recoverable: result.recoverable } });
      } catch (failure) {
        if (live) setPhase({ state: "failed", message: errorMessage(failure, "This action could not be verified"), needsTwoFactor: false });
      }
    })();
    return () => { live = false; };
  }, [begin, pending]);

  const close = () => {
    const token = challengeToken.current;
    challengeToken.current = null;
    if (token) void cancel({ variables: { input: { token } } }).catch(() => undefined);
    pending?.reject(new VerificationCancelled());
  };

  return (
    <Dialog isOpen={pending !== null} onOpenChange={(open) => { if (!open) close(); }} title={pending?.request.title ?? ""} size="sm">
      {!pending ? null : phase.state === "ready" ? (
        <VerifyForm key={pending.id} pending={pending} challenge={phase.challenge} onCancel={close} />
      ) : phase.state === "failed" ? (
        <div className="flex min-w-0 flex-col gap-4">
          <p role="alert" className="text-body-sm text-danger">{phase.message}</p>
          <FormActions>
            <Button variant="ghost" onPress={close}>Not now</Button>
            {phase.needsTwoFactor ? <Button variant="primary" onPress={() => { close(); openProfile("security"); }}>Open Security</Button> : null}
          </FormActions>
        </div>
      ) : (
        <p className="text-body-sm text-muted">Preparing verification…</p>
      )}
    </Dialog>
  );
}
