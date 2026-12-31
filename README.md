# noes

**Commerce-native search, without Elasticsearch.** The repository was called `simple-ecommerce-search-engine` until 2026-12-31; older records keep that name.

A research prototype asking one core question:

> **Can an ecommerce search engine be faster, more flexible, more accurate, and more stable at the same time?**

Not by putting a bigger model in every query. The hypothesis is that merchant-specific intelligence can be learned **offline**, compiled into deterministic commerce-aware structures, and then served through a small predictable runtime.

In this project:

- **Faster** means less CPU/latency for the commerce workloads that can use specialized execution.
- **More flexible** means new merchants, categories, schemas, variants, and relationships should not require new serving code.
- **More accurate** means structural specialization must preserve or improve retrieval correctness/relevance — speed obtained by dropping good results does not count.
- **More stable** means deterministic installed semantics and predictable serving behavior even when catalogs are messy and model proposals are stochastic.

The project has evidence for each piece, but has **not yet proved all four simultaneously end to end**. That is the research program.

```mermaid
flowchart LR
    A[Merchant catalog] --> B[Profile + compress]
    B --> C[Model proposes semantics]
    C --> D[Deterministic validation + compilation]
    D --> E[Compiled merchant context + indexes]

    Q[Shopper query] --> R[Commerce IR]
    R --> P{Best execution path?}
    P -->|structural| N[Native bitmap / range / ID execution]
    P -->|mixed| H[Native narrowing + lexical ranking]
    P -->|open-ended| L[Mature lexical backend]
    N --> K[Top-K results]
    H --> K
    L --> K
```

## What the research has actually shown

| Goal | Current evidence |
|---|---|
| **Faster** | Structural execution can be dramatically cheaper than generic retrieval, but only in measured workload regions. Faceting also showed that the right physical algorithm matters more than language/runtime alone. |
| **More flexible** | A dynamically discovered merchant schema can compile into the same physical operators as hand-written code without meaningful hot-path overhead in the tested case; mixed/unseen synthetic catalogs did not require vertical-specific serving branches. |
| **More accurate** | The project rejected the original whole-engine replacement thesis because mature lexical ranking was better. The current design delegates open-ended relevance and only promotes specialized paths when correctness/relevance survives explicit gates. |
| **More stable** | LLM proposals are useful but stochastic. Deterministic validation/canonicalization substantially reduces that instability and prevents confirmed unsafe promotions — concretely: inferred `ProductType` hyponym relations (e.g. "beds") now require an explicit, auditable PROMOTE verdict before they can become a live serving filter, closing a real defect where an unvalidated relation (`"beds"` admitting `"cat beds"`) shipped as a hard default. Adaptive-consensus model-capability tradeoffs were tested to a REVISE conclusion (Issue #47, closed) rather than remaining an open frontier. |

A few representative measurements, with full caveats preserved in the decision records:

- Real-catalog experiments reached **1.2M products** and a **22,458-query judged corpus**.
- WANDS ordinal faceting beat Solr at every tested point in the 1x–20x controlled scale ladder (**2.5x–72.6x**, depending on checkpoint).
- Phase 9 originally found native's ranking pass **slower** than Solr-restricted (0.42x–0.60x) on real, structural-routed WANDS traffic once realistic candidate-set sizes were used. Localizing that cost (Issue #55) found two fixable implementation defects, not a fundamental limit; once fixed, the identical real comparison flips to native **4.6x–8.2x faster**, reversing the earlier finding (`docs/decisions/PHASE9_DECISION.md`'s dated addendum). A whole-workload follow-up found one of the two fixes **regressed ~1.7x–2.3x** on queries with no residual lexical tokens to score (an unconditional per-candidate hashmap lookup ahead of a now-bypassed zero-work short-circuit); that regression is now fixed and validated, with a small **additional** 2.5–8.2% gain from the same reorder and no correctness change (`docs/decisions/ISSUE55_EMPTY_RESIDUAL_FIX_DECISION.md`). The remaining whole-workload gap traces to catalog-scan cost outside either fix's scope, named as an open follow-up rather than closed.
- E2b feature discovery: **LLM + deterministic validator macro F1 0.7697 vs. 0.5366** for statistics-only.
- E2c: true raw full-descriptor agreement was **74.96%**; deterministic canonicalization raised it to **95.20%** for a single-proposal reading and **100%** for the measured ensemble reading. The experiment still concluded **REVISE**, not GO.
- Multi-tenant pooling looked economically promising in steady state, but rebuild churn and a shared lexical backend produced real tail-latency isolation gaps that became worse/more reliable under correlated bursts.
- An audit of every Solr-comparator eval binary found the fairness-affecting defect class it was looking for shipped live twice: a transport/parse failure silently scored as a native-favoring `NDCG=0.0` in one decision-relevant checkpoint, and a stale query-builder copy silently missing a structural filter arm in another. Fixed via a new shared, tested comparator crate; three of five migrated binaries reverified against live Solr reproduce previously-published numbers byte-for-byte (`docs/decisions/ISSUE55_COMPARATOR_CENTRALIZATION_DECISION.md`).

## The architecture being tested

The structural serving pieces are real `commerce-core` code. The general model-assisted compilation/consensus path is still experimental and is being validated before any productionization decision.

```mermaid
flowchart TB
    subgraph Offline[Offline: flexibility + intelligence]
        P1[Catalog profiling]
        P2[Semantic problem compression]
        P3[Model / heuristic proposals]
        P4[Deterministic canonicalizer + validator]
        P5[Physical compilation]
        P1 --> P2 --> P3 --> P4 --> P5
    end

    subgraph Serving[Serving: speed + accuracy + stability]
        S1[Query compiler]
        S2[Planner]
        S3[Structural indexes]
        S4[Lexical delegate]
        S5[Ranking / top-K]
        S1 --> S2
        S2 --> S3 --> S5
        S2 --> S4 --> S5
    end

    P5 --> S3
    P5 --> S2
```

The boundary is deliberate: **models propose; deterministic code decides what may be installed; serving stays model-free.**

## What this is not

- Not a production search service.
- Not a claim that Rust is generally faster than Lucene.
- Not an Elasticsearch-compatible document engine or query DSL.
- Not an attempt to rebuild mature lexical ranking from scratch.
- No LLM call in the normal query hot path.
- No claim that one specialized execution path should handle every query.
- No distributed serving, sharding, HA, or Kubernetes work until the single-node thesis requires it.

## What is being tested now

The active work is **[Issue #55](https://github.com/yangjeep/noes/issues/55)**, an architecture-falsification loop (PR #56): close semantic-promotion-lifecycle, comparator-fairness, and documentation gaps found while running the loop, then recover public datasets previously degraded by network restrictions. **[Issue #57](https://github.com/yangjeep/noes/issues/57)** is the stage gate immediately after: one frozen, full-matrix end-to-end benchmark (native vs. Solr vs. Elasticsearch vs. Havenask) across every recovered dataset, deciding among strong-architecture / narrow-specialization / control-plane-only / thesis-fails outcomes.

**[Issue #47](https://github.com/yangjeep/noes/issues/47)** (adaptive semantic consensus / proposal-model capability-cost frontier) is **closed**: both phases concluded REVISE — the adaptive controller missed its own call-reduction target, and a cheap-model escalation cascade consumed *more* tokens than the strong-model baseline it was meant to replace. No architecture GO resulted. **[Issue #51](https://github.com/yangjeep/noes/issues/51)** keeps the remaining typed-ambiguity serving question independent, as a backlog item.

## Repository map

- [`crates/commerce-core/`](crates/commerce-core/) — the actual engine/domain code.
- [`crates/search-server/`](crates/search-server/) — a separate, unbenchmarked multi-tenant serving stack (`serving-index`, `serving-lexical`, `serving-store`, `search-server`); see its README and ADR 0016.
- [`docs/README.md`](docs/README.md) — documentation map; start here for anything deeper than this page.
- [`docs/architecture/`](docs/architecture/) — current implementation and component boundaries.
- [`docs/decisions/`](docs/decisions/) — terminal/interim research decisions, chronologically preserved.
- [`docs/experiments/`](docs/experiments/) — protocols and append-only experiment logs.
- [`docs/research/`](docs/research/) — papers, archaeology, economic models, and exploratory research.
- [`docs/adr/`](docs/adr/) — architectural decisions.
- [`benchmarks/`](benchmarks/) + [`artifacts/`](artifacts/) — reproducibility manifests and archived outputs.

## Build / test

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo build --workspace --release
```

Most real-data experiments need their documented external datasets/services; the exact setup lives with the corresponding experiment log/manifest rather than in this README.

## Read next

- **Why this architecture exists:** [`docs/WHY.md`](docs/WHY.md)
- **What is product code vs. experiment code:** [`docs/WHAT.md`](docs/WHAT.md)
- **How the current system works:** [`docs/architecture/README.md`](docs/architecture/README.md)
- **Full evidence history:** [`docs/decisions/README.md`](docs/decisions/README.md)
