//! Catalogue artifacts and where they live.
//!
//! * `artifact`: one version of one tenant as a directory of checksummed
//!   files, built from a schema and product lines.
//! * `storage`: a local directory of tenants and versions with an atomic,
//!   compare-and-swap pointer to each tenant's current version.
//! * `loader`: follows the pointers and swaps new versions in, one tenant
//!   at a time, keeping the last good version when a new one is bad.

pub mod artifact;
pub mod loader;
pub mod storage;

pub use artifact::{Artifact, Manifest};
pub use loader::{Loader, Report, Served};
pub use storage::{LocalStore, Pointer, StoreError};
