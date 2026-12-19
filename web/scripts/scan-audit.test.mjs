import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createServer } from "node:http";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { readFileSync } from "node:fs";
import test from "node:test";
import { buildSchema, graphql } from "graphql";
import { audit } from "./scan-audit.mjs";

const schema = buildSchema(readFileSync(new URL("../schema.graphql", import.meta.url), "utf8"));
const key = "synthetic-only-key".repeat(2);
const library = "private-library";
const run = "private-run";

function fixture() {
  const files = Array.from({ length: 103 }, (_, i) => ({
    id: `private-${i}`, libraryId: library, relativePath: `private-show/Season 01/${i}.mkv`,
    episodeId: i < 97 ? `private-episode-${i}` : null,
    episode: i < 97 ? { showId: "private-series", show: { libraryId: library } } : null,
    matchType: i === 0 ? "manual" : "auto",
  }));
  const codes = ["MATCH_AMBIGUOUS", "MATCH_LOW_CONFIDENCE", "MATCH_MISSING_HINT",
    "MATCH_MISSING_EPISODE", "TMDB_NOT_CONFIGURED", "PROVIDER_REQUEST_FAILED"];
  const issues = Array.from({ length: 105 }, (_, i) => ({
    id: `issue-${i}`, scanRunId: run, libraryId: library,
    mediaFileId: files[97 + (i < 99 ? i % 6 : i - 99)].id, issueCode: i < 100 ? codes[0] : codes[i - 99],
    resolvedAt: i < 99 ? "yesterday" : null,
  }));
  const scan = { id: run, libraryId: library, status: "COMPLETED_WITH_ISSUES",
    discoveredCount: 103, matchedCount: 97, unmatchedCount: 6 };
  function connection(rows, { where, page }) {
    assert.equal(where.libraryId.eq, library);
    if (rows === issues) assert.equal(where.scanRunId.eq, run);
    const end = page.offset + Math.min(page.limit, 37);
    return { edges: rows.slice(page.offset, end).map(node => ({ node })),
      pageInfo: { totalCount: rows.length, hasNextPage: end < rows.length } };
  }
  const rootValue = {
    library: ({ id }) => ({ id, scanning: false }),
    libraryScanRun: () => scan,
    mediaFiles: args => connection(files, args),
    libraryScanIssues: args => connection(issues, args),
  };
  async function query(source, variableValues) {
    assert.match(source, /^query /);
    const result = await graphql({ schema, source, rootValue, variableValues });
    assert.ifError(result.errors?.[0]);
    return result.data;
  }
  return { files, issues, scan, query, read: () => audit(query, library, run, key) };
}

test("real schema, clamped pages, repeated issues, sibling groups and manual exclusions", async () => {
  const { read, files, issues } = fixture();
  files[102].relativePath = "private-other\\Season 02\\private.mkv";
  issues[0].resolvedAt = null;
  issues[0].mediaFileId = files[97].id;
  issues[1].issueCode = "private-error";
  issues[1].resolvedAt = null;
  const before = structuredClone({ files, issues });
  const report = await read();
  assert.deepEqual(report.current, { discovered: 103, linked: 97, unmatched: 6, excluded: 1, suspect: 0 });
  assert.deepEqual(report.groups.map(g => g.files.length), [102, 1]);
  assert.deepEqual(report.groups[0].counts, { EXISTING_LINK: 97, MATCH_AMBIGUOUS: 1,
    MATCH_LOW_CONFIDENCE: 1, MATCH_MISSING_HINT: 1, MATCH_MISSING_EPISODE: 1, TMDB_NOT_CONFIGURED: 1 });
  assert.equal(report.groups[1].counts.PROVIDER_REQUEST_FAILED, 1);
  assert.equal(report.groups[0].files[0].manual, true);
  assert.doesNotMatch(JSON.stringify(report), /private|Season|synthetic/);
  assert.deepEqual(await read(), report);
  assert.deepEqual({ files, issues }, before);
});

test("retry, suspect link and simulated rollback preserve file identity", async () => {
  const { files, read } = fixture();
  const before = await read();
  files[102].episodeId = "private-retry";
  const suspect = await read();
  assert.equal(suspect.current.suspect, 1);
  assert.deepEqual(suspect.delta, { discovered: 0, linked: 1, unmatched: -1 });
  files[102].episode = files[1].episode;
  const recovered = await read();
  assert.equal(recovered.current.suspect, 0);
  assert.equal(recovered.groups[0].files.at(-1).reason, "EXISTING_LINK");
  files[102].episode = files[102].episodeId = null;
  assert.deepEqual(await read(), before);
});

test("refuse cross-library data, unfinished scans and repeated pages", async () => {
  for (const alter of [
    f => { f.scan.libraryId = "another"; },
    f => { f.scan.status = "RUNNING"; },
    f => { f.files[102].libraryId = "another"; },
    f => { f.issues[101].scanRunId = "another"; },
    f => { f.files[100].id = f.files[0].id; },
  ]) {
    const f = fixture();
    alter(f);
    await assert.rejects(f.read(), /inconsistent/);
  }
});

test("separate nested series folders, flag mixed siblings and retain manual evidence", async () => {
  const { files, read } = fixture();
  files[0].relativePath = "private-show/Specials/S00E01.mkv";
  files[1].relativePath = "private-show/Season 02/S02E01.mkv";
  files[1].episode.showId = "other-series";
  files[2].relativePath = "private-show/other-series/Season 02/S02E01.mkv";
  const report = await read();
  assert.equal(report.groups.length, 2);
  assert.equal(report.groups[0].mixedSeries, true);
  assert.equal(report.groups[0].files[0].manual, true);
  assert.equal(report.groups[1].mixedSeries, false);
  assert.doesNotMatch(JSON.stringify(report), /private|other-series|Specials/);
});

test("CLI sends scoped queries only and suppresses raw errors, paths and credentials", async t => {
  const f = fixture();
  let fail = false;
  let calls = 0;
  const server = createServer(async (request, response) => {
    assert.equal(request.headers.authorization, "Bearer private-token");
    assert.equal(request.url, "/graphql");
    let body = "";
    for await (const chunk of request) body += chunk;
    const { query, variables } = JSON.parse(body);
    calls++;
    const result = fail
      ? { errors: [{ message: "private-token /private/home" }] }
      : { data: await f.query(query, variables) };
    response.end(JSON.stringify(result));
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  const endpoint = `http://127.0.0.1:${server.address().port}/graphql`;
  const cli = () => promisify(execFile)(process.execPath, [
    fileURLToPath(new URL("./scan-audit.mjs", import.meta.url)), endpoint, library, run,
  ], { env: { LIBRARIAN_AUDIT_TOKEN: "private-token", LIBRARIAN_AUDIT_KEY: key } });
  const { stdout, stderr } = await cli();
  assert.equal(calls, 8);
  assert.doesNotMatch(stdout + stderr, /private|synthetic/);
  assert.equal(JSON.parse(stdout).current.linked, 97);
  f.scan.matchedCount++;
  await assert.rejects(cli(), error => error.code === 2 && JSON.parse(error.stdout).delta.linked === -1);
  fail = true;
  await assert.rejects(cli(), error => {
    assert.equal(error.code, 1);
    assert.equal(error.stdout, "");
    assert.doesNotMatch(error.stderr, /private|synthetic/);
    return true;
  });
});
