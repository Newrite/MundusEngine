use std::collections::BTreeMap;

use mundus_records::{
    Declaration, IdLedger, Lookup, Operation, Package, RecordKey, RecordType, Registry, Snapshot,
    parse_schemas,
};
use serde_json::json;

const DEFINITION: &str = "test.game.definition";
const BASE: &str = "test.native.base";
const MISSING: &str = "test.core:0xf";

struct Definition;

impl RecordType for Definition {
    const SCHEMA: &'static str = DEFINITION;
}

fn registry() -> Registry {
    let source = r#"
        record "test.game.definition" 1 {
            field 1 "target" "ref" target="test.native.base" optional=#true
            field 2 "amount" "u16"
        }
        record "test.native.base" 1
    "#;
    let mut registry = Registry::default();
    for schema in parse_schemas(&"test.core".parse().unwrap(), source).unwrap() {
        registry.register(schema).unwrap();
    }
    registry
}
fn package(id: &str, requires: &[&str], records: Vec<Declaration>) -> Package {
    Package {
        id: id.parse().unwrap(),
        release: 1,
        requires: requires
            .iter()
            .map(|id| (id.parse().unwrap(), 1))
            .collect::<BTreeMap<_, _>>(),
        before: Vec::new(),
        after: Vec::new(),
        ledger: serde_json::from_value(json!({"next":"0x10"})).unwrap(),
        records,
    }
}

fn declaration(key: &str, schema: &str, op: Operation) -> Declaration {
    Declaration {
        key: key.parse().unwrap(),
        schema: schema.parse().unwrap(),
        version: 1,
        editor_id: None,
        op,
        source: "fixture".into(),
        references: Vec::new(),
    }
}

#[test]
fn identity_round_trip_and_persisted_allocation() {
    let key = "test.core:0x800".parse::<RecordKey>().unwrap();
    assert_eq!(
        serde_json::to_value(&key).unwrap(),
        json!("test.core:0x800")
    );
    for bad in [
        "Test.core:0x800",
        "test..core:0x800",
        "test.core:0x0800",
        "test.core:0x0",
    ] {
        assert!(bad.parse::<RecordKey>().is_err(), "{bad}");
    }

    let mut ledger = IdLedger::default();
    let old = ledger.allocate().unwrap();
    ledger.retire(old).unwrap();
    let mut ledger: IdLedger =
        serde_json::from_value(serde_json::to_value(&ledger).unwrap()).unwrap();
    assert!(ledger.validate_live(old).is_err());
    assert_ne!(ledger.allocate().unwrap(), old);
    assert!(ledger.check_successor(&IdLedger::default()).is_err());
    let restored = serde_json::from_value(json!({"next":"0x3"})).unwrap();
    assert!(
        ledger
            .check_successor(&restored)
            .unwrap_err()
            .to_string()
            .contains("remain retired")
    );
    assert!(ledger.is_retired(old));
}

#[test]
fn dependency_order_selects_entire_provider_and_distinguishes_removal() {
    let key = "test.core:0x1";
    let base = package(
        "test.core",
        &[],
        vec![declaration(key, DEFINITION, Operation::Put)],
    );
    let left = package(
        "test.left",
        &["test.core"],
        vec![declaration(key, DEFINITION, Operation::Put)],
    );
    let right = package(
        "test.right",
        &["test.core"],
        vec![declaration(key, DEFINITION, Operation::Remove)],
    );
    let registry = registry();

    let input = [left.clone(), right.clone(), base.clone()];
    let snapshot = Snapshot::resolve(&input, &registry).unwrap();
    let Lookup::Removed(winner) = snapshot.outcome(&key.parse().unwrap()) else {
        panic!("expected removed")
    };
    assert_eq!(
        snapshot.package(winner.provider).unwrap().as_str(),
        "test.right"
    );
    assert_eq!(snapshot.chain(winner.key).unwrap().len(), 3);
    assert!(matches!(
        snapshot.outcome(&MISSING.parse().unwrap()),
        Lookup::Missing
    ));

    let restored = Snapshot::resolve(&[right, left, base], &registry).unwrap();
    let Lookup::Found(winner) = restored.outcome(&key.parse().unwrap()) else {
        panic!("expected restored")
    };
    assert_eq!(
        restored.package(winner.provider).unwrap().as_str(),
        "test.left"
    );
}

#[test]
fn invalid_catalog_metadata_and_edges_are_rejected() {
    let key = "test.core:0x1";
    let base = package(
        "test.core",
        &[],
        vec![declaration(key, DEFINITION, Operation::Put)],
    );
    let registry = registry();
    assert!(Snapshot::resolve(&[base.clone(), base.clone()], &registry).is_err());
    let repeated = package(
        "test.core",
        &[],
        vec![
            declaration(key, DEFINITION, Operation::Put),
            declaration(key, DEFINITION, Operation::Put),
        ],
    );
    assert!(Snapshot::resolve(&[repeated], &registry).is_err());
    let wrong = package(
        "test.other",
        &["test.core"],
        vec![declaration(key, BASE, Operation::Put)],
    );
    assert!(Snapshot::resolve(&[base.clone(), wrong], &registry).is_err());
    let wrong = package(
        "test.other",
        &[],
        vec![declaration(key, DEFINITION, Operation::Put)],
    );
    assert!(Snapshot::resolve(&[base.clone(), wrong], &registry).is_err());

    let mut dangling = base;
    dangling.records[0].references = registry
        .references(DEFINITION, 1, &json!({"amount":4,"target":MISSING}))
        .unwrap();
    assert!(Snapshot::resolve(&[dangling], &registry).is_err());
}

#[test]
fn body_must_match_declared_edges_and_handle_belongs_to_snapshot() {
    let key = "test.core:0x1";
    let target = "test.core:0x2";
    let input = [package(
        "test.core",
        &[],
        vec![
            declaration(key, DEFINITION, Operation::Put),
            declaration(target, BASE, Operation::Put),
        ],
    )];
    let registry = registry();
    let snapshot = Snapshot::resolve(&input, &registry).unwrap();
    let link = serde_json::from_value(json!(key)).unwrap();
    let handle = snapshot.bind::<Definition>(&link).unwrap();
    let winner = snapshot.get(&handle).unwrap();
    assert!(
        snapshot
            .validate_body(winner, &json!({"amount": 4}), &registry)
            .is_ok()
    );
    assert!(
        snapshot
            .validate_body(winner, &json!({"amount": 4, "target": target}), &registry)
            .is_err()
    );
    assert!(
        snapshot
            .validate_body(winner, &json!({"amount": -4}), &registry)
            .is_err()
    );

    let equivalent = Snapshot::resolve(&input, &registry).unwrap();
    assert!(equivalent.get(&handle).is_none());
    assert!(
        equivalent
            .validate_body(winner, &json!({"amount": 4}), &registry)
            .is_err()
    );
    assert!(snapshot.get(&handle).is_some());
}

#[test]
fn dependency_cycle_reports_an_actual_cycle() {
    let a = package("test.a", &["test.b"], Vec::new());
    let b = package("test.b", &["test.a"], Vec::new());
    let downstream = package("test.c", &["test.b"], Vec::new());
    let error = Snapshot::resolve(&[downstream, a, b], &registry())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("test.a -> test.b -> test.a")
            || error.contains("test.b -> test.a -> test.b")
    );
    assert!(!error.contains("test.c"));
}

#[test]
fn descriptor_fingerprint_depends_on_field_meaning_and_ignores_declaration_order() {
    let owner = "test.core".parse().unwrap();
    let source =
        r#"record "test.game.definition" 1 { field 1 "name" "text"; field 2 "amount" "u16"; }"#;
    let reordered =
        r#"record "test.game.definition" 1 { field 2 "amount" "u16"; field 1 "name" "text"; }"#;
    let changed = source.replace("u16", "u32");
    let fingerprint = |text| parse_schemas(&owner, text).unwrap()[0].fingerprint();
    assert_eq!(fingerprint(source), fingerprint(reordered));
    assert_ne!(fingerprint(source), fingerprint(&changed));
}

#[test]
fn published_local_ids_fill_u32_without_truncating_legacy_keys() {
    let key: RecordKey = "test.core:0xffffffff".parse().unwrap();
    assert_eq!(key.local().get(), u32::MAX);
    for legacy in ["test.core:0x100000000", "test.core:0xffffffffffffffff"] {
        let diagnostic = legacy.parse::<RecordKey>().unwrap_err().to_string();
        assert!(diagnostic.contains("u32"), "{diagnostic}");
    }
    assert!(serde_json::from_value::<IdLedger>(json!({"next":"0x100000000"})).is_err());

    let mut ledger: IdLedger = serde_json::from_value(json!({"next":"0xffffffff"})).unwrap();
    let last = ledger.allocate().unwrap();
    assert_eq!(last, key.local());
    ledger.validate_live(last).unwrap();
    assert!(ledger.allocate().is_err());
    let mut reopened: IdLedger =
        serde_json::from_value(serde_json::to_value(&ledger).unwrap()).unwrap();
    reopened.validate_live(last).unwrap();
    assert!(reopened.allocate().is_err());
}
