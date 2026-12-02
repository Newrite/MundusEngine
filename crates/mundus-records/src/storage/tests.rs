use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use mundus_vfs::{Mount, Vfs, publish};
use serde::Deserialize;
use serde_json::json;
use tempfile::tempdir;

use crate::{Field, FieldKind, RecordType, Schema};

use super::*;

const TARGET: &str = "test.number";
const OTHER: &str = "test.other";
const REF: &str = "test.link";

fn registry() -> Registry {
    let mut registry = Registry::new();
    for schema in [TARGET, OTHER, REF] {
        let fields = if schema == REF {
            &[Field {
                id: 1,
                name: "target",
                kind: FieldKind::Reference(TARGET),
                optional: false,
            }]
        } else {
            &[Field {
                id: 1,
                name: "number",
                kind: FieldKind::U16,
                optional: false,
            }]
        };
        registry
            .register(Schema {
                id: schema,
                version: 1,
                fields,
                validate: |_| Ok(()),
            })
            .unwrap();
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

fn write_package(root: &Path, package: &PackageDocument) {
    write(root, PACKAGE_KEY, &serde_json::to_vec(package).unwrap());
}

fn loose(root: &Path) -> Mount {
    Mount::loose(root).unwrap()
}

fn packed(root: &Path) -> Mount {
    Mount::packed(root).unwrap()
}

fn open(vfs: &Vfs, registry: &Registry) -> RecordStore {
    RecordStore::open(vfs, registry).unwrap().unwrap()
}

fn failure(result: Result<Option<RecordStore>, StorageError>) -> String {
    result
        .err()
        .expect("expected failed publication")
        .to_string()
}

fn winner<'a>(store: &'a RecordStore, key: &RecordKey) -> &'a Winner {
    match store.snapshot().outcome(key) {
        Lookup::Found(winner) => winner,
        _ => panic!("missing {key}"),
    }
}

#[derive(Deserialize)]
struct Unrelated {
    #[serde(rename = "number")]
    _number: u16,
}

impl RecordType for Unrelated {
    const SCHEMA: &'static str = OTHER;
}

#[test]
fn cooked_catalog_uses_layer_local_slots_and_read_checks_types() {
    let root = tempdir().unwrap();
    let source = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let overlay_stage = tempdir().unwrap();
    let registry = registry();
    let (base, number, link) = base();
    write_package(source.path(), &base);
    let source_vfs = Vfs::new(vec![loose(source.path())]);
    let authored = open(&source_vfs, &registry);
    authored.stage(&registry, stage.path()).unwrap();

    let packed_catalog = std::fs::read_to_string(stage.path().join(CATALOG_KEY)).unwrap();
    let catalog: Value = serde_json::from_str(&packed_catalog).unwrap();
    assert_eq!(catalog["names"], json!(["test.base"]));
    assert_eq!(catalog["packages"][0]["records"][0]["key"], json!([0, 1]));
    assert_eq!(
        catalog["packages"][0]["records"][1]["refs"],
        json!([[1, [0, 1]]])
    );
    let raw = std::fs::read_to_string(stage.path().join("records/packed/00000000.bin")).unwrap();
    assert!(raw.contains(r#""target":[0,1]"#));

    let old_name = root.path().join("pack");
    publish(&Vfs::new(vec![loose(stage.path())]), &old_name).unwrap();
    let renamed = root.path().join("renamed");
    std::fs::rename(old_name, &renamed).unwrap();
    let base_mount = packed(&renamed);
    let cooked = open(&Vfs::new(vec![base_mount.clone()]), &registry);
    let (loaded, metrics) = cooked.read_measured(&link, &registry).unwrap().unwrap();
    assert_eq!(loaded, json!({ "target": number }));
    assert!(metrics.body_bytes <= metrics.payload_bytes_read);
    let estimate = cooked.read_bound(&link).unwrap();
    assert!(metrics.payload_bytes_read <= estimate.payload_bytes);
    assert_eq!(
        cooked.body_fingerprint(winner(&cooked, &link)).unwrap(),
        authored.body_fingerprint(winner(&authored, &link)).unwrap()
    );
    let error = cooked
        .read_typed::<Unrelated>(&number, &registry)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("expected test.other"), "{error}");

    let mod_root = tempdir().unwrap();
    let mut overlay = PackageDocument::empty("test.addon".parse().unwrap());
    overlay.requires.insert(base.id.clone(), 1);
    overlay
        .records
        .push(put(number.clone(), TARGET, json!({ "number": 99 })));
    write_package(mod_root.path(), &overlay);
    stage_overlay(
        &Vfs::new(vec![loose(mod_root.path())]),
        &registry,
        overlay_stage.path(),
    )
    .unwrap();
    let overlay_pack = root.path().join("another-pack");
    publish(&Vfs::new(vec![loose(overlay_stage.path())]), &overlay_pack).unwrap();
    let vfs = Vfs::new(vec![base_mount, packed(&overlay_pack)]);
    let with_overlay = open(&vfs, &registry);
    let result = with_overlay.read(&number, &registry).unwrap().unwrap();
    assert_eq!(result, json!({ "number": 99 }));
    let provider = winner(&with_overlay, &number).provider;
    assert_eq!(with_overlay.snapshot().package(provider), Some(&overlay.id));
    assert_eq!(
        with_overlay
            .snapshot()
            .chain(winner(&with_overlay, &number).key)
            .unwrap()
            .len(),
        2
    );
    // An equal key from a different owner snapshot is insufficient.
    assert!(
        with_overlay
            .read_winner(winner(&cooked, &link), &registry)
            .is_err()
    );
    assert_eq!(
        cooked.read(&number, &registry).unwrap(),
        Some(json!({ "number": 41 }))
    );
}

#[test]
fn corrupted_packed_winner_is_an_error_on_use() {
    let source = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let output = tempdir().unwrap();
    let registry = registry();
    let (base, number, _) = base();
    write_package(source.path(), &base);
    open(&Vfs::new(vec![loose(source.path())]), &registry)
        .stage(&registry, stage.path())
        .unwrap();
    publish(&Vfs::new(vec![loose(stage.path())]), output.path()).unwrap();

    let expected = br#"{"number":41}"#;
    let (shard, offset) = std::fs::read_dir(output.path())
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            if path.extension()?.to_str()? != "raw" {
                return None;
            }
            let bytes = std::fs::read(&path).unwrap();
            let offset = bytes
                .windows(expected.len())
                .position(|candidate| candidate == expected)?;
            Some((path, offset))
        })
        .next()
        .expect("packed record extent");
    let mut file = std::fs::OpenOptions::new().write(true).open(shard).unwrap();
    file.seek(SeekFrom::Start((offset + expected.len() - 3) as u64))
        .unwrap();
    file.write_all(b"9").unwrap();
    file.sync_all().unwrap();
    drop(file);

    let cooked = open(&Vfs::new(vec![packed(output.path())]), &registry);
    assert!(cooked.read(&number, &registry).is_err());
    assert!(matches!(
        cooked.snapshot().outcome(&number),
        Lookup::Found(_)
    ));
}

#[test]
fn required_capability_and_duplicate_authoring_fields_fail_before_acceptance() {
    let source = tempdir().unwrap();
    let registry = registry();
    let (base, _, _) = base();
    write(
        source.path(),
        PROFILE_KEY,
        br#"{"version":1,"required":["records-v1"]}"#,
    );
    let vfs = Vfs::new(vec![loose(source.path())]);
    assert!(advertised(&vfs).unwrap());
    assert!(failure(RecordStore::open(&vfs, &registry)).contains("companion"));
    write_package(source.path(), &base);
    assert!(RecordStore::open(&vfs, &registry).is_ok());
    let authored = std::fs::read_to_string(source.path().join(PACKAGE_KEY)).unwrap();
    let dup = authored.replace(r#""number":41"#, r#""number":42,"number":41"#);
    write(source.path(), PACKAGE_KEY, dup.as_bytes());
    assert!(failure(RecordStore::open(&vfs, &registry)).contains("duplicate JSON field"));
    let dup_requires = authored.replacen(
        r#""release":1,"#,
        r#""release":1,"requires":{"test.dep":1,"test.dep":2},"#,
        1,
    );
    write(source.path(), PACKAGE_KEY, dup_requires.as_bytes());
    assert!(failure(RecordStore::open(&vfs, &registry)).contains("duplicate required package"));
    write(
        source.path(),
        PACKAGE_KEY,
        br#"{"version":0,"legacy":{"integerIds":true}}"#,
    );
    assert!(failure(RecordStore::open(&vfs, &registry)).contains("version 0 is unsupported"));
}

#[test]
fn writer_predecessor_and_ledger_prevent_reuse() {
    let source = tempdir().unwrap();
    let registry = registry();
    let id: PackageId = "test.writer".parse().unwrap();
    let mut active = WritablePackage::open(source.path(), id.clone()).unwrap();
    let mut stale = active.clone();
    let mut doc = active.document().clone();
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

    let mut reopened = WritablePackage::open(source.path(), id).unwrap();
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
    let reread = WritablePackage::open(source.path(), doc.id.clone()).unwrap();
    assert!(reread.document().records.is_empty());
}

#[test]
fn save_and_pack_round_trip_precise_record_numbers() {
    let source = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let output = tempdir().unwrap();
    let mut registry = registry();
    let schema = "test.precise";
    registry
        .register(Schema {
            id: schema,
            version: 1,
            fields: &[Field {
                id: 1,
                name: "values",
                kind: FieldKind::Json,
                optional: false,
            }],
            validate: |_| Ok(()),
        })
        .unwrap();
    let id: PackageId = "test.writer".parse().unwrap();
    let mut writer = WritablePackage::open(source.path(), id.clone()).unwrap();
    let mut doc = writer.document().clone();
    let key = doc.allocate_key().unwrap();
    let precise = 51.248_178_375_505_404_f64;
    let body = json!({ "values": [{
        "precise": precise, "tiny": 2.003_039_774_426_776_2e-253_f64,
        "negativeZero": -0.0_f64, "max": u64::MAX, "text": "quote \" and slash \\",
    }] });
    doc.records.push(put(key.clone(), schema, body.clone()));
    writer.save(&doc, &registry).unwrap();
    let reopened = WritablePackage::open(source.path(), id).unwrap();
    assert_eq!(reopened.document(), &doc);
    let authored = open(&Vfs::new(vec![loose(source.path())]), &registry);
    authored.stage(&registry, stage.path()).unwrap();
    publish(&Vfs::new(vec![loose(stage.path())]), output.path()).unwrap();
    let cooked = open(&Vfs::new(vec![packed(output.path())]), &registry);
    let value = cooked.read(&key, &registry).unwrap().unwrap();
    assert_eq!(value, body);
    assert_eq!(
        value["values"][0]["precise"].as_f64().unwrap().to_bits(),
        precise.to_bits()
    );
    assert_eq!(
        value["values"][0]["negativeZero"]
            .as_f64()
            .unwrap()
            .to_bits(),
        (-0.0_f64).to_bits()
    );
    assert_eq!(
        cooked.body_fingerprint(winner(&cooked, &key)).unwrap(),
        authored.body_fingerprint(winner(&authored, &key)).unwrap()
    );
}

#[test]
fn record_body_keeps_json_nesting_and_nonfinite_guards() {
    let nested = |n| format!("{}null{}", "[".repeat(n), "]".repeat(n));
    assert!(value::strict(nested(127).as_bytes()).is_ok());
    assert!(value::strict(nested(128).as_bytes()).is_err());
    assert!(value::strict(b"[1e1000]").is_err());
}
