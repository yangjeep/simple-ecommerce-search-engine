//! One search request against one tenant's version.
//!
//! ```json
//! {"q": "trail shoe",
//!  "filters": [{"field": "brand", "any": ["Acme", "Bolt"]},
//!              {"field": "price", "min": 20, "max": 80}],
//!  "facets": ["brand", "color"],
//!  "sort": {"field": "price", "order": "asc"},
//!  "offset": 0, "limit": 24, "spell": true}
//! ```
//!
//! Every member is optional. Without `q` all products match. Without
//! `sort` the order is: pinned products, then best text match first; equal
//! products, and products of a request without text, by ascending id.
//! With `spell`, a text that finds nothing is searched again in its
//! suggested spelling, and the answer says so in `corrected`.

use serde::Deserialize;
use serde_json::{json, Value};
use serving_index::{Cond, Error, FieldType, Filter, Index};
use serving_lexical::{analysis, Lexical};

use crate::limits::Limits;
use crate::rules::Rules;

/// Products of a page when the request does not say.
const DEFAULT_LIMIT: usize = 24;

/// One tenant's version, ready to answer.
pub struct Tenant {
    pub index: Index,
    pub lexical: Lexical,
    pub rules: Rules,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    #[serde(default)]
    q: String,
    #[serde(default)]
    filters: Vec<FilterRequest>,
    #[serde(default)]
    facets: Vec<String>,
    sort: Option<SortRequest>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    #[serde(default)]
    spell: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilterRequest {
    field: String,
    any: Option<Vec<Scalar>>,
    min: Option<f64>,
    max: Option<f64>,
}

/// A filter value as JSON gives it.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Number(serde_json::Number),
    Bool(bool),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SortRequest {
    field: String,
    #[serde(default)]
    order: Order,
}

#[derive(Debug, Default, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Order {
    #[default]
    Asc,
    Desc,
}

fn invalid<T>(msg: String) -> Result<T, Error> {
    Err(Error::Invalid(msg))
}

impl SearchRequest {
    /// The filters, once the request is within the limits.
    fn checked(&self, limits: &Limits) -> Result<Vec<Filter>, Error> {
        if self.q.chars().count() > limits.max_query_chars {
            return invalid(format!(
                "q is longer than {} characters",
                limits.max_query_chars
            ));
        }
        if self.filters.len() > limits.max_filters {
            return invalid(format!("more than {} filters", limits.max_filters));
        }
        if self.facets.len() > limits.max_facets {
            return invalid(format!("more than {} facets", limits.max_facets));
        }
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT);
        if limit > limits.max_limit {
            return invalid(format!("limit is larger than {}", limits.max_limit));
        }
        if self.offset.saturating_add(limit) > limits.max_window {
            return invalid(format!(
                "offset + limit is larger than {}",
                limits.max_window
            ));
        }
        self.filters
            .iter()
            .map(|f| {
                let cond = match (&f.any, f.min, f.max) {
                    (Some(values), None, None) => {
                        if values.len() > limits.max_filter_values {
                            return invalid(format!(
                                "filter on {:?}: more than {} values",
                                f.field, limits.max_filter_values
                            ));
                        }
                        Cond::AnyOf(
                            values
                                .iter()
                                .map(|v| match v {
                                    Scalar::Text(s) => s.clone(),
                                    Scalar::Number(n) => n.to_string(),
                                    Scalar::Bool(b) => b.to_string(),
                                })
                                .collect(),
                        )
                    }
                    (None, min, max) if min.is_some() || max.is_some() => Cond::Range { min, max },
                    _ => {
                        return invalid(format!(
                            "filter on {:?}: give either \"any\" or \"min\"/\"max\"",
                            f.field
                        ))
                    }
                };
                Ok(Filter {
                    field: f.field.clone(),
                    cond,
                })
            })
            .collect()
    }
}

/// The answer before the products are read.
struct Found {
    total: u64,
    page: Vec<u32>,
    facets: Vec<(String, Value)>,
}

fn find(t: &Tenant, req: &SearchRequest, filters: &[Filter], text: &str) -> Result<Found, Error> {
    let has_text = !analysis::words(text).is_empty();
    let query = t.rules.expand(text);
    let curated = t.rules.curated(text);
    let mut base = if has_text {
        t.lexical.matches(&query)?
    } else {
        t.index.all()
    };
    if let Some(c) = curated {
        base.extend(c.pin.iter().copied());
        base -= &c.hide;
    }
    let selection = t.index.select(base, filters)?;
    let docs = selection.docs()?;
    let (offset, limit) = (req.offset, req.limit.unwrap_or(DEFAULT_LIMIT));
    let page = match &req.sort {
        Some(sort) => {
            selection.sorted(&docs, &sort.field, sort.order == Order::Desc, offset, limit)?
        }
        None => {
            let pinned: Vec<u32> = curated
                .map(|c| {
                    c.pin
                        .iter()
                        .copied()
                        .filter(|d| docs.contains(*d))
                        .collect()
                })
                .unwrap_or_default();
            let mut page: Vec<u32> = pinned.iter().copied().skip(offset).take(limit).collect();
            let want = limit - page.len();
            if want > 0 {
                let skip = offset.saturating_sub(pinned.len());
                let mut rest = docs.clone();
                for d in &pinned {
                    rest.remove(*d);
                }
                if has_text {
                    let ranked = t.lexical.ranked(&query, &rest, skip + want)?;
                    // everything left in `rest` matches the text
                    page.extend(ranked.into_iter().skip(skip));
                } else {
                    page.extend(rest.iter().skip(skip).take(want));
                }
            }
            page
        }
    };
    let mut facets = Vec::with_capacity(req.facets.len());
    for field in &req.facets {
        let number = t.index.schema().field(field).map(|f| f.kind) == Some(FieldType::Number);
        let values: Vec<Value> = selection
            .facet(field)?
            .into_iter()
            .map(|f| {
                let value = if number { json!(f.num) } else { json!(f.label) };
                json!({"value": value, "count": f.count})
            })
            .collect();
        facets.push((field.clone(), Value::Array(values)));
    }
    Ok(Found {
        total: docs.len(),
        page,
        facets,
    })
}

/// Answer `req`. Runs on one thread under its deadline.
pub fn search(t: &Tenant, req: &SearchRequest, limits: &Limits) -> Result<Value, Error> {
    let filters = req.checked(limits)?;
    let mut found = find(t, req, &filters, &req.q)?;
    let mut corrected = None;
    if req.spell && found.total == 0 {
        if let Some(suggestion) = t.lexical.suggest(&req.q)? {
            let again = find(t, req, &filters, &suggestion)?;
            if again.total > 0 {
                found = again;
                corrected = Some(suggestion);
            }
        }
    }
    let mut hits = Vec::with_capacity(found.page.len());
    for doc in found.page {
        let product: Value = serde_json::from_slice(&t.index.doc(doc)?)
            .map_err(|e| Error::Corrupt(format!("document {doc}: {e}")))?;
        hits.push(product);
    }
    let mut out = json!({
        "total": found.total,
        "offset": req.offset,
        "limit": req.limit.unwrap_or(DEFAULT_LIMIT),
        "hits": hits,
        "facets": found.facets.into_iter().collect::<serde_json::Map<String, Value>>(),
    });
    if let Some(text) = corrected {
        out["corrected"] = json!(text);
    }
    Ok(out)
}
