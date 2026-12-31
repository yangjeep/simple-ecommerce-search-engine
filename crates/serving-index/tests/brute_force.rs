//! Filters, ranges, facets and sorting compared with a direct evaluation
//! over the product documents, on a generated catalogue.

use std::collections::BTreeMap;
use std::sync::Arc;

use roaring::RoaringBitmap;
use serde_json::{json, Value};
use serving_index::{build, Cond, Filter, Index, Schema, Source};

const SCHEMA: &str = r#"{"fields":[
    {"name":"brand","type":"keyword"},
    {"name":"tags","type":"keyword"},
    {"name":"rating","type":"number"},
    {"name":"color","type":"keyword","variant":true},
    {"name":"size","type":"keyword","variant":true},
    {"name":"price","type":"number","variant":true}]}"#;

const VARIANT_FIELDS: [&str; 3] = ["color", "size", "price"];
const FIELDS: [&str; 6] = ["brand", "tags", "rating", "color", "size", "price"];

/// xorshift64: the catalogue and the requests are the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len() as u64) as usize]
    }
}

const BRANDS: [&str; 6] = ["Acme", "Bolt", "Cedar", "Dune", "Elm", "acme"];
const TAGS: [&str; 5] = ["new", "sale", "eco", "gift", "bulk"];
const COLORS: [&str; 4] = ["red", "blue", "green", "black"];
const SIZES: [&str; 3] = ["S", "M", "L"];

fn variant(rng: &mut Rng) -> Value {
    let mut v = serde_json::Map::new();
    if rng.below(8) != 0 {
        v.insert("color".into(), json!(rng.pick(&COLORS)));
    }
    if rng.below(8) != 0 {
        v.insert("size".into(), json!(rng.pick(&SIZES)));
    }
    match rng.below(10) {
        0 => {}
        1 => {
            v.insert(
                "price".into(),
                json!([10 + rng.below(8) * 5, 10 + rng.below(8) * 5]),
            );
        }
        _ => {
            v.insert("price".into(), json!(10.0 + rng.below(16) as f64 * 2.5));
        }
    }
    Value::Object(v)
}

fn catalogue(rng: &mut Rng, n: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for i in 0..n {
        // ids whose byte order is not their numeric order
        let mut p = serde_json::Map::new();
        p.insert("id".into(), json!(format!("sku-{}", i * 7 % n)));
        if rng.below(6) != 0 {
            p.insert("brand".into(), json!(rng.pick(&BRANDS)));
        }
        let tags: Vec<&str> = (0..rng.below(4)).map(|_| rng.pick(&TAGS)).collect();
        if !tags.is_empty() {
            p.insert("tags".into(), json!(tags));
        }
        if rng.below(5) != 0 {
            p.insert("rating".into(), json!(1.0 + rng.below(9) as f64 * 0.5));
        }
        match rng.below(5) {
            // its own single variant
            0 => {
                if let Value::Object(v) = variant(rng) {
                    p.extend(v);
                }
            }
            k => {
                let vs: Vec<Value> = (0..k).map(|_| variant(rng)).collect();
                p.insert("variants".into(), json!(vs));
            }
        }
        out.push(Value::Object(p));
    }
    out
}

/// A value as the index orders it.
#[derive(Debug, Clone, PartialEq, PartialOrd)]
enum Key {
    Num(f64),
    Text(String),
}

fn keys(obj: &Value, field: &str) -> Vec<Key> {
    let numeric = matches!(field, "rating" | "price");
    let one = |v: &Value| match v {
        Value::Number(n) if numeric => Key::Num(n.as_f64().unwrap()),
        Value::String(s) => Key::Text(s.clone()),
        other => panic!("unexpected value {other}"),
    };
    match &obj[field] {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().map(one).collect(),
        v => vec![one(v)],
    }
}

fn variants(p: &Value) -> Vec<&Value> {
    match &p["variants"] {
        Value::Array(a) => a.iter().collect(),
        _ => vec![p],
    }
}

fn holds(obj: &Value, f: &Filter) -> bool {
    let have = keys(obj, &f.field);
    match &f.cond {
        Cond::AnyOf(wanted) => have.iter().any(|k| match k {
            Key::Text(s) => wanted.contains(s),
            Key::Num(n) => wanted.iter().any(|w| w.parse::<f64>() == Ok(*n)),
        }),
        Cond::Range { min, max } => have.iter().any(|k| match k {
            Key::Num(n) => min.is_none_or(|m| *n >= m) && max.is_none_or(|m| *n <= m),
            Key::Text(_) => false,
        }),
    }
}

fn is_variant(field: &str) -> bool {
    VARIANT_FIELDS.contains(&field)
}

/// The variants of `p` that pass every variant filter, if `p` passes the
/// product filters and one such variant exists.
fn passing<'a>(p: &'a Value, filters: &[&Filter]) -> Option<Vec<&'a Value>> {
    if !filters
        .iter()
        .filter(|f| !is_variant(&f.field))
        .all(|f| holds(p, f))
    {
        return None;
    }
    let vs: Vec<&Value> = variants(p)
        .into_iter()
        .filter(|v| {
            filters
                .iter()
                .filter(|f| is_variant(&f.field))
                .all(|f| holds(v, f))
        })
        .collect();
    (!vs.is_empty()).then_some(vs)
}

fn keys_of(p: &Value, vs: &[&Value], field: &str) -> Vec<Key> {
    if is_variant(field) {
        vs.iter().flat_map(|v| keys(v, field)).collect()
    } else {
        keys(p, field)
    }
}

fn random_filter(rng: &mut Rng) -> Filter {
    let any = |rng: &mut Rng, field: &str, of: &[&str]| Filter {
        field: field.into(),
        cond: Cond::AnyOf(
            (0..1 + rng.below(2))
                .map(|_| rng.pick(of).to_string())
                .collect(),
        ),
    };
    let range = |rng: &mut Rng, field: &str, lo: f64, span: u64| {
        let min = (rng.below(3) != 0).then(|| lo + rng.below(span) as f64);
        let max = (rng.below(3) != 0).then(|| min.unwrap_or(lo) + rng.below(span) as f64);
        Filter {
            field: field.into(),
            cond: Cond::Range { min, max },
        }
    };
    match rng.below(8) {
        0 => any(rng, "brand", &BRANDS),
        1 => any(rng, "tags", &TAGS),
        2 => range(rng, "rating", 1.0, 5),
        3 => any(rng, "color", &COLORS),
        4 => any(rng, "size", &SIZES),
        5 => range(rng, "price", 10.0, 40),
        6 => any(rng, "price", &["10", "12.5", "20.0", "45"]),
        _ => any(rng, "rating", &["3", "4.5"]),
    }
}

#[test]
fn index_answers_equal_direct_evaluation() {
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let mut products = catalogue(&mut rng, 400);
    let jsonl: String = products.iter().map(|p| format!("{p}\n")).collect();
    let schema = Schema::from_json(SCHEMA).unwrap();
    let mut bytes = Vec::new();
    assert_eq!(build(&schema, jsonl.as_bytes(), &mut bytes).unwrap(), 400);
    let src: Arc<dyn Source> = Arc::new(bytes);
    let ix = Index::open(src).unwrap();
    // doc numbers are ranks in id order
    products.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));

    let mut nonempty = 0;
    for round in 0..300 {
        let filters: Vec<Filter> = (0..rng.below(4)).map(|_| random_filter(&mut rng)).collect();
        let base: Vec<bool> = (0..products.len())
            .map(|_| round % 3 != 0 || rng.below(3) != 0)
            .collect();
        let base_set: RoaringBitmap = (0..products.len() as u32)
            .filter(|d| base[*d as usize])
            .collect();
        let sel = ix.select(base_set, &filters).unwrap();
        let all: Vec<&Filter> = filters.iter().collect();

        // hits
        let want: Vec<(u32, Vec<&Value>)> = products
            .iter()
            .enumerate()
            .filter(|(d, _)| base[*d])
            .filter_map(|(d, p)| Some((d as u32, passing(p, &all)?)))
            .collect();
        let hits = sel.docs().unwrap();
        let want_docs: Vec<u32> = want.iter().map(|w| w.0).collect();
        assert_eq!(
            hits.iter().collect::<Vec<_>>(),
            want_docs,
            "round {round}: {filters:?}"
        );
        nonempty += usize::from(!want.is_empty());

        // disjunctive facets
        for field in FIELDS {
            let others: Vec<&Filter> = filters.iter().filter(|f| f.field != field).collect();
            let mut counts: BTreeMap<String, u64> = BTreeMap::new();
            for (d, p) in products.iter().enumerate() {
                let Some(vs) = passing(p, &others).filter(|_| base[d]) else {
                    continue;
                };
                let mut seen = keys_of(p, &vs, field);
                seen.sort_by(|a, b| a.partial_cmp(b).unwrap());
                seen.dedup();
                for k in seen {
                    *counts.entry(format!("{k:?}")).or_default() += 1;
                }
            }
            let got: BTreeMap<String, u64> = sel
                .facet(field)
                .unwrap()
                .into_iter()
                .map(|f| {
                    let key = if f.label.is_empty() {
                        Key::Num(f.num)
                    } else {
                        Key::Text(f.label)
                    };
                    (format!("{key:?}"), f.count)
                })
                .collect();
            assert_eq!(got, counts, "round {round}: facet {field} with {filters:?}");
            // value order: ascending
            let listed = sel.facet(field).unwrap();
            assert!(listed
                .windows(2)
                .all(|w| (w[0].num, &w[0].label) < (w[1].num, &w[1].label)));
        }

        // sorting, with paging
        for field in FIELDS {
            for descending in [false, true] {
                let mut keyed: Vec<(Option<Key>, u32)> = want
                    .iter()
                    .map(|(d, vs)| {
                        let ks = keys_of(&products[*d as usize], vs, field);
                        let cmp = |a: &Key, b: &Key| a.partial_cmp(b).unwrap();
                        let best = if descending {
                            ks.into_iter().max_by(cmp)
                        } else {
                            ks.into_iter().min_by(cmp)
                        };
                        (best, *d)
                    })
                    .collect();
                keyed.sort_by(|a, b| {
                    let by_key = match (&a.0, &b.0) {
                        (Some(x), Some(y)) if descending => y.partial_cmp(x).unwrap(),
                        (Some(x), Some(y)) => x.partial_cmp(y).unwrap(),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => std::cmp::Ordering::Equal,
                    };
                    by_key.then(a.1.cmp(&b.1))
                });
                let order: Vec<u32> = keyed.iter().map(|k| k.1).collect();
                let (offset, limit) = (rng.below(12) as usize, 1 + rng.below(30) as usize);
                let page: Vec<u32> = order.iter().copied().skip(offset).take(limit).collect();
                let got = sel.sorted(&hits, field, descending, offset, limit).unwrap();
                assert_eq!(
                    got, page,
                    "round {round}: sort {field} desc={descending} with {filters:?}"
                );
                assert_eq!(
                    sel.sorted(&hits, field, descending, 0, usize::MAX).unwrap(),
                    order
                );
            }
        }
    }
    assert!(nonempty > 100, "only {nonempty} requests had hits");
}
