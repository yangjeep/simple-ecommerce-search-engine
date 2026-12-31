//! The index file, opened.
//!
//! ```text
//! body:    documents   table of JSON objects, ascending id (doc number = rank)
//!          ids         table of product ids, same order
//!          entry_doc   u32 × n_entries: the product of each variant entry
//!          per column  table of (f64 number, str label, bitmap of rows),
//!                      in value order; rows are doc numbers, or entry
//!                      numbers for a variant column
//! header:  str schema (JSON), u32 n_docs, u32 n_entries,
//!          sections of the three parts above,
//!          u32 n_columns × (str name, section)
//! trailer: u64 header offset, u64 header length, "SRVIDX01"
//! ```
//!
//! A table is `u64 n`, `u64 × (n + 1)` offsets, records (`bin`). Integers
//! are little-endian, a `str` is `u32 length + UTF-8`, a bitmap is the
//! portable roaring serialization.
//!
//! Opening reads the trailer and the header: memory then holds the schema
//! and one small record per column, whatever the size of the catalogue.
//! A document or id is read when a response needs it. A column is decoded
//! as a whole the first time a request ranges, facets or sorts on it, and
//! stays decoded; a keyword filter on a column not yet decoded is a binary
//! search with positioned reads.
//!
//! What is checked when: opening validates the header and that every
//! section lies inside the file. A table is validated when it is read
//! (offsets, value order, row numbers). Damage therefore fails the
//! requests that touch it with `Error::Corrupt` and never reads out of
//! bounds. [`Index::check_all`] reads everything once.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use roaring::RoaringBitmap;

use crate::bin::{bitmap, corrupt, read, Rd, Section, Table};
use crate::build::MAGIC;
use crate::schema::{FieldType, Schema};
use crate::source::Source;
use crate::{deadline, Error};

pub(crate) struct Value {
    pub label: String,
    pub num: f64,
    pub rows: RoaringBitmap,
}

/// The value numbers of every row (their rank in value order), ascending
/// within a row.
pub(crate) struct RowOrds {
    /// Start of each row's numbers in `ords`, plus the end of the last.
    first: Vec<u32>,
    ords: Vec<u32>,
}

impl RowOrds {
    fn new(values: &[Value], rows: u32) -> Self {
        let n = rows as usize;
        let mut first = vec![0u32; n + 1];
        for r in values.iter().flat_map(|v| &v.rows) {
            first[r as usize + 1] += 1;
        }
        for r in 0..n {
            first[r + 1] += first[r];
        }
        let mut next = first.clone();
        let mut ords = vec![0u32; first[n] as usize];
        for (ord, v) in values.iter().enumerate() {
            for r in &v.rows {
                let at = &mut next[r as usize];
                ords[*at as usize] = ord as u32;
                *at += 1;
            }
        }
        RowOrds { first, ords }
    }

    pub fn of(&self, row: u32) -> &[u32] {
        let r = row as usize;
        &self.ords[self.first[r] as usize..self.first[r + 1] as usize]
    }
}

pub(crate) struct Column {
    pub name: String,
    pub number: bool,
    pub variant: bool,
    /// Size of the row space: products, or entries for a variant column.
    rows: u32,
    table: Table,
    values: OnceLock<Result<Vec<Value>, Error>>,
    ords: OnceLock<RowOrds>,
}

fn decode_value(bytes: &[u8], rows: u32) -> Result<Value, Error> {
    let mut r = Rd::new(bytes);
    let num = f64::from_bits(r.u64()?);
    let label = r.str()?.to_string();
    Ok(Value {
        label,
        num,
        rows: bitmap(r.rest(), rows)?,
    })
}

impl Column {
    /// Every value in value order, decoded on first use.
    pub fn values(&self) -> Result<&[Value], Error> {
        self.values
            .get_or_init(|| {
                let mut out: Vec<Value> = Vec::new();
                // no deadline here: the outcome is kept, and must not be
                // the timeout of the request that happened to come first
                self.table.each(|_, bytes| {
                    let v = decode_value(bytes, self.rows)?;
                    let ordered = match out.last() {
                        None => true,
                        Some(p) if self.number => p.num < v.num,
                        Some(p) => p.label.as_bytes() < v.label.as_bytes(),
                    };
                    if !ordered || v.num.is_nan() {
                        return corrupt(format!("column {}: values out of order", self.name));
                    }
                    out.push(v);
                    Ok(())
                })?;
                Ok(out)
            })
            .as_deref()
            .map_err(Clone::clone)
    }

    pub fn ords(&self) -> Result<&RowOrds, Error> {
        let values = self.values()?;
        Ok(self.ords.get_or_init(|| RowOrds::new(values, self.rows)))
    }

    /// Rows with the keyword `label`.
    fn keyword(&self, label: &str) -> Result<RoaringBitmap, Error> {
        if let Some(values) = self.values.get() {
            let values = values.as_deref().map_err(Clone::clone)?;
            return Ok(values
                .binary_search_by(|v| v.label.as_bytes().cmp(label.as_bytes()))
                .map(|i| values[i].rows.clone())
                .unwrap_or_default());
        }
        let (mut lo, mut hi) = (0, self.table.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let v = decode_value(&self.table.get(mid)?, self.rows)?;
            match v.label.as_bytes().cmp(label.as_bytes()) {
                std::cmp::Ordering::Equal => return Ok(v.rows),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(RoaringBitmap::new())
    }

    /// Rows with a number in `lo..=hi`.
    pub fn range(&self, lo: f64, hi: f64) -> Result<RoaringBitmap, Error> {
        let values = self.values()?;
        let start = values.partition_point(|v| v.num < lo);
        let mut out = RoaringBitmap::new();
        for v in values[start..].iter().take_while(|v| v.num <= hi) {
            out |= &v.rows;
        }
        Ok(out)
    }

    /// Rows with any of `wanted`: exact keywords, or equal numbers.
    pub fn any_of(&self, wanted: &[String]) -> Result<RoaringBitmap, Error> {
        let mut out = RoaringBitmap::new();
        for w in wanted {
            deadline::check()?;
            if !self.number {
                out |= self.keyword(w)?;
            } else if let Ok(n) = w.trim().parse::<f64>() {
                out |= self.range(n, n)?;
            }
        }
        Ok(out)
    }
}

/// Which product each variant entry belongs to. Entries of a product are
/// consecutive and products ascend.
pub(crate) struct Entries {
    pub doc: Vec<u32>,
    /// First entry of each product, plus the end of the last.
    pub first: Vec<u32>,
}

pub struct Index {
    schema: Schema,
    n_docs: u32,
    n_entries: u32,
    src: Arc<dyn Source>,
    docs: Table,
    ids: Table,
    entry_doc: Section,
    entries: OnceLock<Result<Entries, Error>>,
    pub(crate) columns: Vec<Column>,
    by_name: HashMap<String, usize>,
}

impl Index {
    pub fn open(src: Arc<dyn Source>) -> Result<Self, Error> {
        let size = src.len();
        if size < 24 {
            return corrupt("too short");
        }
        let trailer = read(src.as_ref(), size - 24, 24)?;
        let mut r = Rd::new(&trailer);
        let (off, len) = (r.u64()?, r.u64()?);
        if r.rest() != MAGIC {
            return corrupt("wrong file type or format version");
        }
        if off.checked_add(len) != Some(size - 24) {
            return corrupt("header is not where the trailer says");
        }
        let header = read(src.as_ref(), off, len)?;
        let mut r = Rd::new(&header);
        let schema =
            Schema::from_json(r.str()?).or_else(|e| corrupt(format!("stored schema: {e}")))?;
        let (n_docs, n_entries) = (r.u32()?, r.u32()?);
        // every section lies in the body, before the header
        let section = |r: &mut Rd| -> Result<Section, Error> {
            let s = r.section()?;
            if s.off.checked_add(s.len).is_none_or(|end| end > off) {
                return corrupt("section outside the file");
            }
            Ok(s)
        };
        let docs = Table::open(src.clone(), section(&mut r)?)?;
        let ids = Table::open(src.clone(), section(&mut r)?)?;
        let entry_doc = section(&mut r)?;
        if docs.len() != u64::from(n_docs)
            || ids.len() != u64::from(n_docs)
            || entry_doc.len != 4 * u64::from(n_entries)
        {
            return corrupt("document, id and entry counts disagree");
        }
        let defs: Vec<_> = schema.fields.iter().filter(|f| f.is_column()).collect();
        if r.u32()? as usize != defs.len() {
            return corrupt("columns do not match the schema");
        }
        let mut columns = Vec::with_capacity(defs.len());
        let mut by_name = HashMap::new();
        for def in defs {
            if r.str()? != def.name {
                return corrupt("columns do not match the schema");
            }
            by_name.insert(def.name.clone(), columns.len());
            columns.push(Column {
                name: def.name.clone(),
                number: def.kind == FieldType::Number,
                variant: def.variant,
                rows: if def.variant { n_entries } else { n_docs },
                table: Table::open(src.clone(), section(&mut r)?)?,
                values: OnceLock::new(),
                ords: OnceLock::new(),
            });
        }
        if !r.rest().is_empty() {
            return corrupt("header has trailing bytes");
        }
        Ok(Index {
            schema,
            n_docs,
            n_entries,
            src,
            docs,
            ids,
            entry_doc,
            entries: OnceLock::new(),
            columns,
            by_name,
        })
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn n_docs(&self) -> u32 {
        self.n_docs
    }

    /// Every product.
    pub fn all(&self) -> RoaringBitmap {
        let mut b = RoaringBitmap::new();
        b.insert_range(0..self.n_docs);
        b
    }

    /// The stored JSON of one product.
    pub fn doc(&self, doc: u32) -> Result<Vec<u8>, Error> {
        self.docs.get(u64::from(doc))
    }

    /// The product with this id: a binary search with positioned reads.
    pub fn doc_of_id(&self, id: &str) -> Result<Option<u32>, Error> {
        let (mut lo, mut hi) = (0, self.ids.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.ids.get(mid)?.as_slice().cmp(id.as_bytes()) {
                std::cmp::Ordering::Equal => return Ok(Some(mid as u32)),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }

    /// The column of a field, or why a request cannot use that field.
    pub(crate) fn column(&self, field: &str) -> Result<usize, Error> {
        self.by_name.get(field).copied().ok_or_else(|| {
            Error::Invalid(match self.schema.field(field) {
                Some(_) => {
                    format!("field {field:?} is text: it has no values to filter, facet or sort")
                }
                None => format!("unknown field {field:?}"),
            })
        })
    }

    pub(crate) fn entries(&self) -> Result<&Entries, Error> {
        self.entries
            .get_or_init(|| {
                let bytes = read(self.src.as_ref(), self.entry_doc.off, self.entry_doc.len)?;
                let mut first = vec![0u32; self.n_docs as usize + 1];
                let mut doc = Vec::with_capacity(self.n_entries as usize);
                for c in bytes.as_chunks::<4>().0 {
                    let d = u32::from_le_bytes(*c);
                    if d >= self.n_docs || doc.last().is_some_and(|p| *p > d) {
                        return corrupt("entries are not grouped by product");
                    }
                    first[d as usize + 1] += 1;
                    doc.push(d);
                }
                for d in 0..self.n_docs as usize {
                    first[d + 1] += first[d];
                }
                Ok(Entries { doc, first })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Read and validate everything. Run by the builder before a version is
    /// published; the decoded columns stay in memory afterwards.
    pub fn check_all(&self) -> Result<(), Error> {
        let mut last: Option<Vec<u8>> = None;
        self.ids.each(|_, id| {
            if last.as_deref().is_some_and(|p| p >= id) {
                return corrupt("ids are not ascending");
            }
            last = Some(id.to_vec());
            Ok(())
        })?;
        self.docs.each(|i, doc| {
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(doc)
                .map(drop)
                .or_else(|e| corrupt(format!("document {i}: {e}")))
        })?;
        self.entries()?;
        for c in &self.columns {
            c.ords()?;
        }
        Ok(())
    }
}
