use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::{Error, RecordKey, SchemaId};

/// One version of a type declared by its native subsystem or game module.
#[derive(Clone, Copy, Debug)]
pub struct Schema {
    pub id: &'static str,
    pub version: u32,
    pub fields: &'static [Field],
    pub validate: fn(&Value) -> Result<(), String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub id: u16,
    pub name: &'static str,
    pub kind: FieldKind,
    pub optional: bool,
}

/// Kinds understood by the common inspector and the link index.
///
/// Json holds owner-validated compound values. Record links are declared separately as
/// Reference or ReferenceList, so opaque values cannot hide edges from the resolver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldKind {
    Bool,
    Text,
    U16,
    U32,
    FiniteF32,
    Color,
    Json,
    Reference(&'static str),
    ReferenceList(&'static str),
}

impl FieldKind {
    pub(crate) fn target_schema(self) -> Option<&'static str> {
        match self {
            Self::Reference(schema) | Self::ReferenceList(schema) => Some(schema),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Text => "text",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::FiniteF32 => "finite-f32",
            Self::Color => "linear-rgb",
            Self::Json => "json",
            Self::Reference(_) => "reference",
            Self::ReferenceList(_) => "reference-list",
        }
    }

    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Bool => value.is_boolean(),
            Self::Text | Self::Reference(_) => value.is_string(),
            Self::U16 => value.as_u64().is_some_and(|n| u16::try_from(n).is_ok()),
            Self::U32 => value.as_u64().is_some_and(|n| u32::try_from(n).is_ok()),
            Self::FiniteF32 => finite_f32(value).is_some(),
            Self::Color => value.as_array().is_some_and(|items| {
                items.len() == 3 && items.iter().all(|item| finite_f32(item).is_some())
            }),
            Self::Json => true,
            Self::ReferenceList(_) => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
        }
    }
}

fn finite_f32(value: &Value) -> Option<f32> {
    let value = value.as_f64()? as f32;
    value.is_finite().then_some(value)
}

impl Schema {
    pub fn field(&self, id: u16) -> Option<&Field> {
        self.fields.iter().find(|field| field.id == id)
    }

    fn validate_descriptor(&self) -> Result<SchemaId, Error> {
        let id = self.id.parse()?;
        if self.version == 0 {
            return Err(Error::new(format!("schema {id} has a zero version")));
        }
        let mut names = BTreeSet::new();
        let mut tags = BTreeSet::new();
        for field in self.fields {
            if field.id == 0
                || field.name.is_empty()
                || !names.insert(field.name)
                || !tags.insert(field.id)
            {
                return Err(Error::new(format!(
                    "schema {id} has invalid or duplicate field {} ({})",
                    field.name, field.id
                )));
            }
            if let Some(target) = field.kind.target_schema() {
                target.parse::<SchemaId>()?;
            }
        }
        Ok(id)
    }

    /// Schema/field semantics that are enforced by the callback use this version
    /// as their compatibility declaration.
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records.schema.v1");
        hash_text(&mut hash, self.id);
        hash.update(&self.version.to_le_bytes());
        let mut fields: Vec<_> = self.fields.iter().collect();
        fields.sort_unstable_by_key(|field| field.id);
        for field in fields {
            hash.update(&field.id.to_le_bytes());
            hash.update(&[u8::from(field.optional)]);
            hash_text(&mut hash, field.name);
            hash_text(&mut hash, field.kind.label());
            if let Some(target) = field.kind.target_schema() {
                hash_text(&mut hash, target);
            }
        }
        *hash.finalize().as_bytes()
    }

    fn references(&self, value: &Value) -> Result<Vec<DeclaredReference>, Error> {
        let object = value
            .as_object()
            .ok_or_else(|| Error::new(format!("schema {} requires an object", self.id)))?;
        for name in object.keys() {
            if self.fields.iter().all(|field| field.name != name) {
                return Err(Error::new(format!(
                    "unknown field {name:?} in schema {}",
                    self.id
                )));
            }
        }
        let mut references = Vec::new();
        for field in self.fields {
            let Some(value) = object.get(field.name) else {
                if field.optional {
                    continue;
                }
                return Err(Error::new(format!(
                    "required field {}.{} is absent",
                    self.id, field.name
                )));
            };
            if value.is_null() && field.optional {
                continue;
            }
            if !field.kind.accepts(value) {
                return Err(Error::new(format!(
                    "field {}.{} requires {}",
                    self.id,
                    field.name,
                    field.kind.label()
                )));
            }
            let mut add = |value: &Value| -> Result<(), Error> {
                let target = value
                    .as_str()
                    .ok_or_else(|| Error::new("expected a record key"))?
                    .parse::<RecordKey>()
                    .map_err(|error| Error::new(format!("{}.{}: {error}", self.id, field.name)))?;
                references.push(DeclaredReference {
                    field: field.id,
                    target,
                });
                Ok(())
            };
            match field.kind {
                FieldKind::Reference(_) => add(value)?,
                FieldKind::ReferenceList(_) => {
                    for member in value.as_array().into_iter().flatten() {
                        add(member)?;
                    }
                }
                _ => {}
            }
        }
        references.sort_by_key(|edge| edge.field);
        (self.validate)(value)
            .map_err(|reason| Error::new(format!("schema {}: {reason}", self.id)))?;
        Ok(references)
    }
}

fn hash_text(hash: &mut blake3::Hasher, text: &str) {
    hash.update(&(text.len() as u64).to_le_bytes());
    hash.update(text.as_bytes());
}

#[derive(Clone, Debug, Default)]
pub struct Registry {
    schemas: BTreeMap<&'static str, (SchemaId, Schema)>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, schema: Schema) -> Result<(), Error> {
        let id = schema.validate_descriptor()?;
        if self.schemas.contains_key(schema.id) {
            return Err(Error::new(format!("duplicate schema registration {id}")));
        }
        self.schemas.insert(schema.id, (id, schema));
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Schema> {
        self.schemas.get(id).map(|(_, schema)| schema)
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records.registry.v1");
        for (_, schema) in self.schemas.values() {
            hash.update(&schema.fingerprint());
        }
        *hash.finalize().as_bytes()
    }

    pub fn references(
        &self,
        schema: &str,
        version: u32,
        value: &Value,
    ) -> Result<Vec<DeclaredReference>, Error> {
        let (_, schema) = self.require(schema, version)?;
        schema.references(value)
    }

    pub(crate) fn require(&self, id: &str, version: u32) -> Result<(&SchemaId, &Schema), Error> {
        let (key, schema) = self.schemas.get(id).ok_or_else(|| {
            Error::new(format!(
                "schema {id} is not registered; check the required module"
            ))
        })?;
        if schema.version != version {
            return Err(Error::new(format!(
                "unsupported schema {id} version {version}; current version is {}",
                schema.version
            )));
        }
        Ok((key, schema))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredReference {
    pub field: u16,
    pub target: RecordKey,
}

pub trait RecordType {
    const SCHEMA: &'static str;
}

/// A durable typed link. Resolve it in the active snapshot to obtain a handle.
pub struct RecordRef<T> {
    key: RecordKey,
    marker: PhantomData<fn() -> T>,
}

impl<T> RecordRef<T> {
    pub fn new(key: RecordKey) -> Self {
        Self {
            key,
            marker: PhantomData,
        }
    }

    pub fn key(&self) -> &RecordKey {
        &self.key
    }
}

impl<T> Clone for RecordRef<T> {
    fn clone(&self) -> Self {
        Self::new(self.key.clone())
    }
}

impl<T> Eq for RecordRef<T> {}

impl<T> PartialEq for RecordRef<T> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<T> fmt::Debug for RecordRef<T> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.key, out)
    }
}

impl<T> Serialize for RecordRef<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.key.serialize(serializer)
    }
}

impl<'de, T> Deserialize<'de> for RecordRef<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        RecordKey::deserialize(deserializer).map(Self::new)
    }
}
