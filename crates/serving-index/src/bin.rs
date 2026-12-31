//! Little-endian binary encoding of the index file.
//!
//! The file is untrusted input: nothing here indexes without a bounds check
//! or allocates from a length it has not compared with the bytes that
//! exist, and anything short, long or malformed is an `Err`.

use std::io::Write;
use std::sync::Arc;

use roaring::RoaringBitmap;

use crate::source::Source;
use crate::Error;

pub(crate) fn corrupt<T>(msg: impl std::fmt::Display) -> Result<T, Error> {
    Err(Error::Corrupt(msg.to_string()))
}

/// A byte range of the file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Section {
    pub off: u64,
    pub len: u64,
}

pub(crate) fn read(src: &dyn Source, off: u64, len: u64) -> Result<Vec<u8>, Error> {
    let inside = off.checked_add(len).is_some_and(|end| end <= src.len());
    let (true, Ok(len)) = (inside, usize::try_from(len)) else {
        return corrupt("section outside the file");
    };
    src.read(off, len).or_else(corrupt)
}

pub(crate) struct Rd<'a> {
    b: &'a [u8],
}

impl<'a> Rd<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Rd { b }
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if n > self.b.len() {
            return corrupt("truncated");
        }
        let (head, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(head)
    }
    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.b)
    }
    pub fn u32(&mut self) -> Result<u32, Error> {
        let mut a = [0u8; 4];
        a.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(a))
    }
    pub fn u64(&mut self) -> Result<u64, Error> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(a))
    }
    pub fn str(&mut self) -> Result<&'a str, Error> {
        let n = self.u32()? as usize;
        std::str::from_utf8(self.take(n)?).or_else(|_| corrupt("text is not UTF-8"))
    }
    pub fn section(&mut self) -> Result<Section, Error> {
        Ok(Section {
            off: self.u64()?,
            len: self.u64()?,
        })
    }
}

/// A bitmap whose values are all below `limit`.
pub(crate) fn bitmap(mut bytes: &[u8], limit: u32) -> Result<RoaringBitmap, Error> {
    // the checked variant: container kinds, sizes and ordering are validated
    let bm = RoaringBitmap::deserialize_from(&mut bytes)
        .or_else(|e| corrupt(format!("bad bitmap: {e}")))?;
    if !bytes.is_empty() || bm.max().is_some_and(|m| m >= limit) {
        return corrupt("bitmap has trailing bytes or a value out of range");
    }
    Ok(bm)
}

pub(crate) fn put_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

pub(crate) fn put_section(buf: &mut Vec<u8>, s: Section) {
    buf.extend_from_slice(&s.off.to_le_bytes());
    buf.extend_from_slice(&s.len.to_le_bytes());
}

/// A writer that knows how much it wrote.
pub(crate) struct Out<W> {
    w: W,
    pub n: u64,
}

impl<W: Write> Out<W> {
    pub fn new(w: W) -> Self {
        Out { w, n: 0 }
    }

    pub fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.w
            .write_all(bytes)
            .map_err(|e| Error::Invalid(format!("writing the index: {e}")))?;
        self.n += bytes.len() as u64;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), Error> {
        self.w
            .flush()
            .map_err(|e| Error::Invalid(format!("writing the index: {e}")))
    }

    /// A table: `u64 n`, `u64 × (n + 1)` record offsets counted from the
    /// first record, then the records. `lens` are the record sizes, known
    /// beforehand so that no record is kept; `record(i, buf)` appends one.
    pub fn table(
        &mut self,
        lens: impl ExactSizeIterator<Item = usize>,
        mut record: impl FnMut(usize, &mut Vec<u8>),
    ) -> Result<Section, Error> {
        let start = self.n;
        let n = lens.len();
        let mut buf = Vec::with_capacity(8 * (n + 2));
        buf.extend_from_slice(&(n as u64).to_le_bytes());
        let mut end = 0u64;
        buf.extend_from_slice(&end.to_le_bytes());
        for len in lens {
            end += len as u64;
            buf.extend_from_slice(&end.to_le_bytes());
        }
        self.put(&buf)?;
        let records = self.n;
        for i in 0..n {
            buf.clear();
            record(i, &mut buf);
            self.put(&buf)?;
        }
        if self.n - records != end {
            return Err(Error::Invalid("record sizes do not add up".into()));
        }
        Ok(Section {
            off: start,
            len: self.n - start,
        })
    }
}

/// A table in the file ([`Out::table`]), read record by record.
pub(crate) struct Table {
    src: Arc<dyn Source>,
    /// Where the offsets start.
    offsets: u64,
    /// Where the records start, and their total size.
    records: Section,
    n: u64,
}

impl Table {
    /// Reads the record count only.
    pub fn open(src: Arc<dyn Source>, sec: Section) -> Result<Self, Error> {
        let head = read(src.as_ref(), sec.off, sec.len.min(8))?;
        let n = Rd::new(&head).u64()?;
        // n + 1 offsets must fit before anything is believed
        let Some(index) = n.checked_add(2).and_then(|k| k.checked_mul(8)) else {
            return corrupt("table count overflow");
        };
        if index > sec.len {
            return corrupt("table count exceeds its section");
        }
        Ok(Table {
            src,
            offsets: sec.off + 8,
            records: Section {
                off: sec.off + index,
                len: sec.len - index,
            },
            n,
        })
    }

    pub fn len(&self) -> u64 {
        self.n
    }

    /// Record `i`, with two positioned reads.
    pub fn get(&self, i: u64) -> Result<Vec<u8>, Error> {
        if i >= self.n {
            return corrupt("record number out of range");
        }
        let pair = read(self.src.as_ref(), self.offsets + 8 * i, 16)?;
        let mut r = Rd::new(&pair);
        let (a, b) = (r.u64()?, r.u64()?);
        if a > b || b > self.records.len {
            return corrupt("record offsets out of order");
        }
        read(self.src.as_ref(), self.records.off + a, b - a)
    }

    /// Every record in order: `f(i, bytes)`. One read of the whole table.
    pub fn each(&self, mut f: impl FnMut(u64, &[u8]) -> Result<(), Error>) -> Result<(), Error> {
        let index = read(self.src.as_ref(), self.offsets, 8 * (self.n + 1))?;
        let bytes = read(self.src.as_ref(), self.records.off, self.records.len)?;
        let mut r = Rd::new(&index);
        let mut a = r.u64()?;
        if a != 0 {
            return corrupt("first record offset is not zero");
        }
        for i in 0..self.n {
            let b = r.u64()?;
            if a > b || b > self.records.len {
                return corrupt("record offsets out of order");
            }
            f(i, &bytes[a as usize..b as usize])?;
            a = b;
        }
        if a != self.records.len {
            return corrupt("table has trailing bytes");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_round_trip_and_refuse_damage() {
        let recs: [&[u8]; 3] = [b"alpha", b"", b"gamma!"];
        let mut out = Out::new(Vec::new());
        out.put(b"pad").unwrap();
        let sec = out
            .table(recs.iter().map(|r| r.len()), |i, buf| {
                buf.extend_from_slice(recs[i])
            })
            .unwrap();
        let bytes = out.w;
        let src: Arc<dyn Source> = Arc::new(bytes.clone());
        let t = Table::open(src, sec).unwrap();
        assert_eq!(t.len(), 3);
        for (i, r) in recs.iter().enumerate() {
            assert_eq!(t.get(i as u64).unwrap(), *r);
        }
        assert!(t.get(3).is_err());
        let mut seen = Vec::new();
        t.each(|_, b| {
            seen.push(b.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, recs);

        // every truncation is an error, never a panic
        for cut in 0..bytes.len() {
            let src: Arc<dyn Source> = Arc::new(bytes[..cut].to_vec());
            let all = Table::open(src, sec).and_then(|t| t.each(|_, _| Ok(())));
            assert!(all.is_err(), "cut at {cut}");
        }
        // a forged count cannot ask for more than the section holds
        let mut forged = bytes.clone();
        forged[3..11].copy_from_slice(&u64::MAX.to_le_bytes());
        let src: Arc<dyn Source> = Arc::new(forged);
        assert!(Table::open(src, sec).is_err());
        // offsets out of order
        let mut swapped = bytes.clone();
        swapped[19..27].copy_from_slice(&99u64.to_le_bytes());
        let src: Arc<dyn Source> = Arc::new(swapped);
        let t = Table::open(src, sec).unwrap();
        assert!(t.get(0).is_err());
        assert!(t.each(|_, _| Ok(())).is_err());
    }

    #[test]
    fn bitmaps_are_checked() {
        let bm: RoaringBitmap = [1u32, 9].into_iter().collect();
        let mut b = Vec::new();
        bm.serialize_into(&mut b).unwrap();
        assert_eq!(bitmap(&b, 10).unwrap(), bm);
        assert!(bitmap(&b, 9).is_err());
        b.push(0);
        assert!(bitmap(&b, 10).is_err());
        assert!(bitmap(&[0xff, 0xfe], 10).is_err());
    }
}
