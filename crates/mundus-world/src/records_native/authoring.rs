//! Write generated native definitions through the normal Records authoring format.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use mundus_records::{
    Operation, PackageId, RecordKey, Registry, SchemaId, authoring,
    storage::{AUTHORING_KEY, OperationDocument, PackageDocument, RecordStore},
};
use mundus_vfs::Vfs;
use serde_json::{Map, Value, json};

use crate::{BaseAlpha, Primitive, RecordBase, TextureAsset, WorldError, WorldIndex, invalid};

use super::{BASE_OBJECT_SCHEMA, IMAGE_SCHEMA, MATERIAL_SCHEMA, NativeCatalog, TEXTURE_SCHEMA};

/// A claim on the origin package's ledger. Editor identity is an authoring aid.
pub type AllocationRequest = (SchemaId, String);

pub struct NativeAuthoring {
    package: PackageDocument,
    previous: BTreeMap<AllocationRequest, Option<usize>>,
    claims: BTreeMap<AllocationRequest, RecordKey>,
}

pub enum AuthoredGeometry {
    Mesh(String),
    Primitive(Primitive),
}

pub struct AuthoredMaterial {
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub base_color_texture: Option<RecordKey>,
    pub normal_texture: Option<RecordKey>,
    pub metallic_roughness_texture: Option<RecordKey>,
}

impl Default for AuthoredMaterial {
    fn default() -> Self {
        Self {
            color: [1.0; 3],
            alpha: BaseAlpha::default(),
            base_color_texture: None,
            normal_texture: None,
            metallic_roughness_texture: None,
        }
    }
}

impl NativeAuthoring {
    pub fn new(origin: PackageId, previous: Option<PackageDocument>) -> Result<Self, WorldError> {
        let mut package = previous.unwrap_or_else(|| PackageDocument::empty(origin.clone()));
        if package.id != origin {
            return Err(invalid(format!(
                "expected authored package {origin}, found {}",
                package.id
            )));
        }
        package
            .requires
            .entry("mundus.core".parse().expect("Core package ID"))
            .or_insert(1);
        let mut previous = BTreeMap::new();
        for (slot, operation) in package.records.iter().enumerate() {
            if operation.key.origin() == &package.id
                && let Some(editor) = &operation.editor_id
            {
                previous
                    .entry((operation.schema.clone(), editor.clone()))
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(slot));
            }
        }
        Ok(Self {
            package,
            previous,
            claims: BTreeMap::new(),
        })
    }

    /// Read the standard persisted authoring package. Only absence is optional.
    pub fn read(root: &Path) -> Result<Option<PackageDocument>, WorldError> {
        Self::read_package(&root.join(AUTHORING_KEY), false)
    }

    /// Begin a fresh output directory with the identity ledger from a previous build.
    pub fn from_previous(origin: PackageId, path: Option<&Path>) -> Result<Self, WorldError> {
        let previous = path
            .map(|path| Self::read_package(path, true))
            .transpose()?
            .flatten();
        Self::new(origin, previous)
    }

    fn read_package(path: &Path, required: bool) -> Result<Option<PackageDocument>, WorldError> {
        match fs::read_to_string(&path) {
            Ok(source) => authoring::parse(&source)
                .map(Some)
                .map_err(|error| invalid(format!("{}: {error}", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !required => Ok(None),
            Err(source) => Err(crate::resource_io(&path.display().to_string(), source)),
        }
    }

    fn claim(&mut self, request: &AllocationRequest) -> Result<RecordKey, WorldError> {
        let (schema, editor) = request;
        let version = schema_version(schema.as_str())?;
        if editor.trim().is_empty() || self.claims.contains_key(request) {
            return Err(invalid(format!(
                "empty or duplicate authoring identity {schema} {editor:?}"
            )));
        }
        let key = match self.previous.get(request) {
            Some(Some(slot)) => {
                let operation = &self.package.records[*slot];
                if operation.version != version || operation.op != Operation::Put {
                    return Err(invalid(format!(
                        "{} does not have the current {schema} {version} definition",
                        operation.key
                    )));
                }
                operation.key.clone()
            }
            Some(None) => {
                return Err(invalid(format!(
                    "ambiguous authoring identity {schema} {editor:?}"
                )));
            }
            None => self
                .package
                .allocate_key()
                .map_err(|error| invalid(error.to_string()))?,
        };
        self.claims.insert(request.clone(), key.clone());
        Ok(key)
    }

    /// Plan a batch in stable order while returning its keys in caller order.
    pub fn allocate_batch(
        &mut self,
        requests: &[AllocationRequest],
    ) -> Result<Vec<RecordKey>, WorldError> {
        let mut ordered: Vec<_> = requests.iter().collect();
        ordered.sort_unstable();
        for request in ordered {
            self.claim(request)?;
        }
        Ok(requests
            .iter()
            .map(|request| self.claims[request].clone())
            .collect())
    }

    /// Export the real KDL package to which the caller will write complete Put operations.
    pub fn allocation_package(mut self) -> PackageDocument {
        let keys: BTreeSet<_> = self.claims.into_values().collect();
        self.package
            .records
            .retain(|record| !keys.contains(&record.key));
        self.package
    }

    /// Return the completed document for the standard Records compiler.
    pub fn into_document(self) -> PackageDocument {
        self.package
    }

    pub fn texture(&mut self, name: &str, texture: &TextureAsset) -> Result<RecordKey, WorldError> {
        let image = self.put(
            IMAGE_SCHEMA,
            name,
            json!({
                "payload": texture.key,
                "interpretation": texture.format,
                "prepared": true,
            }),
        )?;
        self.put(
            TEXTURE_SCHEMA,
            name,
            json!({
                "image": image,
                "interpretation": texture.format,
            }),
        )
    }

    pub fn material(
        &mut self,
        name: &str,
        surface: AuthoredMaterial,
    ) -> Result<RecordKey, WorldError> {
        let mut body = Map::from_iter([("color".into(), json!(surface.color))]);
        if !matches!(surface.alpha, BaseAlpha::Opaque {}) {
            body.insert("alpha".into(), json!(surface.alpha));
        }
        for (field, key) in [
            ("baseColorTexture", surface.base_color_texture),
            ("normalTexture", surface.normal_texture),
            (
                "metallicRoughnessTexture",
                surface.metallic_roughness_texture,
            ),
        ] {
            if let Some(key) = key {
                body.insert(field.into(), json!(key));
            }
        }
        self.put(MATERIAL_SCHEMA, name, Value::Object(body))
    }

    /// One object can intentionally reuse a Material, including tier surfaces.
    pub fn object(
        &mut self,
        name: &str,
        geometry: AuthoredGeometry,
        material: RecordKey,
        tiers: &BTreeMap<u32, RecordKey>,
    ) -> Result<RecordKey, WorldError> {
        let geometry = match geometry {
            AuthoredGeometry::Mesh(key) => json!({"kind":"mesh", "mesh":key}),
            AuthoredGeometry::Primitive(Primitive::Box { size }) => {
                json!({"kind":"box", "sizeMeters":size})
            }
            AuthoredGeometry::Primitive(Primitive::Sphere { radius }) => {
                json!({"kind":"sphere", "radiusMeters":radius})
            }
            AuthoredGeometry::Primitive(Primitive::Cylinder { radius, height }) => {
                json!({"kind":"cylinder", "radiusMeters":radius, "heightMeters":height})
            }
        };
        let mut visual = json!({"geometry":geometry, "material":material});
        if !tiers.is_empty() {
            visual["tiers"] = Value::Array(
                tiers
                    .iter()
                    .map(|(level, key)| json!({"level":level, "material":key}))
                    .collect(),
            );
        }
        self.put(BASE_OBJECT_SCHEMA, name, json!({"visual":visual}))
    }

    /// Create an independently overridable material for this world-local base.
    pub fn base(
        &mut self,
        id: &str,
        origin: Option<String>,
        geometry: AuthoredGeometry,
        surface: AuthoredMaterial,
    ) -> Result<RecordBase, WorldError> {
        let material = self.material(id, surface)?;
        let definition = self.object(id, geometry, material, &BTreeMap::new())?;
        Ok(RecordBase {
            id: id.into(),
            definition,
            origin,
        })
    }

    fn put(&mut self, schema: &str, name: &str, value: Value) -> Result<RecordKey, WorldError> {
        let request = (
            schema.parse().expect("native schema ID"),
            format!("generated/{name}"),
        );
        let key = self.claim(&request)?;
        let slot = self.previous.get(&request).copied().flatten();
        let operation = OperationDocument {
            key: key.clone(),
            schema: request.0,
            editor_id: Some(request.1),
            version: schema_version(schema)?,
            op: Operation::Put,
            value: Some(value),
        };
        if let Some(slot) = slot {
            self.package.records[slot] = operation;
        } else {
            self.package.records.push(operation);
        }
        Ok(key)
    }

    pub fn write(mut self, root: &Path, retire_missing: bool) -> Result<(), WorldError> {
        if retire_missing {
            let current: BTreeSet<_> = self.claims.into_values().collect();
            let mut records = Vec::with_capacity(self.package.records.len());
            for record in self.package.records {
                if record.key.origin() == &self.package.id
                    && record
                        .editor_id
                        .as_deref()
                        .is_some_and(|id| id.starts_with("generated/"))
                    && !current.contains(&record.key)
                {
                    self.package
                        .ledger
                        .retire(record.key.local())
                        .map_err(|error| invalid(error.to_string()))?;
                } else {
                    records.push(record);
                }
            }
            self.package.records = records;
        }
        let path = root.join(AUTHORING_KEY);
        fs::create_dir_all(path.parent().expect("Records authoring parent"))
            .and_then(|()| fs::write(&path, authoring::render(&self.package)))
            .map_err(|source| crate::resource_io(&path.display().to_string(), source))
    }
}

/// Compile generated KDL through the standard compiler before checking the world.
pub fn open_generated_catalog(
    world: &WorldIndex,
    assets: &Vfs,
) -> Result<Arc<NativeCatalog>, WorldError> {
    let mut registry = Registry::new();
    super::register(&mut registry).map_err(invalid)?;
    let store = RecordStore::open_for_cooking(assets, &registry)
        .map_err(|error| invalid(error.to_string()))?
        .ok_or_else(|| invalid("generated world requires a Records package"))?;
    NativeCatalog::build(world, &store, assets, None)
        .map(Arc::new)
        .map_err(invalid)
}

fn schema_version(schema: &str) -> Result<u32, WorldError> {
    match schema {
        BASE_OBJECT_SCHEMA => Ok(4),
        TEXTURE_SCHEMA => Ok(3),
        IMAGE_SCHEMA | MATERIAL_SCHEMA => Ok(1),
        _ => Err(invalid(format!(
            "{schema} is not a native authoring contract"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_uses_stable_order_and_preserves_a_published_successor() {
        let package: PackageId = "test.generated".parse().unwrap();
        let request = |name: &str| (MATERIAL_SCHEMA.parse().unwrap(), name.to_owned());
        let mut forward = NativeAuthoring::new(package.clone(), None).unwrap();
        let keys = forward
            .allocate_batch(&[request("a"), request("z")])
            .unwrap();
        let mut reversed = NativeAuthoring::new(package.clone(), None).unwrap();
        let reversed_keys = reversed
            .allocate_batch(&[request("z"), request("a")])
            .unwrap();
        assert_eq!(keys[0], reversed_keys[1]);
        assert_eq!(keys[1], reversed_keys[0]);

        let mut first = NativeAuthoring::new(package.clone(), None).unwrap();
        let before = first
            .material("original", AuthoredMaterial::default())
            .unwrap();
        let dropped = first
            .material("retired", AuthoredMaterial::default())
            .unwrap();
        let mut next = NativeAuthoring::new(package.clone(), Some(first.into_document())).unwrap();
        let newer = next.material("added", AuthoredMaterial::default()).unwrap();
        let kept = next
            .material("original", AuthoredMaterial::default())
            .unwrap();
        assert_eq!(before, kept);
        assert!(newer.local() > dropped.local());

        let destination = tempfile::tempdir().unwrap();
        next.write(destination.path(), true).unwrap();
        let saved = NativeAuthoring::read(destination.path()).unwrap().unwrap();
        assert_eq!(saved.id, package);
        assert!(saved.ledger.is_retired(dropped.local()));
        assert!(saved.records.iter().all(|record| record.key != dropped));
    }
}
