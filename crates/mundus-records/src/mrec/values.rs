use std::collections::BTreeMap;

use serde_json::{Map, Number, Value};

use crate::{
    COMPONENTS_FIELD, Error, Field, FieldKind, LocalId, PackageId, RecordKey, Registry, Schema,
    SchemaId,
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

pub(super) struct Decoder<'a> {
    pub strings: &'a Strings,
    pub packages: &'a [PackageId],
}

impl Decoder<'_> {
    pub fn fields(
        &self,
        input: &mut Reader<'_>,
        fields: &[Field],
        depth: usize,
    ) -> Result<Map<String, Value>, Error> {
        check_depth(depth)?;
        let count = input.count(3)?;
        if count > fields.len() {
            return Err(err("object contains more fields than declared"));
        }
        let mut object = Map::new();
        let mut previous = 0;
        // Descriptors need not retain KDL declaration order. Lookup stays off the frame path.
        for _ in 0..count {
            let id = input.u16()?;
            if id <= previous {
                return Err(err("duplicate or noncanonical field ID order"));
            }
            previous = id;
            let slot = fields
                .binary_search_by_key(&id, |field| field.id)
                .map_err(|_| err(format!("unknown field ID {id}")))?;
            let field = &fields[slot];
            let value = self.value(input, &field.kind, depth + 1)?;
            object.insert(field.name.to_string(), value);
        }
        if let Some(field) = fields
            .iter()
            .find(|field| !field.optional && !object.contains_key(field.name.as_ref()))
        {
            return Err(err(format!("missing required field {}", field.name)));
        }
        Ok(object)
    }

    pub fn value(
        &self,
        input: &mut Reader<'_>,
        kind: &FieldKind,
        depth: usize,
    ) -> Result<Value, Error> {
        check_depth(depth)?;
        let out_of_range = || err("value out of descriptor range");
        Ok(match kind {
            FieldKind::Bool => Value::Bool(input.bool()?),
            FieldKind::Text => Value::String(self.strings.get(input.u32()?)?.to_string()),
            FieldKind::U16 { min, max } => {
                let value = input.u16()?;
                if !(*min..=*max).contains(&value) {
                    return Err(out_of_range());
                }
                Value::Number(value.into())
            }
            FieldKind::U32 { min, max } => {
                let value = input.u32()?;
                if !(*min..=*max).contains(&value) {
                    return Err(out_of_range());
                }
                Value::Number(value.into())
            }
            FieldKind::F32 { min, max } => {
                let value = input.f32()?;
                if !(*min..=*max).contains(&value) {
                    return Err(out_of_range());
                }
                Value::Number(Number::from_f64(f64::from(value)).ok_or_else(out_of_range)?)
            }
            FieldKind::Enum(variants) => Value::String(
                variants
                    .get(input.u32()? as usize)
                    .ok_or_else(|| err("invalid enum ordinal"))?
                    .to_string(),
            ),
            FieldKind::Reference(_) => Value::String(read_key(input, self.packages)?.to_string()),
            FieldKind::Struct(fields) => Value::Object(self.fields(input, fields, depth + 1)?),
            FieldKind::List { item, min, max } => {
                let count = input.count(1)?;
                if !(*min as usize..=*max as usize).contains(&count) {
                    return Err(out_of_range());
                }
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    values.push(self.value(input, item, depth + 1)?);
                }
                Value::Array(values)
            }
        })
    }

    pub fn record(
        &self,
        bytes: &[u8],
        schema: &Schema,
        available: &[&Schema],
    ) -> Result<Value, Error> {
        let mut body = Reader::new(bytes);
        let mut fields = self.fields(&mut body, &schema.fields, 0)?;
        let count = body.count(8)?;
        if count != 0 {
            let mut components = Map::new();
            let mut previous = None;
            for _ in 0..count {
                let slot = body.u32()?;
                if previous.is_some_and(|last| slot <= last) {
                    return Err(err("duplicate or noncanonical component slot order"));
                }
                previous = Some(slot);
                let component = available
                    .get(slot as usize)
                    .ok_or_else(|| err(format!("invalid component schema slot {slot}")))?;
                let object = self.fields(&mut body, &component.fields, 0)?;
                components.insert(component.id.to_string(), Value::Object(object));
            }
            fields.insert(COMPONENTS_FIELD.into(), Value::Object(components));
        }
        body.finish()?;
        Ok(Value::Object(fields))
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
    let slot = input.u32()?;
    let package = packages
        .get(slot as usize)
        .ok_or_else(|| err(format!("invalid package slot {slot}")))?;
    let local = LocalId::new(input.u32()?).ok_or_else(|| err("record local ID is zero"))?;
    Ok(RecordKey::new(package.clone(), local))
}

pub(super) fn check_depth(depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(err("descriptor or value nesting too deep"));
    }
    Ok(())
}
