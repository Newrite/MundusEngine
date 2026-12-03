use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use ::kdl::{KdlDocument, KdlNode, KdlValue};
use serde_json::Value;

use super::{Field, FieldKind, Schema, SchemaImport, SchemaKind, normalize_f32};
use crate::{Error, PackageId, authoring::quote as string};

/// Read a UTF-8 KDL 2.0 schema source, including its exact external imports.
pub fn parse_schema_file(
    owner: &PackageId,
    source: &str,
) -> Result<(Vec<Schema>, Vec<SchemaImport>), Error> {
    let doc = KdlDocument::parse_v2(source).map_err(|error| {
        let messages: Vec<_> = error
            .diagnostics
            .iter()
            .map(|diagnostic| format!("{diagnostic} at byte {}", diagnostic.span.offset()))
            .collect();
        Error::new(format!("invalid KDL 2.0: {}", messages.join("; ")))
    })?;
    let mut schemas = BTreeMap::new();
    let mut imports = BTreeMap::new();
    let mut names = BTreeSet::new();
    for node in doc.nodes() {
        let node = Node::read(node)?;
        if node.name() == "import" {
            let import = node.schema_import()?;
            if imports.insert(import.id.clone(), import).is_some() {
                return Err(node.error("duplicate schema import"));
            }
            continue;
        }
        let mut schema = node.schema(owner)?;
        schema.normalize(&mut names)?;
        if schemas.insert(schema.id.clone(), schema).is_some() {
            return Err(node.error("duplicate schema declaration"));
        }
    }
    if let Some(id) = schemas.keys().find(|id| imports.contains_key(*id)) {
        return Err(Error::new(format!(
            "schema {id} is both imported and declared"
        )));
    }
    Ok((
        schemas.into_values().collect(),
        imports.into_values().collect(),
    ))
}

pub fn parse_schemas(owner: &PackageId, source: &str) -> Result<Vec<Schema>, Error> {
    let (schemas, imports) = parse_schema_file(owner, source)?;
    if !imports.is_empty() {
        return Err(Error::new(
            "schema source has imports; use the complete schema file reader",
        ));
    }
    Ok(schemas)
}

/// Emit canonical KDL 2.0 from semantic descriptors. Source comments are not stored.
pub fn render_schema_file(schemas: &[Schema], imports: &[SchemaImport]) -> String {
    let mut output = String::new();
    let mut imports: Vec<_> = imports.iter().collect();
    imports.sort_unstable_by_key(|import| &import.id);
    for import in imports {
        writeln!(
            &mut output,
            "import {} owner={} version={} fingerprint={}",
            string(import.id.as_str()),
            string(import.owner.as_str()),
            import.version,
            string(blake3::Hash::from(import.fingerprint).to_hex().as_str()),
        )
        .expect("writing to a String");
    }
    output.push_str(&render_schemas(schemas));
    output
}

pub fn render_schemas(schemas: &[Schema]) -> String {
    let mut output = String::new();
    let mut schemas: Vec<_> = schemas.iter().collect();
    schemas.sort_unstable_by_key(|schema| &schema.id);
    for schema in schemas {
        let id = string(schema.id.as_str());
        match &schema.kind {
            SchemaKind::Record {
                extensions,
                components,
            } => {
                writeln!(
                    &mut output,
                    "record {id} {} extensions=#{extensions} {{",
                    schema.version,
                )
                .expect("writing to a String");
                for (id, required) in components {
                    writeln!(
                        &mut output,
                        "    component {} required=#{required}",
                        string(id.as_str())
                    )
                    .expect("writing to a String");
                }
            }
            SchemaKind::Component { applies_to } => {
                writeln!(&mut output, "component {id} {} {{", schema.version)
                    .expect("writing to a String");
                for record in applies_to {
                    writeln!(&mut output, "    applies-to {}", string(record.as_str()))
                        .expect("writing to a String");
                }
            }
        }
        write_fields(&mut output, 1, &schema.fields);
        output.push_str("}\n");
    }
    output
}

fn write_fields(output: &mut String, depth: usize, fields: &[Field]) {
    let mut fields: Vec<_> = fields.iter().collect();
    fields.sort_unstable_by_key(|field| field.id);
    for field in fields {
        write!(
            output,
            "{}field {} {} {}",
            indent(depth),
            field.id,
            string(&field.name),
            string(field.kind.label()),
        )
        .expect("writing to a String");
        if field.optional {
            output.push_str(" optional=#true");
        }
        if let Some(default) = &field.default {
            output.push_str(" default=");
            match default {
                Value::String(value) => output.push_str(&string(value)),
                Value::Bool(value) => write!(output, "#{value}").expect("writing to a String"),
                Value::Number(number) if matches!(field.kind, FieldKind::F32 { .. }) => {
                    let value = normalize_f32(number.as_f64().expect("checked number") as f32);
                    write!(output, "{value:e}").expect("writing to a String");
                }
                Value::Number(value) => write!(output, "{value}").expect("writing to a String"),
                _ => unreachable!("checked descriptor default"),
            }
        }
        write_kind(output, depth, &field.kind);
    }
}

fn write_kind(output: &mut String, depth: usize, kind: &FieldKind) {
    match kind {
        FieldKind::U16 { min, max } => write!(output, " min={min} max={max}"),
        FieldKind::U32 { min, max } | FieldKind::List { min, max, .. } => {
            write!(output, " min={min} max={max}")
        }
        FieldKind::F32 { min, max } => {
            let min = normalize_f32(*min);
            let max = normalize_f32(*max);
            write!(output, " min={min:e} max={max:e}")
        }
        FieldKind::Reference(id) => write!(output, " target={}", string(id.as_str())),
        _ => Ok(()),
    }
    .expect("writing to a String");
    let child_indent = indent(depth + 1);
    match kind {
        FieldKind::Struct(fields) => {
            output.push_str(" {\n");
            write_fields(output, depth + 1, fields);
        }
        FieldKind::List { item, .. } => {
            output.push_str(" {\n");
            write!(output, "{child_indent}item {}", string(item.label()))
                .expect("writing to a String");
            write_kind(output, depth + 1, item);
        }
        FieldKind::Enum(cases) => {
            output.push_str(" {\n");
            let mut cases: Vec<_> = cases.iter().collect();
            cases.sort_unstable();
            for choice in cases {
                writeln!(output, "{child_indent}case {}", string(choice))
                    .expect("writing to a String");
            }
        }
        _ => {
            output.push('\n');
            return;
        }
    }
    writeln!(output, "{}}}", indent(depth)).expect("writing to a String");
}

fn indent(depth: usize) -> String {
    "    ".repeat(depth)
}

struct Node<'a> {
    node: &'a KdlNode,
    args: Vec<&'a KdlValue>,
    props: BTreeMap<&'a str, &'a KdlValue>,
}

impl<'a> Node<'a> {
    fn read(node: &'a KdlNode) -> Result<Self, Error> {
        let mut result = Self {
            node,
            args: Vec::new(),
            props: BTreeMap::new(),
        };
        if node.ty().is_some() {
            return Err(result.error("type annotations are not used in schema declarations"));
        }
        for entry in node.entries() {
            if entry.ty().is_some() {
                return Err(result.error("type annotations are not used in schema entries"));
            }
            if let Some(key) = entry.name() {
                if result.props.insert(key.value(), entry.value()).is_some() {
                    return Err(result.error(format!("duplicate property {key}")));
                }
            } else {
                result.args.push(entry.value());
            }
        }
        Ok(result)
    }

    fn name(&self) -> &str {
        self.node.name().value()
    }

    fn error(&self, message: impl std::fmt::Display) -> Error {
        Error::new(format!(
            "{} at byte {}: {message}",
            self.name(),
            self.node.span().offset()
        ))
    }

    fn expect_args(&self, count: usize) -> Result<(), Error> {
        if self.args.len() != count {
            return Err(self.error(format!("expected {count} arguments")));
        }
        Ok(())
    }

    fn expect_props(&self, allowed: &[&str]) -> Result<(), Error> {
        if let Some(key) = self.props.keys().find(|key| !allowed.contains(key)) {
            return Err(self.error(format!("unknown property {key}")));
        }
        Ok(())
    }

    fn arg_text(&self, index: usize) -> Result<&'a str, Error> {
        self.args
            .get(index)
            .and_then(|value| value.as_string())
            .ok_or_else(|| self.error(format!("argument {} must be a string", index + 1)))
    }

    fn arg_integer<T: TryFrom<i128>>(&self, index: usize) -> Result<T, Error> {
        self.args
            .get(index)
            .and_then(|value| value.as_integer())
            .and_then(|value| T::try_from(value).ok())
            .ok_or_else(|| {
                self.error(format!(
                    "argument {} must be an integer in range",
                    index + 1
                ))
            })
    }

    fn text(&self, key: &str) -> Result<&'a str, Error> {
        self.props
            .get(key)
            .and_then(|value| value.as_string())
            .ok_or_else(|| self.error(format!("property {key} must be a string")))
    }

    fn integer<T: TryFrom<i128>>(&self, key: &str) -> Result<Option<T>, Error> {
        self.props
            .get(key)
            .map(|value| {
                value
                    .as_integer()
                    .and_then(|number| T::try_from(number).ok())
                    .ok_or_else(|| {
                        self.error(format!("property {key} must be an integer in range"))
                    })
            })
            .transpose()
    }

    fn f32(&self, key: &str, fallback: f32) -> Result<f32, Error> {
        self.props
            .get(key)
            .map(|value| {
                value
                    .as_float()
                    .or_else(|| value.as_integer().map(|number| number as f64))
                    .map(|number| number as f32)
                    .filter(|number| number.is_finite())
                    .map(normalize_f32)
                    .ok_or_else(|| self.error(format!("property {key} must be a finite f32")))
            })
            .unwrap_or(Ok(fallback))
    }

    fn boolean(&self, key: &str, fallback: bool) -> Result<bool, Error> {
        self.props
            .get(key)
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| self.error(format!("property {key} must be a bool")))
            })
            .unwrap_or(Ok(fallback))
    }

    fn children(&self) -> impl Iterator<Item = Result<Node<'a>, Error>> {
        self.node
            .children()
            .into_iter()
            .flat_map(KdlDocument::nodes)
            .map(Node::read)
    }

    fn leaf(&self) -> Result<(), Error> {
        if self.node.children().is_some() {
            return Err(self.error("unexpected children"));
        }
        Ok(())
    }

    fn schema_import(&self) -> Result<SchemaImport, Error> {
        self.expect_args(1)?;
        self.expect_props(&["owner", "version", "fingerprint"])?;
        self.leaf()?;
        let fingerprint = blake3::Hash::from_hex(self.text("fingerprint")?)
            .map_err(|_| self.error("expected a 32-byte hexadecimal fingerprint"))?;
        let version = self
            .integer("version")?
            .filter(|version| *version != 0)
            .ok_or_else(|| self.error("expected a nonzero import version"))?;
        Ok(SchemaImport {
            id: self.arg_text(0)?.parse()?,
            owner: self.text("owner")?.parse()?,
            version,
            fingerprint: *fingerprint.as_bytes(),
        })
    }

    fn schema(&self, owner: &PackageId) -> Result<Schema, Error> {
        self.expect_args(2)?;
        let record = match self.name() {
            "record" => true,
            "component" => false,
            _ => return Err(self.error("expected record, component or import declaration")),
        };
        self.expect_props(if record { &["extensions"] } else { &[] })?;
        let mut fields = Vec::new();
        let mut components = BTreeMap::new();
        let mut applies_to = BTreeSet::new();
        for child in self.children() {
            let child = child?;
            match child.name() {
                "field" => fields.push(child.field()?),
                "component" if record => {
                    child.expect_args(1)?;
                    child.expect_props(&["required"])?;
                    child.leaf()?;
                    let target = child.arg_text(0)?.parse()?;
                    if components
                        .insert(target, child.boolean("required", false)?)
                        .is_some()
                    {
                        return Err(child.error("duplicate component admission"));
                    }
                }
                "applies-to" if !record => {
                    child.expect_args(1)?;
                    child.expect_props(&[])?;
                    child.leaf()?;
                    if !applies_to.insert(child.arg_text(0)?.parse()?) {
                        return Err(child.error("duplicate applicability declaration"));
                    }
                }
                _ => return Err(child.error("unexpected schema child")),
            }
        }
        let kind = if record {
            SchemaKind::Record {
                extensions: self.boolean("extensions", false)?,
                components,
            }
        } else {
            SchemaKind::Component { applies_to }
        };
        Ok(Schema {
            id: self.arg_text(0)?.parse()?,
            owner: owner.clone(),
            version: self.arg_integer(1)?,
            kind,
            fields,
        })
    }

    fn field(&self) -> Result<Field, Error> {
        if self.name() != "field" {
            return Err(self.error("expected field declaration"));
        }
        self.expect_args(3)?;
        let kind = self.kind(self.arg_text(2)?, true)?;
        let default = self
            .props
            .get("default")
            .map(|value| match value {
                KdlValue::String(value) => Ok(Value::String(value.clone())),
                KdlValue::Bool(value) => Ok(Value::Bool(*value)),
                KdlValue::Integer(value) if !matches!(kind, FieldKind::F32 { .. }) => {
                    u32::try_from(*value)
                        .map(Value::from)
                        .map_err(|_| self.error("default integer is out of range"))
                }
                KdlValue::Integer(_) | KdlValue::Float(_)
                    if matches!(kind, FieldKind::F32 { .. }) =>
                {
                    self.f32("default", 0.0).map(Value::from)
                }
                _ => Err(self.error("default must match the declared scalar kind")),
            })
            .transpose()?;
        Ok(Field {
            id: self.arg_integer(0)?,
            name: self.arg_text(1)?.into(),
            optional: self.boolean("optional", false)?,
            default,
            kind,
        })
    }

    fn kind(&self, name: &str, field: bool) -> Result<FieldKind, Error> {
        let mut allowed = if field {
            vec!["optional", "default"]
        } else {
            Vec::new()
        };
        match name {
            "u16" | "u32" | "f32" | "list" => allowed.extend(["min", "max"]),
            "ref" => allowed.push("target"),
            _ => {}
        }
        self.expect_props(&allowed)?;
        if !matches!(name, "list" | "enum" | "struct") {
            self.leaf()?;
        }
        match name {
            "bool" => Ok(FieldKind::Bool),
            "text" => Ok(FieldKind::Text),
            "u16" => Ok(FieldKind::U16 {
                min: self.integer("min")?.unwrap_or(0),
                max: self.integer("max")?.unwrap_or(u16::MAX),
            }),
            "u32" => Ok(FieldKind::U32 {
                min: self.integer("min")?.unwrap_or(0),
                max: self.integer("max")?.unwrap_or(u32::MAX),
            }),
            "f32" => Ok(FieldKind::F32 {
                min: self.f32("min", f32::MIN)?,
                max: self.f32("max", f32::MAX)?,
            }),
            "ref" => Ok(FieldKind::Reference(self.text("target")?.parse()?)),
            "struct" => Ok(FieldKind::Struct(
                self.children()
                    .map(|child| child?.field())
                    .collect::<Result<_, _>>()?,
            )),
            "enum" => Ok(FieldKind::Enum(
                self.children()
                    .map(|child| {
                        let child = child?;
                        if child.name() != "case" {
                            return Err(child.error("expected enum case"));
                        }
                        child.expect_args(1)?;
                        child.expect_props(&[])?;
                        child.leaf()?;
                        Ok(child.arg_text(0)?.into())
                    })
                    .collect::<Result<_, Error>>()?,
            )),
            "list" => {
                let mut children = self.children();
                let child = children
                    .next()
                    .transpose()?
                    .ok_or_else(|| self.error("list requires an item kind"))?;
                if child.name() != "item" || children.next().is_some() {
                    return Err(self.error("list requires exactly one item declaration"));
                }
                child.expect_args(1)?;
                Ok(FieldKind::List {
                    item: Box::new(child.kind(child.arg_text(0)?, false)?),
                    min: self.integer("min")?.unwrap_or(0),
                    max: self.integer("max")?.unwrap_or(u32::MAX),
                })
            }
            _ => Err(self.error(format!("unknown field kind {name}"))),
        }
    }
}
