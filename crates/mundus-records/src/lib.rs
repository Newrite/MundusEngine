//! Headless identity, schema, and snapshot resolution for installed content.

pub mod authoring;
mod identity;
pub mod mrec;
pub mod resident;
mod resolution;
mod schema;
pub mod storage;

pub use identity::{
    IdLedger, LocalId, PackageId, PackedKey, PlacementKey, PortalKey, RecordKey, SchemaId,
    SpaceEnvironmentKey, SpaceKey, SymbolId, TerrainKey, TerrainLayerKey, WorldKey,
};
pub use resident::{
    FieldAccessError, FieldHandle, ListView, RecordView, ReferenceView, ResidentStats, StructView,
    ValueView,
};
pub use resolution::{
    Candidate, Declaration, Lookup, Operation, Package, PackageOrder, PackedReference,
    RecordHandle, Snapshot, Winner, order_packages,
};
pub use schema::{
    COMPONENTS_FIELD, DeclaredReference, Field, FieldKind, RecordRef, RecordType, Registry, Schema,
    SchemaImport, SchemaKind, parse_schema_file, parse_schemas, render_schema_file, render_schemas,
    schema_access_count,
};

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
