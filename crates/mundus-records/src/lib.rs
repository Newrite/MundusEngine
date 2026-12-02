//! Headless identity, schema, and snapshot resolution for installed content.

mod identity;
mod resolution;
mod schema;
pub mod storage;

pub use identity::{IdLedger, LocalId, PackageId, PackedKey, RecordKey, SchemaId, SymbolId};
pub use resolution::{
    Candidate, Declaration, Lookup, Operation, Package, PackedReference, RecordHandle, Snapshot,
    Winner,
};
pub use schema::{DeclaredReference, Field, FieldKind, RecordRef, RecordType, Registry, Schema};

/// A checked content or schema error, with context supplied by the caller that owns the input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error(String);

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for Error {}
