//! Semantic KDL 2 import/export for one Records package.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use kdl::{KdlDocument, KdlNode, KdlValue};
use serde_json::{Map, Number, Value};

use crate::storage::{OperationDocument, PackageDocument, StorageError, VERSION};
use crate::{IdLedger, Operation};

const COMPONENTS: &str = "$components";
const MAX_DEPTH: usize = 64;

/// Read authoring syntax. The same registry used to open a packed profile
/// checks field types, component applicability, defaults and references.
pub fn parse(input: &str) -> Result<PackageDocument, StorageError> {
    let document = parse_document(input)?;
    let [node] = document.nodes() else {
        return Err(invalid("expected one package node"));
    };
    if node.name().value() != "package" {
        return Err(invalid("expected one package node"));
    }
    let (args, props) = arguments(node, 1, &["version", "release", "next", "exhausted"])?;
    let mut package = PackageDocument::empty(string(args[0])?.parse()?);
    package.version = integer(required(&props, "version")?)?;
    if package.version != VERSION {
        return Err(invalid(format!(
            "{} uses authoring version {}, expected {VERSION}",
            package.id, package.version
        )));
    }
    package.release = integer(required(&props, "release")?)?;
    let next = string(required(&props, "next")?)?.parse()?;
    let exhausted = props
        .get("exhausted")
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| invalid("expected boolean exhausted"))
        })
        .transpose()?
        .unwrap_or(false);
    let mut retired = BTreeSet::new();
    for row in children(node)? {
        match row.name().value() {
            "requires" => {
                let (args, _) = arguments(row, 2, &[])?;
                leaf(row)?;
                let id = string(args[0])?.parse()?;
                let release = integer(args[1])?;
                if package.requires.insert(id, release).is_some() {
                    return Err(invalid("duplicate package requirement"));
                }
            }
            "before" | "after" | "retired" => {
                let (args, _) = arguments(row, 1, &[])?;
                leaf(row)?;
                let value = string(args[0])?;
                match row.name().value() {
                    "before" => package.before.push(value.parse()?),
                    "after" => package.after.push(value.parse()?),
                    _ if !retired.insert(value.parse()?) => {
                        return Err(invalid("duplicate retired local ID"));
                    }
                    _ => {}
                }
            }
            "put" | "remove" => package.records.push(operation(row)?),
            other => return Err(invalid(format!("unexpected package child {other:?}"))),
        }
    }
    package.ledger = IdLedger::from_parts(next, exhausted, retired)?;
    Ok(package)
}

/// Read a single full record operation for the Editor's interchange pane.
pub fn parse_record(input: &str) -> Result<OperationDocument, StorageError> {
    let document = parse_document(input)?;
    let [node] = document.nodes() else {
        return Err(invalid("expected one put or remove node"));
    };
    operation(node)
}

fn parse_document(input: &str) -> Result<KdlDocument, StorageError> {
    KdlDocument::parse_v2(input).map_err(|error| {
        let diagnostics: Vec<_> = error
            .diagnostics
            .iter()
            .map(|message| format!("{message} at byte {}", message.span.offset()))
            .collect();
        invalid(format!("invalid KDL 2.0: {}", diagnostics.join(", ")))
    })
}

fn operation(node: &KdlNode) -> Result<OperationDocument, StorageError> {
    let (args, props) = arguments(node, 2, &["version", "editor-id"])?;
    let key = string(args[0])?.parse()?;
    let schema = string(args[1])?.parse()?;
    let version = integer(required(&props, "version")?)?;
    let editor_id = props
        .get("editor-id")
        .map(|value| string(value).map(str::to_owned))
        .transpose()?;
    let (op, value) = match node.name().value() {
        "put" => {
            let body = object(children(node)?, true, 0)
                .map_err(|error| invalid(format!("{key} · {schema} · {error}")))?;
            (Operation::Put, Some(Value::Object(body)))
        }
        "remove" => {
            leaf(node)?;
            (Operation::Remove, None)
        }
        other => return Err(invalid(format!("unsupported operation {other:?}"))),
    };
    Ok(OperationDocument {
        key,
        schema,
        version,
        editor_id,
        op,
        value,
    })
}

fn object(
    nodes: &[KdlNode],
    record: bool,
    depth: usize,
) -> Result<Map<String, Value>, StorageError> {
    check_depth(depth)?;
    let mut object = Map::new();
    let mut components = Map::new();
    for node in nodes {
        let tag = node.name().value();
        if tag == "component" && record {
            let (args, _) = arguments(node, 1, &[])?;
            let id = string(args[0])?;
            id.parse::<crate::SchemaId>()?;
            let value = Value::Object(self::object(children(node)?, false, depth + 1)?);
            insert(&mut components, id, value)?;
        } else {
            let count = if tag == "field" { 2 } else { 1 };
            let (args, _) = arguments(node, count, &[])?;
            let name = string(args[0])?;
            if name == COMPONENTS {
                return Err(invalid("$components is reserved for component nodes"));
            }
            let value = value(node, args.get(1).copied(), "field", depth)
                .map_err(|error| invalid(format!("field {name:?} · {error}")))?;
            insert(&mut object, name, value)?;
        }
    }
    if !components.is_empty() {
        object.insert(COMPONENTS.into(), Value::Object(components));
    }
    Ok(object)
}

fn value(
    node: &KdlNode,
    input: Option<&KdlValue>,
    scalar_tag: &str,
    depth: usize,
) -> Result<Value, StorageError> {
    check_depth(depth)?;
    match node.name().value() {
        "struct" => Ok(Value::Object(object(children(node)?, false, depth + 1)?)),
        "list" => {
            let values = children(node)?
                .iter()
                .map(|child| {
                    let count = usize::from(child.name().value() == "item");
                    let (args, _) = arguments(child, count, &[])?;
                    value(child, args.first().copied(), "item", depth + 1)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Array(values))
        }
        tag if tag == scalar_tag => {
            leaf(node)?;
            scalar(input.ok_or_else(|| invalid("missing scalar value"))?)
        }
        tag => Err(invalid(format!("unexpected value node {tag:?}"))),
    }
}

fn scalar(value: &KdlValue) -> Result<Value, StorageError> {
    match value {
        KdlValue::String(value) => Ok(Value::String(value.clone())),
        KdlValue::Bool(value) => Ok(Value::Bool(*value)),
        KdlValue::Null => Ok(Value::Null),
        KdlValue::Integer(value) => i64::try_from(*value)
            .map(Number::from)
            .or_else(|_| u64::try_from(*value).map(Number::from))
            .map(Value::Number)
            .map_err(|_| invalid("integer outside supported range")),
        KdlValue::Float(value) => Number::from_f64(*value)
            .map(Value::Number)
            .ok_or_else(|| invalid("non-finite number")),
    }
}

type Props<'a> = BTreeMap<&'a str, &'a KdlValue>;

fn arguments<'a>(
    node: &'a KdlNode,
    count: usize,
    allowed: &[&str],
) -> Result<(Vec<&'a KdlValue>, Props<'a>), StorageError> {
    let mut args = Vec::new();
    let mut props = BTreeMap::new();
    let tag = node.name().value();
    if node.ty().is_some() {
        return Err(invalid(format!("unexpected annotation on {tag:?}")));
    }
    for entry in node.entries() {
        if entry.ty().is_some() {
            return Err(invalid(format!("unexpected value annotation on {tag:?}")));
        }
        if let Some(name) = entry.name().map(kdl::KdlIdentifier::value) {
            if !allowed.contains(&name) || props.insert(name, entry.value()).is_some() {
                return Err(invalid(format!(
                    "unexpected or duplicate {tag:?} property {name:?}"
                )));
            }
        } else {
            args.push(entry.value());
        }
    }
    if args.len() != count {
        return Err(invalid(format!("{tag:?} expects {count} arguments")));
    }
    Ok((args, props))
}

fn required<'a>(props: &Props<'a>, name: &str) -> Result<&'a KdlValue, StorageError> {
    props
        .get(name)
        .copied()
        .ok_or_else(|| invalid(format!("missing {name:?} property")))
}

fn string(value: &KdlValue) -> Result<&str, StorageError> {
    value.as_string().ok_or_else(|| invalid("expected string"))
}

fn integer(value: &KdlValue) -> Result<u32, StorageError> {
    value
        .as_integer()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| invalid("expected u32"))
}

fn leaf(node: &KdlNode) -> Result<(), StorageError> {
    if node.children().is_some() {
        return Err(invalid(format!(
            "{:?} cannot contain children",
            node.name().value()
        )));
    }
    Ok(())
}

fn children(node: &KdlNode) -> Result<&[KdlNode], StorageError> {
    node.children()
        .map(KdlDocument::nodes)
        .ok_or_else(|| invalid(format!("{:?} requires a child block", node.name().value())))
}

fn check_depth(depth: usize) -> Result<(), StorageError> {
    if depth > MAX_DEPTH {
        return Err(invalid(format!(
            "record value exceeds {MAX_DEPTH} levels of nesting"
        )));
    }
    Ok(())
}

fn insert(object: &mut Map<String, Value>, name: &str, value: Value) -> Result<(), StorageError> {
    if object.insert(name.to_owned(), value).is_some() {
        return Err(invalid(format!("duplicate field or component {name:?}")));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::Invalid(message.into())
}

/// Export one checked package. Source comments, ordering of fields, and
/// formatting are discarded. String escaping follows KDL 2 instead of JSON.
pub fn render(package: &PackageDocument) -> String {
    let mut output = String::new();
    write!(
        output,
        "package {} version={} release={} next={}",
        quote(package.id.as_ref()),
        package.version,
        package.release,
        quote(&package.ledger.next().to_string()),
    )
    .unwrap();
    if package.ledger.exhausted() {
        write!(output, " exhausted=#true").unwrap();
    }
    writeln!(output, " {{").unwrap();
    for (id, release) in &package.requires {
        writeln!(output, "    requires {} {release}", quote(id.as_ref())).unwrap();
    }
    for id in &package.before {
        writeln!(output, "    before {}", quote(id.as_ref())).unwrap();
    }
    for id in &package.after {
        writeln!(output, "    after {}", quote(id.as_ref())).unwrap();
    }
    for retired in package.ledger.retired() {
        writeln!(output, "    retired {}", quote(&retired.to_string())).unwrap();
    }
    for row in &package.records {
        write_record(&mut output, row, 1);
    }
    writeln!(output, "}}").unwrap();
    output
}

pub fn render_record(row: &OperationDocument) -> String {
    let mut output = String::new();
    write_record(&mut output, row, 0);
    output
}

fn write_record(output: &mut String, row: &OperationDocument, depth: usize) {
    let indent = "    ".repeat(depth);
    let op = match row.op {
        Operation::Put => "put",
        Operation::Remove => "remove",
    };
    write!(
        output,
        "{indent}{op} {} {} version={}",
        quote(&row.key.to_string()),
        quote(row.schema.as_ref()),
        row.version,
    )
    .unwrap();
    if let Some(editor_id) = &row.editor_id {
        write!(output, " editor-id={}", quote(editor_id)).unwrap();
    }
    if row.op == Operation::Put {
        writeln!(output, " {{").unwrap();
        if let Some(object) = row.value.as_ref().and_then(Value::as_object) {
            write_object(output, object, true, depth + 1);
        }
        writeln!(output, "{indent}}}").unwrap();
    } else {
        writeln!(output).unwrap();
    }
}

fn write_object(output: &mut String, object: &Map<String, Value>, record: bool, depth: usize) {
    for (name, value) in object {
        if record && name == COMPONENTS {
            if let Some(components) = value.as_object() {
                for (id, body) in components {
                    let indent = "    ".repeat(depth);
                    writeln!(output, "{indent}component {} {{", quote(id)).unwrap();
                    if let Some(fields) = body.as_object() {
                        write_object(output, fields, false, depth + 1);
                    }
                    writeln!(output, "{indent}}}").unwrap();
                }
            }
        } else {
            write_value(output, Some(name), value, depth);
        }
    }
}

fn write_value(output: &mut String, name: Option<&str>, value: &Value, depth: usize) {
    let indent = "    ".repeat(depth);
    let name = name
        .map(|name| format!(" {}", quote(name)))
        .unwrap_or_default();
    match value {
        Value::Array(values) => {
            writeln!(output, "{indent}list{name} {{").unwrap();
            for value in values {
                write_value(output, None, value, depth + 1);
            }
        }
        Value::Object(object) => {
            writeln!(output, "{indent}struct{name} {{").unwrap();
            write_object(output, object, false, depth + 1);
        }
        _ => {
            let tag = if name.is_empty() { "item" } else { "field" };
            let scalar = match value {
                Value::String(value) => quote(value),
                Value::Number(value) => value.to_string(),
                Value::Bool(value) => format!("#{value}"),
                _ => "#null".to_owned(),
            };
            writeln!(output, "{indent}{tag}{name} {scalar}").unwrap();
            return;
        }
    }
    writeln!(output, "{indent}}}").unwrap();
}

pub(crate) fn quote(input: &str) -> String {
    let mut output = String::from("\"");
    for ch in input.chars() {
        match ch {
            '\\' => output.push_str("\\\\"),
            '"' => output.push_str("\\\""),
            ch if ch.is_control()
                || matches!(ch, '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' | '\u{feff}') =>
            {
                write!(output, "\\u{{{:x}}}", ch as u32).unwrap();
            }
            _ => output.push(ch),
        }
    }
    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_fixture_and_operation_exchange_round_trip() {
        let source = include_str!("../../../data/records-extensions/ModB/package.kdl");
        let first = parse(source).unwrap();
        let second = parse(&render(&first)).unwrap();
        assert_eq!(first, second);
        let [operation] = first.records.as_slice() else {
            panic!("expected a fixture definition");
        };
        assert_eq!(*operation, parse_record(&render_record(operation)).unwrap());
        let value = operation.value.as_ref().unwrap();
        assert_eq!(value.pointer("/steps/0/kind"), Some(&Value::from("unlock")));
        assert_eq!(
            value.pointer("/$components/example.extension.gate/target"),
            Some(&Value::from("example.extension:0x1")),
        );
        assert!(
            value
                .pointer("/$components/example.extension.gate/enabled")
                .is_none()
        );
    }

    #[test]
    fn removal_and_ledger_round_trip_without_assigning_new_ids() {
        let first = parse(
            r#"
            package "test.editor" version=1 release=2 next="0x3" {
                requires "test.core" 1
                retired "0x1"
                remove "test.core:0x1" "test.record" version=1
                put "test.editor:0x2" "test.record" version=1 editor-id="saved" {
                    field "text" "line\n\u{0}\u{2028} ещё"
                    list "empty" {}
                    struct "nested" {}
                }
            }
        "#,
        )
        .unwrap();
        assert_eq!(parse(&render(&first)).unwrap(), first);
        assert_eq!(first.records[0].op, Operation::Remove);
        assert_eq!(first.ledger.next().to_string(), "0x3");
    }

    #[test]
    fn rejects_duplicate_fields_and_invalid_shape_instead_of_dropping_data() {
        for value in [
            "field \"weight\" 12; field \"weight\" 4",
            "struct \"position\" 1 {}",
            "list \"steps\" { field \"kind\" 3; }",
            "field \"float\" #nan",
        ] {
            let input = format!("put \"test.editor:0x1\" \"test.record\" version=1 {{ {value}; }}");
            assert!(parse_record(&input).is_err(), "{input}");
        }
    }
}
