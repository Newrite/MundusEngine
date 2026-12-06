use std::{fs, path::Path};

use mundus_records::{
    Operation, Registry, Schema, mrec, parse_schemas,
    storage::{OperationDocument, PackageDocument},
};
use mundus_vfs::publish;
use serde_json::{Value, json};

use super::*;
use crate::records::installation::{
    GameRoot, MANIFEST, MANIFEST_VERSION, PackageManifest, Profile, write_json,
};

const SECTION: &str = "placements.json";
const COURTYARD: &str = "mundus.base:0x3";
const OBSERVATORY: &str = "mundus.base:0x4";
const BASE: &str = "mundus.base";
const KEY: &str = "mundus.base:0x2";

#[test]
fn installed_loose_and_packed_sections_keep_ownership_and_resolution_order() {
    let fixture = Fixture::new();
    fixture.overlay("mod.a", put(COURTYARD, None), true, false);
    fixture.overlay("mod.b", put(OBSERVATORY, None), true, true);
    let key = KEY.parse().unwrap();

    let open = |mods: &[&str]| fixture.profile(mods).open(None).unwrap().placements;
    let pristine = open(&[]);
    let origin = &pristine.rows[&key];
    assert_eq!(origin.provider.as_str(), BASE);
    assert_eq!(origin.original.as_ref().unwrap().id, "obelisk");
    for (order, winner, room) in [
        (["mod.a", "mod.b"], "mod.b", OBSERVATORY),
        (["mod.b", "mod.a"], "mod.a", COURTYARD),
    ] {
        let accepted = open(&order);
        let row = &accepted.rows[&key];
        assert_eq!(row.provider.as_str(), winner);
        assert_eq!(row.space.to_string(), room);
        assert_eq!(row.original, origin.original);
    }

    fixture.overlay("mod.b", json!({"op":"remove","key":KEY}), true, false);
    let removed = open(&["mod.a", "mod.b"]);
    assert!(removed.rows[&key].put.is_none());
    assert_eq!(removed.rows[&key].provider.as_str(), "mod.b");
    assert_eq!(removed.rows[&key].original, origin.original);
    assert!(open(&["mod.a"]).rows[&key].put.is_some());
}

#[test]
fn editor_history_keeps_identical_puts_and_bodyless_removes_in_profile_order() {
    let fixture = Fixture::new();
    fixture.overlay("mod.a", put(COURTYARD, None), true, false);
    fixture.overlay("mod.b", json!({"op":"remove","key":KEY}), true, true);
    let key = KEY.parse().unwrap();
    let a: PackageId = "mod.a".parse().unwrap();
    let b: PackageId = "mod.b".parse().unwrap();
    let profile = fixture.profile(&["mod.a", "mod.b"]);
    assert!(profile.open(None).unwrap().placement_history.is_none());
    let editor = profile
        .open_editor_with_budget(None, u64::MAX, true)
        .unwrap();
    let history = editor.placement_history.unwrap();
    let entry = history.entry(&key).unwrap();
    assert_eq!(entry.source.as_ref().unwrap().id, "obelisk");
    assert_eq!(entry.versions.len(), 3);
    assert_eq!(entry.versions[0].operation, entry.versions[1].operation);
    assert_eq!(entry.versions[1].provider, a);
    assert_eq!(entry.versions[2].provider, b);
    assert_eq!(entry.versions[2].operation, PlacementOperation::Remove);
    assert_eq!(history.affected(&a), &[key.clone()]);
    assert_eq!(history.affected(&b), &[key]);
}

#[test]
fn rejects_unauthorized_wrong_type_and_malformed_placement_candidates() {
    let fixture = Fixture::new();
    fixture.overlay("mod.test", put(COURTYARD, None), false, false);
    let problem = fixture.error(&["mod.test"]);
    assert!(
        problem.contains("requires a direct dependency"),
        "{problem}"
    );

    fixture.overlay(
        "mod.test",
        json!({"op":"remove","key":"mundus.base:0x1"}),
        true,
        false,
    );
    let problem = fixture.error(&["mod.test"]);
    assert!(
        problem.contains("collides with an MREC record"),
        "{problem}"
    );

    fixture.overlay(
        "mod.test",
        json!({"op":"remove","key":"mundus.base:0xff"}),
        true,
        false,
    );
    let problem = fixture.error(&["mod.test"]);
    assert!(
        problem.contains("no Placement origin declaration"),
        "{problem}"
    );

    fixture.overlay("mod.test", put(COURTYARD, Some("missing")), true, false);
    let problem = fixture.error(&["mod.test"]);
    assert!(problem.contains("foreign placement operation"), "{problem}");

    for target in ["mundus.base:0xff", "mundus.base:0x1"] {
        fixture.overlay("mod.test", put(target, None), true, false);
        assert!(fixture.error(&["mod.test"]).contains("wrong-type Space"));
    }

    let mut invalid_pose = put(COURTYARD, None);
    invalid_pose["pose"]["rotation"] = json!([0, 0, 0, 0]);
    fixture.overlay("mod.test", invalid_pose, true, false);
    let problem = fixture.error(&["mod.test"]);
    assert!(problem.contains("invalid base alias or pose"), "{problem}");
}

#[test]
fn rejects_duplicate_operations_across_sections() {
    let fixture = Fixture::new();
    fixture.overlay("mod.test", put(COURTYARD, None), true, false);
    let dir = fixture.root.path().join("Data/Mods/mod.test");
    let mut manifest = PackageManifest::read(&dir).unwrap();
    manifest.placements.push(PlacementSectionMount {
        mount: 0,
        key: "more.json".into(),
    });
    write_json(&dir.join(MANIFEST), &manifest).unwrap();
    write_json(
        &dir.join("Assets/more.json"),
        &json!({"version":2,"operations":[{"op":"remove","key":KEY}]}),
    )
    .unwrap();
    let problem = fixture.error(&["mod.test"]);
    assert!(
        problem.contains("duplicate placement operation"),
        "{problem}"
    );
}

#[test]
fn rejects_owned_remove_without_an_origin_put() {
    let fixture = Fixture::new();
    let dir = fixture.root.path().join("Data/Game");
    let mut manifest = PackageManifest::read(&dir).unwrap();
    fixture.write_section(&dir, &mut manifest, json!({"op":"remove","key":KEY}), false);
    let problem = fixture.error(&[]);
    assert!(
        problem.contains("no Placement origin declaration for an owned Remove"),
        "{problem}"
    );
}

#[test]
fn section_read_and_row_decode_respect_memory_grants() {
    let folder = tempfile::tempdir().unwrap();
    let data = json!({"version":2,"operations":[put(COURTYARD, Some("obelisk"))]});
    let bytes = serde_json::to_vec(&data).unwrap();
    fs::write(folder.path().join(SECTION), &bytes).unwrap();
    let vfs = Vfs::new(vec![Mount::loose(folder.path()).unwrap()]);
    let len = bytes.len() as u64;
    for (available, expected) in [(len, "read memory"), (2 * len, "decode memory")] {
        let error = visit_section(&vfs, SECTION, available, |_, _| unreachable!()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn cook_uses_proposed_base_section_before_asset_pack_exists() {
    let fixture = Fixture::new();
    fixture.overlay("mod.a", put(OBSERVATORY, None), true, false);
    let dir = fixture.root.path().join("Data/Game");
    let mut manifest = PackageManifest::read(&dir).unwrap();
    manifest.assets = vec!["Unpublished".into()];
    write_json(&dir.join(MANIFEST), &manifest).unwrap();

    let profile = fixture.profile(&["mod.a"]);
    assert!(profile.open(None).is_err());
    let prepared = profile
        .open_with_asset_override(
            None,
            &dir.join("Unpublished"),
            Mount::loose(&dir.join("Assets")).unwrap(),
        )
        .unwrap();
    let row = &prepared.placements.rows[&KEY.parse().unwrap()];
    assert_eq!(row.original.as_ref().unwrap().id, "obelisk");
    assert_eq!(row.provider.as_str(), "mod.a");
    assert_eq!(row.space.to_string(), OBSERVATORY);
    let receipt = &prepared.placement_receipts[0];
    assert_eq!(prepared.asset_paths[receipt.mount], dir.join("Unpublished"));
    assert_eq!(receipt.key, SECTION);
    assert_eq!(
        receipt.fingerprint,
        ResourceFingerprint::from_bytes(&fs::read(dir.join("Assets").join(SECTION)).unwrap())
    );
}

#[test]
fn cook_rejects_malformed_proposed_section_before_replacing_installed_pack() {
    let fixture = Fixture::new();
    let dir = fixture.root.path().join("Data/Game");
    let mut manifest = PackageManifest::read(&dir).unwrap();
    fixture.write_section(&dir, &mut manifest, put(COURTYARD, Some("obelisk")), true);
    let pack_path = dir.join("Packed");
    let before = Mount::packed(&pack_path).unwrap().catalog_digest();
    let candidate = tempfile::tempdir().unwrap();
    let mut malformed = put(COURTYARD, Some("obelisk"));
    malformed["definition"] = Value::Null;
    write_json(
        &candidate.path().join(SECTION),
        &json!({"version":2,"operations":[malformed]}),
    )
    .unwrap();
    let profile = fixture.profile(&[]);
    let problem = profile
        .open_with_asset_override(None, &pack_path, Mount::loose(candidate.path()).unwrap())
        .err()
        .unwrap()
        .to_string();
    assert!(
        problem.contains("mundus.base: section placements.json"),
        "{problem}"
    );
    assert_eq!(Mount::packed(&pack_path).unwrap().catalog_digest(), before);
    let installed = profile.open(None).unwrap();
    assert_eq!(
        installed.placements.rows[&KEY.parse().unwrap()]
            .space
            .to_string(),
        COURTYARD
    );
}

fn put(space: &str, adopted: Option<&str>) -> Value {
    let mut row = json!({
        "op":"put",
        "key": KEY,
        "space": space,
        "definition": "mundus.base:0x1",
        "pose": {"translation":[0,0,0],"rotation":[0,0,0,1]},
    });
    if let Some(id) = adopted {
        row["source"] = json!({"space":COURTYARD,"id":id});
    }
    row
}

struct Fixture {
    _directory: tempfile::TempDir,
    root: GameRoot,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = GameRoot::resolve(Some(directory.path())).unwrap();
        let core = PackageDocument::empty("mundus.core".parse().unwrap());
        let schemas = parse_schemas(
            &core.id,
            "record \"mundus.native.base-object\" 4 { field 1 \"test\" \"u32\"; }\nrecord \"mundus.native.space\" 1 { field 1 \"test\" \"u32\"; }",
        )
        .unwrap();
        let schema = &schemas[0];
        let mut registry = Registry::new();
        for schema in &schemas {
            registry.register(schema.clone()).unwrap();
        }
        let mut game = PackageDocument::empty(BASE.parse().unwrap());
        game.requires.insert(core.id.clone(), 1);
        let object = game.allocate_key().unwrap();
        assert_eq!(game.allocate_key().unwrap().to_string(), KEY);
        game.records.push(OperationDocument {
            key: object,
            schema: schema.id.clone(),
            version: schema.version,
            editor_id: None,
            op: Operation::Put,
            value: Some(json!({"test":1})),
        });
        for expected in [COURTYARD, OBSERVATORY] {
            let key = game.allocate_key().unwrap();
            assert_eq!(key.to_string(), expected);
            game.records.push(OperationDocument {
                key,
                schema: "mundus.native.space".parse().unwrap(),
                version: 1,
                editor_id: None,
                op: Operation::Put,
                value: Some(json!({"test":1})),
            });
        }
        let this = Self {
            _directory: directory,
            root,
        };
        this.write_records("Data/Core", &core, &schemas, &[], &registry);
        this.write_records(
            "Data/Game",
            &game,
            &[],
            &schemas.iter().map(Schema::import).collect::<Vec<_>>(),
            &registry,
        );
        let dir = this.root.path().join("Data/Game");
        let mut manifest = PackageManifest::read(&dir).unwrap();
        this.write_section(&dir, &mut manifest, put(COURTYARD, Some("obelisk")), false);
        this
    }

    fn write_records(
        &self,
        folder: &str,
        package: &PackageDocument,
        schemas: &[Schema],
        imports: &[mundus_records::SchemaImport],
        registry: &Registry,
    ) {
        let dir = self.root.path().join(folder);
        let manifest = PackageManifest {
            version: MANIFEST_VERSION,
            id: package.id.clone(),
            release: 1,
            records: Some("Records.mrec".into()),
            requires: None,
            imports: None,
            schemas: vec![],
            assets: vec![],
            placements: vec![],
            terrain: vec![],
        };
        write_json(&dir.join(MANIFEST), &manifest).unwrap();
        fs::write(
            dir.join("Records.mrec"),
            mrec::encode(package, schemas, imports, registry).unwrap(),
        )
        .unwrap();
    }

    fn overlay(&self, id: &str, operation: Value, depends: bool, packed: bool) {
        let dir = self.root.path().join("Data/Mods").join(id);
        let mut manifest = PackageManifest {
            version: MANIFEST_VERSION,
            id: id.parse().unwrap(),
            release: 1,
            records: None,
            requires: depends.then(|| [(BASE.parse().unwrap(), 1)].into_iter().collect()),
            imports: None,
            schemas: vec![],
            assets: vec![],
            placements: vec![],
            terrain: vec![],
        };
        self.write_section(&dir, &mut manifest, operation, packed);
    }

    fn write_section(
        &self,
        dir: &Path,
        manifest: &mut PackageManifest,
        operation: Value,
        packed: bool,
    ) {
        let name = if packed { "Packed" } else { "Assets" };
        let source = tempfile::tempdir().unwrap();
        let output = dir.join(name);
        let staging = if packed {
            source.path()
        } else {
            output.as_path()
        };
        write_json(
            &staging.join(SECTION),
            &json!({"version":2,"operations":[operation]}),
        )
        .unwrap();
        if packed {
            publish(&Vfs::new(vec![Mount::loose(staging).unwrap()]), &output).unwrap();
        }
        manifest.assets = vec![name.into()];
        manifest.placements = vec![PlacementSectionMount {
            mount: 0,
            key: SECTION.into(),
        }];
        write_json(&dir.join(MANIFEST), manifest).unwrap();
    }

    fn profile(&self, mods: &[&str]) -> crate::records::installation::InstalledProfile {
        let mut packages = vec!["Data/Core".into(), "Data/Game".into()];
        packages.extend(mods.iter().map(|name| Path::new("Data/Mods").join(name)));
        write_json(
            &self.root.path().join("Profiles/Default/Profile.json"),
            &Profile {
                version: 2,
                world: "mundus.base:0x5".parse().unwrap(),
                packages,
                config: None,
            },
        )
        .unwrap();
        self.root.read_profile("Default").unwrap()
    }

    fn error(&self, mods: &[&str]) -> String {
        self.profile(mods).open(None).err().unwrap().to_string()
    }
}

#[test]
fn editor_saves_early_placement_in_its_original_loose_or_packed_section() {
    use crate::records::installation::ProfileDraft;

    for packed in [false, true] {
        let fixture = Fixture::new();
        let mut a = put(COURTYARD, None);
        a["marker"] = json!("inspectable");
        a["baseAlias"] = json!("obelisk");
        a["origin"] = json!("authored in A");
        fixture.overlay("mod.a", a, true, packed);
        fixture.overlay("mod.b", put(OBSERVATORY, None), true, !packed);
        let profile = fixture.profile(&["mod.a", "mod.b"]);
        let prepared = profile
            .open_editor_with_budget(None, u64::MAX, true)
            .unwrap();
        let package: PackageId = "mod.a".parse().unwrap();
        let key = KEY.parse().unwrap();
        let history = prepared.placement_history.as_ref().unwrap();
        let mut replacement = history.entry(&key).unwrap().versions[1].operation.clone();
        let PlacementOperation::Put { put, .. } = &mut replacement else {
            panic!("expected early Put")
        };
        put.pose.translation[0] = 2.0;
        let target = &prepared.record_targets[&package];
        let (target, _) = target
            .open(
                ProfileDraft::open(&fixture.root, "Default").unwrap(),
                profile.clone(),
                prepared.records.shared_registry(),
                prepared.records_receipts.clone(),
            )
            .unwrap();
        let before = fs::read(target.directory().join(MANIFEST)).unwrap();
        let bad = {
            let mut bad = replacement.clone();
            let PlacementOperation::Put { put, .. } = &mut bad else {
                unreachable!()
            };
            put.definition = "mundus.base:0xff".parse().unwrap();
            bad
        };
        assert!(
            target
                .save_placement(&key, Some(&bad), u64::MAX, |_, _| Ok(()))
                .is_err()
        );
        let written = target
            .save_placement(&key, Some(&replacement), u64::MAX, |_, _| Ok(()))
            .unwrap();
        assert_eq!(written.section.key, SECTION);
        assert_eq!(written.section.mount, 0);
        assert_eq!(fs::read(target.directory().join(MANIFEST)).unwrap(), before);
        let reopened = profile
            .open_editor_with_budget(None, u64::MAX, true)
            .unwrap();
        assert_eq!(reopened.placements.rows[&key].provider.as_str(), "mod.b");
        assert_eq!(
            reopened
                .placement_history
                .unwrap()
                .entry(&key)
                .unwrap()
                .versions[1]
                .operation,
            replacement,
        );
        fs::write(
            target.directory().join(MANIFEST),
            [before, b"\n".to_vec()].concat(),
        )
        .unwrap();
        assert!(
            target
                .save_placement(&key, None, u64::MAX, |_, _| Ok(()))
                .is_err()
        );
    }
}

#[test]
fn placement_checkpoint_allows_an_omitted_package_but_detects_a_changed_open_section() {
    let fixture = Fixture::new();
    fixture.overlay("mod.a", put(COURTYARD, None), true, false);
    fixture.overlay("mod.b", put(OBSERVATORY, None), true, true);
    let full = fixture
        .profile(&["mod.a", "mod.b"])
        .open_editor_with_budget(None, u64::MAX, false)
        .unwrap();
    let checkpoint = full.records_receipts.checkpoint(None, true).unwrap();
    let subset = fixture.profile(&["mod.a"]);
    subset
        .open_editor_with_budget(None, u64::MAX, false)
        .unwrap()
        .records_receipts
        .check_checkpoint(&checkpoint)
        .unwrap();

    let directory = fixture.root.path().join("Data/Mods/mod.a");
    let section = directory.join("Assets").join(SECTION);
    let mut edit = fs::read(&section).unwrap();
    edit.push(b' ');
    fs::write(&section, edit).unwrap();
    let changed = subset
        .open_editor_with_budget(None, u64::MAX, false)
        .unwrap();
    let error = changed
        .records_receipts
        .check_checkpoint(&checkpoint)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("opened placement section changed on disk"),
        "{error}"
    );
}
