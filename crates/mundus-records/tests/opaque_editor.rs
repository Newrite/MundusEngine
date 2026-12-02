use std::fs;

use mundus_records::storage::{OperationDocument, PACKAGE_KEY, RecordStore, WritablePackage};
use mundus_records::{Field, FieldKind, Operation, RecordKey, Registry, Schema};
use mundus_vfs::{Mount, Vfs};
use serde_json::json;

const KNOWN: &str = "test.game.known";
const UNKNOWN: &str = "test.game.plugin";

fn registry() -> Registry {
    let mut registry = Registry::new();
    registry
        .register(Schema {
            id: KNOWN,
            version: 1,
            fields: &[Field {
                id: 1,
                name: "value",
                kind: FieldKind::U16,
                optional: false,
            }],
            validate: |_| Ok(()),
        })
        .unwrap();
    registry
}

#[test]
fn independent_editor_edit_preserves_unavailable_sibling_in_original_context() {
    let source = tempfile::tempdir().unwrap();
    let editor = tempfile::tempdir().unwrap();
    let bytes = br#"{
      "version":1,"id":"test.foundation","release":1,"ledger":{"next":"0x3"},
      "records":[
        {"key":"test.foundation:0x1","schema":"test.game.known","version":1,"op":"put","value":{"value":5}},
        {"key":"test.foundation:0x2","schema":"test.game.plugin","version":1,"op":"put","value":{"unknown-field": [ 3,  1, 2 ]}}
      ]
    }"#;
    let original = source.path().join(PACKAGE_KEY);
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::write(&original, bytes).unwrap();
    let vfs = Vfs::new(vec![Mount::loose(source.path()).unwrap()]);
    let registry = registry();

    assert!(RecordStore::open(&vfs, &registry).is_err());
    let editable = RecordStore::open_for_editing(&vfs, &registry)
        .unwrap()
        .unwrap();
    let known: RecordKey = "test.foundation:0x1".parse().unwrap();
    let opaque: RecordKey = "test.foundation:0x2".parse().unwrap();
    assert_eq!(editable.opaque_documents()[0].key, opaque);
    assert!(editable.read(&opaque, &registry).is_err());

    let mut writer = WritablePackage::open(editor.path(), "test.author".parse().unwrap()).unwrap();
    let mut draft = writer.document().clone();
    draft.requires.insert("test.foundation".parse().unwrap(), 1);
    draft.records.push(OperationDocument {
        key: known.clone(),
        schema: KNOWN.parse().unwrap(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(json!({"value": 7})),
    });
    let preview = editable.with_writable(&draft, &registry).unwrap();
    assert_eq!(preview.opaque_documents(), editable.opaque_documents());
    assert_eq!(
        preview.read(&known, &registry).unwrap(),
        Some(json!({"value": 7}))
    );
    assert!(preview.stage(&registry, editor.path()).is_err());

    writer.save(&draft, &registry).unwrap();
    assert_eq!(fs::read(&original).unwrap(), bytes);
    let mut conflict = draft;
    conflict.records[0].key = opaque;
    assert!(
        editable
            .with_writable(&conflict, &registry)
            .err()
            .unwrap()
            .to_string()
            .contains(UNKNOWN)
    );
}
