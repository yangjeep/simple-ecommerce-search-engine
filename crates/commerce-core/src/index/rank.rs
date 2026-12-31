use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;

use roaring::RoaringBitmap;

use crate::domain::{
    effective_attributes, AttributeMap, AttributeValue, Catalog, Product, ProductId, Variant,
    VariantId,
};
use crate::ir::{CommerceQuery, Preference};

use super::CatalogIndex;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RankedHit {
    pub product: ProductId,
    pub variant: VariantId,
    pub score: f64,
}

fn score_preferences(
    preferences: &[Preference],
    product: &Product,
    variant: &Variant,
    attrs: &AttributeMap,
) -> f64 {
    preferences
        .iter()
        .map(|pref| match pref {
            Preference::Boost {
                attribute,
                value,
                weight,
            } => {
                let hit = match attrs.get(attribute) {
                    Some(AttributeValue::Enum(v)) => v == value,
                    Some(AttributeValue::MultiEnum(vs)) => vs.iter().any(|v| v == value),
                    Some(AttributeValue::Text(t)) => t.contains(value.as_str()),
                    _ => false,
                };
                if hit {
                    *weight
                } else {
                    0.0
                }
            }
            Preference::StructuralBoost(constraint, weight) => {
                if constraint.matches(product, variant) {
                    *weight
                } else {
                    0.0
                }
            }
        })
        .sum()
}

/// Issue #34 Phase 9 (disclosed defect #1, `PHASE2_DECISION.md`): with no
/// curated `Preference` to score (still every real query today --
/// `compile_lexicon`/I7-E04 never emits one), this used to return `0.0`
/// unconditionally, so FastPath's "top-K" was really an arbitrary
/// `(product_id, variant_id)`-ordered subset, not a ranked one. This is the
/// default signal that replaces that: how many of the query's own
/// unresolved tokens (`residual_lexical`) literally appear in the
/// candidate's title or any `Text` attribute (e.g. a WANDS-style
/// `description`). Deliberately intrinsic to `Product` alone (no
/// `effective_attributes` merge) so it stays as cheap as the no-op it
/// replaces -- see `execute_ranked`'s own P1-D comment below for why that
/// merge is avoided whenever possible.
/// Issue #55 (`docs/experiments/ISSUE55_TEXT_TOKEN_CACHE_PROTOCOL.md`):
/// the ranking-scaling checkpoint found `score_text_relevance`'s own
/// per-call `to_lowercase()`/`split_whitespace()` tokenization of a
/// candidate's title and every `Text` attribute -- redone on *every*
/// query call, for every candidate -- was a bigger contributor to
/// `execute_ranked`'s total cost than the full sort that checkpoint
/// fixed. `title` and `Text` attributes are `Product`-level fields (not
/// `Variant`-level -- confirmed by reading `domain::product::Product`'s
/// and `domain::variant::Variant`'s own field lists, not assumed), so
/// this token set is identical for every variant of the same product and
/// never changes for the lifetime of one `CatalogIndex` -- exactly the
/// catalog-dependent, query-independent computation this project's own
/// thesis says belongs at build/ingestion time, not repeated per query.
/// Deliberately reuses the *exact* `to_lowercase()` + `split_whitespace()`
/// logic `score_text_relevance` already used (not `super::tokenize`'s
/// different alphanumeric-splitting rule), so scores are provably
/// unchanged, not merely similar -- proven by
/// `score_text_relevance_precomputed_matches_live_tokenization_across_randomized_inputs`,
/// not just argued.
///
/// Words are interned (`docs/experiments/TEXT_TOKEN_INTERNING_PROTOCOL.md`):
/// each distinct word is stored once in `vocabulary`, and a product holds the
/// numbers of its words. The first version kept two `HashSet<String>` per
/// product, which allocated every word of every description separately.
#[derive(Debug, Clone, Default)]
pub(super) struct TextTokens {
    vocabulary: HashMap<Box<str>, u32>,
    /// Word numbers of all products in catalog order, title words first.
    /// Each product's title part and text part is sorted and has no
    /// duplicates.
    words: Vec<u32>,
    /// Where each product's two parts end in `words`, in catalog order.
    ends: Vec<PartEnds>,
}

#[derive(Debug, Clone, Copy)]
struct PartEnds {
    title: usize,
    text: usize,
}

/// A query's residual tokens as word numbers; `None` for a token that occurs
/// in no product. Resolved once per query, not once per candidate.
pub(super) struct ResolvedResidual(Vec<Option<u32>>);

impl TextTokens {
    /// Append the next product. Products must be added in catalog order: the
    /// n-th call defines position n of [`TextTokens::score`].
    pub(super) fn push(&mut self, product: &Product) {
        let title = self.push_part(std::iter::once(product.title.as_str()));
        let text = self.push_part(product.attributes.values().filter_map(|value| match value {
            AttributeValue::Text(t) => Some(t.as_str()),
            _ => None,
        }));
        self.ends.push(PartEnds { title, text });
    }

    /// Intern the distinct words of `texts` and return where they end.
    fn push_part<'a>(&mut self, texts: impl Iterator<Item = &'a str>) -> usize {
        let mut part = Vec::new();
        for text in texts {
            for word in text.to_lowercase().split_whitespace() {
                part.push(self.intern(word));
            }
        }
        part.sort_unstable();
        part.dedup();
        self.words.extend_from_slice(&part);
        self.words.len()
    }

    fn intern(&mut self, word: &str) -> u32 {
        if let Some(&number) = self.vocabulary.get(word) {
            return number;
        }
        let number = u32::try_from(self.vocabulary.len()).expect("fewer than 2^32 distinct words");
        self.vocabulary.insert(word.into(), number);
        number
    }

    /// Give back the spare capacity left by growing.
    pub(super) fn shrink_to_fit(&mut self) {
        self.vocabulary.shrink_to_fit();
        self.words.shrink_to_fit();
        self.ends.shrink_to_fit();
    }

    pub(super) fn resolve(&self, residual_lexical: &[String]) -> ResolvedResidual {
        ResolvedResidual(
            residual_lexical
                .iter()
                .map(|token| self.vocabulary.get(token.to_lowercase().as_str()).copied())
                .collect(),
        )
    }

    /// Score of the product at catalog position `position`: 2 for every
    /// residual token in its title plus 1 for every one in its text
    /// attributes. A repeated residual token counts each time.
    fn score(&self, residual: &ResolvedResidual, position: usize) -> f64 {
        if residual.0.is_empty() {
            return 0.0;
        }
        let start = match position {
            0 => 0,
            _ => self.ends[position - 1].text,
        };
        let ends = self.ends[position];
        let title = &self.words[start..ends.title];
        let text = &self.words[ends.title..ends.text];
        residual
            .0
            .iter()
            .map(|token| {
                let mut hit = 0.0;
                if let Some(word) = token {
                    if title.binary_search(word).is_ok() {
                        hit += 2.0;
                    }
                    if text.binary_search(word).is_ok() {
                        hit += 1.0;
                    }
                }
                hit
            })
            .sum()
    }
}

/// The original, live-tokenization-per-call implementation, kept only as
/// the independent reference `TextTokens::score` is proven equivalent
/// against -- no longer called by `execute_ranked` itself
/// (see `TextTokens`'s own doc comment).
#[cfg(test)]
fn score_text_relevance(residual_lexical: &[String], product: &Product) -> f64 {
    if residual_lexical.is_empty() {
        return 0.0;
    }
    let title_lower = product.title.to_lowercase();
    let title_tokens: HashSet<&str> = title_lower.split_whitespace().collect();
    let text_attrs_lower: Vec<String> = product
        .attributes
        .values()
        .filter_map(|v| match v {
            AttributeValue::Text(t) => Some(t.to_lowercase()),
            _ => None,
        })
        .collect();
    let text_attr_tokens: HashSet<&str> = text_attrs_lower
        .iter()
        .flat_map(|t| t.split_whitespace())
        .collect();

    residual_lexical
        .iter()
        .map(|token| {
            let token = token.to_lowercase();
            let mut hit = 0.0;
            if title_tokens.contains(token.as_str()) {
                hit += 2.0;
            }
            if text_attr_tokens.contains(token.as_str()) {
                hit += 1.0;
            }
            hit
        })
        .sum()
}

pub(super) fn execute_ranked(
    index: &CatalogIndex,
    query: &CommerceQuery,
    catalog: &Catalog,
    k: usize,
) -> Vec<RankedHit> {
    // Issue #6 P1-D (`docs/experiments/PHASE2_LOG.md` P2-E13): a real-data
    // benchmark measured this function costing ~1078ms for a single
    // FastPath query against the real 1.2M-product catalog, entirely from
    // computing `effective_attributes` (a per-candidate HashMap merge/
    // clone) for every one of ~1.2M candidates -- even though `compile_lexicon`
    // (this project's own shipping baseline lexicon, I7-E04) never emits a
    // real `Preference`, so `query.preferences` is empty on essentially
    // every real query, and the merged attrs were computed only to feed a
    // `score_preferences` call that would have returned `0.0` regardless,
    // without ever reading them. Still skip the merge in that case -- the
    // Issue #34 default signal above reads only `Product` fields already at
    // hand via `lookup_variant`, not the merged attrs -- so this keeps the
    // P1-D cost fix intact while no longer leaving preference-less queries
    // with zero ranking signal at all.
    // Issue #55 whole-workload checkpoint
    // (`docs/decisions/ISSUE55_WHOLE_WORKLOAD_DECISION.md`): the
    // `product_location` lookup below is real, non-free work (a `HashMap`
    // hash + probe per candidate) that only pays for itself when there is
    // a non-empty `residual_lexical` to score against
    // `text_tokens`. A query with no residual lexical at all (the
    // "no constraints -> everything" case, e.g. WANDS's real
    // "driftwood mirror"/"marble") used to pay *zero* per-candidate cost
    // here (the old, pre-token-cache `score_text_relevance` checked
    // emptiness as its very first line); check both emptiness conditions
    // once, outside the loop, so that case is restored to zero
    // per-candidate cost instead of one avoidable hashmap lookup each.
    let use_preferences = !query.preferences.is_empty();
    let has_residual_lexical = !query.residual_lexical.is_empty();
    let residual = index.text_tokens.resolve(&query.residual_lexical);
    let scored: Vec<RankedHit> = index
        .execute(query, catalog)
        .into_iter()
        .map(|(product, variant)| {
            let (p, v) = index
                .lookup_variant(catalog, variant)
                .expect("execute() only returns ids that exist in this catalog");
            let score = if use_preferences {
                let attrs = effective_attributes(p, v);
                score_preferences(&query.preferences, p, v, &attrs)
            } else if has_residual_lexical {
                let p_idx = *index
                    .product_location
                    .get(&product)
                    .expect("execute() only returns ids that exist in this catalog");
                index.text_tokens.score(&residual, p_idx)
            } else {
                0.0
            };
            RankedHit {
                product,
                variant,
                score,
            }
        })
        .collect();

    select_top_k(scored, k)
}

/// The comparator every top-k selection in this module orders by: score
/// descending, then `(product_id, variant_id)` ascending so ties never
/// depend on hash-map iteration order (unchanged from before Issue #55 --
/// this experiment changes how the top-k is *extracted*, never the order
/// candidates are ranked in).
fn rank_order(a: &RankedHit, b: &RankedHit) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then(a.product.0.cmp(&b.product.0))
        .then(a.variant.0.cmp(&b.variant.0))
}

/// Issue #55 (`docs/experiments/ISSUE55_RANK_SCALING_PROTOCOL.md`,
/// `docs/decisions/PHASE9_DECISION.md`'s "what would be built next" item
/// 2): the previous implementation called `Vec::sort_by` over the
/// *entire* `scored` vector before truncating to `k` -- a full
/// `O(n log n)` sort regardless of how small `k` is, profiled and
/// confirmed the dominant, fixable cost behind native's ranking cost
/// scaling with candidate-set size on real WANDS data (P9-E06/P9-E04).
/// `k` is a small constant in every real query (10); `n`, the candidate-
/// set size, is not bounded and was already measured at a median of 568
/// on real structural-routed WANDS traffic. `slice::select_nth_unstable_by`
/// partitions the true `k`-th element into place in average `O(n)` (vs.
/// `O(n log n)` for a full sort), after which only the resulting
/// `k`-element front needs its own `O(k log k)` sort -- identical final
/// output to the old full-sort-then-truncate for the same input and
/// comparator (proven by `select_top_k_matches_full_sort_reference`
/// across many randomized inputs including heavy ties, not merely
/// argued), asymptotically `O(n + k log k)` instead of `O(n log n)`.
fn select_top_k(mut scored: Vec<RankedHit>, k: usize) -> Vec<RankedHit> {
    if k == 0 {
        return Vec::new();
    }
    if scored.len() > k {
        scored.select_nth_unstable_by(k - 1, rank_order);
        scored.truncate(k);
    }
    scored.sort_by(rank_order);
    scored
}

/// Issue #14 P3-E03: rank a query's structural candidates further
/// narrowed by an externally-supplied ordinal bitmap -- e.g. Round 1's
/// `lexical_and_candidates` AND-narrowing over unresolved residual-text
/// tokens, the mechanism `admission::admit_lexically_narrowed` uses to
/// safely admit a query with non-empty `residual_lexical` when every
/// residual token is verifiable via the native token-postings index (no
/// delegate call). Every hard constraint in `query.constraints` is still
/// re-verified exactly against each surviving candidate via
/// `CommerceQuery::matches_variant` -- correctness never depends on
/// trusting the caller's narrowing bitmap, matching `plan::execute_planned`'s
/// own "commerce_core re-verifies every hard constraint against every
/// returned hit itself" contract. Still no ranking signal here (unlike
/// `execute_ranked`, which gained a default `residual_lexical`-vs-title/text
/// signal in Issue #34 Phase 9 -- not extended to this narrower, separately
/// admission-gated path): ties break on ascending `(product_id, variant_id)`,
/// which is why this mechanism's own safety depends on the *caller* keeping
/// the narrowed candidate set small, not on anything this function does.
pub(super) fn execute_ranked_narrowed_by(
    index: &CatalogIndex,
    query: &CommerceQuery,
    narrow_by: &RoaringBitmap,
    catalog: &Catalog,
    k: usize,
) -> Vec<RankedHit> {
    let candidates = index.indexed_candidates(&query.constraints) & narrow_by;
    let mut scored: Vec<RankedHit> = candidates
        .iter()
        .filter_map(|ord| {
            let variant_id = index.variant_id_at(ord)?;
            let (product, variant) = index.lookup_variant(catalog, variant_id)?;
            query
                .matches_variant(product, variant)
                .then_some(RankedHit {
                    product: product.id,
                    variant: variant_id,
                    score: 0.0,
                })
        })
        .collect();
    scored.sort_by(|a, b| {
        a.product
            .0
            .cmp(&b.product.0)
            .then(a.variant.0.cmp(&b.variant.0))
    });
    scored.truncate(k);
    scored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{attributes, BrandId, CategoryId, ProductTypeId};
    use crate::fixtures::variant_safety_catalog;
    use crate::ir::compile;
    use crate::ir::SemanticLexicon;

    fn product_with(title: &str, text_attrs: Vec<(&'static str, AttributeValue)>) -> Product {
        Product {
            id: ProductId(1),
            product_type: ProductTypeId(1),
            brand: BrandId(1),
            category: CategoryId(1),
            title: title.to_string(),
            attributes: attributes(text_attrs),
            variants: vec![],
        }
    }

    #[test]
    fn score_text_relevance_precomputed_matches_live_tokenization_across_randomized_inputs() {
        use rand::seq::SliceRandom;
        use rand::{Rng, SeedableRng};
        use rand_chacha::ChaCha8Rng;

        let vocab = [
            "waterproof",
            "lightweight",
            "running",
            "trail",
            "leather",
            "insulated",
            "Zoom",
            "Air",
        ];
        let mut rng = ChaCha8Rng::seed_from_u64(155);
        for trial in 0..500u32 {
            // A product with a randomly-sized, randomly-ordered subset of
            // the vocabulary in its title, and (sometimes) a second
            // subset in a Text attribute -- exercising empty titles, empty
            // attributes, and residual tokens that hit neither, per this
            // experiment's own adversarial-review checklist.
            let mut shuffled = vocab;
            shuffled.shuffle(&mut rng);
            let title_len = rng.gen_range(0..=vocab.len());
            let title = shuffled[..title_len].join(" ");

            let mut attrs: Vec<(&'static str, AttributeValue)> = Vec::new();
            if rng.gen_bool(0.5) {
                let mut shuffled2 = vocab;
                shuffled2.shuffle(&mut rng);
                let attr_len = rng.gen_range(0..=vocab.len());
                attrs.push((
                    "description",
                    AttributeValue::Text(shuffled2[..attr_len].join(" ")),
                ));
            }
            let product = product_with(&title, attrs);

            let residual_len = rng.gen_range(0..=3);
            let residual: Vec<String> = (0..residual_len)
                .map(|_| vocab.choose(&mut rng).unwrap().to_string())
                .collect();

            let expected = score_text_relevance(&residual, &product);
            let mut tokens = TextTokens::default();
            tokens.push(&product);
            let actual = tokens.score(&tokens.resolve(&residual), 0);
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "trial {trial}: precomputed score diverged from live tokenization \
                 (title={title:?}, residual={residual:?})"
            );
        }
    }

    /// Many products in one store: words are shared between products and
    /// between title and text, some products have neither, some words need
    /// more than ASCII lowercasing, and some query tokens occur nowhere.
    #[test]
    fn interned_scores_match_live_tokenization_for_every_product_of_a_shared_store() {
        use rand::{Rng, SeedableRng};
        use rand_chacha::ChaCha8Rng;

        let words = [
            "oak",
            "Oak",
            "OAK,",
            "sofa",
            "SOFA",
            "3-seat",
            "İstanbul",
            "straße",
            "STRASSE",
            "ΟΔΟΣ",
            "\u{a0}",
            "½",
            "bed",
        ];
        let separators = [" ", "  ", "\t", "\n", "\u{a0}", "\u{3000}"];
        let mut rng = ChaCha8Rng::seed_from_u64(66);
        let mut text = |max: usize| {
            let mut out = String::new();
            for _ in 0..rng.gen_range(0..=max) {
                out.push_str(words[rng.gen_range(0..words.len())]);
                out.push_str(separators[rng.gen_range(0..separators.len())]);
            }
            out
        };
        let products: Vec<Product> = (0..300)
            .map(|i| {
                let mut attrs = vec![("material", AttributeValue::Enum("oak".to_string()))];
                if i % 3 != 0 {
                    attrs.push(("description", AttributeValue::Text(text(12))));
                }
                if i % 5 == 0 {
                    attrs.push(("care", AttributeValue::Text(text(4))));
                }
                product_with(&text(5), attrs)
            })
            .collect();
        let mut tokens = TextTokens::default();
        for product in &products {
            tokens.push(product);
        }
        tokens.shrink_to_fit();

        let queries: [&[&str]; 9] = [
            &[],
            &["oak"],
            &["OAK"],
            &["oak", "oak"],
            &["nowhere"],
            &["nowhere", "sofa", "oak,"],
            &["i\u{307}stanbul", "İSTANBUL"],
            &["straße", "strasse"],
            &["", "½", "οδος", "οδοσ"],
        ];
        for query in queries {
            let residual: Vec<String> = query.iter().map(ToString::to_string).collect();
            let resolved = tokens.resolve(&residual);
            for (position, product) in products.iter().enumerate() {
                assert_eq!(
                    tokens.score(&resolved, position).to_bits(),
                    score_text_relevance(&residual, product).to_bits(),
                    "product {position}, residual {residual:?}"
                );
            }
        }
    }

    /// Independent, obviously-correct reference: full sort by the exact
    /// same comparator, then truncate. `select_top_k` must be
    /// indistinguishable from this for any input -- this is the "RED"
    /// baseline the optimized implementation is checked against, not
    /// merely argued to be equivalent.
    fn full_sort_reference(mut scored: Vec<RankedHit>, k: usize) -> Vec<RankedHit> {
        scored.sort_by(rank_order);
        scored.truncate(k);
        scored
    }

    #[test]
    fn select_top_k_matches_full_sort_reference_across_randomized_inputs() {
        use rand::{Rng, SeedableRng};
        use rand_chacha::ChaCha8Rng;

        let mut rng = ChaCha8Rng::seed_from_u64(55);
        for trial in 0..500u32 {
            let n = rng.gen_range(0..200);
            // A small discrete score set (not a continuous random range)
            // deliberately manufactures heavy ties -- exactly where a
            // partial-selection algorithm most plausibly diverges from a
            // full sort's own tie-breaking, per this experiment's own
            // adversarial-review checklist.
            let score_pool = [0.0, 1.0, 1.0, 2.0, 2.0, 2.0];
            let scored: Vec<RankedHit> = (0..n)
                .map(|i| RankedHit {
                    product: ProductId(rng.gen_range(0..20)),
                    variant: VariantId(i),
                    score: score_pool[rng.gen_range(0..score_pool.len())],
                })
                .collect();
            let k = rng.gen_range(0..30);

            let expected = full_sort_reference(scored.clone(), k);
            let actual = select_top_k(scored, k);
            assert_eq!(
                actual, expected,
                "trial {trial}: select_top_k diverged from the full-sort reference (n={n}, k={k})"
            );
        }
    }

    #[test]
    fn select_top_k_handles_k_zero() {
        let scored = vec![RankedHit {
            product: ProductId(1),
            variant: VariantId(1),
            score: 5.0,
        }];
        assert_eq!(select_top_k(scored, 0), Vec::new());
    }

    #[test]
    fn select_top_k_handles_k_larger_than_candidate_set() {
        let scored = vec![
            RankedHit {
                product: ProductId(1),
                variant: VariantId(1),
                score: 5.0,
            },
            RankedHit {
                product: ProductId(2),
                variant: VariantId(2),
                score: 1.0,
            },
        ];
        let result = select_top_k(scored.clone(), 10);
        assert_eq!(result, full_sort_reference(scored, 10));
    }

    #[test]
    fn select_top_k_handles_empty_candidate_set() {
        assert_eq!(select_top_k(Vec::new(), 10), Vec::new());
    }

    #[test]
    fn empty_residual_scores_zero_regardless_of_title() {
        let p = product_with("Nike Air Zoom Runner", vec![]);
        assert_eq!(score_text_relevance(&[], &p), 0.0);
    }

    #[test]
    fn title_token_hit_outweighs_text_attribute_hit() {
        let p = product_with(
            "Nike Air Zoom Runner",
            vec![(
                "description",
                AttributeValue::Text("a lightweight running shoe".to_string()),
            )],
        );
        let title_hit = score_text_relevance(&["zoom".to_string()], &p);
        let attr_hit = score_text_relevance(&["lightweight".to_string()], &p);
        assert_eq!(title_hit, 2.0);
        assert_eq!(attr_hit, 1.0);
        assert!(title_hit > attr_hit);
    }

    #[test]
    fn unmatched_token_contributes_nothing() {
        let p = product_with("Nike Air Zoom Runner", vec![]);
        assert_eq!(score_text_relevance(&["kayak".to_string()], &p), 0.0);
    }

    #[test]
    fn matching_is_case_insensitive() {
        let p = product_with("Nike Air Zoom Runner", vec![]);
        assert_eq!(score_text_relevance(&["ZOOM".to_string()], &p), 2.0);
    }

    #[test]
    fn execute_ranked_uses_the_default_signal_when_preferences_are_empty() {
        let catalog = variant_safety_catalog();
        let index = CatalogIndex::build(&catalog);
        // Empty lexicon: nothing resolves to a constraint or preference, so
        // every token of "zoom" lands in residual_lexical and preferences
        // stays empty -- exactly the real-world shape this fix targets.
        let query = compile("zoom", &SemanticLexicon::new());
        assert!(query.preferences.is_empty());
        assert_eq!(query.residual_lexical, vec!["zoom".to_string()]);

        let ranked = execute_ranked(&index, &query, &catalog, 10);
        assert_eq!(
            ranked.len(),
            2,
            "both variants of the one product: {ranked:?}"
        );
        assert!(
            ranked.iter().all(|hit| hit.score == 2.0),
            "\"zoom\" is a title token, so both of this product's variants should score 2.0: {ranked:?}"
        );
    }

    fn product_with_id(id: u64, title: &str) -> Product {
        Product {
            id: ProductId(id),
            product_type: ProductTypeId(1),
            brand: BrandId(1),
            category: CategoryId(1),
            title: title.to_string(),
            attributes: attributes([]),
            variants: vec![Variant {
                id: VariantId(id),
                attributes: attributes([]),
                price: crate::domain::Price::usd(999),
                inventory: crate::domain::Inventory::in_stock(1),
            }],
        }
    }

    /// Issue #55 whole-workload checkpoint
    /// (`docs/decisions/ISSUE55_WHOLE_WORKLOAD_DECISION.md`): a query with
    /// empty `residual_lexical` and empty `preferences` used to still pay
    /// a `product_location` hashmap lookup per candidate even though the
    /// score is trivially `0.0` regardless. This proves output is
    /// unaffected by the reordering (every hit scores `0.0`, ties break on
    /// ascending `(product_id, variant_id)` exactly as `rank_order`
    /// documents) on a real multi-product catalog, not just the single
    /// pre-existing fixture. The latency claim itself is measured
    /// separately by `p9_e05_full_catalog_ranking_tail` against real WANDS
    /// data.
    #[test]
    fn execute_ranked_short_circuits_to_zero_when_residual_and_preferences_are_both_empty() {
        let catalog = Catalog {
            products: vec![
                product_with_id(3, "Zebra Print Rug"),
                product_with_id(1, "Aardvark Lamp"),
                product_with_id(2, "Marble Table"),
            ],
        };
        let index = CatalogIndex::build(&catalog);
        let query = CommerceQuery::default();
        assert!(query.residual_lexical.is_empty());
        assert!(query.preferences.is_empty());

        let ranked = execute_ranked(&index, &query, &catalog, 10);
        assert_eq!(ranked.len(), 3, "{ranked:?}");
        assert!(
            ranked.iter().all(|hit| hit.score == 0.0),
            "empty residual_lexical/preferences must score every hit 0.0: {ranked:?}"
        );
        let ids: Vec<u64> = ranked.iter().map(|hit| hit.product.0).collect();
        assert_eq!(
            ids,
            vec![1, 2, 3],
            "all tied at 0.0, so ties break on ascending product id: {ranked:?}"
        );
    }
}
