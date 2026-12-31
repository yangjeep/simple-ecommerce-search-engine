# noes serving stack

`noes-server` is a small multi-tenant search service: build a catalogue into a versioned artifact, publish it atomically, serve it over HTTP, replace it without a restart.

It is separate from the research engine in `commerce-core`. [ADR 0016](../../docs/adr/0016-dynamic-schema-serving-stack.md) says why, and what is open. Nothing here has been benchmarked.

| Crate | What it is |
|---|---|
| [`serving-index`](../serving-index/) | Columnar index over a per-tenant schema in one file, read on demand: filters, ranges, disjunctive facets, sorting, stored documents, request deadline. |
| [`serving-lexical`](../serving-lexical/) | Embedded Tantivy text search: analysis, matching, BM25 ranking, spelling suggestion. |
| [`serving-store`](../serving-store/) | Checksummed artifacts, a local directory store with a compare-and-swap pointer, a loader that hot-swaps tenants. |
| `search-server` (this crate) | The HTTP API, rules and limits: the `noes-server` binary, and the `noes-build` command. |

The module headers of each crate document the file formats and the exact semantics.

## Try it

```bash
cat > schema.json <<'EOF'
{"fields": [
  {"name": "title", "type": "text"},
  {"name": "brand", "type": "keyword", "searchable": true},
  {"name": "color", "type": "keyword", "variant": true},
  {"name": "size",  "type": "keyword", "variant": true},
  {"name": "price", "type": "number",  "variant": true}
]}
EOF
cat > products.jsonl <<'EOF'
{"id": "p1", "title": "Trail running shoe", "brand": "Acme", "variants": [{"color": "red", "size": "M", "price": 80}, {"color": "blue", "size": "L", "price": 85}]}
{"id": "p2", "title": "Road running shoe", "brand": "Bolt", "variants": [{"color": "red", "size": "L", "price": 70}, {"color": "blue", "size": "M", "price": 75}]}
{"id": "p3", "title": "Leather sofa", "brand": "Cedar", "color": "brown", "price": 900}
EOF

cargo run --release -p search-server --bin noes-build -- \
  --store ./store --tenant shop --schema schema.json --products products.jsonl
cargo run --release -p search-server --bin noes-server -- --store ./store --listen 127.0.0.1:8080

curl -s localhost:8080/v1/tenants/shop/search -d '{
  "q": "running shoe",
  "filters": [{"field": "color", "any": ["red"]}, {"field": "size", "any": ["M"]}],
  "facets": ["brand", "color"],
  "sort": {"field": "price", "order": "asc"}}'
```

The last request returns `p1` only: `p2` has a red variant and an M variant, but no red M variant.

Run `noes-build` again with changed products and the server serves the new version within its poll interval (`--poll-ms`, default 2000).

## Schema and products

A schema lists fields. `text` is searched by words. `keyword` is filtered, faceted and sorted by exact value, and also searched with `"searchable": true`. `number` is filtered by value or range, faceted and sorted. `"variant": true` puts a keyword or number on the variants of a product.

A product is one JSON object per line with a unique `id` (string or number). Variant fields are read from each object in `variants`; a product without `variants` is its own single variant. A value may be an array. Fields the schema does not name are stored and returned as given.

Products are ordered by id as text (byte order): that order is the tie-break of every sort.

## API

| Request | Answer |
|---|---|
| `GET /healthz` | 200 while the process runs. |
| `GET /readyz` | 200 once the store has been read, 503 before that and while stopping. |
| `GET /v1/tenants/{tenant}` | The version in service and its product count. |
| `POST /v1/tenants/{tenant}/search` | A search, below. |

Search request, every member optional:

```json
{"q": "trail shoe",
 "filters": [{"field": "brand", "any": ["Acme", "Bolt"]},
             {"field": "price", "min": 20, "max": 80}],
 "facets": ["brand", "color"],
 "sort": {"field": "price", "order": "desc"},
 "offset": 0, "limit": 24,
 "spell": true}
```

- `q`: every word must match, each in any searched field. Without `q` all products match.
- `filters`: all must hold. A filter is either `any` (the field has one of these values) or `min`/`max` (a number in the inclusive range, either bound optional). Filters on variant fields must all hold for the same variant.
- `facets`: value counts per field. A facet ignores the filters on its own field and applies all others. Counts are products, also for variant fields.
- `sort`: one field, `asc` (default) by a product's smallest value or `desc` by its largest; products without a value last; ties by ascending id. On a variant field only the variants that pass the variant filters count. Without `sort`: pinned products, then best text match first, ties by ascending id.
- `spell`: when the text finds nothing, search again with the suggested spelling and report it in `corrected`.

Answer:

```json
{"tenant": "shop", "version": "v001767052800-000000000-4242",
 "total": 2, "offset": 0, "limit": 24,
 "hits": [{"id": "p1", "title": "Trail running shoe", "...": "the product as it was given"}],
 "facets": {"brand": [{"value": "Acme", "count": 1}, {"value": "Bolt", "count": 1}]}}
```

Errors are `{"error": "..."}`: 400 wrong request, 404 unknown tenant or path, 408 body too slow, 413 body too large, 429 no free place in time (with `Retry-After`), 500 damaged index or failed request, 503 out of time.

## Rules

Optional, given to `noes-build` with `--rules FILE`; they are part of the artifact.

```json
{"synonyms": [["sofa", "couch", "love seat"]],
 "queries": [{"query": "summer sale", "pin": ["p3", "p1"], "hide": ["p9"]}]}
```

A query word that is a one-word member of a synonym set also matches the other members. A query rule applies to exactly its query (case and punctuation aside): pinned products are in the result and come first when no sort is requested, hidden products are left out. Filters apply to pinned products too.

## Limits

All are defaults, set at start as `--name value`.

| Option | Default | Meaning |
|---|---|---|
| `--max-body-bytes` | 65536 | Request body. |
| `--max-query-chars` | 256 | Length of `q`. |
| `--max-filters`, `--max-filter-values` | 32, 256 | Filters per request, values per filter. |
| `--max-facets` | 32 | Facets per request. |
| `--max-limit`, `--max-window` | 100, 10000 | Page size, and `offset + limit`. |
| `--request-ms` | 5000 | Working time of a request; the work checks the clock itself and stops. |
| `--queue-ms` | 1000 | Wait for a free place before 429. |
| `--head-ms`, `--body-ms` | 30000, 5000 | Time for a client to send the head (also the idle time of a connection), and the body. |
| `--max-connections` | 512 | Open connections. |
| `--max-in-flight`, `--max-in-flight-per-tenant` | 2 x cores (at least 4), half of that | Requests at work in the process, and of one tenant. |
| `--shutdown-ms` | 10000 | Time for running requests to finish after SIGTERM or Ctrl-C. |

## Store layout

```text
<store>/<tenant>/current.json                 pointer: version and SHA-256 of its manifest
<store>/<tenant>/versions/<version>/          manifest.json, index.bin, lexical/, rules.json
```

`noes-build` builds in a staging directory inside the store, moves it into `versions/` with one rename and then replaces the pointer, only if the pointer still names the version it saw at the start. It keeps the last `--keep` versions (default 3). A server verifies every file against the manifest before it opens a version; a version that fails stays out and the previous one keeps serving. The server needs write access to the store: Tantivy takes a lock file in `lexical/` while it opens.

## Not included

Authentication, TLS, metrics, an admin interface, autocomplete, object storage, incremental updates, more than one node.
