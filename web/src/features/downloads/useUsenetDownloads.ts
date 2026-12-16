import type { DataTableState } from "glass-ux/data-table";
import { useMemo } from "react";

import { useSettingsConnection } from "@/features/settings/useSettingsConnection";
import {
  UsenetDownloadCountsDocument,
  UsenetDownloadsTableDocument,
  type UsenetDownloadOrderByInput,
  type UsenetDownloadsTableQuery,
  type UsenetDownloadWhereInput,
} from "@/graphql/generated/graphql";
import { USENET_ACTIVE_STATES } from "@/lib/entities/usenet";
import { useLiveQuery as useQuery } from "@/lib/graphql/live/hooks";

export type UsenetDownloadRow = UsenetDownloadsTableQuery["usenetDownloads"]["edges"][number]["node"];

export const USENET_PRESETS = ["all", "active", "completed", "failed", "cancelled"] as const;
export type UsenetPreset = (typeof USENET_PRESETS)[number];

const BATCH = 50;

function presetWhere(preset: UsenetPreset): UsenetDownloadWhereInput | null {
  switch (preset) {
    case "active": return { state: { inList: [...USENET_ACTIVE_STATES] } };
    case "completed": return { state: { eq: "completed" } };
    case "failed": return { or: [{ state: { eq: "failed" } }, { postProcessStatus: { inList: ["failed", "needs_review"] } }] };
    case "cancelled": return { state: { eq: "cancelled" } };
    default: return null;
  }
}

function optionValues(raw: unknown): string[] {
  if (raw && typeof raw === "object" && "values" in raw && Array.isArray(raw.values)) return raw.values.filter((value): value is string => typeof value === "string");
  return [];
}

/**
 * The Usenet table's state as a server query. Only declared filters cross this boundary.
 */
export function usenetDownloadsVariables(state: DataTableState, preset: UsenetPreset): { where: UsenetDownloadWhereInput; orderBy: UsenetDownloadOrderByInput[] } {
  const conditions: UsenetDownloadWhereInput[] = [];
  const base = presetWhere(preset);
  if (base) conditions.push(base);
  for (const { id, value } of state.filters) {
    const values = optionValues(value);
    switch (id) {
      case "state": if (values.length) conditions.push({ state: { inList: values } }); break;
      case "import": {
        const waiting = values.includes("waiting");
        const stored = values.filter((item) => item !== "waiting");
        const or: UsenetDownloadWhereInput[] = [];
        if (stored.length) or.push({ postProcessStatus: { inList: stored } });
        if (waiting) or.push({ postProcessStatus: { isNull: true } });
        if (or.length) conditions.push({ or });
        break;
      }
      case "library":
        if (values.length) {
          conditions.push(values.includes("none")
            ? { or: [{ libraryId: { isNull: true } }, ...(values.length > 1 ? [{ libraryId: { inList: values.filter((item) => item !== "none") } }] : [])] }
            : { libraryId: { inList: values } });
        }
        break;
      default: throw new Error(`Unsupported Usenet download filter: ${id}`);
    }
  }
  const query = state.search?.trim();
  if (query) conditions.push({ nzbName: { contains: query } });

  const orderBy: UsenetDownloadOrderByInput[] = state.sorting.flatMap(({ id, desc }): UsenetDownloadOrderByInput[] => {
    const direction = desc ? "DESC" : "ASC";
    switch (id) {
      case "name": return [{ nzbName: direction }];
      case "state": return [{ state: direction }];
      case "size": return [{ sizeBytes: direction }];
      case "added": return [{ createdAt: direction }];
      default: return [];
    }
  });
  return { where: conditions.length ? { and: conditions } : {}, orderBy: orderBy.length ? orderBy : [{ createdAt: "DESC" }] };
}

export function useUsenetDownloads(state: DataTableState, preset: UsenetPreset) {
  const variables = useMemo(() => usenetDownloadsVariables(state, preset), [state, preset]);
  const list = useSettingsConnection(UsenetDownloadsTableDocument, variables, (data) => data.usenetDownloads, { infinite: true, batchSize: BATCH, live: true });
  const counts = useQuery(UsenetDownloadCountsDocument);

  const presetCounts: Partial<Record<UsenetPreset, number>> = counts.data ? {
    all: counts.data.all.pageInfo.totalCount ?? undefined,
    active: counts.data.active.pageInfo.totalCount ?? undefined,
    completed: counts.data.completed.pageInfo.totalCount ?? undefined,
    failed: counts.data.failed.pageInfo.totalCount ?? undefined,
    cancelled: counts.data.cancelled.pageInfo.totalCount ?? undefined,
  } : {};

  const refetch = () => {
    void list.refetch().catch(() => {});
    void counts.refetch();
  };

  return { rows: list.rows, list, counts: presetCounts, variables, refetch };
}
