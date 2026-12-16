import { useNavigate } from "@tanstack/react-router";
import { toast } from "glass-ux/toast";
import { useCallback } from "react";

import { describeSearchOutcome, type SearchOutcomeLike } from "./readiness";

/** Shows what a `searchMissing` really did, with a link to the fix when there is one. */
export function useSearchOutcomeToast() {
  const navigate = useNavigate();
  return useCallback((result: SearchOutcomeLike, subject: string) => {
    const message = describeSearchOutcome(result, subject);
    const fix = message.fix;
    toast[message.tone](message.title, {
      description: message.description,
      action: fix ? { label: fix.label, onClick: () => void navigate({ to: fix.path }) } : undefined,
      // A problem someone has to act on stays until it is read.
      timeout: message.tone === "danger" ? 0 : undefined,
    });
    return message;
  }, [navigate]);
}
