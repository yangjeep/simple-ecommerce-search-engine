//! A columnar index for one tenant's catalogue, over a schema the tenant
//! supplies: keyword and number columns for filters, ranges, disjunctive
//! facets and sorting, plus the stored product documents.
//!
//! The whole index is one file. Opening it reads a small header; documents,
//! ids and columns are fetched with positioned reads when a request needs
//! them (see `index`).

mod bin;
mod build;
pub mod deadline;
mod index;
mod query;
mod schema;
mod source;

pub use build::build;
pub use index::Index;
pub use query::{Cond, FacetCount, Filter, Selection};
pub use schema::{FieldDef, FieldType, Schema};
pub use source::{FileSource, Source};

/// Why an operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The input (schema, product, request) is wrong; the text says how.
    Invalid(String),
    /// The index file is damaged or unreadable.
    Corrupt(String),
    /// The request's deadline passed (`deadline`).
    TimedOut,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Invalid(m) => write!(f, "{m}"),
            Error::Corrupt(m) => write!(f, "index file: {m}"),
            Error::TimedOut => write!(f, "out of time"),
        }
    }
}

impl std::error::Error for Error {}
