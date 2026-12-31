//! The index on a small invented catalogue: semantics, and damage.

use std::sync::Arc;

use roaring::RoaringBitmap;
use serving_index::{build, Cond, Error, Filter, Index, Schema, Source};

const SCHEMA: &str = r#"{"fields":[
    {"name":"title","type":"text"},
    {"name":"brand","type":"keyword","searchable":true},
    {"name":"tags","type":"keyword"},
    {"name":"rating","type":"number"},
    {"name":"color","type":"keyword","variant":true},
    {"name":"size","type":"keyword","variant":true},
    {"name":"price","type":"number","variant":true}]}"#;

// ids are given out of order on purpose
const PRODUCTS: &str = r#"
{"id":"p3","title":"Trail shoe","brand":"Acme","tags":["new","sale"],"rating":4.5,
 "variants":[{"color":"red","size":"S","price":50},{"color":"blue","size":"M","price":60}]}
{"id":"p1","title":"Road shoe","brand":"Acme","rating":"3","variants":[{"color":"red","size":"M","price":40},{"color":"blue","size":"S","price":"45.5"}]}
{"id":"p2","title":"Sandal","brand":"Bolt","tags":"sale","color":"red","size":"M","price":20}
{"id":"p4","title":"Sock","brand":"bolt","note":"not in the schema","variants":[]}
"#;

fn bytes() -> Vec<u8> {
    let schema = Schema::from_json(SCHEMA).unwrap();
    let mut out = Vec::new();
    // each product on one line
    let lines = PRODUCTS.replace(",\n ", ",");
    assert_eq!(build(&schema, lines.as_bytes(), &mut out).unwrap(), 4);
    out
}

fn open(bytes: Vec<u8>) -> Result<Index, Error> {
    let src: Arc<dyn Source> = Arc::new(bytes);
    Index::open(src)
}

fn any(field: &str, values: &[&str]) -> Filter {
    Filter {
        field: field.into(),
        cond: Cond::AnyOf(values.iter().map(|v| v.to_string()).collect()),
    }
}

fn range(field: &str, min: Option<f64>, max: Option<f64>) -> Filter {
    Filter {
        field: field.into(),
        cond: Cond::Range { min, max },
    }
}

fn docs(ix: &Index, filters: &[Filter]) -> Vec<u32> {
    ix.select(ix.all(), filters)
        .unwrap()
        .docs()
        .unwrap()
        .iter()
        .collect()
}

fn facet(ix: &Index, filters: &[Filter], field: &str) -> Vec<(String, u64)> {
    ix.select(ix.all(), filters)
        .unwrap()
        .facet(field)
        .unwrap()
        .into_iter()
        .map(|f| {
            (
                if f.label.is_empty() {
                    f.num.to_string()
                } else {
                    f.label
                },
                f.count,
            )
        })
        .collect()
}

fn counts(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
    pairs.iter().map(|(l, c)| (l.to_string(), *c)).collect()
}

#[test]
fn documents_are_ordered_by_id_and_stored_as_given() {
    let ix = open(bytes()).unwrap();
    assert_eq!(ix.n_docs(), 4);
    for (doc, id) in ["p1", "p2", "p3", "p4"].iter().enumerate() {
        assert_eq!(ix.doc_of_id(id).unwrap(), Some(doc as u32));
        let stored: serde_json::Value =
            serde_json::from_slice(&ix.doc(doc as u32).unwrap()).unwrap();
        assert_eq!(stored["id"], *id);
    }
    assert_eq!(ix.doc_of_id("p0").unwrap(), None);
    assert_eq!(ix.doc_of_id("p9").unwrap(), None);
    let stored: serde_json::Value = serde_json::from_slice(&ix.doc(3).unwrap()).unwrap();
    assert_eq!(stored["note"], "not in the schema");
    ix.check_all().unwrap();
}

#[test]
fn filters_match_exact_keywords_numbers_and_ranges() {
    let ix = open(bytes()).unwrap();
    assert_eq!(docs(&ix, &[any("brand", &["Acme"])]), [0, 2]);
    // exact: "bolt" and "Bolt" are two values
    assert_eq!(docs(&ix, &[any("brand", &["Bolt"])]), [1]);
    assert_eq!(
        docs(&ix, &[any("brand", &["Bolt", "bolt", "none"])]),
        [1, 3]
    );
    assert_eq!(docs(&ix, &[any("tags", &["sale"])]), [1, 2]);
    // a number given as text in the catalogue is the same number
    assert_eq!(docs(&ix, &[any("rating", &["3"])]), [0]);
    assert_eq!(docs(&ix, &[any("rating", &["3.0", "x"])]), [0]);
    assert_eq!(docs(&ix, &[range("rating", Some(3.0), Some(4.5))]), [0, 2]);
    assert_eq!(docs(&ix, &[range("rating", Some(3.5), None)]), [2]);
    assert_eq!(docs(&ix, &[range("price", None, Some(40.0))]), [0, 1]);
    assert_eq!(docs(&ix, &[range("price", Some(45.5), Some(45.5))]), [0]);
    // several filters must all hold
    assert_eq!(
        docs(&ix, &[any("brand", &["Acme"]), any("tags", &["sale"])]),
        [2]
    );
    assert!(docs(&ix, &[any("brand", &["Acme"]), any("brand", &["Bolt"])]).is_empty());
}

/// Conditions on two attributes of a variant never match across two
/// variants of one product.
#[test]
fn variant_conditions_hold_for_one_variant() {
    let ix = open(bytes()).unwrap();
    // p1 has red/M and blue/S, p3 has red/S and blue/M, p2 is its own variant red/M
    assert_eq!(docs(&ix, &[any("color", &["red"])]), [0, 1, 2]);
    assert_eq!(docs(&ix, &[any("size", &["M"])]), [0, 1, 2]);
    assert_eq!(
        docs(&ix, &[any("color", &["red"]), any("size", &["M"])]),
        [0, 1]
    );
    assert_eq!(
        docs(&ix, &[any("color", &["blue"]), any("size", &["M"])]),
        [2]
    );
    assert_eq!(
        docs(&ix, &[any("color", &["blue"]), any("size", &["S"])]),
        [0]
    );
    // p3 has a red variant and a variant at 60, but no red variant at 60
    assert_eq!(
        docs(
            &ix,
            &[any("color", &["red"]), range("price", Some(55.0), None)]
        ),
        [] as [u32; 0]
    );
    assert_eq!(
        docs(
            &ix,
            &[any("color", &["blue"]), range("price", Some(55.0), None)]
        ),
        [2]
    );
    // three conditions, one variant
    let f = [
        any("color", &["red"]),
        any("size", &["S"]),
        range("price", Some(50.0), Some(50.0)),
    ];
    assert_eq!(docs(&ix, &f), [2]);
    let f = [
        any("color", &["red"]),
        any("size", &["S"]),
        range("price", Some(60.0), Some(60.0)),
    ];
    assert!(docs(&ix, &f).is_empty());
    // a product condition combines with the variant that matched
    assert_eq!(
        docs(
            &ix,
            &[
                any("brand", &["Acme"]),
                any("color", &["red"]),
                any("size", &["M"])
            ]
        ),
        [0]
    );
}

#[test]
fn facets_leave_out_their_own_filter_and_count_products() {
    let ix = open(bytes()).unwrap();
    assert_eq!(
        facet(&ix, &[], "brand"),
        counts(&[("Acme", 2), ("Bolt", 1), ("bolt", 1)])
    );
    assert_eq!(facet(&ix, &[], "tags"), counts(&[("new", 1), ("sale", 2)]));
    assert_eq!(facet(&ix, &[], "rating"), counts(&[("3", 1), ("4.5", 1)]));
    // two red variants in different products count twice, never per variant
    assert_eq!(facet(&ix, &[], "color"), counts(&[("blue", 2), ("red", 3)]));
    // disjunctive: the brand filter does not narrow the brand facet
    let f = [any("brand", &["Acme"]), any("tags", &["sale"])];
    assert_eq!(facet(&ix, &f, "brand"), counts(&[("Acme", 1), ("Bolt", 1)]));
    assert_eq!(facet(&ix, &f, "tags"), counts(&[("new", 1), ("sale", 1)]));
    // a variant facet counts the variants that pass the other variant filters
    let f = [any("size", &["M"])];
    assert_eq!(facet(&ix, &f, "color"), counts(&[("blue", 1), ("red", 2)]));
    assert_eq!(facet(&ix, &f, "size"), counts(&[("M", 3), ("S", 2)]));
    let f = [any("size", &["M"]), any("color", &["red"])];
    assert_eq!(facet(&ix, &f, "color"), counts(&[("blue", 1), ("red", 2)]));
    assert_eq!(facet(&ix, &f, "size"), counts(&[("M", 2), ("S", 1)]));
    assert_eq!(facet(&ix, &f, "price"), counts(&[("20", 1), ("40", 1)]));
    // a product facet sees only products with a variant that passes
    assert_eq!(facet(&ix, &f, "brand"), counts(&[("Acme", 1), ("Bolt", 1)]));
}

#[test]
fn sorting_breaks_ties_by_id_and_puts_missing_values_last() {
    let ix = open(bytes()).unwrap();
    let sel = ix.select(ix.all(), &[]).unwrap();
    let all = ix.all();
    assert_eq!(
        sel.sorted(&all, "brand", false, 0, 10).unwrap(),
        [0, 2, 1, 3]
    );
    assert_eq!(
        sel.sorted(&all, "brand", true, 0, 10).unwrap(),
        [3, 1, 0, 2]
    );
    assert_eq!(
        sel.sorted(&all, "rating", false, 0, 10).unwrap(),
        [0, 2, 1, 3]
    );
    assert_eq!(
        sel.sorted(&all, "rating", true, 0, 10).unwrap(),
        [2, 0, 1, 3]
    );
    // cheapest variant ascending, dearest descending
    assert_eq!(
        sel.sorted(&all, "price", false, 0, 10).unwrap(),
        [1, 0, 2, 3]
    );
    assert_eq!(
        sel.sorted(&all, "price", true, 0, 10).unwrap(),
        [2, 0, 1, 3]
    );
    assert_eq!(sel.sorted(&all, "price", false, 1, 2).unwrap(), [0, 2]);
    assert!(sel.sorted(&all, "price", false, 4, 2).unwrap().is_empty());
    // only the variants that pass the variant filters give the price
    let sel = ix.select(ix.all(), &[any("color", &["blue"])]).unwrap();
    let hits = sel.docs().unwrap();
    assert_eq!(sel.sorted(&hits, "price", false, 0, 10).unwrap(), [0, 2]);
    let sel = ix.select(ix.all(), &[any("color", &["red"])]).unwrap();
    let hits = sel.docs().unwrap();
    assert_eq!(sel.sorted(&hits, "price", true, 0, 10).unwrap(), [2, 0, 1]);
}

#[test]
fn the_base_set_limits_everything() {
    let ix = open(bytes()).unwrap();
    let base: RoaringBitmap = [1u32, 2].into_iter().collect();
    let sel = ix.select(base, &[any("color", &["red"])]).unwrap();
    assert_eq!(sel.docs().unwrap().iter().collect::<Vec<_>>(), [1, 2]);
    let brands: Vec<_> = sel
        .facet("brand")
        .unwrap()
        .into_iter()
        .map(|f| (f.label, f.count))
        .collect();
    assert_eq!(brands, counts(&[("Acme", 1), ("Bolt", 1)]));
}

#[test]
fn wrong_requests_and_wrong_products_are_refused() {
    let ix = open(bytes()).unwrap();
    for f in [
        any("nope", &["x"]),
        any("title", &["x"]),
        range("brand", None, None),
    ] {
        assert!(matches!(ix.select(ix.all(), &[f]), Err(Error::Invalid(_))));
    }
    let sel = ix.select(ix.all(), &[]).unwrap();
    assert!(matches!(sel.facet("title"), Err(Error::Invalid(_))));
    assert!(matches!(
        sel.sorted(&ix.all(), "nope", false, 0, 1),
        Err(Error::Invalid(_))
    ));

    let schema = Schema::from_json(SCHEMA).unwrap();
    for bad in [
        r#"{"title":"no id"}"#,
        r#"{"id":"a"}
{"id":"a"}"#,
        r#"{"id":"a","rating":"high"}"#,
        r#"{"id":"a","brand":{"name":"x"}}"#,
        r#"{"id":"a","variants":[1]}"#,
        r#"{"id":"a","variants":{}}"#,
        r#"[1]"#,
    ] {
        let got = build(&schema, bad.as_bytes(), Vec::new());
        assert!(matches!(got, Err(Error::Invalid(_))), "{bad}");
    }
}

/// Everything the index can be asked, as one comparable text.
fn answers(ix: &Index) -> Result<String, Error> {
    ix.check_all()?;
    let mut out = String::new();
    for d in 0..ix.n_docs() {
        out.push_str(&String::from_utf8_lossy(&ix.doc(d)?));
    }
    let filters = [any("color", &["red"]), range("price", Some(30.0), None)];
    let sel = ix.select(ix.all(), &filters)?;
    out.push_str(&format!("{:?}", sel.docs()?));
    for field in ["brand", "tags", "rating", "color", "size", "price"] {
        out.push_str(&format!("{:?}", sel.facet(field)?));
        out.push_str(&format!(
            "{:?}",
            sel.sorted(&ix.all(), field, false, 0, 10)?
        ));
    }
    Ok(out)
}

/// A truncated file is refused at open or by the first read that needs the
/// missing part.
#[test]
fn truncated_files_are_refused() {
    let good = bytes();
    answers(&open(good.clone()).unwrap()).unwrap();
    for cut in 0..good.len() {
        let got = open(good[..cut].to_vec()).and_then(|ix| answers(&ix));
        assert!(matches!(got, Err(Error::Corrupt(_))), "cut at {cut}");
    }
}

/// A flipped bit is refused where it breaks the structure and never
/// panics. Where it only changes stored text or a value the index cannot
/// know: it does not checksum itself, the artifact around it does.
#[test]
fn flipped_bits_never_panic() {
    let good = bytes();
    let mut refused = 0;
    for at in 0..good.len() {
        for bit in [0x01u8, 0x80] {
            let mut bad = good.clone();
            bad[at] ^= bit;
            match open(bad).and_then(|ix| answers(&ix)) {
                Err(Error::Corrupt(_)) => refused += 1,
                Err(e) => panic!("byte {at}: {e}"),
                Ok(_) => {}
            }
        }
    }
    assert!(refused > 0);
}
