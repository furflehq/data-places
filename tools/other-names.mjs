// The other names of cities, regions and countries: New York's "New York City"
// and "NYC", Mumbai's "Bombay". For tools/build-places-osm.mjs, which reads
// them from a place's boundary and from its place node, as OSM has them on
// either (Kolkata's "Calcutta" is only on its node), and
// tools/place-index.mjs, which lists each place under them. (Destinations'
// are the build's own.)

/** The tags they're in, each also in English. */
export const OTHER_NAME_TAGS = ["alt_name", "short_name", "official_name", "old_name"].flatMap((k) => [k, `${k}:en`]);

/**
 * SQL for the list of an object's other names, each once: a tag may hold
 * several, with ";" between.
 * @param {(tag: string) => string} get  a tag's SQL
 */
export const otherNames = (get) => `list_distinct(list_filter(list_transform(
  list_concat(${OTHER_NAME_TAGS.map((k) => `string_split(coalesce(${get(k)}, ''), ';')`).join(", ")}),
  lambda x: trim(x)), lambda x: x <> ''))`;

/**
 * The other names of the places in the build's place rows (table out), into
 * a table other_names (osm, name): a boundary's own, and its place node's
 * where that is the same place (the same Wikidata item, or the same name),
 * not only a place it's labelled by.
 */
export async function collectOtherNames(run) {
  await run(`
CREATE OR REPLACE TABLE other_names AS
WITH named AS (
  SELECT 'r' || oid AS osm, unnest(other_names) AS name FROM b
  UNION ALL
  SELECT 'r' || oid, unnest(node_other_names) FROM b
  WHERE wikidata IS NULL OR node_wikidata IS NULL OR wikidata = node_wikidata OR name = node_name
  UNION ALL
  SELECT 'n' || oid, unnest(other_names) FROM p_only)
SELECT DISTINCT osm, name FROM named WHERE osm IN (SELECT osm FROM out)`);
}
