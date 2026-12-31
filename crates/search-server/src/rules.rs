//! Merchant rules: synonyms, and products pinned or hidden per query.
//!
//! ```json
//! {"synonyms": [["sofa", "couch", "love seat"]],
//!  "queries": [{"query": "summer sale", "pin": ["p3", "p1"], "hide": ["p9"]}]}
//! ```
//!
//! * A synonym set lists texts that mean the same. A query word that is a
//!   one-word member of a set also matches products that have any other
//!   member (all the words of a member of several words). Words are
//!   compared as index terms, so `sofas` finds the set of `sofa`.
//! * A query rule applies to the query with exactly its words (case and
//!   punctuation aside). Pinned products are in the result whatever the
//!   text matches and come first, in the order given, when the request
//!   does not ask for a sort. Hidden products are not in the result.
//!   Filters apply to pinned products like to any other.
//!
//! The rules are part of the artifact and are compiled when a version is
//! loaded: product ids become doc numbers of that version.

use std::collections::HashMap;

use roaring::RoaringBitmap;
use serde::Deserialize;
use serving_index::Index;
use serving_lexical::{analysis, TextQuery};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    synonyms: Vec<Vec<String>>,
    #[serde(default)]
    queries: Vec<QueryRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryRule {
    query: String,
    #[serde(default)]
    pin: Vec<String>,
    #[serde(default)]
    hide: Vec<String>,
}

/// What a query rule does to a result.
#[derive(Debug, Default, PartialEq)]
pub struct Curated {
    /// Pinned products, in rule order.
    pub pin: Vec<u32>,
    pub hide: RoaringBitmap,
}

#[derive(Default)]
pub struct Rules {
    /// Index term of a one-word member -> the other members of its sets.
    synonyms: HashMap<String, Vec<String>>,
    /// Normalized query -> its rule.
    queries: HashMap<String, Curated>,
    /// Product ids named by query rules that this version does not have.
    pub unknown_products: usize,
}

/// The words of a query, lowercased and joined by one space.
fn normalized(text: &str) -> String {
    analysis::words(text).join(" ")
}

/// The index term of `text` if it is exactly one.
fn single_term(text: &str) -> Option<String> {
    let mut terms = analysis::terms(text);
    (terms.len() == 1).then(|| terms.remove(0))
}

impl Rules {
    /// Read `json` (the artifact's rules file, if it has one) against the
    /// products of `index`.
    pub fn compile(json: Option<&[u8]>, index: &Index) -> Result<Self, String> {
        let file: RulesFile = match json {
            Some(bytes) => serde_json::from_slice(bytes).map_err(|e| format!("rules: {e}"))?,
            None => RulesFile::default(),
        };
        let mut rules = Rules::default();
        for set in &file.synonyms {
            for member in set {
                let Some(term) = single_term(member) else {
                    continue;
                };
                let others = rules.synonyms.entry(term.clone()).or_default();
                for other in set {
                    if single_term(other).as_ref() != Some(&term) && !others.contains(other) {
                        others.push(other.clone());
                    }
                }
            }
        }
        for rule in &file.queries {
            let key = normalized(&rule.query);
            if key.is_empty() {
                return Err(format!("rules: query {:?} has no words", rule.query));
            }
            let mut docs = |ids: &[String]| -> Result<Vec<u32>, String> {
                let mut out = Vec::new();
                for id in ids {
                    match index.doc_of_id(id).map_err(|e| e.to_string())? {
                        Some(doc) if !out.contains(&doc) => out.push(doc),
                        Some(_) => {}
                        None => rules.unknown_products += 1,
                    }
                }
                Ok(out)
            };
            let curated = Curated {
                pin: docs(&rule.pin)?,
                hide: docs(&rule.hide)?.into_iter().collect(),
            };
            if rules.queries.insert(key, curated).is_some() {
                return Err(format!("rules: two rules for the query {:?}", rule.query));
            }
        }
        Ok(rules)
    }

    /// The text query of `text`: one group per word, with the synonyms of
    /// the word as further alternatives.
    pub fn expand(&self, text: &str) -> TextQuery {
        let groups = analysis::words(text)
            .into_iter()
            .map(|word| {
                let synonyms = single_term(&word).and_then(|term| self.synonyms.get(&term));
                let mut group = vec![word];
                group.extend(synonyms.into_iter().flatten().cloned());
                group
            })
            .collect();
        TextQuery { groups }
    }

    /// The rule for exactly this query.
    pub fn curated(&self, text: &str) -> Option<&Curated> {
        self.queries.get(&normalized(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn index() -> Index {
        let schema =
            serving_index::Schema::from_json(r#"{"fields":[{"name":"title","type":"text"}]}"#)
                .unwrap();
        let products = "{\"id\":\"a\"}\n{\"id\":\"b\"}\n{\"id\":\"c\"}\n";
        let mut bytes = Vec::new();
        serving_index::build(&schema, products.as_bytes(), &mut bytes).unwrap();
        Index::open(Arc::new(bytes)).unwrap()
    }

    fn compile(json: &str) -> Result<Rules, String> {
        Rules::compile(Some(json.as_bytes()), &index())
    }

    #[test]
    fn synonyms_add_alternatives_to_a_word() {
        let rules =
            compile(r#"{"synonyms":[["sofa","Couch","love seat"],["couch","daybed"]]}"#).unwrap();
        let groups = |text: &str| rules.expand(text).groups;
        assert_eq!(
            groups("red sofas"),
            [vec!["red"], vec!["sofas", "Couch", "love seat"]]
        );
        // a word in two sets gets the members of both
        assert_eq!(
            groups("COUCH"),
            [vec!["couch", "sofa", "love seat", "daybed"]]
        );
        // a member of several words is an alternative, never a trigger
        assert_eq!(groups("love seat"), [vec!["love"], vec!["seat"]]);
        assert_eq!(groups("the"), [vec!["the"]]);
        assert!(groups(" ").is_empty());
        assert!(
            Rules::compile(None, &index())
                .unwrap()
                .expand("sofa")
                .groups
                == [vec!["sofa"]]
        );
    }

    #[test]
    fn query_rules_name_products_of_this_version() {
        let rules = compile(
            r#"{"queries":[{"query":"Summer  SALE!","pin":["c","a","c","gone"],"hide":["b","gone"]},
                           {"query":"lamp"}]}"#,
        )
        .unwrap();
        let c = rules.curated("summer sale").unwrap();
        assert_eq!(c.pin, [2, 0]);
        assert_eq!(c.hide.iter().collect::<Vec<_>>(), [1]);
        assert_eq!(rules.unknown_products, 2);
        assert_eq!(rules.curated(" summer, sale "), Some(c));
        assert!(rules.curated("summer").is_none());
        assert!(rules.curated("summer sale now").is_none());
        assert_eq!(rules.curated("LAMP"), Some(&Curated::default()));
    }

    #[test]
    fn wrong_rules_are_refused() {
        for bad in [
            "{",
            r#"{"synonym":[]}"#,
            r#"{"queries":[{"query":"!"}]}"#,
            r#"{"queries":[{"query":"a b"},{"query":"A  b"}]}"#,
            r#"{"queries":[{"query":"a","boost":["x"]}]}"#,
        ] {
            assert!(compile(bad).is_err(), "{bad}");
        }
    }
}
