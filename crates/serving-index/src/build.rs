//! Building the index file from product documents.
//!
//! A product is one JSON object per line:
//!
//! ```json
//! {"id": "p1", "title": "Trail shoe", "brand": "Acme", "tags": ["new", "sale"],
//!  "variants": [{"color": "red", "size": "42", "price": 79.5},
//!               {"color": "blue", "size": "43", "price": 82}]}
//! ```
//!
//! `id` is a string or a number and must be unique. Product fields are read
//! from the object itself, variant fields from each element of `variants`;
//! a product without `variants` is its own single variant. Fields the
//! schema does not name are stored and returned, not indexed.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Write};

use roaring::RoaringBitmap;
use serde_json::{Map, Value};

use crate::bin::{put_section, put_str, Out, Section};
use crate::schema::{FieldDef, FieldType, Schema};
use crate::Error;

pub(crate) const MAGIC: &[u8; 8] = b"SRVIDX01";

fn invalid<T>(msg: String) -> Result<T, Error> {
    Err(Error::Invalid(msg))
}

/// The id of a product document.
fn id_of(doc: &Map<String, Value>) -> Option<String> {
    match doc.get("id")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The values of one field in one object: nothing, one, or an array.
fn values(v: Option<&Value>) -> &[Value] {
    match v {
        None | Some(Value::Null) => &[],
        Some(Value::Array(a)) => a,
        Some(one) => std::slice::from_ref(one),
    }
}

/// Values of one column, each with the rows that carry it.
enum Builder {
    Keyword(BTreeMap<String, RoaringBitmap>),
    /// Keyed by the bits of the number (`-0` stored as `0`).
    Number(HashMap<u64, RoaringBitmap>),
}

impl Builder {
    fn add(&mut self, v: &Value, row: u32) -> Result<(), String> {
        match self {
            Builder::Keyword(map) => {
                let label = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Null => return Ok(()),
                    _ => return Err("a keyword must be a string, number or boolean".into()),
                };
                if !label.is_empty() {
                    map.entry(label).or_default().insert(row);
                }
            }
            Builder::Number(map) => {
                let num = match v {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) if s.trim().is_empty() => return Ok(()),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    Value::Null => return Ok(()),
                    _ => None,
                };
                let Some(num) = num.filter(|n| n.is_finite()) else {
                    return Err(format!("{v} is not a number"));
                };
                map.entry((num + 0.0).to_bits()).or_default().insert(row);
            }
        }
        Ok(())
    }

    /// (label, number, rows) in value order: bytes for keywords, numeric
    /// otherwise. A number has no label.
    fn into_sorted(self) -> Vec<(String, f64, RoaringBitmap)> {
        match self {
            Builder::Keyword(map) => map.into_iter().map(|(l, rows)| (l, 0.0, rows)).collect(),
            Builder::Number(map) => {
                let mut out: Vec<_> = map
                    .into_iter()
                    .map(|(bits, rows)| (String::new(), f64::from_bits(bits), rows))
                    .collect();
                out.sort_by(|a, b| a.1.total_cmp(&b.1));
                out
            }
        }
    }
}

/// Read `products` (JSON lines) and write the index file to `out`. Returns
/// the number of products.
///
/// All product lines are held in memory while the index is built.
pub fn build(schema: &Schema, products: impl BufRead, out: impl Write) -> Result<u32, Error> {
    // (id, line) in ascending id order: the doc number of a product is its
    // rank, so ascending doc order is the id tie-break of every sort
    let mut lines: Vec<(String, String)> = Vec::new();
    for (n, line) in products.lines().enumerate() {
        let line = line.map_err(|e| Error::Invalid(format!("products line {}: {e}", n + 1)))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let doc: Map<String, Value> = serde_json::from_str(line)
            .map_err(|e| Error::Invalid(format!("products line {}: {e}", n + 1)))?;
        let Some(id) = id_of(&doc) else {
            return invalid(format!("products line {}: no id", n + 1));
        };
        lines.push((id, line.to_string()));
    }
    lines.sort();
    if let Some(pair) = lines.windows(2).find(|p| p[0].0 == p[1].0) {
        return invalid(format!("product id {:?} occurs twice", pair[0].0));
    }
    if lines.len() >= u32::MAX as usize {
        return invalid("too many products".into());
    }

    let columns: Vec<&FieldDef> = schema.fields.iter().filter(|f| f.is_column()).collect();
    let mut builders: Vec<Builder> = columns
        .iter()
        .map(|f| match f.kind {
            FieldType::Number => Builder::Number(HashMap::new()),
            _ => Builder::Keyword(BTreeMap::new()),
        })
        .collect();
    let has_variants = columns.iter().any(|f| f.variant);
    let mut entry_doc: Vec<u32> = Vec::new();
    for (doc, (id, line)) in lines.iter().enumerate() {
        let doc = doc as u32;
        let obj: Map<String, Value> =
            serde_json::from_str(line).map_err(|e| Error::Invalid(e.to_string()))?;
        let variants: Vec<&Map<String, Value>> = match obj.get("variants") {
            None | Some(Value::Null) => vec![&obj],
            Some(Value::Array(a)) if a.is_empty() => vec![&obj],
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| v.as_object())
                .collect::<Option<_>>()
                .ok_or_else(|| {
                    Error::Invalid(format!("product {id:?}: a variant is not an object"))
                })?,
            Some(_) => return invalid(format!("product {id:?}: variants is not an array")),
        };
        let first_entry = entry_doc.len();
        if has_variants {
            if entry_doc.len() + variants.len() >= u32::MAX as usize {
                return invalid("too many variants".into());
            }
            entry_doc.extend(std::iter::repeat_n(doc, variants.len()));
        }
        for (f, b) in columns.iter().zip(&mut builders) {
            let err =
                |e: String| Error::Invalid(format!("product {id:?}, field {:?}: {e}", f.name));
            if f.variant {
                for (i, variant) in variants.iter().enumerate() {
                    for v in values(variant.get(&f.name)) {
                        b.add(v, (first_entry + i) as u32).map_err(err)?;
                    }
                }
            } else {
                for v in values(obj.get(&f.name)) {
                    b.add(v, doc).map_err(err)?;
                }
            }
        }
    }

    let mut out = Out::new(out);
    let docs = out.table(lines.iter().map(|l| l.1.len()), |i, buf| {
        buf.extend_from_slice(lines[i].1.as_bytes())
    })?;
    let ids = out.table(lines.iter().map(|l| l.0.len()), |i, buf| {
        buf.extend_from_slice(lines[i].0.as_bytes())
    })?;
    let n_docs = lines.len() as u32;
    drop(lines);
    let entries = Section {
        off: out.n,
        len: 4 * entry_doc.len() as u64,
    };
    for chunk in entry_doc.chunks(1 << 16) {
        let bytes: Vec<u8> = chunk.iter().flat_map(|d| d.to_le_bytes()).collect();
        out.put(&bytes)?;
    }
    let mut header = Vec::new();
    let schema_json = serde_json::to_string(schema).map_err(|e| Error::Invalid(e.to_string()))?;
    put_str(&mut header, &schema_json);
    header.extend_from_slice(&n_docs.to_le_bytes());
    header.extend_from_slice(&(entry_doc.len() as u32).to_le_bytes());
    put_section(&mut header, docs);
    put_section(&mut header, ids);
    put_section(&mut header, entries);
    header.extend_from_slice(&(columns.len() as u32).to_le_bytes());
    for (f, b) in columns.iter().zip(builders) {
        let vals = b.into_sorted();
        // record: f64 number, str label, bitmap of rows
        let sec = out.table(
            vals.iter()
                .map(|(l, _, rows)| 12 + l.len() + rows.serialized_size()),
            |i, buf| {
                let (label, num, rows) = &vals[i];
                buf.extend_from_slice(&num.to_bits().to_le_bytes());
                put_str(buf, label);
                rows.serialize_into(&mut *buf).expect("writing to memory");
            },
        )?;
        put_str(&mut header, &f.name);
        put_section(&mut header, sec);
    }
    let header_off = out.n;
    out.put(&header)?;
    out.put(&header_off.to_le_bytes())?;
    out.put(&(header.len() as u64).to_le_bytes())?;
    out.put(MAGIC)?;
    out.flush()?;
    Ok(n_docs)
}
