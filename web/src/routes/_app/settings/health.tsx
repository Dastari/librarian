import { createFileRoute, redirect } from "@tanstack/react-router";

import { SystemHealthSettings } from "@/features/health/SystemHealthSettings";
import { session } from "@/lib/auth/session";

/** System health, for administrators (design.md "System health"). The query is admin-only too. */
export const Route = createFileRoute("/_app/settings/health")({
  staticData: { crumb: "Health" },
  beforeLoad: () => {
    if (session.getSnapshot().user?.role !== "admin") throw redirect({ href: "/settings", replace: true });
  },
  component: SystemHealthSettings,
});
