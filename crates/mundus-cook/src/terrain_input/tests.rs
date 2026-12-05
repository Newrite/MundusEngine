use std::{
    fs,
    path::{Path, PathBuf},
};

use mundus_records::{Registry, Schema, authoring, mrec, parse_schemas, storage::PackageDocument};
use mundus_vfs::publish;

use super::*;
use crate::records::installation::{
    GameRoot, InstalledProfile, MANIFEST, MANIFEST_VERSION, PROFILE_VERSION, PackageManifest,
    Profile, write_json,
};

const TERRAIN: &str = "mundus.base:0xa6";
const GRID: TerrainGrid = TerrainGrid {
    origin: [3.0, 3.0],
    spacing: 0.125,
    paint_steps_per_cell: 1,
};

fn section(operations: Vec<TerrainOperation>) -> TerrainSection {
    TerrainSection {
        version: VERSION,
        terrains: vec![TerrainSectionField {
            terrain: TERRAIN.parse().unwrap(),
            grid: GRID,
            operations,
        }],
    }
}

fn height(value: f32) -> TerrainOperation {
    TerrainOperation::Height {
        coordinate: [15, 8],
        height: Some(value),
    }
}

fn paint(layer: &str) -> TerrainOperation {
    TerrainOperation::Paint {
        coordinate: [15, 8],
        weights: Some(vec![TerrainWeight {
            layer: layer.parse().unwrap(),
            weight: u16::MAX,
        }]),
    }
}

fn sample(terrain: &EffectiveTerrain) -> (f32, TerrainLayerKey) {
    let field = &terrain.fields[&TERRAIN.parse().unwrap()];
    let sample = field.terrain.samples[8 * 49 + 15];
    (sample.height, field.palette[&sample.material].clone())
}

#[test]
fn installed_sections_compose_independent_channels_and_honor_same_channel_order() {
    let fixture = Fixture::new();
    let red = "mundus.base:0xab";
    let blue = "mundus.base:0xad";
    fixture.add("mod.a", Some(section(vec![height(0.625)])), false);
    fixture.add("mod.b", Some(section(vec![paint(blue)])), true);
    for order in [["mod.a", "mod.b"], ["mod.b", "mod.a"]] {
        assert_eq!(
            sample(&fixture.open(&order)),
            (0.625, blue.parse().unwrap())
        );
    }
    assert_eq!(sample(&fixture.open(&["mod.a"])).0, 0.625);
    assert_eq!(
        sample(&fixture.open(&["mod.b"])).0,
        sample(&fixture.open(&[])).0
    );

    fixture.add(
        "mod.a",
        Some(section(vec![height(0.625), paint(red)])),
        false,
    );
    assert_eq!(
        sample(&fixture.open(&["mod.a", "mod.b"])),
        (0.625, blue.parse().unwrap())
    );
    assert_eq!(
        sample(&fixture.open(&["mod.b", "mod.a"])),
        (0.625, red.parse().unwrap())
    );
}

#[test]
fn writer_checks_later_addresses_only_and_omitting_an_override_restores_the_lower_value() {
    let fixture = Fixture::new();
    let path = Path::new("Data/Mods/mod.a");
    fixture.add("mod.a", None, false);
    fixture.add("mod.b", Some(section(vec![height(0.625)])), true);
    let profile = fixture.profile(&["mod.a", "mod.b"]);
    use crate::records::installation::{ModTarget, ProfileDraft};
    let accepted = profile.open(Some(path)).unwrap();
    let edit = accepted.terrain_editor.as_ref().unwrap();
    let key = TERRAIN.parse().unwrap();
    assert!(edit.blocked_heights[&key].contains(&[15, 8]));
    assert!(edit.blocked_paint.is_empty());
    let disk = ProfileDraft::open(&fixture.root, "Test").unwrap();
    let (target, _) = ModTarget::open(disk.clone(), profile.clone(), path, &accepted).unwrap();
    let (stale, _) = ModTarget::open(disk, profile.clone(), path, &accepted).unwrap();
    assert!(target.save_terrain(&section(vec![height(0.8)])).is_err());
    target
        .save_terrain(&section(vec![paint("mundus.base:0xad")]))
        .unwrap();
    assert_eq!(
        sample(&profile.open(None).unwrap().terrain),
        (0.625, "mundus.base:0xad".parse().unwrap())
    );
    assert!(stale.save_terrain(&TerrainSection::default()).is_err());
    target.save_terrain(&TerrainSection::default()).unwrap();
    assert_eq!(
        sample(&profile.open(None).unwrap().terrain),
        sample(&fixture.open(&["mod.b"]))
    );
    let manifest = PackageManifest::read(&fixture.root.path().join(path)).unwrap();
    assert_eq!(manifest.assets.len(), 2);
    assert_eq!(manifest.terrain[0].mount, 1);
    assert_eq!(
        fs::read(fixture.root.path().join(path).join("Assets/other.txt")).unwrap(),
        b"retain"
    );
}

#[test]
fn unrelated_layer_keeps_paint_native_slot_and_explicit_legacy_slots() {
    let blue = "mod.b:0x1".parse::<TerrainLayerKey>().unwrap();
    let stock = "mundus.base:0xa7".parse::<TerrainLayerKey>().unwrap();
    let layers = BTreeMap::from([
        (
            blue.clone(),
            TerrainLayerDefinition {
                material: "mod.b:0x2".parse().unwrap(),
                legacy_index: None,
            },
        ),
        (
            stock.clone(),
            TerrainLayerDefinition {
                material: "mundus.base:0xa9".parse().unwrap(),
                legacy_index: Some(1),
            },
        ),
    ]);
    let assign = |layers: &BTreeMap<TerrainLayerKey, TerrainLayerDefinition>| {
        let mut palette = NativePalette::new();
        let mut indices = LayerIndices::new();
        extend_palette(&mut palette, &mut indices, layers.iter()).unwrap();
        indices
    };
    let original = assign(&layers);
    let mut expanded = layers;
    expanded.insert(
        "mod.a:0x1".parse().unwrap(),
        TerrainLayerDefinition {
            material: "mod.a:0x2".parse().unwrap(),
            legacy_index: None,
        },
    );
    let next = assign(&expanded);
    assert_eq!(next[&blue], original[&blue]);
    assert_eq!(next[&stock], 1);
    assert_ne!(next[&blue], next[&stock]);
}

#[test]
fn missing_covered_height_fails_and_all_missing_cells_claim_the_space() {
    let fixture = Fixture::new();
    fixture.add(
        "mod.a",
        Some(section(vec![TerrainOperation::Height {
            coordinate: [15, 8],
            height: None,
        }])),
        false,
    );
    let err = fixture
        .profile(&["mod.a"])
        .open(None)
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("missing covered height"), "{err}");
    let operations = (0..32)
        .flat_map(|z| {
            (0..48).map(move |x| TerrainOperation::Cell {
                coordinate: [x, z],
                present: false,
            })
        })
        .collect();
    fixture.add("mod.a", Some(section(operations)), false);
    let effective = fixture.open(&["mod.a"]);
    assert!(effective.fields.is_empty());
    assert!(
        effective
            .claimed_spaces
            .contains(&"mundus.base:0xa1".parse().unwrap())
    );
}

#[test]
fn new_negative_cells_reuse_the_existing_edges() {
    let fixture = Fixture::new();
    let mut operations = Vec::new();
    for z in 0..32 {
        operations.push(TerrainOperation::Cell {
            coordinate: [-1, z],
            present: true,
        });
    }
    for z in 0..33 {
        let coordinate = [-1, z];
        operations.push(TerrainOperation::Height {
            coordinate,
            height: Some(0.25),
        });
        operations.push(TerrainOperation::Paint {
            coordinate,
            weights: Some(vec![TerrainWeight {
                layer: "mundus.base:0xa7".parse().unwrap(),
                weight: u16::MAX,
            }]),
        });
    }
    fixture.add("mod.a", Some(section(operations)), false);
    let pristine = fixture.open(&[]);
    let expanded = fixture.open(&["mod.a"]);
    let key = TERRAIN.parse().unwrap();
    let expanded = &expanded.fields[&key];
    assert_eq!(expanded.cell_origin, [-1, 0]);
    assert_eq!(expanded.terrain.origin, [2.875, 3.0]);
    assert_eq!(expanded.terrain.dimensions, [50, 33]);
    assert_eq!(expanded.local_coordinate([-1, 0]), Some([0, 0]));
    assert_eq!(expanded.absolute_coordinate([1, 0]), Some([0, 0]));
    assert_eq!(
        expanded.terrain.samples[1],
        pristine.fields[&key].terrain.samples[0]
    );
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
        let game = authoring::parse(include_str!(
            "../../../../data/portal-lab/records/package.kdl"
        ))
        .unwrap();
        let schemas = parse_schemas(
            &core.id,
            include_str!("../../../../data/portal-lab/schemas/core.kdl"),
        )
        .unwrap();
        let own = parse_schemas(
            &game.id,
            include_str!("../../../../data/portal-lab/schemas/game.kdl"),
        )
        .unwrap();
        let mut registry = Registry::new();
        for schema in schemas.iter().chain(&own) {
            registry.register(schema.clone()).unwrap();
        }
        let imports = schemas.iter().map(Schema::import).collect::<Vec<_>>();
        let assets = root.path().join("Data/Game/Assets");
        fs::create_dir_all(assets.join("records")).unwrap();
        fs::write(
            assets.join(SECTION_KEY),
            include_bytes!("../../../../data/portal-lab/records/terrain.json"),
        )
        .unwrap();
        for (folder, document, descriptors, imports, raw_assets) in [
            ("Data/Core", &core, schemas.as_slice(), &[][..], false),
            ("Data/Game", &game, own.as_slice(), imports.as_slice(), true),
        ] {
            let dir = root.path().join(folder);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("Records.mrec"),
                mrec::encode(document, descriptors, imports, &registry).unwrap(),
            )
            .unwrap();
            let manifest = PackageManifest {
                version: MANIFEST_VERSION,
                id: document.id.clone(),
                release: 1,
                records: Some("Records.mrec".into()),
                schemas: Vec::new(),
                imports: None,
                requires: None,
                assets: if raw_assets {
                    vec!["Assets".into()]
                } else {
                    Vec::new()
                },
                placements: Vec::new(),
                terrain: if raw_assets {
                    vec![TerrainSectionMount {
                        mount: 0,
                        key: SECTION_KEY.into(),
                    }]
                } else {
                    Vec::new()
                },
            };
            write_json(&dir.join(MANIFEST), &manifest).unwrap();
        }
        Self {
            _directory: directory,
            root,
        }
    }

    fn add(&self, id: &str, section: Option<TerrainSection>, packed: bool) {
        let dir = self.root.path().join("Data/Mods").join(id);
        let assets = dir.join("Assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("other.txt"), b"retain").unwrap();
        let terrain = if let Some(section) = section {
            write_json(&assets.join(SECTION_KEY), &section).unwrap();
            vec![TerrainSectionMount {
                mount: 0,
                key: SECTION_KEY.to_owned(),
            }]
        } else {
            Vec::new()
        };
        if packed {
            publish(
                &Vfs::new(vec![Mount::loose(&assets).unwrap()]),
                &dir.join("Packed"),
            )
            .unwrap();
        }
        let manifest = PackageManifest {
            version: MANIFEST_VERSION,
            id: id.parse().unwrap(),
            release: 1,
            records: None,
            schemas: Vec::new(),
            imports: None,
            requires: Some(BTreeMap::from([("mundus.base".parse().unwrap(), 1)])),
            assets: vec![if packed { "Packed" } else { "Assets" }.into()],
            placements: Vec::new(),
            terrain,
        };
        write_json(&dir.join(MANIFEST), &manifest).unwrap();
    }

    fn profile(&self, mods: &[&str]) -> InstalledProfile {
        let mut packages = vec!["Data/Core".into(), "Data/Game".into()];
        packages.extend(
            mods.iter()
                .map(|name| PathBuf::from("Data/Mods").join(name)),
        );
        let profile = Profile {
            version: PROFILE_VERSION,
            world: "mundus.base:0xa0".parse().unwrap(),
            packages,
            config: None,
        };
        write_json(
            &self.root.path().join("Profiles/Test/Profile.json"),
            &profile,
        )
        .unwrap();
        InstalledProfile {
            root: self.root.clone(),
            name: "Test".into(),
            profile,
        }
    }

    fn open(&self, mods: &[&str]) -> EffectiveTerrain {
        self.profile(mods).open(None).unwrap().terrain
    }
}
