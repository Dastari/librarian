#!/usr/bin/env node
/**
 * Compares `schema.graphql` with SDL exported from the backend's own schema builder, without a
 * running backend (no live services, no database file):
 *
 *   cd backend && EXPORT_GRAPHQL_SCHEMA=/tmp/backend.graphql \
 *     cargo test --lib services::graphql::schema::tests::schema_builds_without_recursing
 *   cd web && node scripts/check-schema.mjs /tmp/backend.graphql          # exits 1 on drift
 *   cd web && node scripts/check-schema.mjs /tmp/backend.graphql --write  # refresh the snapshot
 *
 * Both sides are normalised the way `pnpm schema:pull` writes the snapshot (introspection, then
 * `printSchema`) and compared with types and fields in name order, so only real differences show.
 */
import { readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";

import { buildClientSchema, buildSchema, introspectionFromSchema, lexicographicSortSchema, printSchema } from "graphql";

const [exported, flag] = process.argv.slice(2);
if (!exported || (flag && flag !== "--write")) {
  console.error("Usage: node scripts/check-schema.mjs <exported.graphql> [--write]");
  process.exit(2);
}
const target = resolve(process.cwd(), "schema.graphql");

/** As `pull-schema.mjs` would print it, had it introspected a server built from this SDL. */
const asPulled = (sdl) =>
  printSchema(buildClientSchema(introspectionFromSchema(buildSchema(sdl), { descriptions: true, inputValueDeprecation: true })));
const sorted = (sdl) => printSchema(lexicographicSortSchema(buildSchema(sdl)));

const backend = asPulled(readFileSync(exported, "utf8"));
if (flag === "--write") {
  writeFileSync(target, `${backend}\n`);
  console.log(`Wrote ${target} from ${exported}`);
  process.exit(0);
}

const want = sorted(backend).split("\n");
const have = sorted(readFileSync(target, "utf8")).split("\n");
if (want.join("\n") === have.join("\n")) {
  console.log("schema.graphql matches the backend schema.");
  process.exit(0);
}
const count = (lines) => lines.reduce((map, line) => map.set(line, (map.get(line) ?? 0) + 1), new Map());
const [wantCount, haveCount] = [count(want), count(have)];
const missing = [...wantCount].filter(([line, n]) => (haveCount.get(line) ?? 0) < n).map(([line]) => `+ ${line}`);
const extra = [...haveCount].filter(([line, n]) => (wantCount.get(line) ?? 0) < n).map(([line]) => `- ${line}`);
console.error(`schema.graphql differs from the backend schema (+ only in the backend, - only in the snapshot):`);
console.error([...missing, ...extra].slice(0, 200).join("\n"));
process.exit(1);
