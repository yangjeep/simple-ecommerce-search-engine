//! Where artifacts live: a local directory.
//!
//! ```text
//! <root>/<tenant>/current.json                    pointer to the current version
//! <root>/<tenant>/versions/<version>/…            one artifact, never changed
//! <root>/<tenant>/staging-<pid>-<n>/…             an artifact being built
//! ```
//!
//! Publishing is "files first, pointer last". A version is built in a
//! staging directory of the same file system, moved to its place with one
//! rename, and becomes visible only when the pointer names it. The pointer
//! is one small file, replaced by a rename under a compare-and-swap: a
//! publisher states which version it saw as current, and loses if another
//! publisher moved the pointer meanwhile. Readers never see half a version
//! or half a pointer.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::artifact::{read_small, sha256_hex, valid_name, Manifest, MANIFEST};

const POINTER: &str = "current.json";
const VERSIONS: &str = "versions";
const LOCK: &str = "publish.lock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The pointer did not name the version the publisher expected.
    Conflict {
        expected: Option<String>,
        found: Option<String>,
    },
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let name = |v: &Option<String>| v.clone().unwrap_or_else(|| "none".into());
        match self {
            StoreError::Conflict { expected, found } => write!(
                f,
                "the current version is {}, not {} as expected",
                name(found),
                name(expected)
            ),
            StoreError::Failed(e) => write!(f, "{e}"),
        }
    }
}

fn failed(what: impl std::fmt::Display, e: impl std::fmt::Display) -> StoreError {
    StoreError::Failed(format!("{what}: {e}"))
}

/// `current.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pointer {
    pub version: String,
    /// SHA-256 of that version's `manifest.json`: the pointer pins the
    /// exact content, not only a name.
    pub manifest_sha256: String,
}

pub struct LocalStore {
    root: PathBuf,
}

static STAGED: AtomicU64 = AtomicU64::new(0);

fn sync_dir(dir: &Path) {
    // makes a rename durable; a file system that cannot is not an error
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
}

impl LocalStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalStore { root: root.into() }
    }

    fn tenant_dir(&self, tenant: &str) -> Result<PathBuf, StoreError> {
        if !valid_name(tenant) {
            return Err(StoreError::Failed(format!("bad tenant name {tenant:?}")));
        }
        Ok(self.root.join(tenant))
    }

    /// Where a version of a tenant is (or would be).
    pub fn version_dir(&self, tenant: &str, version: &str) -> Result<PathBuf, StoreError> {
        if !valid_name(version) {
            return Err(StoreError::Failed(format!("bad version name {version:?}")));
        }
        Ok(self.tenant_dir(tenant)?.join(VERSIONS).join(version))
    }

    /// The tenants that have a pointer, sorted.
    pub fn tenants(&self) -> Result<Vec<String>, StoreError> {
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(failed(self.root.display(), e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| failed(self.root.display(), e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_name(&name) && entry.path().join(POINTER).is_file() {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// What the tenant's pointer names; `None` before the first publish.
    pub fn current(&self, tenant: &str) -> Result<Option<Pointer>, StoreError> {
        let path = self.tenant_dir(tenant)?.join(POINTER);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = read_small(&path).map_err(|e| StoreError::Failed(e.to_string()))?;
        let pointer: Pointer = serde_json::from_slice(&bytes).map_err(|e| failed(POINTER, e))?;
        if !valid_name(&pointer.version) {
            return Err(failed(POINTER, "bad version name"));
        }
        Ok(Some(pointer))
    }

    /// A new empty directory to build an artifact in.
    pub fn stage(&self, tenant: &str) -> Result<PathBuf, StoreError> {
        let n = STAGED.fetch_add(1, Ordering::Relaxed);
        let dir = self
            .tenant_dir(tenant)?
            .join(format!("staging-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.parent().unwrap_or(&self.root))
            .and_then(|_| std::fs::create_dir(&dir))
            .map_err(|e| failed(dir.display(), e))?;
        Ok(dir)
    }

    /// Make the artifact in the staging directory `staged` the tenant's
    /// current version, if the current version still is `expected` (`None`:
    /// there is none yet).
    ///
    /// On a conflict the version has been stored but is not current.
    pub fn publish(
        &self,
        tenant: &str,
        staged: &Path,
        expected: Option<&str>,
    ) -> Result<Pointer, StoreError> {
        let bytes =
            read_small(&staged.join(MANIFEST)).map_err(|e| StoreError::Failed(e.to_string()))?;
        let manifest = Manifest::parse(&bytes).map_err(|e| StoreError::Failed(e.to_string()))?;
        if manifest.tenant != tenant {
            return Err(failed(MANIFEST, "built for another tenant"));
        }
        let dir = self.version_dir(tenant, &manifest.version)?;
        let versions = dir.parent().unwrap_or(&self.root);
        std::fs::create_dir_all(versions).map_err(|e| failed(versions.display(), e))?;
        if dir.exists() {
            return Err(failed(dir.display(), "the version exists already"));
        }
        std::fs::rename(staged, &dir).map_err(|e| failed(dir.display(), e))?;
        sync_dir(versions);
        let pointer = Pointer {
            version: manifest.version,
            manifest_sha256: sha256_hex(&bytes),
        };
        self.swap(tenant, &pointer, expected)?;
        Ok(pointer)
    }

    /// Point the tenant at a version that is stored already (a rollback),
    /// under the same compare-and-swap as a publish.
    pub fn set_current(
        &self,
        tenant: &str,
        version: &str,
        expected: Option<&str>,
    ) -> Result<Pointer, StoreError> {
        let manifest = self.version_dir(tenant, version)?.join(MANIFEST);
        let bytes = read_small(&manifest).map_err(|e| StoreError::Failed(e.to_string()))?;
        let pointer = Pointer {
            version: version.to_string(),
            manifest_sha256: sha256_hex(&bytes),
        };
        self.swap(tenant, &pointer, expected)?;
        Ok(pointer)
    }

    /// Replace the pointer if it still names `expected`.
    fn swap(
        &self,
        tenant: &str,
        pointer: &Pointer,
        expected: Option<&str>,
    ) -> Result<(), StoreError> {
        let dir = self.tenant_dir(tenant)?;
        // one publisher at a time; the system drops the lock with the file,
        // also when its holder dies
        let lock_path = dir.join(LOCK);
        let lock = std::fs::File::create(&lock_path).map_err(|e| failed(lock_path.display(), e))?;
        lock.lock().map_err(|e| failed(lock_path.display(), e))?;
        let found = self.current(tenant)?.map(|p| p.version);
        if found.as_deref() != expected {
            return Err(StoreError::Conflict {
                expected: expected.map(str::to_string),
                found,
            });
        }
        let mut bytes = serde_json::to_vec_pretty(pointer).map_err(|e| failed(POINTER, e))?;
        bytes.push(b'\n');
        let tmp = dir.join(format!("{POINTER}.tmp"));
        std::fs::File::create(&tmp)
            .and_then(|mut f| {
                f.write_all(&bytes)?;
                f.sync_all()
            })
            .and_then(|_| std::fs::rename(&tmp, dir.join(POINTER)))
            .map_err(|e| failed(POINTER, e))?;
        sync_dir(&dir);
        Ok(())
    }

    /// The stored versions of a tenant, oldest name first.
    pub fn versions(&self, tenant: &str) -> Result<Vec<String>, StoreError> {
        let dir = self.tenant_dir(tenant)?.join(VERSIONS);
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(failed(dir.display(), e)),
        };
        for entry in entries {
            let name = entry
                .map_err(|e| failed(dir.display(), e))?
                .file_name()
                .to_string_lossy()
                .into_owned();
            if valid_name(&name) {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Delete all but the `keep` last versions by name; never the current
    /// one. Returns the deleted versions. A server still answering from a
    /// deleted version keeps its open files until it has swapped.
    pub fn prune(&self, tenant: &str, keep: usize) -> Result<Vec<String>, StoreError> {
        let current = self.current(tenant)?.map(|p| p.version);
        let versions = self.versions(tenant)?;
        let old = versions.len().saturating_sub(keep);
        let mut deleted = Vec::new();
        for version in versions.into_iter().take(old) {
            if Some(&version) == current.as_ref() {
                continue;
            }
            let dir = self.version_dir(tenant, &version)?;
            // the manifest first: a half-deleted version cannot be opened
            let _ = std::fs::remove_file(dir.join(MANIFEST));
            std::fs::remove_dir_all(&dir).map_err(|e| failed(dir.display(), e))?;
            deleted.push(version);
        }
        Ok(deleted)
    }
}
