//! Filters, disjunctive facets and sorting over an [`Index`].
//!
//! A request has a base set of products (all of them, or the matches of a
//! text search) and a list of filters, which must all hold. Filters on
//! product fields select products. Filters on variant fields select
//! variant entries and are intersected as entries before they are mapped
//! to products: two conditions are never satisfied by two different
//! variants of one product.
//!
//! A facet is disjunctive: it is counted over the products that pass every
//! filter except those on the facet's own field, so the values a shopper
//! could switch to stay visible. A facet on a variant field counts each
//! product once per value, over the entries that pass the other variant
//! filters.

use roaring::RoaringBitmap;

use crate::index::{Column, Index};
use crate::{deadline, Error};

/// What a filter asks of one field.
#[derive(Debug, Clone, PartialEq)]
pub enum Cond {
    /// The field has one of these values (exact keyword, equal number).
    AnyOf(Vec<String>),
    /// The field has a number in `min..=max`; an absent bound is open.
    Range { min: Option<f64>, max: Option<f64> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Filter {
    pub field: String,
    pub cond: Cond,
}

/// One facet value and the number of products that have it.
#[derive(Debug, Clone, PartialEq)]
pub struct FacetCount {
    /// The keyword; empty for a number field.
    pub label: String,
    /// The number; 0 for a keyword field.
    pub num: f64,
    pub count: u64,
}

/// A base set and filters, resolved to rows.
pub struct Selection<'a> {
    index: &'a Index,
    base: RoaringBitmap,
    /// (column, rows that pass) per filter.
    filters: Vec<(usize, RoaringBitmap)>,
}

impl Index {
    /// Resolve `filters` against the columns. `base` are the products
    /// considered at all.
    pub fn select(&self, base: RoaringBitmap, filters: &[Filter]) -> Result<Selection<'_>, Error> {
        let mut resolved = Vec::with_capacity(filters.len());
        for f in filters {
            let c = self.column(&f.field)?;
            let col = &self.columns[c];
            let rows = match &f.cond {
                Cond::AnyOf(values) => col.any_of(values)?,
                Cond::Range { min, max } => {
                    if !col.number {
                        return Err(Error::Invalid(format!(
                            "field {:?} is not a number: it has no ranges",
                            f.field
                        )));
                    }
                    col.range(
                        min.unwrap_or(f64::NEG_INFINITY),
                        max.unwrap_or(f64::INFINITY),
                    )?
                }
            };
            resolved.push((c, rows));
        }
        Ok(Selection {
            index: self,
            base,
            filters: resolved,
        })
    }
}

impl Selection<'_> {
    /// The products that pass the product filters, and the entries that
    /// pass the variant filters (`None`: there is no variant filter), both
    /// without the filters on column `skip`.
    fn parts(&self, skip: Option<usize>) -> (RoaringBitmap, Option<RoaringBitmap>) {
        let mut docs = self.base.clone();
        let mut entries: Option<RoaringBitmap> = None;
        for (c, rows) in &self.filters {
            if Some(*c) == skip {
                continue;
            }
            if self.index.columns[*c].variant {
                match &mut entries {
                    Some(e) => *e &= rows,
                    None => entries = Some(rows.clone()),
                }
            } else {
                docs &= rows;
            }
        }
        (docs, entries)
    }

    /// `docs` that own at least one of `entries`.
    fn with_entry(
        &self,
        docs: RoaringBitmap,
        entries: &RoaringBitmap,
    ) -> Result<RoaringBitmap, Error> {
        let entry_doc = &self.index.entries()?.doc;
        let mut owners = RoaringBitmap::new();
        for (i, e) in entries.iter().enumerate() {
            deadline::check_every(i as u64)?;
            // entries ascend with their products
            owners.insert(entry_doc[e as usize]);
        }
        Ok(docs & owners)
    }

    /// The products that pass every filter.
    pub fn docs(&self) -> Result<RoaringBitmap, Error> {
        match self.parts(None) {
            (docs, None) => Ok(docs),
            (docs, Some(entries)) => self.with_entry(docs, &entries),
        }
    }

    /// Product counts per value of `field`, in value order, without the
    /// filters on `field` itself. One pass over the candidate products.
    pub fn facet(&self, field: &str) -> Result<Vec<FacetCount>, Error> {
        let c = self.index.column(field)?;
        let col = &self.index.columns[c];
        let ords = col.ords()?;
        let values = col.values()?;
        let mut counts = vec![0u64; values.len()];
        let (docs, entries) = self.parts(Some(c));
        if col.variant {
            let first = &self.index.entries()?.first;
            // the product counted last per value: once per product
            let mut last = vec![u32::MAX; values.len()];
            for (i, d) in docs.iter().enumerate() {
                deadline::check_every(i as u64)?;
                for e in first[d as usize]..first[d as usize + 1] {
                    if entries.as_ref().is_some_and(|set| !set.contains(e)) {
                        continue;
                    }
                    for v in ords.of(e) {
                        if last[*v as usize] != d {
                            last[*v as usize] = d;
                            counts[*v as usize] += 1;
                        }
                    }
                }
            }
        } else {
            let docs = match entries {
                Some(entries) => self.with_entry(docs, &entries)?,
                None => docs,
            };
            for (i, d) in docs.iter().enumerate() {
                deadline::check_every(i as u64)?;
                for v in ords.of(d) {
                    counts[*v as usize] += 1;
                }
            }
        }
        Ok(values
            .iter()
            .zip(counts)
            .filter(|(_, count)| *count > 0)
            .map(|(v, count)| FacetCount {
                label: v.label.clone(),
                num: v.num,
                count,
            })
            .collect())
    }

    /// `docs[offset..offset + limit]` in the order of `field`: ascending by
    /// a product's smallest value, or descending by its largest; products
    /// without a value last; equal products by ascending id. For a variant
    /// field only the variants that pass the variant filters count.
    pub fn sorted(
        &self,
        docs: &RoaringBitmap,
        field: &str,
        descending: bool,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u32>, Error> {
        let col: &Column = &self.index.columns[self.index.column(field)?];
        let ords = col.ords()?;
        // smaller key first; a product without a value has the largest
        let key = |ord: u32| if descending { u32::MAX - 1 - ord } else { ord };
        let pick = |row: &[u32]| (if descending { row.last() } else { row.first() }).copied();
        let mut keyed: Vec<(u32, u32)> = Vec::with_capacity(docs.len() as usize);
        if col.variant {
            let first = &self.index.entries()?.first;
            let (_, entries) = self.parts(None);
            for (i, d) in docs.iter().enumerate() {
                deadline::check_every(i as u64)?;
                let best = (first[d as usize]..first[d as usize + 1])
                    .filter(|e| entries.as_ref().is_none_or(|set| set.contains(*e)))
                    .filter_map(|e| pick(ords.of(e)))
                    .map(key)
                    .min();
                keyed.push((best.unwrap_or(u32::MAX), d));
            }
        } else {
            for (i, d) in docs.iter().enumerate() {
                deadline::check_every(i as u64)?;
                keyed.push((pick(ords.of(d)).map_or(u32::MAX, key), d));
            }
        }
        let end = offset.saturating_add(limit).min(keyed.len());
        if offset >= end {
            return Ok(Vec::new());
        }
        if end < keyed.len() {
            keyed.select_nth_unstable(end - 1);
            keyed.truncate(end);
        }
        keyed.sort_unstable();
        Ok(keyed[offset..].iter().map(|k| k.1).collect())
    }
}
