// tools/other-names.mjs: the other names of cities, regions and countries.
import { test } from "node:test";
import assert from "node:assert/strict";
import { DuckDBInstance } from "@duckdb/node-api";
import { collectOtherNames, otherNames } from "../tools/other-names.mjs";

test("an object's other names, from each tag and its :en, split at ;", async () => {
  const db = await (await DuckDBInstance.create(":memory:")).connect();
  const names = async (tags) => {
    const sql = `SELECT ${otherNames((k) => `t->>'${k}'`)} AS n FROM (SELECT '${JSON.stringify(tags)}'::JSON AS t)`;
    return (await db.runAndReadAll(sql)).getRowObjectsJson()[0].n.sort();
  };
  assert.deepEqual(await names({ name: "Kolkata" }), []);
  assert.deepEqual(await names({ alt_name: "USA;US; The States;", "short_name:en": "USA", "old_name:en": "Colonies", "old_name:cs": "Kolonie" }),
    ["Colonies", "The States", "US", "USA"]);
});

test("a boundary has its place node's other names too, where that's the same place", async () => {
  const db = await (await DuckDBInstance.create(":memory:")).connect();
  const run = (s) => db.run(s);
  await run(`CREATE TABLE b (oid BIGINT, name VARCHAR, wikidata VARCHAR, other_names VARCHAR[], node_name VARCHAR, node_wikidata VARCHAR, node_other_names VARCHAR[])`);
  await run(`INSERT INTO b VALUES
    (1, 'Kolkata', 'Q1348', [], 'Kolkata', 'Q1348', ['Calcutta']),
    (2, 'Kolkata district', 'Q2088496', ['KMC'], 'Kolkata', 'Q1348', ['Calcutta']),
    (3, 'Birmingham', 'Q20986424', [], 'Birmingham', 'Q2256', ['Brum']),
    (4, 'Dropped', NULL, ['Gone'], NULL, NULL, NULL)`);
  await run(`CREATE TABLE p_only (oid BIGINT, other_names VARCHAR[]); INSERT INTO p_only VALUES (5, ['Constantinople', 'Constantinople'])`);
  await run(`CREATE TABLE out AS SELECT unnest(['r1', 'r2', 'r3', 'n5']) AS osm`);
  await collectOtherNames(run);
  const rows = (await db.runAndReadAll("SELECT osm, name FROM other_names ORDER BY osm, name")).getRowObjectsJson();
  assert.deepEqual(rows.map((r) => `${r.osm} ${r.name}`), ["n5 Constantinople", "r1 Calcutta", "r2 KMC", "r3 Brum"]);
});
