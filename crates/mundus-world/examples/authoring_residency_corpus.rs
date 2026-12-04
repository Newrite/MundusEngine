//! Generate loose world authoring corpora for residency comparisons.
//!
//! Run `cargo run --release -p mundus-world --example authoring_residency_corpus -- <new-dir> <space-count>`.
//! The comparison uses 8 and 128 spaces with mounts at `<new-dir>/source` and `<new-dir>/user-layer`.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    Bounds, NativeWorld, Placement, PlacementMarker, Pose, Space, SpaceScene, TerrainLayout,
    TerrainSample, USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY, WORLD_FORMAT_VERSION,
    WORLD_INDEX_KEY, WorldIndex, WorldRepresentation,
};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use serde_json::json;

#[path = "support/portal_lab.rs"]
mod portal_lab_records;

const PORTAL_LAB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/portal-lab");
const ANNEX_LAYOUT: TerrainLayout = TerrainLayout {
    origin: [0.0, 0.0],
    spacing: 0.5,
    dimensions: [257, 257],
};
const ANNEX_BOUNDS: Bounds = Bounds {
    min: [0.0, -16.0, 0.0],
    max: [128.0, 16.0, 128.0],
};
const MARKER: &str = "marker";
const MARKER_POSE: Pose = Pose {
    translation: [8.0, 1.0, 8.0],
    ..Pose::IDENTITY
};
const INHERITED_MARKER_POSE: Pose = Pose {
    translation: [8.5, 1.0, 8.0],
    ..MARKER_POSE
};
const SIGNED_ZERO_SAMPLE: [u32; 2] = [16, 16];

#[derive(Serialize)]
struct AnnexScene {
    #[serde(flatten)]
    metadata: SpaceScene,
    terrain: AnnexTerrain,
}

#[derive(Serialize)]
struct AnnexTerrain {
    #[serde(flatten)]
    layout: TerrainLayout,
    samples: AnnexSamples,
}

struct AnnexSamples(usize);

impl Serialize for AnnexSamples {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let [width, depth] = ANNEX_LAYOUT.dimensions;
        let mut sequence = serializer.serialize_seq(Some((width * depth) as usize))?;
        for z in 0..depth {
            for x in 0..width {
                sequence.serialize_element(&sample(self.0, [x, z]))?;
            }
        }
        sequence.end()
    }
}

fn sample(annex: usize, coordinate: [u32; 2]) -> TerrainSample {
    let [x, z] = coordinate.map(|axis| axis as i32);
    // Shift the ridges and material bands independently for each annex.
    let ridge = 32 - ((x + 3 * (annex % 129) as i32) % 129 - 64).abs();
    let valley = 28 - ((z + 5 * (annex % 113) as i32) % 113 - 56).abs();
    let height = if coordinate == SIGNED_ZERO_SAMPLE {
        0.0
    } else {
        (ridge * valley) as f32 / 256.0 + (x - z) as f32 / 128.0
    };
    TerrainSample {
        height,
        material: ((x / 11 + z / 13 + (annex % 3) as i32) % 3) as u16,
    }
}

fn portal_lab() -> io::Result<Vfs> {
    Ok(Vfs::new(vec![Mount::loose(Path::new(PORTAL_LAB))?]))
}

fn create_record(root: &Path, key: &str) -> io::Result<File> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().expect("world record keys have a parent"))?;
    File::create_new(path)
}

fn write_record(root: &Path, key: &str, record: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut writer = BufWriter::new(create_record(root, key)?);
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn annex_space(annex: usize) -> Space {
    let id = format!("annex-{annex:03}");
    Space {
        scene: format!("world/portal-lab/spaces/{id}.json"),
        id,
        bounds: ANNEX_BOUNDS,
    }
}

fn annex_scene(space: &Space, annex: usize) -> AnnexScene {
    AnnexScene {
        metadata: SpaceScene {
            version: WORLD_FORMAT_VERSION,
            space: space.id.clone(),
            placements: vec![Placement {
                id: MARKER.into(),
                pose: MARKER_POSE,
                base: "courtyard-basin-orb".into(),
                marker: Some(PlacementMarker::Inspectable),
                origin: Some(format!("{}#{MARKER}", space.scene)),
            }],
            terrain: None,
            terrain_pages: None,
            sun: None,
            water_surfaces: Vec::new(),
            grass_patches: Vec::new(),
        },
        terrain: AnnexTerrain {
            layout: ANNEX_LAYOUT,
            samples: AnnexSamples(annex),
        },
    }
}

fn prepare(root: &Path, space_count: usize) -> Result<(), Box<dyn Error>> {
    let original = portal_lab()?;
    let mut index = WorldIndex::from_bytes(&original.read(WORLD_INDEX_KEY)?)?;
    if index.representation != WorldRepresentation::Authoring {
        return Err("the Portal Lab fixture must contain authoring records".into());
    }
    let original_count = index.spaces.len();
    let annex_count = space_count
        .checked_sub(original_count)
        .filter(|count| *count > 0)
        .ok_or("space count must add at least one annex to Portal Lab")?;

    fs::create_dir(root)?;
    let source = root.join("source");
    for key in original.keys()? {
        if key != WORLD_INDEX_KEY {
            original.copy_to(&key, &mut create_record(&source, &key)?)?;
        }
    }

    index.spaces.extend((0..annex_count).map(annex_space));
    let index = Arc::new(WorldIndex::from_bytes(&serde_json::to_vec(&index)?)?);
    for (annex, space) in index.spaces[original_count..].iter().enumerate() {
        write_record(&source, &space.scene, &annex_scene(space, annex))?;
    }

    // Check the scene reader and bounds with one decoded room at a time.
    let generated = Vfs::new(vec![Mount::loose(&source)?]);
    let catalog = portal_lab_records::portal_lab_catalog(&index, &generated)?;
    let effective = NativeWorld::new(index.clone(), catalog)?;
    let mut scene_bytes = 0;
    for space in &index.spaces {
        let bytes = generated.read(&space.scene)?;
        scene_bytes += bytes.len();
        effective.check_scene(space, &SpaceScene::from_bytes(&bytes)?)?;
    }

    let final_space = &index.spaces[space_count - 1].id;
    let mut inherited_sample = sample(annex_count - 1, SIGNED_ZERO_SAMPLE);
    inherited_sample.height = -0.0;
    let user_layer = json!({
        "version": USER_LAYER_FORMAT_VERSION,
        "world": index.id,
        "portals": [],
        "placements": [{ "space": final_space, "id": MARKER, "pose": INHERITED_MARKER_POSE }],
        "suns": [],
        "terrain_samples": [{
            "space": final_space,
            "coordinate": SIGNED_ZERO_SAMPLE,
            "sample": inherited_sample,
        }],
    });
    write_record(&root.join("user-layer"), USER_LAYER_KEY, &user_layer)?;
    write_record(&source, WORLD_INDEX_KEY, index.as_ref())?;
    println!(
        "generated {space_count} spaces ({scene_bytes} authoring scene bytes), with inherited edits in {final_space}"
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [root, space_count] = args.as_slice() else {
        return Err("usage: authoring_residency_corpus <new-dir> <space-count>".into());
    };
    prepare(
        Path::new(root),
        space_count
            .to_str()
            .ok_or("space count must be UTF-8")?
            .parse()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::WorldEditor;

    #[test]
    fn generated_world_preserves_portal_lab_and_applies_the_inherited_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("corpus");
        prepare(&root, 8).unwrap();

        let original = portal_lab().unwrap();
        let source = Vfs::new(vec![Mount::loose(&root.join("source")).unwrap()]);
        let original_index =
            WorldIndex::from_bytes(&original.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let index = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let mut preserved = index.clone();
        preserved.spaces.truncate(2);
        assert_eq!(preserved, original_index);
        for key in original.keys().unwrap() {
            if key != WORLD_INDEX_KEY {
                assert_eq!(source.read(&key).unwrap(), original.read(&key).unwrap());
            }
        }
        assert_eq!(index.spaces.len(), 8);
        assert_eq!(index.spaces[2].id, "annex-000");
        assert_eq!(index.spaces[7].id, "annex-005");

        let plain = WorldEditor::open_with_catalog(
            |key| source.read(key),
            |world| portal_lab_records::portal_lab_catalog(world, &source),
        )
        .unwrap();
        let base = plain.scene("annex-005").unwrap();
        let terrain = base.terrain.as_ref().unwrap();
        assert_eq!(terrain.dimensions, [257, 257]);
        assert_eq!(terrain.sample([16, 16]).unwrap().height.to_bits(), 0);
        assert_ne!(
            terrain.sample([64, 16]).unwrap().height,
            plain
                .scene("annex-000")
                .unwrap()
                .terrain
                .as_ref()
                .unwrap()
                .sample([64, 16])
                .unwrap()
                .height,
        );

        let layered = Vfs::new(vec![
            Mount::loose(&root.join("source")).unwrap(),
            Mount::loose(&root.join("user-layer")).unwrap(),
        ]);
        let editor = WorldEditor::open_with_catalog(
            |key| layered.read(key),
            |world| portal_lab_records::portal_lab_catalog(world, &layered),
        )
        .unwrap();
        let edited = editor.scene("annex-005").unwrap();
        assert_eq!(edited.placements[0].id, "marker");
        assert_eq!(base.placements[0].pose.translation, [8.0, 1.0, 8.0]);
        assert_eq!(edited.placements[0].pose.translation, [8.5, 1.0, 8.0]);
        let edited = edited.terrain.as_ref().unwrap().sample([16, 16]).unwrap();
        assert_eq!(edited.height.to_bits(), (-0.0f32).to_bits());
        assert_eq!(edited.material, terrain.sample([16, 16]).unwrap().material);
    }
}
