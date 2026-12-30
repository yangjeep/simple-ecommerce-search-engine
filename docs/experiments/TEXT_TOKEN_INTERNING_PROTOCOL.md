# Preregistered protocol: intern the ranking tokens

Written and committed before the engine is changed and before anything is
measured.

## Question

Issue #66 (`docs/decisions/ISSUE66_RESOURCE_ENVELOPE_DECISION.md`) found that
H1 needs at least 4x B0's RAM, that native's ≈ 4.1 GiB of anonymous memory at
500k products causes it, and that this footprint is the campaign's biggest
lever. Which structure holds that memory was not attributed.

`CatalogIndex::product_text_tokens` is a candidate. Issue #55 added it to save
query time. It keeps two `HashSet<String>` per product (title words, words of
the `Text` attributes), so every distinct word of every description is a
separate heap allocation plus a 24-byte `String` in a sparse table.
`approximate_size_bytes` does not count it.

## Hypotheses

- **H0:** this cache is a large part of native's memory. Storing each word once
  in a shared vocabulary, and a sorted list of `u32` word numbers per product,
  removes most of it without changing one answer or slowing queries down.
- **H1 (competing):** the memory is mainly elsewhere (the catalog's own strings
  and attribute maps, the hash maps by id), and the change is immaterial.
- **H2 (competing):** the memory goes down, but binary search in the word list
  costs more than the hash lookups it replaces.

A rough estimate from the types, not a measurement: about 60 distinct words per
description is around 4 KB per product, or 2 GB at 500k products.

## Treatments

- **Baseline:** the commit that adds this file. The engine equals `623545d`.
- **Treatment:** the same harness source with only the token cache changed.

The words are the same as before: `to_lowercase()` then `split_whitespace()`.

## Workload

The 480 WANDS queries, compiled with the catalog's own lexicon and executed with
`CatalogIndex::execute_ranked`, k = 10, on:

- 1x: the real catalog, 42,994 products;
- 12x: `scripts/datasets/replicate_wands_scale.py 12`, 515,928 products, the
  500k tier of issues #62 to #66.

Harness: `crates/issue62-eval/src/bin/text_token_memory.rs`. One thread, three
fresh processes per treatment and size, treatments alternating. No Solr is
involved: this measures native alone.

## Metrics

- `RssAnon` after the index is built (primary, median of three runs);
- SHA-256 over every returned product, variant and score bit pattern;
- time per query (median of five passes per query; sum, P50, P95, P99);
- build time and peak RSS.

## Gates

1. **Correctness, required:** the digests are equal at both sizes, and a
   randomized test finds the new score bit-identical to live tokenization.
   Otherwise REJECT.
2. **Memory, at 12x:** at least 25% less anonymous memory is KEEP, 10% to 25%
   is REFINE, less than 10% is REJECT.
3. **Guards, at 12x:** the summed query time may rise by at most 5% and the
   build time by at most 10%. If either is exceeded, at most REFINE.

## Known limits, stated in advance

- Replicated products add no new words. A real catalog of 500k products has a
  larger vocabulary, so the shared part is understated at 12x. The 1x result
  has a real vocabulary and is reported beside it.
- `RssAnon` includes the catalog itself and memory the allocator keeps after
  loading. Both are the same for the two treatments.
- This does not rerun #66's envelope. A smaller footprint suggests a smaller
  RAM minimum for H1; it does not prove one.

## Amendment 1 (2026-12-30)

Made after the 1x runs had finished and before any 12x run had produced a
number. One pass over the 480 queries takes minutes at 12x, so five passes in
six processes would take hours. At 12x each process times **one** pass after the
unmeasured warm-up pass. The three fresh processes per treatment, the median
over them, and every gate stay as they are. The 1x runs keep five passes; they
were made with the harness of the preregistration commit, which had the number
fixed at five and did not print it.
