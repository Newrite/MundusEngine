use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write};
use std::sync::Arc;

use serde_json::{Map, Number, Value};

use crate::resident::{ArenaBuilder, Cell, Span};
use crate::{
    COMPONENTS_FIELD, DeclaredReference, Error, Field, FieldKind, LocalId, PackageId, PackedKey,
    RecordKey, Registry, Schema, SchemaId, SymbolId,
};

use super::wire::{MAX_DEPTH, Reader, StringWriter, Strings, Writer, err, small};

type PackageSlots<'a> = BTreeMap<&'a PackageId, u32>;

pub(super) struct Encoder<'a, 'symbols> {
    pub strings: &'symbols mut StringWriter,
    pub packages: &'a PackageSlots<'a>,
}

impl Encoder<'_, '_> {
    pub fn fields(
        &mut self,
        out: &mut Writer,
        schema: &[Field],
        body: &Map<String, Value>,
        depth: usize,
    ) -> Result<(), Error> {
        check_depth(depth)?;
        let mut present: Vec<_> = schema
            .iter()
            .filter_map(|field| body.get(field.name.as_ref()).map(|value| (field, value)))
            .collect();
        present.sort_unstable_by_key(|(field, _)| field.id);
        out.count(present.len())?;
        for (field, value) in present {
            out.u16(field.id);
            self.value(out, &field.kind, value, depth + 1)?;
        }
        Ok(())
    }

    pub fn value(
        &mut self,
        out: &mut Writer,
        kind: &FieldKind,
        value: &Value,
        depth: usize,
    ) -> Result<(), Error> {
        check_depth(depth)?;
        let wrong = || err("field value does not match the compiled descriptor");
        match kind {
            FieldKind::Bool => out.bool(value.as_bool().ok_or_else(wrong)?),
            FieldKind::Text => out.u32(self.strings.intern(value.as_str().ok_or_else(wrong)?)?),
            FieldKind::U16 { min, max } => {
                let integer = value.as_u64().ok_or_else(wrong)?;
                if !(u64::from(*min)..=u64::from(*max)).contains(&integer) {
                    return Err(wrong());
                }
                out.u16(integer as u16);
            }
            FieldKind::U32 { min, max } => {
                let integer = value.as_u64().ok_or_else(wrong)?;
                if !(u64::from(*min)..=u64::from(*max)).contains(&integer) {
                    return Err(wrong());
                }
                out.u32(integer as u32);
            }
            FieldKind::F32 { min, max } => {
                let float = value.as_f64().ok_or_else(wrong)? as f32;
                if !(*min..=*max).contains(&float) {
                    return Err(wrong());
                }
                out.f32(float);
            }
            FieldKind::Enum(variants) => {
                let text = value.as_str().ok_or_else(wrong)?;
                let ordinal = variants
                    .iter()
                    .position(|variant| variant.as_ref() == text)
                    .ok_or_else(wrong)?;
                out.u32(small(ordinal)?);
            }
            FieldKind::Reference(_) => write_key(
                out,
                self.packages,
                &value.as_str().ok_or_else(wrong)?.parse()?,
            )?,
            FieldKind::Struct(fields) => {
                self.fields(out, fields, value.as_object().ok_or_else(wrong)?, depth + 1)?;
            }
            FieldKind::List { item, min, max } => {
                let items = value.as_array().ok_or_else(wrong)?;
                if !(*min as usize..=*max as usize).contains(&items.len()) {
                    return Err(wrong());
                }
                out.count(items.len())?;
                for value in items {
                    self.value(out, item, value, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    pub fn record(
        &mut self,
        out: &mut Writer,
        schemas: &BTreeMap<&SchemaId, u32>,
        registry: &Registry,
        schema: &Schema,
        body: &Value,
    ) -> Result<(), Error> {
        let body = body
            .as_object()
            .ok_or_else(|| err("record body is not an object"))?;
        self.fields(out, &schema.fields, body, 0)?;
        let Some(components) = body.get(COMPONENTS_FIELD) else {
            out.u32(0);
            return Ok(());
        };
        let components = components
            .as_object()
            .ok_or_else(|| err("record components are not an object"))?;
        out.count(components.len())?;
        let mut sorted: Vec<_> = components.iter().collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (id, fields) in sorted {
            let component = registry
                .get(id)
                .ok_or_else(|| err(format!("unknown component {id}")))?;
            let slot = schemas
                .get(&component.id)
                .ok_or_else(|| err(format!("missing descriptor or import for component {id}")))?;
            out.u32(*slot);
            let fields = fields
                .as_object()
                .ok_or_else(|| err(format!("component {id} is not an object")))?;
            self.fields(out, &component.fields, fields, 0)?;
        }
        Ok(())
    }
}

enum Scalar<'a> {
    Bool(bool),
    Integer(u32),
    Float(f32),
    Text(&'a str),
    Enum(u32, &'a str),
}

impl Scalar<'_> {
    fn document(self) -> Value {
        match self {
            Self::Bool(value) => Value::Bool(value),
            Self::Integer(value) => Value::Number(value.into()),
            Self::Float(value) => Value::Number(
                Number::from_f64(f64::from(value)).expect("finite binary32 was checked"),
            ),
            Self::Text(value) | Self::Enum(_, value) => Value::String(value.to_owned()),
        }
    }
}

fn scalar<'a>(
    input: &mut Reader<'_>,
    kind: &'a FieldKind,
    strings: &'a Strings,
) -> Result<Scalar<'a>, Error> {
    let out_of_range = || err("value out of descriptor range");
    Ok(match kind {
        FieldKind::Bool => Scalar::Bool(input.bool()?),
        FieldKind::Text => Scalar::Text(strings.get(input.u32()?)?),
        FieldKind::U16 { min, max } => {
            let value = input.u16()?;
            if !(*min..=*max).contains(&value) {
                return Err(out_of_range());
            }
            Scalar::Integer(value.into())
        }
        FieldKind::U32 { min, max } => {
            let value = input.u32()?;
            if !(*min..=*max).contains(&value) {
                return Err(out_of_range());
            }
            Scalar::Integer(value)
        }
        FieldKind::F32 { min, max } => {
            let value = input.f32()?;
            if !(*min..=*max).contains(&value) {
                return Err(out_of_range());
            }
            Scalar::Float(value)
        }
        FieldKind::Enum(variants) => {
            let ordinal = input.u32()?;
            let name = variants
                .get(ordinal as usize)
                .ok_or_else(|| err("invalid enum ordinal"))?;
            Scalar::Enum(ordinal, name)
        }
        _ => return Err(err("expected a scalar field kind")),
    })
}

pub(super) fn decode_default(
    input: &mut Reader<'_>,
    kind: &FieldKind,
    strings: &Strings,
    depth: usize,
) -> Result<Value, Error> {
    check_depth(depth)?;
    Ok(scalar(input, kind, strings)?.document())
}

#[derive(Clone, Copy)]
struct WireKey {
    package: u32,
    local: LocalId,
}

fn read_wire_key(input: &mut Reader<'_>) -> Result<WireKey, Error> {
    Ok(WireKey {
        package: input.u32()?,
        local: LocalId::new(input.u32()?).ok_or_else(|| err("record local ID is zero"))?,
    })
}

impl WireKey {
    fn stable(self, packages: &[PackageId]) -> Result<RecordKey, Error> {
        let package = packages
            .get(self.package as usize)
            .ok_or_else(|| err(format!("invalid package slot {}", self.package)))?;
        Ok(RecordKey::new(package.clone(), self.local))
    }
}

// All readers share this walker and therefore admit the same value encodings.
// The first admission pass retains only link metadata. The second pass writes
// effective bodies into the arena, and Tools may explicitly request documents.
trait Sink {
    type Value;
    type Fields;
    type List;
    type Components;

    fn scalar(&mut self, value: Scalar<'_>) -> Result<Self::Value, Error>;
    fn reference(
        &mut self,
        value: WireKey,
        target: &SchemaId,
        field: u16,
        path: &dyn fmt::Display,
    ) -> Result<Self::Value, Error>;
    fn begin_fields(&mut self, count: usize) -> Result<Self::Fields, Error>;
    fn put_field(
        &mut self,
        fields: &mut Self::Fields,
        index: usize,
        slot: u16,
        field: &Field,
        value: Self::Value,
    );
    fn structure(&mut self, fields: Self::Fields) -> Self::Value;
    fn begin_list(&mut self, count: usize) -> Result<Self::List, Error>;
    fn put_item(&mut self, list: &mut Self::List, index: usize, value: Self::Value);
    fn end_list(&mut self, list: Self::List) -> Self::Value;
    fn begin_components(&mut self, count: usize) -> Result<Self::Components, Error>;
    fn put_component(
        &mut self,
        components: &mut Self::Components,
        index: usize,
        local_slot: u32,
        schema: &Schema,
        fields: Self::Fields,
    );
}

pub(super) struct Decoder<'a> {
    pub strings: &'a Strings,
    pub available: &'a [&'a Schema],
    pub packages: &'a [PackageId],
    /// Present during the first pass, for both runtime and owned imports.
    pub allowed_packages: Option<&'a [bool]>,
}

impl Decoder<'_> {
    fn fields<S: Sink>(
        &self,
        sink: &mut S,
        input: &mut Reader<'_>,
        fields: &[Field],
        depth: usize,
        path: &dyn fmt::Display,
    ) -> Result<S::Fields, Error> {
        check_depth(depth)?;
        let count = input.count(3)?;
        if count > fields.len() {
            return Err(err("object contains more fields than declared"));
        }
        let mut object = sink.begin_fields(count)?;
        let mut previous = 0;
        let mut next = 0;
        for index in 0..count {
            let id = input.u16()?;
            if id <= previous {
                return Err(err("duplicate or noncanonical field ID order"));
            }
            previous = id;
            while fields.get(next).is_some_and(|field| field.id < id) {
                if !fields[next].optional {
                    return Err(err(format!(
                        "missing required field {path}.{}",
                        fields[next].name
                    )));
                }
                next += 1;
            }
            let field = fields
                .get(next)
                .filter(|field| field.id == id)
                .ok_or_else(|| err(format!("unknown field ID {id} below {path}")))?;
            let slot = next as u16;
            next += 1;
            let value = self.value(
                sink,
                input,
                &field.kind,
                depth + 1,
                field.id,
                &format_args!("{path}.{}", field.name),
            )?;
            sink.put_field(&mut object, index, slot, field, value);
        }
        if let Some(field) = fields[next..].iter().find(|field| !field.optional) {
            return Err(err(format!("missing required field {path}.{}", field.name)));
        }
        Ok(object)
    }

    fn value<S: Sink>(
        &self,
        sink: &mut S,
        input: &mut Reader<'_>,
        kind: &FieldKind,
        depth: usize,
        field: u16,
        path: &dyn fmt::Display,
    ) -> Result<S::Value, Error> {
        check_depth(depth)?;
        match kind {
            FieldKind::Reference(target) => {
                let key = read_wire_key(input)?;
                if key.package as usize >= self.packages.len() {
                    return Err(err(format!("{path}: invalid package slot {}", key.package)));
                }
                if self
                    .allowed_packages
                    .is_some_and(|allowed| !allowed[key.package as usize])
                {
                    return Err(err(format!(
                        "{path}: uses key {} from an undeclared package dependency",
                        key.stable(self.packages)?,
                    )));
                }
                sink.reference(key, target, field, path)
            }
            FieldKind::Struct(fields) => {
                let object = self.fields(sink, input, fields, depth + 1, path)?;
                Ok(sink.structure(object))
            }
            FieldKind::List { item, min, max } => {
                let count = input.count(1)?;
                if !(*min as usize..=*max as usize).contains(&count) {
                    return Err(err(format!(
                        "field {path} requires [{min}, {max}] elements, found {count}"
                    )));
                }
                let mut list = sink.begin_list(count)?;
                for index in 0..count {
                    let value = self.value(
                        sink,
                        input,
                        item,
                        depth + 1,
                        field,
                        &format_args!("{path}[{index}]"),
                    )?;
                    sink.put_item(&mut list, index, value);
                }
                Ok(sink.end_list(list))
            }
            _ => sink.scalar(scalar(input, kind, self.strings)?),
        }
    }

    fn record<S: Sink>(
        &self,
        bytes: &[u8],
        schema: &Schema,
        sink: &mut S,
    ) -> Result<(S::Fields, S::Components), Error> {
        let mut body = Reader::new(bytes);
        let mut previous = None;
        let fields = self.fields(sink, &mut body, &schema.fields, 0, &schema.id)?;
        let count = body.count(8)?;
        let mut components = sink.begin_components(count)?;
        let mut required = schema.required_components()?.peekable();
        for index in 0..count {
            let slot = body.u32()?;
            if previous.is_some_and(|last| slot <= last) {
                return Err(err("duplicate or noncanonical component slot order"));
            }
            previous = Some(slot);
            let component = self
                .available
                .get(slot as usize)
                .ok_or_else(|| err(format!("invalid component schema slot {slot}")))?;
            schema.check_component(component)?;
            if let Some(&next) = required.peek() {
                match next.cmp(&component.id) {
                    std::cmp::Ordering::Less => return Err(schema.missing_required_component(next)),
                    std::cmp::Ordering::Equal => {
                        required.next();
                    }
                    std::cmp::Ordering::Greater => {}
                }
            }
            let object = self.fields(
                sink,
                &mut body,
                &component.fields,
                0,
                &format_args!("{}.{COMPONENTS_FIELD}.{}", schema.id, component.id),
            )?;
            sink.put_component(&mut components, index, slot, component, object);
        }
        if let Some(next) = required.next() {
            return Err(schema.missing_required_component(next));
        }
        body.finish()?;
        Ok((fields, components))
    }

    pub fn document(&self, bytes: &[u8], schema: &Schema) -> Result<Value, Error> {
        let (mut object, components) = self.record(bytes, schema, &mut Document(self.packages))?;
        if !components.is_empty() {
            object.insert(COMPONENTS_FIELD.to_owned(), Value::Object(components));
        }
        Ok(Value::Object(object))
    }

    pub fn references(
        &self,
        bytes: &[u8],
        schema: &Schema,
        paths: &mut ReferencePaths,
    ) -> Result<Vec<DeclaredReference>, Error> {
        let mut links = Links {
            packages: self.packages,
            paths,
            references: Vec::new(),
        };
        self.record(bytes, schema, &mut links)?;
        Ok(links.references)
    }

    pub fn resident(
        &self,
        bytes: &[u8],
        schema: &Schema,
        builder: &mut ArenaBuilder,
        packages: &[Option<SymbolId>],
        descriptors: &[u32],
    ) -> Result<(Span, Span), Error> {
        self.record(
            bytes,
            schema,
            &mut Resident {
                builder,
                packages,
                descriptors,
            },
        )
    }
}

struct Document<'a>(&'a [PackageId]);

impl Sink for Document<'_> {
    type Value = Value;
    type Fields = Map<String, Value>;
    type List = Vec<Value>;
    type Components = Self::Fields;

    fn scalar(&mut self, value: Scalar<'_>) -> Result<Value, Error> {
        Ok(value.document())
    }

    fn reference(
        &mut self,
        key: WireKey,
        _: &SchemaId,
        _: u16,
        _: &dyn fmt::Display,
    ) -> Result<Value, Error> {
        Ok(Value::String(key.stable(self.0)?.to_string()))
    }

    fn begin_fields(&mut self, _: usize) -> Result<Self::Fields, Error> {
        Ok(Map::new())
    }

    fn put_field(
        &mut self,
        fields: &mut Self::Fields,
        _: usize,
        _: u16,
        field: &Field,
        value: Value,
    ) {
        fields.insert(field.name.to_string(), value);
    }

    fn structure(&mut self, fields: Self::Fields) -> Value {
        Value::Object(fields)
    }

    fn begin_list(&mut self, count: usize) -> Result<Self::List, Error> {
        Ok(Vec::with_capacity(count))
    }

    fn put_item(&mut self, list: &mut Self::List, _: usize, value: Value) {
        list.push(value);
    }

    fn end_list(&mut self, list: Self::List) -> Value {
        Value::Array(list)
    }

    fn begin_components(&mut self, _: usize) -> Result<Self::Components, Error> {
        Ok(Map::new())
    }

    fn put_component(
        &mut self,
        components: &mut Self::Components,
        _: usize,
        _: u32,
        schema: &Schema,
        fields: Self::Fields,
    ) {
        components.insert(schema.id.to_string(), Value::Object(fields));
    }
}

#[derive(Default)]
pub(super) struct ReferencePaths {
    paths: HashSet<Arc<str>>,
    scratch: String,
}

impl ReferencePaths {
    fn intern(&mut self, path: &dyn fmt::Display) -> Arc<str> {
        self.scratch.clear();
        write!(&mut self.scratch, "{path}").expect("writing to a String is infallible");
        if let Some(path) = self.paths.get(self.scratch.as_str()) {
            return path.clone();
        }
        let path: Arc<str> = self.scratch.as_str().into();
        self.paths.insert(path.clone());
        path
    }
}

struct Links<'a> {
    packages: &'a [PackageId],
    paths: &'a mut ReferencePaths,
    references: Vec<DeclaredReference>,
}

impl Sink for Links<'_> {
    type Value = ();
    type Fields = ();
    type List = ();
    type Components = ();

    fn scalar(&mut self, _: Scalar<'_>) -> Result<(), Error> {
        Ok(())
    }

    fn reference(
        &mut self,
        key: WireKey,
        target: &SchemaId,
        field: u16,
        path: &dyn fmt::Display,
    ) -> Result<(), Error> {
        self.references.push(DeclaredReference {
            field,
            target: key.stable(self.packages)?,
            target_schema: target.clone(),
            path: self.paths.intern(path),
        });
        Ok(())
    }

    fn begin_fields(&mut self, _: usize) -> Result<(), Error> {
        Ok(())
    }
    fn put_field(&mut self, _: &mut (), _: usize, _: u16, _: &Field, _: ()) {}
    fn structure(&mut self, _: ()) {}
    fn begin_list(&mut self, _: usize) -> Result<(), Error> {
        Ok(())
    }
    fn put_item(&mut self, _: &mut (), _: usize, _: ()) {}
    fn end_list(&mut self, _: ()) {}
    fn begin_components(&mut self, _: usize) -> Result<(), Error> {
        Ok(())
    }
    fn put_component(&mut self, _: &mut (), _: usize, _: u32, _: &Schema, _: ()) {}
}

struct Resident<'a> {
    builder: &'a mut ArenaBuilder,
    packages: &'a [Option<SymbolId>],
    descriptors: &'a [u32],
}

impl Sink for Resident<'_> {
    type Value = Cell;
    type Fields = Span;
    type List = Span;
    type Components = Span;

    fn scalar(&mut self, value: Scalar<'_>) -> Result<Cell, Error> {
        Ok(match value {
            Scalar::Bool(value) => Cell::bool(value),
            Scalar::Integer(value) => Cell::integer(value),
            Scalar::Float(value) => Cell::float(value),
            Scalar::Text(value) => Cell::text(self.builder.intern_text(value)?),
            Scalar::Enum(slot, _) => Cell::variant(slot),
        })
    }

    fn reference(
        &mut self,
        key: WireKey,
        _: &SchemaId,
        _: u16,
        _: &dyn fmt::Display,
    ) -> Result<Cell, Error> {
        let package = self.packages[key.package as usize]
            .ok_or_else(|| err("validated reference package has no accepted symbol"))?;
        Ok(Cell::reference(PackedKey {
            package,
            local: key.local,
        }))
    }

    fn begin_fields(&mut self, count: usize) -> Result<Span, Error> {
        self.builder.reserve_fields(count)
    }

    fn put_field(&mut self, fields: &mut Span, index: usize, slot: u16, _: &Field, value: Cell) {
        self.builder.set_field(*fields, index, slot, value);
    }

    fn structure(&mut self, fields: Span) -> Cell {
        Cell::structure(fields)
    }

    fn begin_list(&mut self, count: usize) -> Result<Span, Error> {
        self.builder.reserve_list(count)
    }

    fn put_item(&mut self, list: &mut Span, index: usize, value: Cell) {
        self.builder.set_list_item(*list, index, value);
    }

    fn end_list(&mut self, list: Span) -> Cell {
        Cell::list(list)
    }

    fn begin_components(&mut self, count: usize) -> Result<Span, Error> {
        self.builder.reserve_components(count)
    }

    fn put_component(
        &mut self,
        components: &mut Span,
        index: usize,
        local_slot: u32,
        _: &Schema,
        fields: Span,
    ) {
        self.builder.set_component(
            *components,
            index,
            self.descriptors[local_slot as usize],
            fields,
        );
    }
}

pub(super) fn write_key(
    out: &mut Writer,
    packages: &PackageSlots<'_>,
    key: &RecordKey,
) -> Result<(), Error> {
    let slot = packages
        .get(key.origin())
        .ok_or_else(|| err(format!("undeclared package slot for {key}")))?;
    out.u32(*slot);
    out.u32(key.local().get());
    Ok(())
}

pub(super) fn read_key(input: &mut Reader<'_>, packages: &[PackageId]) -> Result<RecordKey, Error> {
    read_wire_key(input)?.stable(packages)
}

pub(super) fn check_depth(depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(err("descriptor or value nesting too deep"));
    }
    Ok(())
}
