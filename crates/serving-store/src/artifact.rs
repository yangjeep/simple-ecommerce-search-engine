//! One version of one tenant's catalogue, prebuilt: a directory of files
//! plus a manifest.
//!
//! ```text
//! manifest.json   format, tenant, version, product count, and for every
//!                 other file its size and SHA-256
//! index.bin       columns, ids and documents (`serving_index`)
//! lexical/…       the files Tantivy wrote (`serving_lexical`)
//! rules.json      optional; opaque here, read by the server
//! ```
//!
//! Trust: every file is checked against the size and SHA-256 in the
//! manifest before anything parses it. `serving_index` validates what it
//! reads on its own; Tantivy's readers are not hardened against hostile
//! files, so a panic while opening is caught and reported as a failed open.

use std::io::{BufRead, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serving_index::{Error, FileSource, Index, Schema};
use serving_lexical::{Lexical, LexicalBuilder};
use sha2::{Digest, Sha256};

pub const FORMAT: u32 = 1;
pub const MANIFEST: &str = "manifest.json";
const INDEX: &str = "index.bin";
const LEXICAL: &str = "lexical";
const RULES: &str = "rules.json";
/// Largest manifest or rules file read whole.
const MAX_SMALL_FILE: u64 = 16 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub tenant: String,
    pub version: String,
    pub products: u32,
    pub files: Vec<FileEntry>,
}

fn io(what: impl std::fmt::Display, e: std::io::Error) -> Error {
    Error::Corrupt(format!("{what}: {e}"))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Size and SHA-256 of a file, read in pieces.
fn sha256_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok((size, hex(&hasher.finalize())));
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
}

/// A tenant or version name: 1 to 64 of `A-Z a-z 0-9 _ -`. Such a name is
/// safe as one path segment of a URL and of the store.
pub fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A file path inside an artifact: `/`-separated names, none of them
/// empty, `.` or `..`.
fn valid_rel_path(s: &str) -> bool {
    s.len() <= 255
        && s.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
}

/// A version name that sorts by its time of creation.
pub fn new_version() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "v{:012}-{:09}-{}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id()
    )
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let bad = |why: String| Err(Error::Corrupt(format!("{MANIFEST}: {why}")));
        let m: Manifest = match serde_json::from_slice(bytes) {
            Ok(m) => m,
            Err(e) => return bad(e.to_string()),
        };
        if m.format != FORMAT {
            return bad(format!("format {} is not {FORMAT}", m.format));
        }
        if !valid_name(&m.tenant) || !valid_name(&m.version) {
            return bad("bad tenant or version name".into());
        }
        for (i, f) in m.files.iter().enumerate() {
            let sha_ok = f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit());
            if !valid_rel_path(&f.path) || f.path == MANIFEST || !sha_ok {
                return bad(format!("bad entry for {:?}", f.path));
            }
            if m.files[..i].iter().any(|g| g.path == f.path) {
                return bad(format!("{:?} listed twice", f.path));
            }
        }
        Ok(m)
    }
}

/// The text of each searched field of one product: strings as they are,
/// numbers and booleans printed, arrays joined.
fn texts(doc: &serde_json::Value, fields: &[&str]) -> Vec<(usize, String)> {
    fn text(v: &serde_json::Value) -> String {
        match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(" "),
            serde_json::Value::Null | serde_json::Value::Object(_) => String::new(),
            other => other.to_string(),
        }
    }
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| (i, text(&doc[*f])))
        .filter(|(_, t)| !t.is_empty())
        .collect()
}

fn list_files(dir: &Path, prefix: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // a writer's lock files are no part of the artifact
        if name.ends_with(".lock") || name == MANIFEST {
            continue;
        }
        let key = format!("{prefix}{name}");
        if entry.file_type()?.is_dir() {
            list_files(&entry.path(), &format!("{key}/"), out)?;
        } else {
            out.push(key);
        }
    }
    Ok(())
}

/// Build the artifact of `tenant` in the empty directory `dir`: read the
/// products (JSON lines), write every file, read all of it back once, and
/// write the manifest last.
pub fn build(
    dir: &Path,
    tenant: &str,
    version: &str,
    schema: &Schema,
    products: impl BufRead,
    rules: Option<&[u8]>,
) -> Result<Manifest, Error> {
    if !valid_name(tenant) || !valid_name(version) {
        return Err(Error::Invalid(
            "tenant and version names are 1 to 64 of A-Z a-z 0-9 _ -".into(),
        ));
    }
    let index_path = dir.join(INDEX);
    let file = std::fs::File::create(&index_path).map_err(|e| io(INDEX, e))?;
    let mut out = BufWriter::new(file);
    let n = serving_index::build(schema, products, &mut out)?;
    out.into_inner()
        .map_err(|e| io(INDEX, e.into_error()))?
        .sync_all()
        .map_err(|e| io(INDEX, e))?;

    let index = Index::open(Arc::new(
        FileSource::open(&index_path).map_err(|e| io(INDEX, e))?,
    ))?;
    index.check_all()?;
    let fields: Vec<&str> = schema.searchable().map(|f| f.name.as_str()).collect();
    let lexical_dir = dir.join(LEXICAL);
    std::fs::create_dir(&lexical_dir).map_err(|e| io(LEXICAL, e))?;
    let mut lexical = LexicalBuilder::create(&lexical_dir, &fields)?;
    for doc in 0..n {
        let value: serde_json::Value = serde_json::from_slice(&index.doc(doc)?)
            .map_err(|e| Error::Corrupt(format!("document {doc}: {e}")))?;
        let texts = texts(&value, &fields);
        let borrowed: Vec<(usize, &str)> = texts.iter().map(|(i, t)| (*i, t.as_str())).collect();
        lexical.add(doc, &borrowed)?;
    }
    lexical.finish()?;
    Lexical::open(&lexical_dir, &fields, n)?;
    if let Some(rules) = rules {
        std::fs::write(dir.join(RULES), rules).map_err(|e| io(RULES, e))?;
    }

    let mut paths = Vec::new();
    list_files(dir, "", &mut paths).map_err(|e| io("listing the artifact", e))?;
    paths.sort();
    let mut files = Vec::new();
    for path in paths {
        let (size, sha256) = sha256_file(&dir.join(&path)).map_err(|e| io(&path, e))?;
        files.push(FileEntry { path, size, sha256 });
    }
    let manifest = Manifest {
        format: FORMAT,
        tenant: tenant.to_string(),
        version: version.to_string(),
        products: n,
        files,
    };
    let mut bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| Error::Invalid(e.to_string()))?;
    bytes.push(b'\n');
    // checked again as a reader would: a file name Tantivy chose that the
    // manifest rules refuse must fail here, not at the first load
    Manifest::parse(&bytes)?;
    let mut file = std::fs::File::create(dir.join(MANIFEST)).map_err(|e| io(MANIFEST, e))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| io(MANIFEST, e))?;
    Ok(manifest)
}

/// Read a file of at most [`MAX_SMALL_FILE`] bytes.
pub(crate) fn read_small(path: &Path) -> Result<Vec<u8>, Error> {
    let what = path.display();
    let meta = std::fs::symlink_metadata(path).map_err(|e| io(&what, e))?;
    if !meta.is_file() || meta.len() > MAX_SMALL_FILE {
        return Err(Error::Corrupt(format!(
            "{what}: not a regular file of at most {MAX_SMALL_FILE} bytes"
        )));
    }
    std::fs::read(path).map_err(|e| io(&what, e))
}

/// Every file of `manifest` is in `dir` with its size and SHA-256.
pub fn verify(dir: &Path, manifest: &Manifest) -> Result<(), Error> {
    for f in &manifest.files {
        let path = dir.join(&f.path);
        let is_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        let (size, sha256) = sha256_file(&path).map_err(|e| io(&f.path, e))?;
        if !is_file || size != f.size || sha256 != f.sha256 {
            return Err(Error::Corrupt(format!(
                "{}: size or checksum differs from the manifest",
                f.path
            )));
        }
    }
    Ok(())
}

/// An artifact, verified and opened.
pub struct Artifact {
    pub manifest: Manifest,
    pub index: Index,
    pub lexical: Lexical,
    pub rules: Option<Vec<u8>>,
}

/// Verify the artifact in `dir` against its manifest and open it.
pub fn open(dir: &Path) -> Result<Artifact, Error> {
    let manifest = Manifest::parse(&read_small(&dir.join(MANIFEST))?)?;
    verify(dir, &manifest)?;
    let listed = |path: &str| manifest.files.iter().any(|f| f.path == path);
    if !listed(INDEX) {
        return Err(Error::Corrupt(format!("{MANIFEST}: no {INDEX}")));
    }
    let index = Index::open(Arc::new(
        FileSource::open(&dir.join(INDEX)).map_err(|e| io(INDEX, e))?,
    ))?;
    if index.n_docs() != manifest.products {
        return Err(Error::Corrupt(format!(
            "{INDEX}: product count differs from the manifest"
        )));
    }
    let fields: Vec<&str> = index
        .schema()
        .searchable()
        .map(|f| f.name.as_str())
        .collect();
    let lexical_dir = dir.join(LEXICAL);
    let n = index.n_docs();
    let opening = std::panic::AssertUnwindSafe(|| Lexical::open(&lexical_dir, &fields, n));
    let lexical = std::panic::catch_unwind(opening)
        .unwrap_or_else(|_| Err(Error::Corrupt("lexical index: opening it panicked".into())))?;
    let rules = match listed(RULES) {
        true => Some(read_small(&dir.join(RULES))?),
        false => None,
    };
    Ok(Artifact {
        manifest,
        index,
        lexical,
        rules,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths_are_checked() {
        for good in ["shop", "shop-1", "A_b", &"x".repeat(64)] {
            assert!(valid_name(good), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a b", "a.b", &"x".repeat(65), "é"] {
            assert!(!valid_name(bad), "{bad}");
        }
        for good in [
            "index.bin",
            "lexical/meta.json",
            "lexical/.managed.json",
            "a/b/c.d",
        ] {
            assert!(valid_rel_path(good), "{good}");
        }
        for bad in [
            "", "/a", "a/", "../a", "a/../b", "a/./b", "a//b", "a\\b", "a b",
        ] {
            assert!(!valid_rel_path(bad), "{bad}");
        }
        assert!(valid_name(&new_version()));
    }

    #[test]
    fn manifests_are_checked() {
        let sha = "0".repeat(64);
        let text = |path: &str, format: u32, tenant: &str| {
            format!(
                r#"{{"format":{format},"tenant":"{tenant}","version":"v1","products":1,
                "files":[{{"path":"{path}","size":1,"sha256":"{sha}"}}]}}"#
            )
        };
        assert!(Manifest::parse(text("index.bin", 1, "shop").as_bytes()).is_ok());
        for bad in [
            text("../index.bin", 1, "shop"),
            text("/etc/passwd", 1, "shop"),
            text("manifest.json", 1, "shop"),
            text("index.bin", 2, "shop"),
            text("index.bin", 1, "../shop"),
            "{".to_string(),
        ] {
            assert!(Manifest::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
