use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::Vfs;
use serde::{Deserialize, Serialize};

use crate::{COMPONENTS_FIELD, Registry, SchemaId, SchemaImport, mrec};

use super::{
    Layer, PROFILE_KEY, PackageDocument, Profile, StorageError, VERSION, invalid, optional_resource,
};

pub(super) const CATALOG_KEY: &str = "records/packed/manifest.json";

/// Routing index for the existing VFS archive. Each member is a complete MREC.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    version: u32,
    files: Vec<String>,
}

pub(super) fn read_bundle(vfs: &Vfs, bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, StorageError> {
    let bundle: Bundle = super::decode_json(CATALOG_KEY, bytes)?;
    if bundle.version != VERSION
        || bundle.files.is_empty()
        || bundle
            .files
            .windows(2)
            .any(|entries| entries[0] >= entries[1])
    {
        return Err(invalid(format!(
            "{CATALOG_KEY} has an invalid version or member list"
        )));
    }
    bundle
        .files
        .into_iter()
        .map(|name| {
            let valid = name
                .strip_prefix("records/packed/")
                .and_then(|name| name.strip_suffix(".mrec"))
                .is_some_and(|stem| {
                    stem.len() == 8
                        && stem
                            .bytes()
                            .all(|ch| ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
                });
            if !valid {
                return Err(invalid(format!(
                    "{CATALOG_KEY} has an invalid member path {name}"
                )));
            }
            let bytes = optional_resource(vfs, &name)?
                .ok_or_else(|| invalid(format!("{CATALOG_KEY} references missing {name}")))?;
            Ok((name, bytes))
        })
        .collect()
}

pub(super) fn encode_document(
    doc: &PackageDocument,
    registry: &Registry,
) -> Result<Vec<u8>, StorageError> {
    encode_document_with_imports(doc, registry, &[])
}

pub(super) fn encode_document_with_imports(
    doc: &PackageDocument,
    registry: &Registry,
    retained: &[SchemaImport],
) -> Result<Vec<u8>, StorageError> {
    let schemas = registry
        .descriptors()
        .filter(|schema| schema.owner == doc.id)
        .cloned()
        .collect::<Vec<_>>();
    let mut pending = BTreeSet::new();
    pending.extend(retained.iter().map(|import| import.id.clone()));
    for schema in &schemas {
        pending.extend(schema.referenced_types().into_iter().cloned());
    }
    for operation in &doc.records {
        pending.insert(operation.schema.clone());
        if let Some(components) = operation
            .value
            .as_ref()
            .and_then(|value| value.get(COMPONENTS_FIELD))
            .and_then(serde_json::Value::as_object)
        {
            for id in components.keys() {
                pending.insert(id.parse::<SchemaId>()?);
            }
        }
    }
    let mut imports = Vec::new();
    for id in pending {
        let schema = registry
            .get(id.as_str())
            .ok_or_else(|| invalid(format!("{}: schema {id} is not available", doc.id)))?;
        if schema.owner != doc.id {
            if !doc.requires.contains_key(&schema.owner) {
                return Err(invalid(format!(
                    "{} uses schema {} but does not require its owner {}",
                    doc.id, id, schema.owner
                )));
            }
            imports.push(schema.import());
        }
    }
    mrec::encode(doc, &schemas, &imports, registry).map_err(Into::into)
}

pub(super) fn stage(
    layers: &[Arc<Layer>],
    profile: &Profile,
    stage: &Path,
) -> Result<(), StorageError> {
    if layers.is_empty() {
        return Ok(());
    }
    let packed = stage.join("records/packed");
    fs::create_dir_all(&packed).map_err(|error| StorageError::io(CATALOG_KEY, error))?;
    let mut files = Vec::with_capacity(layers.len());
    for (index, layer) in layers.iter().enumerate() {
        let records = layer.records.as_ref().ok_or_else(|| {
            invalid("installed asset packages must be published through their package manifest")
        })?;
        let index = u32::try_from(index).map_err(|_| invalid("too many records packages"))?;
        let key = format!("records/packed/{index:08x}.mrec");
        fs::write(stage.join(&key), records.bytes())
            .map_err(|error| StorageError::io(&key, error))?;
        files.push(key);
    }
    write_json(
        stage,
        CATALOG_KEY,
        &Bundle {
            version: VERSION,
            files,
        },
    )?;
    if profile.version != 0 {
        write_json(stage, PROFILE_KEY, profile)?;
    }
    Ok(())
}

fn write_json(stage: &Path, key: &str, value: &impl Serialize) -> Result<(), StorageError> {
    let bytes = serde_json::to_vec(value).map_err(|error| StorageError::json(key, error))?;
    fs::write(stage.join(key), bytes).map_err(|error| StorageError::io(key, error))
}
