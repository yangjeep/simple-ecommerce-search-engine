//! Keeps the served tenants in step with the store.
//!
//! One pass ([`Loader::poll_once`]): list the tenants, read each pointer,
//! and for every tenant whose pointer names a version other than the one
//! being served, verify that version, open it and swap it in.
//!
//! * A swap is one map update. Requests that started on the old version
//!   keep their `Arc` and finish on it.
//! * A version that fails to verify or open is reported and the version
//!   being served stays. The bad version is not tried again until the
//!   pointer names another one.
//! * A tenant that disappears from the store, or a store that cannot be
//!   read, changes nothing: what is loaded keeps being served.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::artifact::{self, sha256_hex, Artifact, MANIFEST};
use crate::storage::LocalStore;

/// One tenant's version in service.
pub struct Served<T> {
    pub version: String,
    pub products: u32,
    pub value: T,
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// (tenant, version) swapped in.
    pub installed: Vec<(String, String)>,
    /// (tenant, error) of versions refused in this pass; a store that could
    /// not be listed is reported under the tenant name `*`.
    pub failed: Vec<(String, String)>,
}

/// What a version becomes once opened: the server adds what it derives
/// from the artifact (its rules) and may refuse.
type Prepare<T> = Box<dyn Fn(Artifact) -> Result<T, String> + Send + Sync>;

pub struct Loader<T> {
    store: LocalStore,
    prepare: Prepare<T>,
    served: RwLock<HashMap<String, Arc<Served<T>>>>,
    /// Per tenant, the version that was refused last.
    refused: Mutex<HashMap<String, String>>,
    polled: AtomicBool,
}

impl<T> Loader<T> {
    pub fn new(
        store: LocalStore,
        prepare: impl Fn(Artifact) -> Result<T, String> + Send + Sync + 'static,
    ) -> Self {
        Loader {
            store,
            prepare: Box::new(prepare),
            served: RwLock::default(),
            refused: Mutex::default(),
            polled: AtomicBool::new(false),
        }
    }

    /// The version of `tenant` in service.
    pub fn get(&self, tenant: &str) -> Option<Arc<Served<T>>> {
        self.served
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(tenant)
            .cloned()
    }

    /// Number of tenants in service.
    pub fn len(&self) -> usize {
        self.served.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True once a pass over the store has finished.
    pub fn ready(&self) -> bool {
        self.polled.load(Ordering::SeqCst)
    }

    fn load(
        &self,
        tenant: &str,
        version: &str,
        manifest_sha256: &str,
    ) -> Result<Served<T>, String> {
        let dir = self
            .store
            .version_dir(tenant, version)
            .map_err(|e| e.to_string())?;
        let manifest = artifact::read_small(&dir.join(MANIFEST)).map_err(|e| e.to_string())?;
        if sha256_hex(&manifest) != manifest_sha256 {
            return Err(format!("{MANIFEST}: checksum differs from the pointer"));
        }
        let artifact = artifact::open(&dir).map_err(|e| e.to_string())?;
        if artifact.manifest.tenant != tenant || artifact.manifest.version != version {
            return Err(format!("{MANIFEST}: made for another tenant or version"));
        }
        Ok(Served {
            version: version.to_string(),
            products: artifact.manifest.products,
            value: (self.prepare)(artifact)?,
        })
    }

    /// One pass over all tenants. Never panics and never removes a tenant.
    pub fn poll_once(&self) -> Report {
        let mut report = Report::default();
        let tenants = match self.store.tenants() {
            Ok(tenants) => tenants,
            Err(e) => {
                report.failed.push(("*".into(), e.to_string()));
                return report;
            }
        };
        for tenant in tenants {
            let pointer = match self.store.current(&tenant) {
                Ok(Some(pointer)) => pointer,
                Ok(None) => continue,
                Err(e) => {
                    report.failed.push((tenant, e.to_string()));
                    continue;
                }
            };
            if self
                .get(&tenant)
                .is_some_and(|s| s.version == pointer.version)
            {
                continue;
            }
            let mut refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
            if refused.get(&tenant) == Some(&pointer.version) {
                continue;
            }
            let loading = std::panic::AssertUnwindSafe(|| {
                self.load(&tenant, &pointer.version, &pointer.manifest_sha256)
            });
            let loaded = std::panic::catch_unwind(loading)
                .unwrap_or_else(|_| Err("opening the version panicked".into()));
            match loaded {
                Ok(served) => {
                    refused.remove(&tenant);
                    self.served
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tenant.clone(), Arc::new(served));
                    report.installed.push((tenant, pointer.version));
                }
                Err(e) => {
                    refused.insert(tenant.clone(), pointer.version.clone());
                    report
                        .failed
                        .push((tenant, format!("version {}: {e}", pointer.version)));
                }
            }
        }
        self.polled.store(true, Ordering::SeqCst);
        report
    }
}
