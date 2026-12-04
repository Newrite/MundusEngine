//! Derive a private diagnostic scene from the same authored and packed forest rows.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Write},
    path::Path,
    sync::Arc,
};

use mundus_cook::hlod::forest_packets::ForestPacketPolicy;
use mundus_cook::records::{authoring_world_view, cooked_world_view};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, Bounds, Placement, PlacementPages, SpaceScene, WORLD_FORMAT_VERSION,
    WORLD_INDEX_KEY, WorldIndex, WorldRepresentation,
    hlod::{
        HlodLevel, HlodNode,
        selection::{HlodDistance, HlodDistanceBands},
    },
};
use serde::Serialize;
use serde_json::json;

const BANDS: &str = "settings/forest-spatial-bands.json";

fn error(message: &str) -> io::Error {
    io::Error::other(message)
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [pack, authoring, output, x, z] = args.as_slice() else {
        return Err("usage: forest_alpha_fixture FULL_PACK AUTHORING PRIVATE_AUTHORING X Z".into());
    };
    let leaf = HlodNode::new(
        HlodLevel::Cell128,
        [
            x.to_str().ok_or("invalid X")?.parse()?,
            z.to_str().ok_or("invalid Z")?.parse()?,
        ],
    )?;
    prepare(
        Path::new(pack),
        Path::new(authoring),
        Path::new(output),
        leaf,
    )
}

fn owned(placement: &Placement, leaf: HlodNode) -> bool {
    let [x, _, z] = placement.pose.translation;
    HlodNode::from_world_xz(HlodLevel::Cell128, [x, z]).is_ok_and(|node| node == leaf)
}

fn create(directory: &Path, key: &str) -> io::Result<BufWriter<File>> {
    let path = directory.join(key);
    fs::create_dir_all(
        path.parent()
            .ok_or_else(|| error("missing private output parent"))?,
    )?;
    Ok(BufWriter::new(File::create_new(path)?))
}

fn prepare(
    pack: &Path,
    authoring: &Path,
    output: &Path,
    leaf: HlodNode,
) -> Result<(), Box<dyn Error>> {
    let vfs = Vfs::new(vec![Mount::packed(pack)?]);
    let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
    let world = cooked_world_view(&vfs, &header)?;
    let policy = ForestPacketPolicy::read_optional(&vfs)?.ok_or("missing packed forest policy")?;
    let target = policy.target();
    let space = world
        .space(&target.space)
        .ok_or("packed forest room is missing")?;
    if target.world != world.id {
        return Err("forest policy belongs to a different packed world".into());
    }
    let original_index = fs::read(authoring.join(WORLD_INDEX_KEY))?;
    let authored_header = Arc::new(WorldIndex::from_bytes(&original_index)?);
    let authored = Vfs::new(vec![Mount::loose(authoring)?]);
    let original = authoring_world_view(&authored, &authored_header)?;
    if original.representation != WorldRepresentation::Authoring
        || original.id != world.id
        || original.space(&space.id) != Some(space)
        || original.spawn != world.spawn
    {
        return Err("authoring and packed world anchors differ".into());
    }
    let pages = PlacementPages::read(&vfs, world.clone(), &space.id)?;
    let parent = leaf.parent().ok_or("leaf has no parent")?;
    let mut packed = BTreeMap::new();
    let mut shards = Vec::new();
    let mut bounds = Bounds {
        min: [f32::INFINITY; 3],
        max: [f32::NEG_INFINITY; 3],
    };
    for page in pages
        .pages()
        .iter()
        .filter(|page| page.id.cell == parent.xz())
    {
        let rows = pages.read_page(page.id)?;
        let mut selected = 0usize;
        for row in rows {
            if policy.placement_bases().contains(&row.base) && owned(&row, leaf) {
                let row_bounds = pages.placement_bounds(&row)?;
                for axis in 0..3 {
                    bounds.min[axis] = bounds.min[axis].min(row_bounds.min[axis]);
                    bounds.max[axis] = bounds.max[axis].max(row_bounds.max[axis]);
                }
                if packed.insert(row.id.clone(), row).is_some() {
                    return Err("duplicate packed placement identity".into());
                }
                selected += 1;
            }
        }
        shards.push(json!({"id": page.id, "selected_rows": selected, "bytes": page.byte_len()}));
    }
    if packed.is_empty() {
        return Err("the selected canonical leaf has no packed forest rows".into());
    }
    let selected_bases: BTreeSet<_> = packed.values().map(|row| row.base.as_str()).collect();
    let base_by_id: BTreeMap<_, _> = original
        .bases()
        .iter()
        .map(|base| (base.id.as_str(), base))
        .collect();
    let mut materials = Vec::new();
    let mut mask_rows = 0;
    let mut opaque_rows = 0;
    for id in selected_bases {
        let asset = base_by_id.get(id).ok_or("missing authored base")?;
        if world.bases().iter().find(|base| base.id == id) != Some(*asset) {
            return Err(format!("packed material differs from authored base {id}").into());
        }
        let BaseGeometry::Mesh { mesh } = &asset.geometry else {
            return Err(format!("expected a rigid mesh for {id}").into());
        };
        let mesh = original
            .meshes
            .iter()
            .find(|asset| asset.id == *mesh)
            .ok_or("missing authored mesh")?;
        let packed_mesh = world
            .meshes
            .iter()
            .find(|asset| asset.id == mesh.id)
            .ok_or("missing packed mesh")?;
        if mesh != packed_mesh {
            return Err(format!("packed geometry descriptor differs from {}", mesh.id).into());
        }
        let mesh_bytes = fs::read(authoring.join(&mesh.key))?;
        let mesh_hash = blake3::hash(&mesh_bytes);
        let packed_fingerprint = vfs.resource_fingerprint(&packed_mesh.key, 0)?.fingerprint;
        if packed_fingerprint.len != mesh_bytes.len() as u64
            || &packed_fingerprint.digest != mesh_hash.as_bytes()
        {
            return Err(format!("packed geometry bytes differ from {}", mesh.id).into());
        }
        let texture = asset.base_color_texture.as_deref().map(|id| -> Result<_, Box<dyn Error>> {
            let authored = original.textures.iter().find(|texture| texture.id == id).ok_or("missing authored texture")?;
            let cooked = world.textures.iter().find(|texture| texture.id == id).ok_or("missing cooked texture")?;
            if (authored.width, authored.height) != (cooked.width, cooked.height) {
                return Err(format!("texture dimensions changed at {id}").into());
            }
            let auth = fs::read(authoring.join(&authored.key))?;
            let payload = vfs.resource_fingerprint(&cooked.key, 0)?.fingerprint;
            Ok(json!({"id": id, "source_key": authored.key, "source_blake3": blake3::hash(&auth).to_hex().as_str(),
                      "packed_key": cooked.key, "packed_blake3": blake3::Hash::from_bytes(payload.digest).to_hex().as_str()}))
        }).transpose()?;
        let rows = packed.values().filter(|row| row.base == id).count();
        match asset.alpha {
            BaseAlpha::Opaque {} => opaque_rows += rows,
            BaseAlpha::Mask { .. } if texture.is_some() => mask_rows += rows,
            _ => return Err(format!("unsupported forest material at {id}").into()),
        }
        materials.push(json!({"base": id, "rows": rows, "mesh_key": mesh.key,
                               "mesh_blake3": mesh_hash.to_hex().as_str(), "alpha": asset.alpha, "texture": texture}));
    }
    if mask_rows == 0 || opaque_rows == 0 {
        return Err("selected leaf needs both masked and opaque forest rows".into());
    }

    let mut scene: SpaceScene =
        serde_json::from_reader(BufReader::new(File::open(authoring.join(&space.scene))?))?;
    if scene.version != WORLD_FORMAT_VERSION || scene.space != space.id {
        return Err("scene source version or room differs".into());
    }
    let original_placements = scene.placements.len();
    let mut selected = BTreeMap::new();
    let mut keep = Vec::new();
    let mut other_forests = 0usize;
    let mut other_masks = 0usize;
    for placement in std::mem::take(&mut scene.placements) {
        if policy.placement_bases().contains(&placement.base) {
            if owned(&placement, leaf) {
                if selected
                    .insert(placement.id.clone(), placement.clone())
                    .is_some()
                {
                    return Err("duplicate authored forest placement".into());
                }
                keep.push(placement);
            } else {
                other_forests += 1;
            }
        } else if matches!(
            base_by_id
                .get(placement.base.as_str())
                .ok_or("unknown placement base")?
                .alpha,
            BaseAlpha::Mask { .. }
        ) {
            other_masks += 1;
        } else {
            keep.push(placement);
        }
    }
    if selected != packed {
        return Err("authored IDs, bases, or poses differ from the canonical packed leaf".into());
    }
    scene.placements = keep;
    let other_grass = scene.grass_patches.len();
    scene.grass_patches.clear();
    original.check_scene(space, &scene)?;

    let pose = [
        (bounds.min[0] + bounds.max[0]) * 0.5,
        bounds.max[1] + 400.0,
        (bounds.min[2] + bounds.max[2]) * 0.5,
    ];
    let bands = HlodDistanceBands::from_bytes(&vfs.read(BANDS)?)?;
    let distance = HlodDistance::to_bounds(pose, bounds)?;
    if !space.bounds.contains(pose)
        || !bands.band(HlodLevel::Cell128).wants_proxy(distance, false)
        || bands.band(HlodLevel::Cell256).wants_proxy(distance, true)
    {
        return Err("proposed station is outside the 128 m band or room".into());
    }
    let selected_rows: Vec<_> = selected.into_values().collect();
    let poses_hash = blake3::hash(&serde_json::to_vec(&selected_rows)?);
    let receipt = json!({
        "world": original.id, "space": space.id, "scene_key": space.scene,
        "leaf": [128, leaf.xz()[0], leaf.xz()[1]], "storage_cell": parent.xz(),
        "bounds": bounds, "camera": pose, "spawn": original.spawn, "room_bounds": space.bounds,
        "page_shards": shards, "selected_rows": selected_rows.len(),
        "selected_pose_blake3": poses_hash.to_hex().as_str(), "materials": materials,
        "opaque_rows": opaque_rows, "mask_rows": mask_rows, "original_placements": original_placements,
        "removed_other_forest": other_forests, "removed_other_masks": other_masks,
        "removed_grass_patches": other_grass, "remaining_placements": scene.placements.len(),
    });
    write_json(create(output, &space.scene)?, &scene)?;
    write_json(
        create(output, "forest-alpha-membership.json")?,
        &selected_rows,
    )?;
    write_json(create(output, "forest-alpha-source.json")?, &receipt)?;
    Ok(())
}

fn write_json(mut file: BufWriter<File>, value: &impl Serialize) -> Result<(), Box<dyn Error>> {
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}
