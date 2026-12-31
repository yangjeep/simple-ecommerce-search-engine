# ADR 0016: A separate dynamic-schema serving stack

## Status

Proposed. This is contributed code with tests, not the outcome of an experiment in this repository. Nothing here has been benchmarked, and no claim is made that it is faster, smaller or more accurate than `commerce-core`, Solr, Elasticsearch or anything else. The crates are `serving-index`, `serving-lexical`, `serving-store` and `search-server`; `crates/search-server/README.md` shows how to run them.

The architecture page says the repository adds product machinery only when a falsifiable experiment shows it is needed. This contribution is an exception made at the owner's request. That is why it is Proposed, and why it is kept apart from the measured engine.

## Context

The repository holds a research engine (`commerce-core`) and evaluation harnesses. `docs/WHAT.md` says so directly: it is not a deployable search service. Three gaps follow from that:

- **Nothing is persisted.** `CatalogIndex` is built in memory from typed domain values and lives on the heap. Issue #62 found that under the memory ceiling the competitors were held to, native did not complete the 1M tier (`docs/decisions/ISSUE62_PHYSICAL_FOOTPRINT_DECISION.md`). Issue #66 found that the native + delegate treatment needs at least 4x the RAM of the Solr-only baseline, with RAM as its limiting resource (`docs/decisions/ISSUE66_RESOURCE_ENVELOPE_DECISION.md`). The in-heap footprint is the largest open problem those records name.
- **There is no multi-tenant serving code.** Phases 7 and 8 measured pooling economics and isolation gaps with harnesses (architecture §8); no product code loads, isolates or replaces a tenant.
- **There is no request path.** Experiments call the engine in process or through harness servers written per issue.

## Decision

Add a small serving stack next to the research engine, as four crates that depend on each other in this order and not on `commerce-core`:

- **`serving-index`**: one file per catalogue version holding the product documents, their ids, and one column per filterable field (value dictionary in value order, one roaring bitmap of rows per value). Opening reads a header. A document or id is fetched with positioned reads when a response needs it. A column is decoded when a request first ranges, facets or sorts on it, and stays decoded. A keyword filter on a column not yet decoded is a binary search in the file. Reads are bounds-checked and return an error on damage. There is no `unsafe` and no memory mapping in this crate.
- **`serving-lexical`**: an embedded Tantivy index for text. Matching and BM25 ranking are Tantivy's. The crate owns the analysis chain (HTML strip, UAX#29 words, lowercase, English stop words, Porter stemmer), the query shape (all words must match, each in any searched field, with alternatives per word) and a vocabulary-based spelling suggestion. Tantivy opens its files memory-mapped.
- **`serving-store`**: an artifact is a directory with a manifest listing every file's size and SHA-256. A local directory holds tenants and versions. A version is published files first, then one pointer file is replaced by rename under a compare-and-swap. A loader follows the pointers, verifies and opens new versions and swaps them in per tenant, and keeps the last good version when a new one is refused.
- **`search-server`**: an HTTP JSON API (binary `noes-server`) with one tenant per path segment (text, any-of and range filters, disjunctive facets, one sort key with id tie-break, paging, optional spelling correction), a rule layer (synonyms, products pinned or hidden per query), request limits, a per-request deadline, per-tenant and per-process concurrency limits, and graceful shutdown. A second binary, `noes-build`, builds an artifact from a schema and product lines and publishes it.

Query serving is deterministic and calls no model, as the hard rules require.

### Product/Variant correctness

A schema field is either a product field or a variant field. Each variant of a product is one entry; a product without variants is its own single entry. A variant column's bitmaps are over entries, not products. All variant filters of a request are intersected as entry sets before they are mapped to products, so two conditions are never satisfied by two different variants. Variant facets count each product once per value over the entries that pass the other variant filters, and a sort on a variant field uses only the entries that pass. Tests cover this at three levels: fixed cases, a comparison against direct evaluation over generated products (`crates/serving-index/tests/brute_force.rs`), and the HTTP API.

### Relation to `commerce-core`: why a separate index

The same building blocks are used: dense document numbers, roaring bitmaps per value, one-pass ordinal facet counting (ADR 0011), ascending id as the tie-break. The index is separate for these reasons, the second of which is a real departure from the project's stated bias:

1. **Persistence would change the measured object.** Every decision record in `docs/decisions/` was measured against `CatalogIndex` as it is. Giving it an on-disk, lazily decoded form is a change to physical representation that should go through an experiment, not arrive as a side effect of a contribution. A separate crate leaves the measured engine byte-identical.
2. **The schema is a generic field list, not the typed commerce model.** `CLAUDE.md` says to prefer typed commerce concepts over generic document abstractions. This index knows three field kinds (keyword, number, text) and two scopes (product, variant). It does not know product types, categories, brands, identifiers or prices as types. The choice was made so that a tenant can be served from a schema file and product lines without compiling anything, which is the "unseen merchant schema needs no serving code" goal taken literally. It gives up what the typed model enables. Whether that trade is right is not settled by this ADR.
3. **There is no Commerce IR and no planner in the request path.** A request states its filters explicitly. Text is matched lexically. There is no query understanding, no structural/lexical split, no residual policy (ADR 0012), no identifier fast path (ADR 0013), no ambiguity handling and no learned semantics. The stack serves what it is asked; it does not interpret.
4. **Lexical search is embedded, not delegated over the `LexicalDelegate` contract.** It still follows "delegate open-ended lexical retrieval and ranking to a mature backend": the backend is Tantivy, in process, and ranking is its BM25. No lexical scoring was rebuilt.

## Consequences

- The repository now contains something that can be started, loaded with a catalogue and queried over HTTP. `docs/WHAT.md` and the architecture page say where it sits.
- What is in memory after a tenant is opened is the schema and one small record per column, independent of the number of products; the rest follows the requests. This is a property of the file format and is covered by tests of behaviour, **not a measurement**. Resident memory under a real workload has not been measured, and the #62 and #66 findings stand until an experiment repeats them against this artifact.

## Open points

- **No measurements.** Latency, CPU, resident memory, artifact size, build time and build memory are all unmeasured. The natural next step is an experiment that runs the #62 tiers and the #66 envelope against this stack under the existing protocol.
- **Decoded columns stay on the heap** until the version is replaced. A column that was faceted or sorted also keeps a row-to-value table (4 bytes per row plus 4 per value occurrence). There is no eviction and no memory-mapped column form. A tenant whose requests touch every column ends up with every column in memory.
- **The builder holds every product line in memory** while it sorts them by id and builds the columns.
- **Two indexes, not one architecture.** It is undecided whether `CatalogIndex` should gain this on-disk form, whether this index should gain typed concepts and the planner, or whether both stay. Until then a fix to one does not reach the other.
- **Updates are whole-catalogue rebuilds.** There is no incremental update and nothing from the mutable-state work (architecture §7).
- **Request model is small.** One sort key. No field weights. Keyword filters are exact, case included. Number facets list distinct values; there are no range buckets or statistics. Synonyms are triggered by single words only. Pins are ignored when a sort is requested.
- **Spelling scans the vocabulary linearly** for each unknown word, under the request deadline.
- **Analysis is English only**, and word splitting follows current Unicode (UAX#29); it is not byte-identical to any particular Lucene release.
- **A refused version is not retried** until the pointer names another version, so a transient read error at load time needs a republish or a restart.
- **Operations are out of scope.** Local directory store only, single node, no authentication, no TLS, no metrics. Tantivy's readers are not hardened against hostile files; the stack relies on the artifact checksums before it opens them. Tantivy also takes a lock file in the index directory while a reader opens, so the server needs write access to the store.
