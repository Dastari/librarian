import { createFileRoute, getRouteApi } from "@tanstack/react-router";

import { LibraryExplorer } from "@/features/libraries/LibraryExplorer";
import { useIsAdmin } from "@/lib/auth/useSession";

const parent = getRouteApi("/_app/libraries/$libraryId");

function ExplorerPage() {
  const { library } = parent.useLoaderData();
  const admin = useIsAdmin();
  if (!admin) return <p className="text-muted">Only administrators can browse storage.</p>;
  return <LibraryExplorer key={library.path} library={library} />;
}

export const Route = createFileRoute("/_app/libraries/$libraryId/explorer")({
  staticData: { crumb: "Explorer", fixedHeight: true },
  component: ExplorerPage,
});
