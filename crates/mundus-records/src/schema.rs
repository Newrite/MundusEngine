use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::identity::intern_name;
use crate::{Error, PackageId, RecordKey, SchemaId};

mod kdl;
pub use kdl::{parse_schema_file, parse_schemas, render_schema_file, render_schemas};

pub const COMPONENTS_FIELD: &str = "$components";

static SCHEMA_ACCESSES: AtomicU64 = AtomicU64::new(0);

/// Diagnostic count of schema and field lookups across generic setup and authoring paths.
pub fn schema_access_count() -> u64 {
    SCHEMA_ACCESSES.load(Ordering::Relaxed)
}

pub(crate) fn count_schema_access() {
    SCHEMA_ACCESSES.fetch_add(1, Ordering::Relaxed);
}

/// The structural contract exported by a package. Its owner is part of its identity.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub id: SchemaId,
    pub owner: PackageId,
    pub version: u32,
    pub kind: SchemaKind,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SchemaKind {
    Record {
        extensions: bool,
        /// Value `true` requires exactly one inline instance.
        components: BTreeMap<SchemaId, bool>,
    },
    Component {
        /// Empty permits any record type that admits this component.
        applies_to: BTreeSet<SchemaId>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub id: u16,
    pub name: Arc<str>,
    pub kind: FieldKind,
    pub optional: bool,
    pub default: Option<Value>,
}

impl Field {
    /// Explicit values take precedence. Storage and authoring retain presence separately.
    pub fn value<'a>(&'a self, object: &'a Map<String, Value>) -> Option<&'a Value> {
        object.get(self.name.as_ref()).or(self.default.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FieldKind {
    Bool,
    Text,
    U16 {
        min: u16,
        max: u16,
    },
    U32 {
        min: u32,
        max: u32,
    },
    F32 {
        min: f32,
        max: f32,
    },
    Enum(Vec<Arc<str>>),
    Reference(SchemaId),
    Struct(Vec<Field>),
    List {
        item: Box<FieldKind>,
        min: u32,
        max: u32,
    },
}

impl FieldKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Text => "text",
            Self::U16 { .. } => "u16",
            Self::U32 { .. } => "u32",
            Self::F32 { .. } => "f32",
            Self::Enum(_) => "enum",
            Self::Reference(_) => "ref",
            Self::Struct(_) => "struct",
            Self::List { .. } => "list",
        }
    }

    fn accepts_scalar(&self, value: &Value) -> bool {
        match self {
            Self::Bool => value.is_boolean(),
            Self::Text => value.is_string(),
            Self::U16 { min, max } => value
                .as_u64()
                .is_some_and(|number| (u64::from(*min)..=u64::from(*max)).contains(&number)),
            Self::U32 { min, max } => value
                .as_u64()
                .is_some_and(|number| (u64::from(*min)..=u64::from(*max)).contains(&number)),
            Self::F32 { min, max } => value
                .as_f64()
                .is_some_and(|number| (*min..=*max).contains(&(number as f32))),
            Self::Enum(cases) => value
                .as_str()
                .is_some_and(|text| cases.iter().any(|case| case.as_ref() == text)),
            _ => false,
        }
    }

    fn collect_types<'a>(&'a self, types: &mut BTreeSet<&'a SchemaId>) {
        match self {
            Self::Reference(id) => {
                types.insert(id);
            }
            Self::Struct(fields) => {
                for field in fields {
                    field.kind.collect_types(types);
                }
            }
            Self::List { item, .. } => item.collect_types(types),
            _ => {}
        }
    }
}

impl Schema {
    pub(crate) fn check_binding_owner<T: RecordType>(&self) -> Result<(), Error> {
        if let Some(owner) = T::OWNER
            && self.owner.as_str() != owner
        {
            return Err(Error::new(format!(
                "binding for {} version {} expects owner {owner}, found {}",
                T::SCHEMA,
                T::VERSION,
                self.owner
            )));
        }
        if !matches!(self.kind, SchemaKind::Record { .. }) {
            return Err(Error::new(format!(
                "binding {} requires a record schema",
                T::SCHEMA
            )));
        }
        Ok(())
    }

    pub(crate) fn check_component(&self, component: &Schema) -> Result<(), Error> {
        let SchemaKind::Record {
            extensions,
            components,
        } = &self.kind
        else {
            return Err(Error::new(format!(
                "component schema {} cannot define a record",
                self.id
            )));
        };
        let SchemaKind::Component { applies_to } = &component.kind else {
            return Err(Error::new(format!(
                "schema {} describes a record, expected a component",
                component.id
            )));
        };
        if !applies_to.is_empty() && !applies_to.contains(&self.id) {
            return Err(Error::new(format!(
                "component {} does not apply to record schema {}",
                component.id, self.id
            )));
        }
        if !extensions && !components.contains_key(&component.id) {
            return Err(Error::new(format!(
                "schema {} does not admit {}",
                self.id, component.id
            )));
        }
        Ok(())
    }

    pub(crate) fn required_components(&self) -> Result<impl Iterator<Item = &SchemaId>, Error> {
        let SchemaKind::Record { components, .. } = &self.kind else {
            return Err(Error::new(format!(
                "component schema {} cannot define a record",
                self.id
            )));
        };
        Ok(components
            .iter()
            .filter_map(|(id, required)| required.then_some(id)))
    }

    pub(crate) fn missing_required_component(&self, id: &SchemaId) -> Error {
        Error::new(format!("schema {} requires component {id}", self.id))
    }

    pub fn field(&self, id: u16) -> Option<&Field> {
        count_schema_access();
        self.fields.iter().find(|field| field.id == id)
    }

    pub fn referenced_types(&self) -> BTreeSet<&SchemaId> {
        let mut types = self.reference_targets();
        match &self.kind {
            SchemaKind::Record { components, .. } => types.extend(components.keys()),
            SchemaKind::Component { applies_to } => types.extend(applies_to),
        }
        types
    }

    fn reference_targets(&self) -> BTreeSet<&SchemaId> {
        let mut types = BTreeSet::new();
        for field in &self.fields {
            field.kind.collect_types(&mut types);
        }
        types
    }

    pub fn import(&self) -> SchemaImport {
        SchemaImport {
            id: self.id.clone(),
            owner: self.owner.clone(),
            version: self.version,
            fingerprint: self.fingerprint(),
        }
    }

    /// The owner and canonical semantic KDL define the exact import fingerprint.
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records.schema.v2");
        hash.update(self.owner.as_str().as_bytes());
        hash.update(&[0]);
        hash.update(render_schemas(std::slice::from_ref(self)).as_bytes());
        *hash.finalize().as_bytes()
    }

    fn normalize(&mut self, names: &mut BTreeSet<Arc<str>>) -> Result<(), Error> {
        if self.version == 0 {
            return Err(Error::new(format!("schema {} has zero version", self.id)));
        }
        self.id.interned(names);
        self.owner.interned(names);
        match &mut self.kind {
            SchemaKind::Record { components, .. } => {
                *components = std::mem::take(components)
                    .into_iter()
                    .map(|(mut id, required)| {
                        id.interned(names);
                        (id, required)
                    })
                    .collect();
            }
            SchemaKind::Component { applies_to } => {
                *applies_to = std::mem::take(applies_to)
                    .into_iter()
                    .map(|mut id| {
                        id.interned(names);
                        id
                    })
                    .collect();
            }
        }
        normalize_fields(&mut self.fields, names)
            .map_err(|error| Error::new(format!("schema {}: {error}", self.id)))
    }
}

fn normalize_fields(fields: &mut [Field], names: &mut BTreeSet<Arc<str>>) -> Result<(), Error> {
    fields.sort_unstable_by_key(|field| field.id);
    let mut ids = BTreeSet::new();
    let mut field_names = BTreeSet::new();
    for field in fields {
        if field.id == 0
            || field.name.is_empty()
            || field.name.as_ref() == COMPONENTS_FIELD
            || !ids.insert(field.id)
            || !field_names.insert(Arc::clone(&field.name))
        {
            return Err(Error::new(format!(
                "invalid or duplicate field {} ({})",
                field.name, field.id
            )));
        }
        intern_name(&mut field.name, names);
        normalize_kind(&mut field.kind, names)
            .map_err(|error| Error::new(format!("field {}: {error}", field.name)))?;
        if let Some(value) = &mut field.default {
            if !field.optional || !field.kind.accepts_scalar(value) {
                return Err(Error::new(format!(
                    "invalid default for field {}",
                    field.name
                )));
            }
            if matches!(field.kind, FieldKind::F32 { .. }) {
                *value = Value::from(normalize_f32(
                    value.as_f64().expect("checked default") as f32
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn normalize_f32(value: f32) -> f32 {
    if value == 0.0 { 0.0 } else { value }
}

fn normalize_kind(kind: &mut FieldKind, names: &mut BTreeSet<Arc<str>>) -> Result<(), Error> {
    match kind {
        FieldKind::U16 { min, max } if *min > *max => Err(Error::new("reversed u16 range")),
        FieldKind::U32 { min, max } if *min > *max => Err(Error::new("reversed u32 range")),
        FieldKind::F32 { min, max } => {
            if !min.is_finite() || !max.is_finite() || *min > *max {
                return Err(Error::new("invalid f32 range"));
            }
            *min = normalize_f32(*min);
            *max = normalize_f32(*max);
            Ok(())
        }
        FieldKind::Enum(cases) => {
            cases.sort_unstable();
            if cases.is_empty() || cases.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(Error::new("enum requires unique cases"));
            }
            for case in cases {
                intern_name(case, names);
            }
            Ok(())
        }
        FieldKind::Reference(id) => {
            id.interned(names);
            Ok(())
        }
        FieldKind::Struct(fields) => normalize_fields(fields, names),
        FieldKind::List { item, min, max } => {
            if *min > *max {
                return Err(Error::new("reversed list length range"));
            }
            normalize_kind(item, names)
        }
        _ => Ok(()),
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SchemaImport {
    pub id: SchemaId,
    pub owner: PackageId,
    pub version: u32,
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Debug, Default)]
pub struct Registry {
    schemas: BTreeMap<SchemaId, Arc<Schema>>,
    names: BTreeSet<Arc<str>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, mut schema: Schema) -> Result<(), Error> {
        if let Some(existing) = self.get(schema.id.as_str()) {
            return Err(Error::new(format!(
                "schema {} from {} conflicts with the schema from {}",
                schema.id, schema.owner, existing.owner
            )));
        }
        schema.normalize(&mut self.names)?;
        self.schemas.insert(schema.id.clone(), Arc::new(schema));
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Schema> {
        count_schema_access();
        // Borrowing the canonical wire name avoids allocating a new SchemaId for a lookup.
        self.schemas.get(id).map(Arc::as_ref)
    }

    pub fn descriptors(&self) -> impl Iterator<Item = &Schema> {
        self.schemas.values().map(Arc::as_ref)
    }

    pub(crate) fn shared_descriptors(&self) -> impl ExactSizeIterator<Item = &Arc<Schema>> {
        self.schemas.values()
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records.registry.v2");
        for schema in self.descriptors() {
            hash.update(&schema.fingerprint());
        }
        *hash.finalize().as_bytes()
    }

    pub fn require(&self, id: &str, version: u32) -> Result<(&SchemaId, &Schema), Error> {
        let schema = self
            .get(id)
            .ok_or_else(|| Error::new(format!("schema {id} is not in the active set")))?;
        if schema.version != version {
            return Err(Error::new(format!(
                "unsupported schema {id} version {version}; available version is {}",
                schema.version
            )));
        }
        Ok((&schema.id, schema))
    }

    /// Resolve a consumer binding against this snapshot's accepted descriptors.
    pub fn require_binding<T: RecordType>(&self) -> Result<&Schema, Error> {
        let (_, schema) = self.require(T::SCHEMA, T::VERSION)?;
        schema.check_binding_owner::<T>()?;
        Ok(schema)
    }
    pub fn validate_import(&self, import: &SchemaImport) -> Result<&Schema, Error> {
        let (_, schema) = self
            .require(import.id.as_str(), import.version)
            .map_err(|error| {
                Error::new(format!(
                    "schema import {} from {} version {}: {error}",
                    import.id, import.owner, import.version,
                ))
            })?;
        if schema.owner != import.owner {
            return Err(Error::new(format!(
                "schema import {} expects owner {}, found {}",
                import.id, import.owner, schema.owner
            )));
        }
        let actual = schema.fingerprint();
        if actual != import.fingerprint {
            return Err(Error::new(format!(
                "schema import {} from {} version {} expects fingerprint {}, found {}",
                import.id,
                import.owner,
                import.version,
                blake3::Hash::from(import.fingerprint).to_hex(),
                blake3::Hash::from(actual).to_hex(),
            )));
        }
        Ok(schema)
    }

    /// Check descriptor links after all of the profile's imports have been resolved.
    pub fn validate_links(&self) -> Result<(), Error> {
        for schema in self.descriptors() {
            for target in schema.reference_targets() {
                self.expect_kind(schema, target, true)?;
            }
            match &schema.kind {
                SchemaKind::Record { components, .. } => {
                    for id in components.keys() {
                        self.component(schema, id.as_str())?;
                    }
                }
                SchemaKind::Component { applies_to } => {
                    for id in applies_to {
                        self.expect_kind(schema, id, true)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn expect_kind<'a>(
        &'a self,
        requester: &Schema,
        id: &SchemaId,
        record: bool,
    ) -> Result<&'a Schema, Error> {
        let target = self.get(id.as_str()).ok_or_else(|| {
            Error::new(format!(
                "schema {} from {} requires missing schema {id}",
                requester.id, requester.owner,
            ))
        })?;
        if matches!(target.kind, SchemaKind::Record { .. }) != record {
            return Err(Error::new(format!(
                "schema {} links to {id} of the wrong kind",
                requester.id,
            )));
        }
        Ok(target)
    }

    fn component<'a>(&'a self, record: &Schema, id: &str) -> Result<&'a Schema, Error> {
        let component = self.get(id).ok_or_else(|| {
            Error::new(format!(
                "record schema {} has unknown component {id}",
                record.id
            ))
        })?;
        record.check_component(component)?;
        Ok(component)
    }

    /// Validate authoring and convert each f32 to its binary32 value while keeping presence.
    pub fn normalize_body(
        &self,
        id: &str,
        version: u32,
        value: &mut Value,
    ) -> Result<Vec<DeclaredReference>, Error> {
        let edges = self.references(id, version, value)?;
        let (_, schema) = self.require(id, version)?;
        let body = value.as_object_mut().expect("checked record body");
        normalize_body_fields(&schema.fields, body);
        if let Some(components) = body.get_mut(COMPONENTS_FIELD) {
            for (id, value) in components.as_object_mut().expect("checked components") {
                let schema = self.get(id).expect("checked component type");
                normalize_body_fields(
                    &schema.fields,
                    value.as_object_mut().expect("checked component body"),
                );
            }
        }
        Ok(edges)
    }
    pub fn references(
        &self,
        id: &str,
        version: u32,
        value: &Value,
    ) -> Result<Vec<DeclaredReference>, Error> {
        let (_, schema) = self.require(id, version)?;
        let mut edges = Vec::new();
        let body = validate_object(&schema.fields, value, &id, true, &mut edges)?;
        let included = body
            .get(COMPONENTS_FIELD)
            .map(|value| {
                value
                    .as_object()
                    .ok_or_else(|| Error::new(format!("schema {id} requires a component object")))
            })
            .transpose()?;
        if let Some(missing) = schema.required_components()?.find(|component| {
            !included.is_some_and(|values| values.contains_key(component.as_str()))
        }) {
            return Err(schema.missing_required_component(missing));
        }
        for (component_id, value) in included.into_iter().flatten() {
            let component = self.component(schema, component_id)?;

            validate_object(
                &component.fields,
                value,
                &format_args!("{id}.{COMPONENTS_FIELD}.{component_id}"),
                false,
                &mut edges,
            )?;
        }
        Ok(edges)
    }
}

fn normalize_body_fields(fields: &[Field], object: &mut Map<String, Value>) {
    for field in fields {
        if let Some(value) = object.get_mut(field.name.as_ref()) {
            normalize_body_value(&field.kind, value);
        }
    }
}

fn normalize_body_value(kind: &FieldKind, value: &mut Value) {
    match kind {
        FieldKind::F32 { .. } => {
            *value = Value::from(normalize_f32(value.as_f64().expect("checked number") as f32));
        }
        FieldKind::Struct(fields) => {
            normalize_body_fields(fields, value.as_object_mut().expect("checked struct"));
        }
        FieldKind::List { item, .. } => {
            for value in value.as_array_mut().expect("checked list") {
                normalize_body_value(item, value);
            }
        }
        _ => {}
    }
}
fn validate_object<'a>(
    fields: &[Field],
    value: &'a Value,
    path: &dyn fmt::Display,
    allow_components: bool,
    edges: &mut Vec<DeclaredReference>,
) -> Result<&'a Map<String, Value>, Error> {
    let object = value
        .as_object()
        .ok_or_else(|| Error::new(format!("{path} requires an object")))?;
    for name in object.keys() {
        if !(allow_components && name == COMPONENTS_FIELD)
            && !fields.iter().any(|field| field.name.as_ref() == name)
        {
            return Err(Error::new(format!("unknown field {path}.{name}")));
        }
    }
    for field in fields {
        if let Some(value) = object.get(field.name.as_ref()) {
            validate_value(
                &field.kind,
                field.id,
                value,
                &format_args!("{path}.{}", field.name),
                edges,
            )?;
        } else if !field.optional {
            return Err(Error::new(format!(
                "required field {path}.{} is absent",
                field.name
            )));
        }
    }
    Ok(object)
}

fn validate_value(
    kind: &FieldKind,
    field: u16,
    value: &Value,
    path: &dyn fmt::Display,
    edges: &mut Vec<DeclaredReference>,
) -> Result<(), Error> {
    let invalid = || Error::new(format!("field {path} requires {}", kind.label()));
    match kind {
        FieldKind::Reference(id) => {
            let target = value
                .as_str()
                .ok_or_else(invalid)?
                .parse::<RecordKey>()
                .map_err(|error| Error::new(format!("field {path}: {error}")))?;
            edges.push(DeclaredReference {
                field,
                target,
                target_schema: id.clone(),
                path: path.to_string().into(),
            });
        }
        FieldKind::Struct(fields) => {
            validate_object(fields, value, path, false, edges)?;
        }
        FieldKind::List { item, min, max } => {
            let items = value.as_array().ok_or_else(invalid)?;
            if u32::try_from(items.len()).is_err() || !(*min..=*max).contains(&(items.len() as u32))
            {
                return Err(Error::new(format!(
                    "field {path} requires [{min}, {max}] elements, found {}",
                    items.len()
                )));
            }
            for (index, value) in items.iter().enumerate() {
                validate_value(item, field, value, &format_args!("{path}[{index}]"), edges)?;
            }
        }
        _ if !kind.accepts_scalar(value) => return Err(invalid()),
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeclaredReference {
    pub field: u16,
    pub target: RecordKey,
    pub target_schema: SchemaId,
    pub path: Arc<str>,
}

pub trait RecordType {
    const SCHEMA: &'static str;
    const VERSION: u32 = 1;
    const OWNER: Option<&'static str> = None;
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
