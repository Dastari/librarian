import { useMutation } from "@apollo/client/react";
import { useLiveQuery as useQuery } from "@/lib/graphql/live/hooks";
import { toast } from "glass-ux/toast";

import { LibraryScanStateDocument, ScanLibraryDocument } from "@/graphql/generated/graphql";
import { errorMessage } from "@/lib/graphql/errors";

/** A watch event can queue a second run while the current walk is still active. */
export function activeScan<T extends { status: string; libraryId: string }>(runs: T[], libraryId: string) {
  const current = runs.filter((run) => run.libraryId === libraryId);
  return current.find((run) => run.status === "RUNNING") ?? current.find((run) => run.status === "QUEUED") ?? null;
}

/** Active scan run for a library plus a `scan()` action; live-updates from the run subscription. */
export function useLibraryScan(libraryId: string) {
  const state = useQuery(LibraryScanStateDocument, { variables: { libraryId } });
  const [scanLibrary, { loading }] = useMutation(ScanLibraryDocument);

  const scan = async () => {
    try {
      const { data } = await scanLibrary({ variables: { id: libraryId } });
      const result = data?.scanLibrary;
      if (result?.success) toast.success(result.message ?? "Scan started");
      else toast.warning(result?.message ?? "Scan could not start");
      void state.refetch();
    } catch (error) {
      toast.danger(errorMessage(error, "Scan could not start"));
    }
  };

  const latestRun = activeScan(state.data?.libraryScanRuns.edges.map(({ node }) => node) ?? [], libraryId);
  const running = latestRun !== null;
  return { latestRun, running, unresolvedIssues: state.data?.libraryScanIssues.pageInfo.totalCount ?? 0, scan, scanning: loading };
}
