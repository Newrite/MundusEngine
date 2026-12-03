use mundus_records::{
    Lookup, Operation, RecordKey, RecordRef, RecordType, Registry, authoring, mrec, parse_schemas,
    resident::{FieldAccessError, ValueView},
    storage::{OperationDocument, PackageDocument, RecordStore},
};
use serde_json::json;

const DEFINITION: &str = "resident.core.definition";
const BASE: &str = "resident.core:0x1";
const MODDED: &str = "resident.mod:0x1";
const COMPONENT: &str = "resident.mod.tuning";
const LABEL: &str = "Shared caption 🔧";
const CORE: &str = r#"
record "resident.core.definition" 1 extensions=#true {
    field 1 "caption" "text"
    field 3 "enabled" "bool" optional=#true default=#true
    field 7 "ratio" "f32" min=-1 max=1 optional=#true
    field 20 "shape" "enum" optional=#true default="row" {
        case "column"
        case "row"
    }
    field 30 "count" "u32" min=1 optional=#true
    field 35 "note" "text" optional=#true default="descriptor default"
    field 90 "entries" "list" max=4 {
        item "struct" {
            field 1 "caption" "text"
            field 3 "weight" "u16" max=96
        }
    }
}
"#;
const MOD: &str = r#"
component "resident.mod.tuning" 1 {
    applies-to "resident.core.definition"
    field 1 "target" "ref" target="resident.core.definition"
    field 3 "threshold" "u16" min=10
}
"#;
const CORE_PACKAGE: &str = r#"
package "resident.core" version=1 release=1 next="0x2" {
    put "resident.core:0x1" "resident.core.definition" version=1 {
        field "caption" "Shared caption 🔧"
        list "entries" {
            struct {
                field "caption" "Shared caption 🔧"
                field "weight" 96
            }
        }
    }
}
"#;
const MOD_PACKAGE: &str = r#"
package "resident.mod" version=1 release=1 next="0x2" {
    requires "resident.core" 1
    put "resident.mod:0x1" "resident.core.definition" version=1 {
        field "caption" "Shared caption 🔧"
        field "enabled" #true
        field "ratio" -0.5
        field "shape" "column"
        field "count" 4294967295
        list "entries" {}
        component "resident.mod.tuning" {
            field "target" "resident.core:0x1"
            field "threshold" 42
        }
    }
}
"#;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Packed = Vec<(String, Vec<u8>)>;

struct Binding;

impl RecordType for Binding {
    const SCHEMA: &'static str = DEFINITION;
    const OWNER: Option<&'static str> = Some("resident.core");
}

struct WrongOwner;

impl RecordType for WrongOwner {
    const SCHEMA: &'static str = DEFINITION;
    const OWNER: Option<&'static str> = Some("resident.mod");
}

fn fixture() -> Result<(Packed, Registry), Box<dyn std::error::Error>> {
    let core = authoring::parse(CORE_PACKAGE)?;
    let addon = authoring::parse(MOD_PACKAGE)?;
    let core_schemas = parse_schemas(&core.id, CORE)?;
    let addon_schemas = parse_schemas(&addon.id, MOD)?;
    let imports = [core_schemas[0].import()];
    let mut registry = Registry::new();
    for schema in core_schemas.iter().chain(&addon_schemas) {
        registry.register(schema.clone())?;
    }
    let sources = vec![
        (
            "core.mrec".into(),
            mrec::encode(&core, &core_schemas, &[], &registry)?,
        ),
        (
            "addon.mrec".into(),
            mrec::encode(&addon, &addon_schemas, &imports, &registry)?,
        ),
    ];
    Ok((sources, registry))
}

#[test]
fn packed_views_borrow_fields_components_and_numeric_links() -> TestResult {
    let (sources, _) = fixture()?;
    let store = RecordStore::from_packed(sources)?;
    let base_key: RecordKey = BASE.parse()?;
    let modded_key: RecordKey = MODDED.parse()?;
    let base = store.view(&base_key).unwrap();
    let modded = store.view(&modded_key).unwrap();
    assert_eq!(base.key(), base_key);
    assert_eq!(base.schema().id.as_str(), DEFINITION);
    let fields = base.fields();
    assert!(std::ptr::eq(
        fields.descriptors(),
        modded.fields().descriptors()
    ));
    let caption = fields.field_handle("caption").unwrap();
    let enabled = fields.field_handle("enabled").unwrap();
    let count = fields.field_handle("count").unwrap();
    let shape = fields.field_handle("shape").unwrap();
    assert!(matches!(
        fields.field(&caption)?,
        Some(ValueView::Text(LABEL))
    ));
    assert!(fields.field(&enabled)?.is_none());
    assert!(fields.field_with_default(&count)?.is_none());
    let note = fields.field_handle("note").unwrap();
    assert!(matches!(
        fields.field_with_default(&note)?,
        Some(ValueView::Text("descriptor default"))
    ));
    assert!(matches!(
        fields.field_with_default(&enabled)?,
        Some(ValueView::Bool(true))
    ));
    assert!(matches!(
        fields.field_with_default(&shape)?,
        Some(ValueView::Enum("row"))
    ));
    assert!(fields.field_handle("unknown").is_none());
    assert!(matches!(
        modded.fields().field(&enabled)?,
        Some(ValueView::Bool(true))
    ));
    assert!(matches!(
        modded.fields().field(&count)?,
        Some(ValueView::U32(u32::MAX))
    ));
    assert!(matches!(
        modded.fields().field_by_id(30),
        Some(ValueView::U32(u32::MAX))
    ));
    assert!(matches!(
        modded.fields().get("ratio"),
        Some(ValueView::F32(-0.5))
    ));
    assert!(matches!(
        modded.fields().field(&shape)?,
        Some(ValueView::Enum("column"))
    ));

    let Some(ValueView::List(entries)) = fields.get("entries") else {
        panic!("missing list");
    };
    assert_eq!(entries.len(), 1);
    assert!(entries.get(1).is_none());
    let Some(ValueView::Struct(entry)) = entries.iter().next() else {
        panic!("missing nested struct");
    };
    assert!(matches!(entry.get("weight"), Some(ValueView::U16(96))));
    // Both structs have a field with ID 1 and the same descriptor-owned name.
    // Reusing a prepared handle from either structure in the other must fail.
    assert!(matches!(
        entry.field(&caption),
        Err(FieldAccessError::DifferentStructure)
    ));
    assert!(matches!(
        fields.field(&entry.field_handle("caption").unwrap()),
        Err(FieldAccessError::DifferentStructure)
    ));
    for (struct_view, field) in [(fields, "caption"), (modded.fields(), "caption")] {
        let Some(ValueView::Text(text)) = struct_view.get(field) else {
            panic!("missing caption");
        };
        let Some(ValueView::Text(nested)) = entry.get("caption") else {
            panic!("missing nested caption");
        };
        assert!(
            std::ptr::eq(text, nested),
            "same text should borrow one backing"
        );
    }
    let Some(ValueView::List(empty)) = modded.fields().get("entries") else {
        panic!("missing explicit empty list");
    };
    assert!(empty.is_empty());

    assert!(base.component(COMPONENT).is_none());
    let tuning = modded.component(COMPONENT).unwrap();
    assert!(matches!(tuning.get("threshold"), Some(ValueView::U16(42))));
    assert_eq!(modded.components().count(), 1);
    let Some(ValueView::Reference(reference)) = tuning.get("target") else {
        panic!("expected numeric reference");
    };
    assert_eq!(reference.packed_key(), base.packed_key());
    assert_eq!(reference.target_schema().as_str(), DEFINITION);
    assert_eq!(reference.origin(), "resident.core");
    assert_eq!(reference.local().get(), 1);
    assert_eq!(reference.key(), base_key);
    assert_eq!(store.view_reference(reference).unwrap().key(), base_key);

    let materialized = base.to_document();
    assert!(materialized.get("enabled").is_none());
    let materialized = modded.to_document();
    assert_eq!(materialized["enabled"], json!(true));
    assert_eq!(
        materialized["$components"][COMPONENT]["target"],
        json!(BASE)
    );
    Ok(())
}

#[test]
fn readers_keep_their_generation_and_only_current_handles_can_cross_clones() -> TestResult {
    let (sources, _) = fixture()?;
    let base = RecordStore::from_packed_for_editing(sources)?;
    let key: RecordKey = MODDED.parse()?;
    let handle = base
        .snapshot()
        .bind::<Binding>(&RecordRef::new(key.clone()))?;
    let old = base.view_handle(&handle).unwrap();
    let caption = old.fields().field_handle("caption").unwrap();
    let Some(ValueView::Reference(old_link)) = old.component(COMPONENT).unwrap().get("target")
    else {
        panic!("missing reference before publication");
    };
    let Lookup::Found(old_winner) = base.snapshot().outcome(&key) else {
        panic!("missing original winner");
    };
    // This package sorts before the two original package slots, which changes
    // their numeric values in the new generation.
    let writer = authoring::parse(
        r#"
        package "resident.aaa" version=1 release=1 next="0x1" {
            requires "resident.core" 1
            requires "resident.mod" 1
            put "resident.mod:0x1" "resident.core.definition" version=1 {
                field "caption" "Edited"
                list "entries" {}
            }
        }
        "#,
    )?;
    let published = base.with_writable(&writer, base.registry())?;
    assert!(!base.snapshot().same_generation(published.snapshot()));
    assert!(published.view_handle(&handle).is_none());
    assert!(published.view_winner(old_winner).is_err());
    assert!(published.view_reference(old_link).is_none());
    let current = published.view(&key).unwrap();
    assert_ne!(old.packed_key(), current.packed_key());
    assert_eq!(old.key(), current.key());
    assert!(matches!(
        current.fields().field(&caption),
        Err(FieldAccessError::DifferentSnapshot)
    ));
    assert!(current.component(COMPONENT).is_none(), "full Put clears it");
    assert!(matches!(
        current.fields().get("caption"),
        Some(ValueView::Text("Edited"))
    ));

    let same_generation = base.clone();
    assert!(same_generation.view_handle(&handle).is_some());
    assert!(same_generation.view_reference(old_link).is_some());
    let still_borrowed = same_generation.view(&key).unwrap();
    assert!(matches!(
        still_borrowed.fields().field(&caption)?,
        Some(ValueView::Text(LABEL))
    ));
    assert!(old.component(COMPONENT).is_some());
    assert_eq!(
        published
            .snapshot()
            .chain(current.packed_key())
            .unwrap()
            .iter()
            .map(|candidate| published
                .snapshot()
                .package(candidate.provider)
                .unwrap()
                .as_str())
            .collect::<Vec<_>>(),
        ["resident.mod", "resident.aaa"],
    );
    Ok(())
}

#[test]
fn typed_views_and_snapshot_handles_require_the_bound_schema_owner() -> TestResult {
    let (sources, _) = fixture()?;
    let store = RecordStore::from_packed(sources)?;
    let key: RecordKey = MODDED.parse()?;
    assert!(store.view_typed::<Binding>(&key)?.is_some());
    // The record is allocated by resident.mod and uses a schema from
    // resident.core. The schema supplier decides the binding's valid owner.
    let denied = store.view_typed::<WrongOwner>(&key).err().unwrap();
    assert!(denied.to_string().contains("resident.core"));
    let denied = store
        .snapshot()
        .bind::<WrongOwner>(&RecordRef::new(key))
        .err()
        .unwrap();
    assert!(denied.to_string().contains("resident.core"));
    Ok(())
}

#[test]
fn record_body_fingerprint_is_independent_of_package_slot_numbers() -> TestResult {
    let (mut sources, registry) = fixture()?;
    let store = RecordStore::from_packed(sources.clone())?;
    let key: RecordKey = MODDED.parse()?;
    let extra = PackageDocument::empty("resident.aaa".parse()?);
    sources.push((
        "unrelated.mrec".into(),
        mrec::encode(&extra, &[], &[], &registry)?,
    ));
    let shifted = RecordStore::from_packed(sources)?;
    let snapshot_a = store.snapshot();
    let snapshot_b = shifted.snapshot();
    let (Lookup::Found(a), Lookup::Found(b)) = (snapshot_a.outcome(&key), snapshot_b.outcome(&key))
    else {
        panic!("missing record");
    };
    assert_ne!(a.key, b.key);
    assert_eq!(store.body_fingerprint(a)?, shifted.body_fingerprint(b)?);
    Ok(())
}

#[test]
fn authored_text_pool_stays_constant_for_many_identical_values() -> TestResult {
    let (sources, registry) = fixture()?;
    let mut core = authoring::parse(CORE_PACKAGE)?;
    let item = core.records[0].value.clone();
    for _ in 0..2048 {
        let key = core.allocate_key()?;
        core.records.push(OperationDocument {
            key,
            schema: DEFINITION.parse()?,
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: item.clone(),
        });
    }
    let schemas = parse_schemas(&core.id, CORE)?;
    let large_store = RecordStore::from_packed(vec![
        (
            "core.mrec".into(),
            mrec::encode(&core, &schemas, &[], &registry)?,
        ),
        sources[1].clone(),
    ])?;
    let small_store = RecordStore::from_packed(sources)?;
    let small = small_store.layout_stats().resident;
    let large = large_store.layout_stats().resident;
    assert_eq!(large.text_values, 1);
    assert_eq!(large.text_bytes, LABEL.len());
    assert_eq!(small.text_bytes, large.text_bytes);
    assert_eq!(small.text_values, large.text_values);
    assert_eq!(small.component_values, large.component_values);
    assert_eq!(large.field_cells - small.field_cells, 2048 * 4);
    assert_eq!(large.list_cells - small.list_cells, 2048);
    // Each extra body contributes four fields (two root, two nested) and one
    // list cell. The size delta has no terms for descriptor field names or
    // copies of the shared caption.
    assert_eq!(large.value_bytes - small.value_bytes, 2048 * (4 * 10 + 8));
    Ok(())
}

#[test]
fn runtime_compaction_drops_text_from_losing_candidates() -> TestResult {
    let (mut sources, registry) = fixture()?;
    let editor = authoring::parse(
        r#"
        package "resident.editor" version=1 release=1 next="0x1" {
            requires "resident.core" 1
            put "resident.core:0x1" "resident.core.definition" version=1 {
                field "caption" "Replacement"
                list "entries" {}
            }
        }
        "#,
    )?;
    // The mod uses the same original string, so omit it to isolate the loser.
    sources.pop();
    let descriptor = registry.get(DEFINITION).unwrap();
    let bytes = mrec::encode(&editor, &[], &[descriptor.import()], &registry)?;
    sources.push(("editor.mrec".into(), bytes));
    let store = RecordStore::from_packed(sources)?;
    assert_eq!(store.layout_stats().resident.text_values, 1);
    assert_eq!(
        store.layout_stats().resident.text_bytes,
        "Replacement".len()
    );
    let key: RecordKey = BASE.parse()?;
    let winner = store.view(&key).unwrap();
    assert!(matches!(
        winner.fields().get("caption"),
        Some(ValueView::Text("Replacement"))
    ));
    assert_eq!(
        store.snapshot().chain(winner.packed_key()).unwrap().len(),
        2
    );
    Ok(())
}

#[test]
fn tombstones_remove_bodies_and_restore_only_after_a_valid_put() -> TestResult {
    let (mut sources, registry) = fixture()?;
    let descriptor = registry.get(DEFINITION).unwrap();
    let import = descriptor.import();
    let deletion = authoring::parse(
        r#"
        package "resident.delete" version=1 release=1 next="0x1" {
            requires "resident.core" 1
            remove "resident.core:0x1" "resident.core.definition" version=1
        }
        "#,
    )?;
    let deleted_bytes = mrec::encode(&deletion, &[], std::slice::from_ref(&import), &registry)?;
    sources.push(("delete.mrec".into(), deleted_bytes));
    // The enabled add-on's reference still requires the removed definition.
    let failure = RecordStore::from_packed(sources.clone()).err().unwrap();
    assert!(failure.to_string().contains(BASE));

    let mut without_addon = sources.clone();
    without_addon.remove(1);
    let store = RecordStore::from_packed(without_addon)?;
    let key: RecordKey = BASE.parse()?;
    assert!(matches!(store.snapshot().outcome(&key), Lookup::Removed(_)));
    assert!(store.view(&key).is_none());
    assert_eq!(store.layout_stats().resident.text_values, 0);

    let revival = authoring::parse(
        r#"
        package "resident.revive" version=1 release=1 next="0x1" {
            requires "resident.core" 1
            requires "resident.delete" 1
            put "resident.core:0x1" "resident.core.definition" version=1 {
                field "caption" "Revived"
                list "entries" {}
            }
        }
        "#,
    )?;
    let revived_bytes = mrec::encode(&revival, &[], &[import], &registry)?;
    sources.push(("revive.mrec".into(), revived_bytes));
    let store = RecordStore::from_packed(sources)?;
    let revived = store.view(&key).unwrap();
    assert!(matches!(
        revived.fields().get("caption"),
        Some(ValueView::Text("Revived"))
    ));
    let modded = store.view(&MODDED.parse()?).unwrap();
    let Some(ValueView::Reference(reference)) = modded.component(COMPONENT).unwrap().get("target")
    else {
        panic!("missing reference after revival");
    };
    assert_eq!(store.view_reference(reference).unwrap().key(), key);
    let provenance = store.snapshot().chain(revived.packed_key()).unwrap();
    assert_eq!(provenance.len(), 3);
    assert_eq!(provenance[1].op, Operation::Remove);
    Ok(())
}
