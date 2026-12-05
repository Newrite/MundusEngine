use serde_json::json;

use super::*;
use crate::parse_schemas;
use crate::storage::OperationDocument;

const BASE: &str = r#"
record "sample.base.item" 1 extensions=#true {
    field 1 "label" "text"
    field 2 "enabled" "bool" optional=#true default=#true
    field 3 "effort" "f32" min=-1.0 max=1.0 optional=#true default=0.25
}
"#;

const EXTENSION: &str = r#"
component "sample.overlay.stats" 1 {
    applies-to "sample.base.item"
    field 1 "item" "ref" target="sample.base.item"
}
"#;

fn fixture() -> (PackageDocument, Vec<Schema>, Registry) {
    let mut base = PackageDocument::empty("sample.base".parse().unwrap());
    let id = base.allocate_key().unwrap();
    base.records.push(OperationDocument {
        key: id,
        schema: "sample.base.item".parse().unwrap(),
        version: 1,
        editor_id: Some("example".into()),
        op: Operation::Put,
        value: Some(json!({ "label": "packaged material" })),
    });
    let schemas = parse_schemas(&base.id, BASE).unwrap();
    let mut registry = Registry::new();
    registry.register(schemas[0].clone()).unwrap();
    (base, schemas, registry)
}

#[test]
fn discovers_load_order_without_reading_records() {
    struct MetadataRead<'a> {
        cursor: io::Cursor<&'a [u8]>,
        limit: usize,
    }

    impl Read for MetadataRead<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let end = self.cursor.position() as usize + out.len();
            assert!(
                end <= self.limit,
                "discovery tried reading beyond package metadata"
            );
            self.cursor.read(out)
        }
    }

    impl Seek for MetadataRead<'_> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(position)
        }
    }

    let (mut base, schemas, registry) = fixture();
    base.requires.insert("other.base".parse().unwrap(), 15);
    base.before.push("other.later".parse().unwrap());
    base.after.push("other.earlier".parse().unwrap());
    let bytes = encode(&base, &schemas, &[], &registry).unwrap();
    let limit = wire::directory(&bytes, bytes.len()).unwrap().ranges[1].end;
    let metadata = read_package_metadata(MetadataRead {
        cursor: io::Cursor::new(bytes.as_slice()),
        limit,
    })
    .unwrap();
    let accepted = inspect(&bytes).unwrap();
    assert_eq!(metadata.id, accepted.id);
    assert_eq!(metadata.release, accepted.release);
    assert_eq!(metadata.requires, accepted.requires);
    assert_eq!(metadata.before, accepted.before);
    assert_eq!(metadata.after, accepted.after);
}

#[test]
fn embeds_schemas_and_preserves_explicit_optional_values() {
    let (mut base, schemas, registry) = fixture();
    let key = base.allocate_key().unwrap();
    base.records.push(OperationDocument {
        key,
        schema: schemas[0].id.clone(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(json!({ "label": "packaged material", "enabled": true, "effort": 0.375 })),
    });
    let bytes = encode(&base, &schemas, &[], &registry).unwrap();
    assert_eq!(
        bytes
            .windows(b"packaged material".len())
            .filter(|window| *window == b"packaged material")
            .count(),
        1
    );
    assert_eq!(&bytes[..8], b"MUNDREC\0");

    let metadata = inspect(&bytes).unwrap();
    let mut mounted = Registry::new();
    mounted.register(metadata.schemas[0].clone()).unwrap();
    assert_eq!(metadata.record_count(), 2);
    assert_eq!(metadata.decode(&mounted).unwrap(), base);
    assert_eq!(
        encode(&base, &metadata.schemas, &[], &mounted).unwrap(),
        bytes
    );
}

#[test]
fn encodes_foreign_keys_and_component_instances_and_pins_imports() {
    let (base, base_schemas, mut registry) = fixture();
    let mut extension = PackageDocument::empty("sample.overlay".parse().unwrap());
    extension.requires.insert(base.id.clone(), 1);
    let schemas = parse_schemas(&extension.id, EXTENSION).unwrap();
    registry.register(schemas[0].clone()).unwrap();
    registry.validate_links().unwrap();
    let key = extension.allocate_key().unwrap();
    extension.records.push(OperationDocument {
        key,
        schema: base.records[0].schema.clone(),
        version: 1,
        editor_id: None,
        op: Operation::Put,
        value: Some(json!({
            "label": "extended",
            "$components": { "sample.overlay.stats": { "item": "sample.base:0x1" } }
        })),
    });
    let expected = [base_schemas[0].import()];
    let bytes = encode(&extension, &schemas, &expected, &registry).unwrap();
    let metadata = inspect(&bytes).unwrap();
    assert_eq!(metadata.schemas, schemas);
    assert_eq!(metadata.imports, expected);
    assert_eq!(metadata.decode(&registry).unwrap(), extension);
    assert!(encode(&extension, &schemas, &[], &registry).is_err());
    let mut bad = expected;
    bad[0].fingerprint[0] ^= 0x80;
    assert!(encode(&extension, &schemas, &bad, &registry).is_err());
}

#[test]
fn checks_section_bounds_version_and_integrity() {
    let (base, schemas, registry) = fixture();
    let baseline = encode(&base, &schemas, &[], &registry).unwrap();
    assert!(inspect(&baseline[..baseline.len() - 1]).is_err());
    let mut invalid = baseline.clone();
    invalid[8..12].copy_from_slice(&2_u32.to_le_bytes());
    assert!(
        inspect(&invalid)
            .err()
            .unwrap()
            .to_string()
            .contains("version 2")
    );
    let mut invalid = baseline.clone();
    invalid[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(
        inspect(&invalid)
            .err()
            .unwrap()
            .to_string()
            .contains("range")
    );
    let mut invalid = baseline;
    *invalid.last_mut().unwrap() ^= 1;
    assert!(
        inspect(&invalid)
            .err()
            .unwrap()
            .to_string()
            .contains("digest")
    );
}

fn resign(bytes: &mut [u8]) {
    let digest = blake3::hash(&bytes[48..]);
    bytes[16..48].copy_from_slice(digest.as_bytes());
}

fn section_offset(bytes: &[u8], kind: usize) -> usize {
    let field_offset = 48 + (kind - 1) * 24 + 8;
    u64::from_le_bytes(bytes[field_offset..field_offset + 8].try_into().unwrap()) as usize
}

#[test]
fn rejects_malformed_index_and_values_even_with_matching_integrity() {
    let (base, schemas, registry) = fixture();
    let baseline = encode(&base, &schemas, &[], &registry).unwrap();
    let mut invalid = baseline.clone();
    let length_offset = section_offset(&baseline, 4) + 4 + 32;
    invalid[length_offset..length_offset + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    resign(&mut invalid);
    assert!(
        inspect(&invalid)
            .err()
            .unwrap()
            .to_string()
            .contains("range")
    );

    let mut invalid = baseline.clone();
    let body_offset = section_offset(&baseline, 5);
    invalid[body_offset..body_offset + 4].copy_from_slice(&1000_u32.to_le_bytes());
    resign(&mut invalid);
    let metadata = inspect(&invalid).unwrap();
    assert!(
        metadata
            .decode(&registry)
            .unwrap_err()
            .to_string()
            .contains("item count")
    );
}

#[test]
fn rejected_wire_value_cannot_hide_behind_a_winning_override() {
    let (base, schemas, registry) = fixture();
    let mut invalid_base = encode(&base, &schemas, &[], &registry).unwrap();
    let mut overlay = PackageDocument::empty("sample.overlay".parse().unwrap());
    overlay.requires.insert(base.id.clone(), 1);
    overlay.records.push(OperationDocument {
        value: Some(json!({ "label": "winning override", "enabled": true })),
        ..base.records[0].clone()
    });
    let overlay_bytes = encode(&overlay, &[], &[schemas[0].import()], &registry).unwrap();

    // Break the string slot of the first Put while preserving the MREC digest.
    let slot = section_offset(&invalid_base, 5) + 6;
    invalid_base[slot..slot + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    resign(&mut invalid_base);
    let err = crate::storage::RecordStore::from_packed(vec![
        ("base.mrec".to_owned(), invalid_base),
        ("overlay.mrec".to_owned(), overlay_bytes),
    ])
    .err()
    .expect("the losing origin is still structurally validated")
    .to_string();
    assert!(
        err.contains("sample.base:0x1") && err.contains("invalid string slot"),
        "{err}"
    );
}

#[test]
fn finite_binary32_uses_a_single_encoding_for_zero() {
    let mut encoded = Writer::default();
    encoded.f32(-0.0);
    assert_eq!(encoded.0, [0; 4]);
    assert_eq!(Reader::new(&encoded.0).f32().unwrap().to_bits(), 0);
    for rejected in [-0.0_f32, f32::NAN, f32::INFINITY] {
        assert!(
            Reader::new(&rejected.to_bits().to_le_bytes())
                .f32()
                .is_err()
        );
    }
}

#[test]
fn origin_declaration_must_be_live_and_carry_a_definition() {
    let (mut base, schemas, registry) = fixture();
    base.records[0].key = "sample.base:0x2".parse().unwrap();
    assert!(
        encode(&base, &schemas, &[], &registry)
            .unwrap_err()
            .to_string()
            .contains("has not been issued")
    );
    base.records[0].key = "sample.base:0x1".parse().unwrap();
    base.records[0].op = Operation::Remove;
    base.records[0].value = None;
    assert!(
        encode(&base, &schemas, &[], &registry)
            .unwrap_err()
            .to_string()
            .contains("origin definition")
    );
}
