// Read-only. Only allow-listed codes, counts and keyed pseudonyms leave this process.
import { createHmac } from "node:crypto";
import { readFileSync } from "node:fs";
import { parse, print } from "graphql";

const documents = parse(readFileSync(new URL("./scan-audit.graphql", import.meta.url), "utf8"));
const { AuditScope: header, AuditFiles: files, AuditIssues: issues } =
  Object.fromEntries(documents.definitions.map(operation => {
    if (operation.operation !== "query") throw new Error("Audit requires queries");
    return [operation.name.value, print(operation)];
  }));

const causes = [
  "MATCH_AMBIGUOUS", "MATCH_LOW_CONFIDENCE", "MATCH_DUPLICATE_COPY", "MATCH_MISSING_HINT",
  "MATCH_MISSING_EPISODE", "TMDB_NOT_CONFIGURED", "PROVIDER_REQUEST_FAILED",
  "MATCH_PIPELINE_FAILED", "MATCH_NO_RESULT",
];

function check(ok) {
  if (!ok) throw new Error("Incomplete or inconsistent audit scope");
}

async function pages(query, document, field, scope) {
  const rows = new Map();
  let total;
  for (;;) {
    const data = await query(document, { ...scope, offset: rows.size });
    const { edges, pageInfo } = data[field];
    total ??= pageInfo.totalCount;
    check(total === pageInfo.totalCount);
    for (const { node } of edges) {
      check(node.libraryId === scope.library && !rows.has(node.id));
      rows.set(node.id, node);
    }
    if (!pageInfo.hasNextPage) {
      check(total == null || total === rows.size);
      return rows.values();
    }
    check(edges.length > 0);
  }
}

export async function audit(query, library, run, key) {
  check(library && run && key?.length >= 32);
  const scope = { library, run };
  const before = await query(header, scope);
  const scan = before.libraryScanRun;
  check(before.library?.id === library && !before.library.scanning &&
    scan?.libraryId === library && scan.id === run &&
    ["COMPLETED", "COMPLETED_WITH_ISSUES"].includes(scan.status));

  const reasons = new Map();
  for (const issue of await pages(query, issues, "libraryScanIssues", scope)) {
    check(issue.scanRunId === run);
    if (issue.resolvedAt || !issue.mediaFileId || !causes.includes(issue.issueCode)) continue;
    const old = reasons.get(issue.mediaFileId);
    if (!old || causes.indexOf(issue.issueCode) < causes.indexOf(old)) {
      reasons.set(issue.mediaFileId, issue.issueCode);
    }
  }

  const tag = (kind, id) => createHmac("sha256", key)
    .update(JSON.stringify([library, kind, id])).digest("hex").slice(0, 24);
  const groups = new Map();
  let linked = 0, discovered = 0, excluded = 0, suspect = 0;
  for (const file of await pages(query, files, "mediaFiles", scope)) {
    const parts = file.relativePath?.split(/[\\/]/).filter(Boolean);
    parts?.pop();
    if (/^(season[ ._-]*\d+|s\d+|specials)$/i.test(parts?.at(-1))) parts.pop();
    const folder = parts?.length ? tag("folder", parts) : parts ? "ROOT" : "UNKNOWN";
    const targets = [file.episodeId, file.movieId, file.trackId, file.chapterId].filter(Boolean);
    const manual = file.matchType === "manual" || !!file.matchConfirmedAt;
    const suspicious = targets.length > 1 ||
      (!!file.episodeId && file.episode?.show?.libraryId !== library);
    const reason = targets.length ? "EXISTING_LINK" : reasons.get(file.id) ?? "UNCLASSIFIED";
    const group = groups.get(folder) ?? { folder, counts: {}, files: [] };
    group.counts[reason] = (group.counts[reason] ?? 0) + 1;
    group.files.push({ file: tag("file", file.id), reason, manual, suspect: suspicious,
      series: file.episode?.showId ? tag("series", file.episode.showId) : null,
      target: targets.length ? tag("target", [file.episodeId, file.movieId, file.trackId, file.chapterId]) : null });
    groups.set(folder, group);
    discovered++;
    linked += Number(targets.length > 0);
    excluded += Number(manual);
    suspect += Number(suspicious);
  }
  check(JSON.stringify(before) === JSON.stringify(await query(header, scope)));
  for (const group of groups.values()) {
    const series = new Set(group.files.map(file => file.series).filter(Boolean));
    group.mixedSeries = group.folder !== "ROOT" && group.folder !== "UNKNOWN" && series.size > 1;
  }
  const unmatched = discovered - linked;
  return {
    library: tag("library", library), run: tag("run", run),
    recorded: { discovered: scan.discoveredCount, linked: scan.matchedCount, unmatched: scan.unmatchedCount },
    current: { discovered, linked, unmatched, excluded, suspect },
    delta: { discovered: discovered - scan.discoveredCount, linked: linked - scan.matchedCount,
      unmatched: unmatched - scan.unmatchedCount },
    groups: [...groups.values()],
  };
}

if (import.meta.main) {
  try {
    const [endpoint, library, run] = process.argv.slice(2);
    const url = new URL(endpoint);
    check(url.protocol === "http:" && ["127.0.0.1", "[::1]"].includes(url.hostname) &&
      !url.username && !url.password && !url.search && !url.hash && url.pathname === "/graphql");
    const token = process.env.LIBRARIAN_AUDIT_TOKEN;
    check(token);
    const query = async (document, variables) => {
      const response = await fetch(url, {
        method: "POST", redirect: "error", signal: AbortSignal.timeout(30000),
        headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
        body: JSON.stringify({ query: document, variables }),
      });
      check(response.ok);
      const result = await response.json();
      check(!result.errors?.length && result.data);
      return result.data;
    };
    const report = await audit(query, library, run, process.env.LIBRARIAN_AUDIT_KEY);
    console.log(JSON.stringify(report, null, 2));
    if (Object.values(report.delta).some(Boolean) ||
      report.current.suspect || report.groups.some(group => group.mixedSeries)) process.exitCode = 2;
  } catch {
    console.error("Audit failed. Check local endpoint, credentials, scope, run and pagination.");
    process.exitCode = 1;
  }
}
