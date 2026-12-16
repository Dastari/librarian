import { createFileRoute } from "@tanstack/react-router";

import { DownloadsLayout } from "@/features/downloads/DownloadsLayout";

export const Route = createFileRoute("/_app/downloads")({
  staticData: { crumb: "Downloads", fixedHeight: true },
  component: DownloadsLayout,
});
