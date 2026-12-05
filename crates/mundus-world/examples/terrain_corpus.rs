//! Generate a nonflat authoring grid and a separate sparse edit layer for cook measurements.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use mundus_world::{
    Bounds, Pose, Space, SpaceScene, SpawnPoint, TerrainLayout, TerrainSample,
    USER_LAYER_FORMAT_VERSION, USER_LAYER_KEY, WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WorldIndex,
    WorldRepresentation,
};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};

const SPACE: &str = "terrain-corpus";
const SCENE_KEY: &str = "world/portal-lab/terrain-corpus.json";
const SPACING: f32 = 0.5;
const EDIT: [u32; 2] = [TerrainLayout::PAGE_CELLS, 2];

#[derive(Serialize)]
struct Scene<'a> {
    #[serde(flatten)]
    metadata: Value,
    terrain: &'a TerrainGrid,
}

#[derive(Serialize)]
struct TerrainGrid {
    #[serde(flatten)]
    layout: TerrainLayout,
    samples: Samples,
}

struct Samples([u32; 2]);

impl Serialize for Samples {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let [width, depth] = self.0;
        let count = usize::try_from(u64::from(width) * u64::from(depth))
            .map_err(serde::ser::Error::custom)?;
        let mut sequence = serializer.serialize_seq(Some(count))?;
        for z in 0..depth {
            for x in 0..width {
                sequence.serialize_element(&sample([x, z]))?;
            }
        }
        sequence.end()
    }
}

fn sample([x, z]: [u32; 2]) -> TerrainSample {
    let ridge = (x % 127) as f32 - 63.0;
    let valley = (z % 113) as f32 - 56.0;
    TerrainSample {
        height: ridge * valley / 256.0 + (x % 23) as f32 / 8.0 - (z % 19) as f32 / 8.0,
        material: ((x / 11 + z / 13) % 3) as u16,
    }
}

fn write_record(root: &Path, key: &str, record: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().expect("record keys have parents"))?;
    let mut writer = BufWriter::new(File::create_new(path)?);
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn prepare(root: &Path, dimensions: [u32; 2]) -> Result<(), Box<dyn Error>> {
    let [width, depth] = dimensions;
    // Every sample coordinate must be exact at the corpus spacing and origin.
    let max_dimension = (1 << f32::MANTISSA_DIGITS) + 1;
    if !(EDIT[0] + 2..=max_dimension).contains(&width)
        || !(EDIT[1] + 2..=max_dimension).contains(&depth)
    {
        return Err(
            io::Error::other("grid must contain the internal edit and exact coordinates").into(),
        );
    }
    fs::create_dir(root)?;
    let source = root.join("source");
    let index = WorldIndex {
        version: mundus_world::WORLD_INDEX_FORMAT_VERSION,
        record_bases: Vec::new(),
        representation: WorldRepresentation::Authoring,
        id: SPACE.into(),
        spawn: SpawnPoint {
            space: SPACE.into(),
            pose: Pose::IDENTITY,
        },
        spaces: vec![Space {
            id: SPACE.into(),
            scene: SCENE_KEY.into(),
            bounds: Bounds {
                min: [0.0, -32.0, 0.0],
                max: [
                    (width - 1) as f32 * SPACING,
                    32.0,
                    (depth - 1) as f32 * SPACING,
                ],
            },
        }],
        portals: Vec::new(),
        textures: Vec::new(),
        meshes: Vec::new(),
    };
    let grid = TerrainGrid {
        layout: TerrainLayout {
            origin: [0.0; 2],
            spacing: SPACING,
            dimensions,
        },
        samples: Samples(dimensions),
    };
    // Keep the regular scene record fields and replace only the streamed terrain.
    let mut metadata = serde_json::to_value(SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: SPACE.into(),
        placements: Vec::new(),
        terrain: None,
        terrain_pages: None,
        sun: None,
        water_surfaces: Vec::new(),
        grass_patches: Vec::new(),
    })?;
    metadata
        .as_object_mut()
        .expect("space scene is an object")
        .remove("terrain");
    let scene = Scene {
        metadata,
        terrain: &grid,
    };
    let edited = TerrainSample {
        height: sample(EDIT).height + 1.5,
        material: 7,
    };
    let user_layer = json!({
        "version": USER_LAYER_FORMAT_VERSION,
        "world": SPACE,
        "portals": [],
        "placements": [],
        "terrain_heights": [{ "space": SPACE, "coordinate": EDIT, "height": edited.height }],
        "terrain_paint": [{ "space": SPACE, "coordinate": EDIT, "material": edited.material }],
        "suns": [],
    });

    write_record(&source, SCENE_KEY, &scene)?;
    write_record(&root.join("user-layer"), USER_LAYER_KEY, &user_layer)?;
    write_record(&source, WORLD_INDEX_KEY, &index)?;
    println!("generated {width} × {depth} terrain samples and one edit at {EDIT:?}");
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [root, width, depth] = args.as_slice() else {
        return Err("usage: terrain_corpus <new-dir> <width-in-samples> <depth-in-samples>".into());
    };
    let parse = |arg: &std::ffi::OsStr| -> Result<u32, Box<dyn Error>> {
        Ok(arg.to_str().ok_or("dimensions must be UTF-8")?.parse()?)
    };
    prepare(Path::new(root), [parse(width)?, parse(depth)?])
}
