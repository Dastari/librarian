import { createFileRoute } from "@tanstack/react-router";

import { UsenetDownloadsPage } from "@/features/downloads/UsenetDownloadsPage";

export const Route = createFileRoute("/_app/downloads/usenet")({
  staticData: { crumb: "Usenet", fixedHeight: true },
  component: UsenetDownloadsPage,
});
