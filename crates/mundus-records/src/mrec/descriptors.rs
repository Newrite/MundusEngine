use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, Field, FieldKind, PackageId, Schema, SchemaId, SchemaImport, SchemaKind};

use super::values::{Decoder, Encoder, check_depth};
use super::wire::{Reader, StringWriter, Strings, Writer, err};

pub(super) enum Descriptor<'a> {
    Owned(&'a Schema),
    Imported(&'a SchemaImport),
}

impl Descriptor<'_> {
    pub fn id(&self) -> &SchemaId {
        match self {
            Self::Owned(schema) => &schema.id,
            Self::Imported(import) => &import.id,
        }
    }

    fn identity(&self) -> (&PackageId, u32) {
        match self {
            Self::Owned(schema) => (&schema.owner, schema.version),
            Self::Imported(import) => (&import.owner, import.version),
        }
    }
}

pub(super) fn write(
    index: &[Descriptor<'_>],
    packages: &BTreeMap<&PackageId, u32>,
    strings: &mut StringWriter,
) -> Result<Writer, Error> {
    let mut out = Writer::default();
    out.count(index.len())?;
    for descriptor in index {
        let (owner, version) = descriptor.identity();
        if version == 0 {
            return Err(err(format!(
                "zero descriptor version for {}",
                descriptor.id()
            )));
        }
        out.u32(strings.intern(descriptor.id().as_str())?);
        out.u32(*packages.get(owner).ok_or_else(|| {
            err(format!(
                "schema {} owner {owner} is not a dependency",
                descriptor.id()
            ))
        })?);
        out.u32(version);
        match descriptor {
            Descriptor::Owned(schema) => {
                match &schema.kind {
                    SchemaKind::Record {
                        extensions,
                        components,
                    } => {
                        out.u8(0);
                        out.bool(*extensions);
                        out.count(components.len())?;
                        for (id, required) in components {
                            out.u32(strings.intern(id.as_str())?);
                            out.bool(*required);
                        }
                    }
                    SchemaKind::Component { applies_to } => {
                        out.u8(1);
                        out.count(applies_to.len())?;
                        for id in applies_to {
                            out.u32(strings.intern(id.as_str())?);
                        }
                    }
                }
                write_fields(&mut out, &schema.fields, strings, 0)?;
            }
            Descriptor::Imported(import) => {
                out.u8(2);
                out.bytes(&import.fingerprint);
            }
        }
    }
    Ok(out)
}

fn write_fields(
    out: &mut Writer,
    fields: &[Field],
    strings: &mut StringWriter,
    depth: usize,
) -> Result<(), Error> {
    check_depth(depth)?;
    let mut fields: Vec<_> = fields.iter().collect();
    fields.sort_unstable_by_key(|field| field.id);
    out.count(fields.len())?;
    for field in fields {
        out.u16(field.id);
        out.u32(strings.intern(&field.name)?);
        out.bool(field.optional);
        write_kind(out, &field.kind, strings, depth + 1)?;
        out.bool(field.default.is_some());
        if let Some(value) = &field.default {
            scalar_default(&field.kind, field.optional)?;
            Encoder {
                strings,
                packages: &BTreeMap::new(),
            }
            .value(out, &field.kind, value, depth + 1)?;
        }
    }
    Ok(())
}

fn write_kind(
    out: &mut Writer,
    kind: &FieldKind,
    strings: &mut StringWriter,
    depth: usize,
) -> Result<(), Error> {
    check_depth(depth)?;
    match kind {
        FieldKind::Bool => out.u8(0),
        FieldKind::Text => out.u8(1),
        FieldKind::U16 { min, max } => {
            out.u8(2);
            out.u16(*min);
            out.u16(*max);
        }
        FieldKind::U32 { min, max } => {
            out.u8(3);
            out.u32(*min);
            out.u32(*max);
        }
        FieldKind::F32 { min, max } => {
            out.u8(4);
            out.f32(*min);
            out.f32(*max);
        }
        FieldKind::Enum(variants) => {
            out.u8(5);
            out.count(variants.len())?;
            for variant in variants {
                out.u32(strings.intern(variant)?);
            }
        }
        FieldKind::Reference(target) => {
            out.u8(6);
            out.u32(strings.intern(target.as_str())?);
        }
        FieldKind::Struct(fields) => {
            out.u8(7);
            write_fields(out, fields, strings, depth + 1)?;
        }
        FieldKind::List { item, min, max } => {
            out.u8(8);
            out.u32(*min);
            out.u32(*max);
            write_kind(out, item, strings, depth + 1)?;
        }
    }
    Ok(())
}

fn scalar_default(kind: &FieldKind, optional: bool) -> Result<(), Error> {
    if optional
        && matches!(
            kind,
            FieldKind::Bool
                | FieldKind::Text
                | FieldKind::U16 { .. }
                | FieldKind::U32 { .. }
                | FieldKind::F32 { .. }
                | FieldKind::Enum(_)
        )
    {
        Ok(())
    } else {
        Err(err("defaults apply to optional scalar fields only"))
    }
}

pub(super) struct Table {
    pub owned: Vec<Schema>,
    pub imports: Vec<SchemaImport>,
    pub slots: Vec<(SchemaId, u32)>,
}

pub(super) fn read(
    bytes: &[u8],
    packages: &[PackageId],
    strings: &Strings,
) -> Result<Table, Error> {
    let mut input = Reader::new(bytes);
    let count = input.count(13)?;
    let mut table = Table {
        owned: Vec::new(),
        imports: Vec::new(),
        slots: Vec::with_capacity(count),
    };
    for _ in 0..count {
        let id = string_schema(&mut input, strings)?;
        if table
            .slots
            .last()
            .is_some_and(|(previous, _)| &id <= previous)
        {
            return Err(err("duplicate or noncanonical schema slot order"));
        }
        let owner = packages
            .get(input.u32()? as usize)
            .ok_or_else(|| err(format!("invalid descriptor owner slot for {id}")))?
            .clone();
        let version = input.u32()?;
        if version == 0 {
            return Err(err(format!("zero version for {id}")));
        }
        table.slots.push((id.clone(), version));
        let kind = match input.u8()? {
            0 => {
                let extensions = input.bool()?;
                let count = input.count(5)?;
                let mut components = BTreeMap::new();
                for _ in 0..count {
                    let id = string_schema(&mut input, strings)?;
                    if components
                        .last_key_value()
                        .is_some_and(|(previous, _)| &id <= previous)
                    {
                        return Err(err("duplicate or noncanonical component declaration order"));
                    }
                    components.insert(id, input.bool()?);
                }
                SchemaKind::Record {
                    extensions,
                    components,
                }
            }
            1 => {
                let count = input.count(4)?;
                let mut applies_to = BTreeSet::new();
                for _ in 0..count {
                    let id = string_schema(&mut input, strings)?;
                    if applies_to.last().is_some_and(|previous| &id <= previous) {
                        return Err(err(
                            "duplicate or noncanonical component applicability order",
                        ));
                    }
                    applies_to.insert(id);
                }
                SchemaKind::Component { applies_to }
            }
            2 => {
                table.imports.push(SchemaImport {
                    id,
                    owner,
                    version,
                    fingerprint: input.array()?,
                });
                continue;
            }
            other => return Err(err(format!("descriptor tag {other} is not supported"))),
        };
        let fields = read_fields(&mut input, strings, 0)?;
        table.owned.push(Schema {
            id,
            owner,
            version,
            kind,
            fields,
        });
    }
    input.finish()?;
    Ok(table)
}

fn string_schema(input: &mut Reader<'_>, strings: &Strings) -> Result<SchemaId, Error> {
    strings.get(input.u32()?)?.parse()
}

fn read_fields(
    input: &mut Reader<'_>,
    strings: &Strings,
    depth: usize,
) -> Result<Vec<Field>, Error> {
    check_depth(depth)?;
    let count = input.count(9)?;
    let mut fields = Vec::with_capacity(count);
    let mut last_id = 0;
    for _ in 0..count {
        let id = input.u16()?;
        if id <= last_id {
            return Err(err("duplicate or noncanonical descriptor field order"));
        }
        last_id = id;
        let name = strings.get(input.u32()?)?.clone();
        let optional = input.bool()?;
        let kind = read_kind(input, strings, depth + 1)?;
        let default = if input.bool()? {
            scalar_default(&kind, optional)?;
            Some(
                Decoder {
                    strings,
                    packages: &[],
                }
                .value(input, &kind, depth + 1)?,
            )
        } else {
            None
        };
        fields.push(Field {
            id,
            name,
            optional,
            default,
            kind,
        });
    }
    Ok(fields)
}

fn read_kind(input: &mut Reader<'_>, strings: &Strings, depth: usize) -> Result<FieldKind, Error> {
    check_depth(depth)?;
    Ok(match input.u8()? {
        0 => FieldKind::Bool,
        1 => FieldKind::Text,
        2 => FieldKind::U16 {
            min: input.u16()?,
            max: input.u16()?,
        },
        3 => FieldKind::U32 {
            min: input.u32()?,
            max: input.u32()?,
        },
        4 => FieldKind::F32 {
            min: input.f32()?,
            max: input.f32()?,
        },
        5 => {
            let count = input.count(4)?;
            let mut variants = Vec::with_capacity(count);
            for _ in 0..count {
                let variant = strings.get(input.u32()?)?.clone();
                if variants.last().is_some_and(|previous| &variant <= previous) {
                    return Err(err("duplicate or noncanonical enum case order"));
                }
                variants.push(variant);
            }
            FieldKind::Enum(variants)
        }
        6 => FieldKind::Reference(string_schema(input, strings)?),
        7 => FieldKind::Struct(read_fields(input, strings, depth + 1)?),
        8 => FieldKind::List {
            min: input.u32()?,
            max: input.u32()?,
            item: Box::new(read_kind(input, strings, depth + 1)?),
        },
        other => return Err(err(format!("field kind {other} is not supported"))),
    })
}
