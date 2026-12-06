use std::path::Path;

use mundus_vfs::{Mount, Vfs, publish};
use serde_json::json;
use tempfile::tempdir;

use crate::{RecordType, parse_schemas};

use super::*;

const TARGET: &str = "test.number";
const OTHER: &str = "test.other";
const REF: &str = "test.link";

fn registry() -> Registry {
    let source = r#"
record "test.number" 1 {
    field 1 "number" "u16"
}
record "test.other" 1 {
    field 1 "number" "u16"
}
record "test.link" 1 {
    field 1 "target" "ref" target="test.number"
}
record "test.factor" 1 {
    field 1 "factor" "f32" optional=#true default=0.1
}
"#;
    let mut registry = Registry::new();
    for schema in parse_schemas(&"test.base".parse().unwrap(), source).unwrap() {
        registry.register(schema).unwrap();
    }
    registry
}

fn put(key: RecordKey, schema: &str, body: Value) -> OperationDocument {
    OperationDocument {
        key,
        schema: schema.parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(body),
    }
}

fn base() -> (PackageDocument, RecordKey, RecordKey) {
    let mut doc = PackageDocument::empty("test.base".parse().unwrap());
    let number = doc.allocate_key().unwrap();
    let link = doc.allocate_key().unwrap();
    doc.records
        .push(put(link.clone(), REF, json!({ "target": number })));
    doc.records
        .push(put(number.clone(), TARGET, json!({ "number": 41 })));
    (doc, number, link)
}

fn write(root: &Path, key: &str, bytes: &[u8]) {
    let path = root.join(key);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn write_authoring(root: &Path, package: &PackageDocument) {
    write(
        root,
        AUTHORING_KEY,
        crate::authoring::render(package).as_bytes(),
    );
}

fn loose(root: &Path) -> Mount {
    Mount::loose(root).unwrap()
}

fn packed(root: &Path) -> Mount {
    Mount::packed(root).unwrap()
}

fn winner<'a>(store: &'a RecordStore, key: &RecordKey) -> &'a Winner {
    match store.snapshot().outcome(key) {
        Lookup::Found(winner) => winner,
        _ => panic!("missing {key}"),
    }
}

struct Unrelated {
    _number: u16,
}

impl RecordType for Unrelated {
    const SCHEMA: &'static str = OTHER;
}

#[test]
fn writable_round_trip_keeps_an_explicit_unused_schema_import() {
    let root = tempdir().unwrap();
    let registry = registry();
    let mut document = PackageDocument::empty("test.patch".parse().unwrap());
    let (_, number, _) = base();
    document.requires.insert(number.origin().clone(), 1);
    document
        .records
        .push(put(number, TARGET, json!({ "number": 17 })));
    let imports = [TARGET, OTHER].map(|schema| registry.get(schema).unwrap().import());
    let bytes = mrec::encode(&document, &[], &imports, &registry).unwrap();
    write(root.path(), WRITABLE_KEY, &bytes);

    let mut writable =
        WritablePackage::open_with_registry(root.path(), document.id.clone(), &registry).unwrap();
    document.records[0].value = Some(json!({ "number": 25 }));
    writable.save(&document, &registry).unwrap();
    let bytes = std::fs::read(root.path().join(WRITABLE_KEY)).unwrap();
    let saved = mrec::inspect(&bytes).unwrap();
    assert_eq!(
        saved.imports,
        mrec::inspect(&mrec::encode(&document, &[], &imports, &registry).unwrap())
            .unwrap()
            .imports
    );
    assert_eq!(saved.decode(&registry).unwrap(), document);
}

#[test]
fn installed_preview_uses_the_manifest_relative_records_file_as_its_source() {
    let registry = registry();
    let (base, number, _) = base();
    let bytes = format::encode_document(&base, &registry).unwrap();
    let original = RecordStore::from_installed_checked(
        vec![InstalledInput::Records("Base.mrec".into(), bytes)],
        true,
        |_, _| Ok(()),
    )
    .unwrap();
    let mut patch = PackageDocument::empty("test.patch".parse().unwrap());
    patch.requires.insert(base.id, 1);
    patch
        .records
        .push(put(number.clone(), TARGET, json!({"number": 27})));
    let path = "Data/Mods/Patch/Definitions/Custom.mrec";
    let edited = original
        .with_writable_source(&patch, Arc::from(path))
        .unwrap();
    assert_eq!(winner(&edited, &number).source.as_ref(), path);
}

#[test]
fn repeated_reference_paths_share_their_allocation_in_the_resident_index() {
    let registry = registry();
    let (mut package, number, first) = base();
    let second = package.allocate_key().unwrap();
    package
        .records
        .push(put(second.clone(), REF, json!({ "target": number })));
    let bytes = format::encode_document(&package, &registry).unwrap();
    let store = RecordStore::from_packed(vec![("Paths.mrec".into(), bytes)]).unwrap();
    assert!(Arc::ptr_eq(
        &winner(&store, &first).references[0].path,
        &winner(&store, &second).references[0].path,
    ));
}

#[test]
fn cooked_bundle_opens_embedded_descriptors_after_pack_rename() {
    let root = tempdir().unwrap();
    let source = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let registry = registry();
    let (base, number, link) = base();
    write_authoring(source.path(), &base);
    let source_vfs = Vfs::new(vec![loose(source.path())]);
    assert!(RecordStore::open(&source_vfs, &registry).unwrap().is_none());
    let authored = RecordStore::open_for_cooking(&source_vfs, &registry)
        .unwrap()
        .unwrap();
    authored.stage(&registry, stage.path()).unwrap();

    let old_name = root.path().join("pack");
    publish(&Vfs::new(vec![loose(stage.path())]), &old_name).unwrap();
    let renamed = root.path().join("renamed");
    std::fs::rename(old_name, &renamed).unwrap();
    let vfs = Vfs::new(vec![packed(&renamed)]);
    let cooked = RecordStore::open(&vfs, &Registry::default())
        .unwrap()
        .unwrap();
    let loaded = cooked.view(&link).unwrap().to_document();
    assert_eq!(loaded, json!({ "target": number }));
    assert_eq!(
        cooked.body_fingerprint(winner(&cooked, &link)).unwrap(),
        authored.body_fingerprint(winner(&authored, &link)).unwrap(),
    );
    let error = cooked
        .view_typed::<Unrelated>(&number)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("expected test.other"), "{error}");
    assert!(cooked.view_winner(winner(&authored, &link)).is_err());

    drop(vfs);
    drop(root);
    for _ in 0..3 {
        let view = cooked.view(&number).unwrap();
        assert_eq!(view.to_document(), json!({"number": 41}));
        assert_eq!(
            view.to_document(),
            cooked
                .view_winner(winner(&cooked, &number))
                .unwrap()
                .to_document(),
        );
    }
}

#[test]
fn failed_reload_does_not_change_live_definitions() {
    let registry = registry();
    let (base, number, _) = base();
    let source = (
        "source.mrec".to_owned(),
        format::encode_document(&base, &registry).unwrap(),
    );
    let original = RecordStore::from_packed(vec![source.clone()]).unwrap();
    let mut truncated = source.clone();
    truncated.1.pop();
    assert!(RecordStore::from_packed(vec![truncated]).is_err());
    let mut corrupt = source;
    let last = corrupt.1.last_mut().unwrap();
    *last ^= 1;
    assert!(RecordStore::from_packed(vec![corrupt]).is_err());
    assert_eq!(
        original.view(&number).unwrap().to_document(),
        json!({"number": 41}),
    );
}

#[test]
fn authoring_and_packed_body_fingerprints_use_the_same_float_semantics() {
    let source = tempdir().unwrap();
    let registry = registry();
    let (mut base, _, _) = base();
    let factor = base.allocate_key().unwrap();
    base.records.push(put(
        factor.clone(),
        "test.factor",
        json!({"factor": 0.1_f64}),
    ));
    write_authoring(source.path(), &base);
    let vfs = Vfs::new(vec![loose(source.path())]);
    let authored = RecordStore::open_for_editing(&vfs, &registry)
        .unwrap()
        .unwrap();
    let bytes = format::encode_document(&base, &registry).unwrap();
    let packed = RecordStore::from_packed(vec![("factor.mrec".to_owned(), bytes)]).unwrap();
    assert_eq!(
        packed.view(&factor).unwrap().to_document(),
        authored.view(&factor).unwrap().to_document(),
    );
    assert_eq!(
        packed.body_fingerprint(winner(&packed, &factor)).unwrap(),
        authored
            .body_fingerprint(winner(&authored, &factor))
            .unwrap(),
    );
}

#[test]
fn tombstone_rejects_live_inbound_reference_and_later_put_restores() {
    let registry = registry();
    let (base, number, _) = base();
    let mut drop_definition = PackageDocument::empty("test.drop".parse().unwrap());
    drop_definition.requires.insert(base.id.clone(), 1);
    drop_definition.records.push(OperationDocument {
        key: number.clone(),
        schema: TARGET.parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Remove,
        value: None,
    });
    let mut restore = PackageDocument::empty("test.restore".parse().unwrap());
    restore.requires.insert(base.id.clone(), 1);
    restore
        .records
        .push(put(number.clone(), TARGET, json!({"number": 99})));
    let bytes = |name: &str, document: &PackageDocument| {
        (
            name.to_owned(),
            format::encode_document(document, &registry).unwrap(),
        )
    };
    let before = bytes("base.mrec", &base);
    let tombstone = bytes("drop.mrec", &drop_definition);
    let replacement = bytes("restore.mrec", &restore);
    let original = RecordStore::from_packed(vec![before.clone()]).unwrap();
    assert!(
        RecordStore::from_packed(vec![before.clone(), replacement.clone(), tombstone.clone()])
            .is_err()
    );
    let resolved = RecordStore::from_packed(vec![before, tombstone, replacement]).unwrap();
    assert_eq!(
        original.view(&number).unwrap().to_document(),
        json!({"number": 41}),
    );
    assert_eq!(
        resolved.view(&number).unwrap().to_document(),
        json!({"number": 99}),
    );
    assert_eq!(
        resolved.snapshot().key(winner(&resolved, &number).key),
        Some(number)
    );
}

#[test]
fn selected_history_reads_authored_values_and_links_behind_tombstones() {
    let registry = registry();
    let (mut original, target, link) = base();
    let factor = original.allocate_key().unwrap();
    original
        .records
        .push(put(factor.clone(), "test.factor", json!({})));
    original.records[0].editor_id = Some("OriginalLink".into());

    let mut later = PackageDocument::empty("test.later".parse().unwrap());
    later.requires.insert(original.id.clone(), original.release);
    later
        .records
        .push(put(factor.clone(), "test.factor", json!({"factor": 0.1})));
    for (key, schema) in [(target.clone(), TARGET), (link.clone(), REF)] {
        later.records.push(OperationDocument {
            key,
            schema: schema.parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Remove,
            value: None,
        });
    }
    let mut store = RecordStore::from_packed_for_editing(
        [&original, &later]
            .into_iter()
            .map(|doc| {
                (
                    doc.id.to_string(),
                    format::encode_document(doc, &registry).unwrap(),
                )
            })
            .collect(),
    )
    .unwrap();

    let versions = store.record_versions(&link).unwrap();
    assert_eq!(versions[0].provider, original.id);
    assert_eq!(
        versions[0].operation.editor_id.as_deref(),
        Some("OriginalLink")
    );
    assert_eq!(versions[0].operation.version, 1);
    assert_eq!(versions[0].operation.value, Some(json!({"target": target})));
    assert_eq!(versions[1].provider, later.id);
    assert_eq!(versions[1].operation.op, Operation::Remove);
    assert_eq!(versions[1].operation.value, None);
    assert!(matches!(
        store.snapshot().outcome(&target),
        Lookup::Removed(_)
    ));
    assert!(
        store
            .validate_version(&link, &original.id)
            .unwrap_err()
            .to_string()
            .contains("targets removed")
    );
    let factors = store.record_versions(&factor).unwrap();
    assert_eq!(factors[0].operation.value, Some(json!({})));
    assert!(
        factors[1].operation.value.as_ref().unwrap()["factor"]
            .as_f64()
            .is_some()
    );
    store.release_sources();
    assert!(store.record_versions(&link).is_err());
    assert!(store.view(&factor).is_some());
}

#[test]
fn obsolete_json_authoring_is_rejected() {
    let source = tempdir().unwrap();
    let registry = registry();
    write(source.path(), OBSOLETE_AUTHORING_KEY, br#"{"version":1}"#);
    let vfs = Vfs::new(vec![loose(source.path())]);
    assert!(advertised(&vfs).unwrap());
    let message = RecordStore::open_for_cooking(&vfs, &registry)
        .err()
        .unwrap()
        .to_string();
    assert!(
        message.contains("obsolete Records authoring format"),
        "{message}"
    );
    assert!(message.contains(AUTHORING_KEY), "{message}");
}

#[test]
fn detached_authoring_accepts_explicit_core_dependency_for_any_origin() {
    let source = tempdir().unwrap();
    let core: PackageId = "mundus.core".parse().unwrap();
    let mut registry = Registry::new();
    let schemas = parse_schemas(
        &core,
        r#"
record "mundus.test.value" 1 {
    field 1 "number" "u16"
}
"#,
    )
    .unwrap();
    for schema in schemas {
        registry.register(schema).unwrap();
    }
    let mut authored = PackageDocument::empty("test.world".parse().unwrap());
    authored.requires.insert(core, 1);
    let key = authored.allocate_key().unwrap();
    authored
        .records
        .push(put(key.clone(), "mundus.test.value", json!({"number": 7})));
    write_authoring(source.path(), &authored);

    let vfs = Vfs::new(vec![loose(source.path())]);
    let store = RecordStore::open_for_cooking(&vfs, &registry)
        .unwrap()
        .unwrap();
    assert_eq!(
        store.view(&key).unwrap().to_document(),
        json!({"number": 7})
    );
    let staged = tempdir().unwrap();
    store.stage(&registry, staged.path()).unwrap();
    let packed = Vfs::new(vec![loose(staged.path())]);
    let reopened = RecordStore::open(&packed, &Registry::new())
        .unwrap()
        .unwrap();
    assert_eq!(
        reopened.view(&key).unwrap().to_document(),
        json!({"number": 7})
    );
}

#[test]
fn writer_predecessor_and_ledger_prevent_reuse() {
    let source = tempdir().unwrap();
    let registry = registry();
    let id: PackageId = "test.writer".parse().unwrap();
    let mut active =
        WritablePackage::open_with_registry(source.path(), id.clone(), &registry).unwrap();
    let mut stale = active.clone();
    let mut doc = active.document().clone();
    doc.requires.insert("test.base".parse().unwrap(), 1);
    let key = doc.allocate_key().unwrap();
    doc.records
        .push(put(key.clone(), TARGET, json!({ "number": 70 })));
    active.save(&doc, &registry).unwrap();
    assert!(
        stale
            .save(&doc, &registry)
            .unwrap_err()
            .to_string()
            .contains("predecessor changed")
    );
    assert!(source.path().join(WRITABLE_KEY).is_file());

    let mut reopened = WritablePackage::open_with_registry(source.path(), id, &registry).unwrap();
    assert_eq!(reopened.document(), &doc);
    let mut missing = doc.clone();
    missing.records.clear();
    assert!(
        reopened
            .save(&missing, &registry)
            .unwrap_err()
            .to_string()
            .contains("retire")
    );
    let released = doc.clone();
    doc.retire_definition(&key).unwrap();
    reopened.save(&doc, &registry).unwrap();
    assert!(reopened.save(&released, &registry).is_err());

    let new_key = doc.allocate_key().unwrap();
    assert!(new_key.local() > key.local());
    doc.records
        .push(put(new_key, TARGET, json!({ "number": 71 })));
    let denied = reopened.save_checked(&doc, &registry, || Err(invalid("stale host generation")));
    assert!(denied.is_err());
    let reread =
        WritablePackage::open_with_registry(source.path(), doc.id.clone(), &registry).unwrap();
    assert!(reread.document().records.is_empty());
}

#[test]
fn publication_cannot_reassign_old_ledger_holes() {
    let mut old = PackageDocument::empty("test.base".parse().unwrap());
    let previously_issued = old.allocate_key().unwrap();
    let mut candidate = old.clone();
    candidate
        .records
        .push(put(previously_issued, TARGET, json!({"number": 70})));
    assert!(check_publication_history(&old, &candidate).is_err());
}

#[test]
fn record_body_keeps_json_nesting_and_nonfinite_guards() {
    let nested = |n| format!("{}null{}", "[".repeat(n), "]".repeat(n));
    assert!(value::strict(nested(127).as_bytes()).is_ok());
    assert!(value::strict(nested(128).as_bytes()).is_err());
    assert!(value::strict(b"[1e1000]").is_err());
}

#[test]
fn preview_keeps_two_packages_in_their_original_positions() {
    let registry = registry();
    let (base, number, _) = base();
    let overlay = |id: &str, value| {
        let mut document = PackageDocument::empty(id.parse().unwrap());
        document.requires.insert(base.id.clone(), 1);
        document
            .records
            .push(put(number.clone(), TARGET, json!({"number": value})));
        document
    };
    let early = overlay("test.early", 20);
    let late = overlay("test.late", 30);
    let sources = [&base, &early, &late].map(|document| {
        (
            document.id.to_string(),
            format::encode_document(document, &registry).unwrap(),
        )
    });
    let store = RecordStore::from_packed_for_editing(sources.into())
        .unwrap()
        .with_writable_source(&overlay("test.late", 31), Arc::from("late"))
        .unwrap()
        .with_writable_source(&overlay("test.early", 21), Arc::from("early"))
        .unwrap();
    let versions = store.record_versions(&number).unwrap();
    assert_eq!(
        versions
            .iter()
            .map(|version| &version.operation.value)
            .collect::<Vec<_>>(),
        [
            &Some(json!({"number": 41})),
            &Some(json!({"number": 21})),
            &Some(json!({"number": 31}))
        ]
    );
}
