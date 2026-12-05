use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use mundus_cook::{
    records::installation::InstalledProfile,
    spatial_graph::PreparedSpatialGraph,
    terrain_input::{EffectiveTerrain, TerrainEditorInput},
    terrain_prepare::TerrainPreparationStats,
};
use mundus_records::RecordKey;
use mundus_world::{NativeWorld, TerrainLayout};

use crate::editor::terrain::PackageTerrainEditor;

use super::{PackageTerrainBinding, PackageTerrainRoom, TerrainAppearance};

pub(crate) type PackageTerrainRooms = BTreeMap<String, PackageTerrainBinding>;

pub(crate) fn package_material_roots(
    terrain: &EffectiveTerrain,
    graph: Option<&PreparedSpatialGraph>,
) -> BTreeSet<RecordKey> {
    let Some(graph) = graph else {
        return BTreeSet::new();
    };
    terrain.material_roots(|space| graph.bindings.room_for(space).is_some())
}

pub(crate) fn report_package_preparation(
    stats: &TerrainPreparationStats,
    pack: Option<&Path>,
    elapsed: Duration,
) {
    println!(
        "TERRAIN_PREPARED {}",
        serde_json::json!({
            "geometry_built": stats.geometry_built,
            "geometry_reused": stats.geometry_reused,
            "paint_built": stats.paint_built,
            "paint_reused": stats.paint_reused,
            "pages_published": stats.pages_published,
            "pages_reused": stats.pages_reused,
            "pages_removed": stats.pages_removed,
            "payload_bytes_written": stats.payload_bytes_written,
            "cache_metadata_bytes": stats.cache_metadata_bytes,
            "component_payload_bytes_written": stats.component_payload_bytes_written,
            "component_metadata_bytes_written": stats.component_metadata_bytes_written,
            "manifest_bytes_written": stats.manifest_bytes_written,
            "pack_shard_bytes_written": stats.pack_shard_bytes_written,
            "pack_catalog_bytes_written": stats.pack_catalog_bytes_written,
            "pack_path": pack,
            "elapsed_us": elapsed.as_micros(),
        })
    );
}

pub(crate) fn install_package_content(
    world: &Arc<NativeWorld>,
    terrain: EffectiveTerrain,
    mut layouts: BTreeMap<String, TerrainLayout>,
    editor: Option<(InstalledProfile, PathBuf, TerrainEditorInput)>,
    inspect_samples: bool,
) -> Result<(PackageTerrainRooms, Option<PackageTerrainEditor>), Box<dyn Error>> {
    let mut rooms = PackageTerrainRooms::new();
    for space in &terrain.claimed_spaces {
        if let Some(room) = world.space_id(space) {
            rooms.insert(room.to_owned(), PackageTerrainBinding::Removed);
        }
    }
    let mut fields = Vec::new();
    for (key, field) in terrain.fields {
        let Some(room) = world.space_id(&field.space) else {
            continue;
        };
        let layout = layouts
            .remove(room)
            .ok_or_else(|| format!("Terrain {key} has no prepared layout in {room}"))?;
        let materials = field
            .palette
            .iter()
            .map(|(&slot, layer)| (slot, terrain.layers[layer].material.clone()))
            .collect();
        let appearance = TerrainAppearance::records(world.catalog(), &materials)?;
        let source = editor
            .as_ref()
            .map(|(_, _, source)| source)
            .filter(|source| source.can_edit_field(&key));
        if let Some(source) = source {
            let blocked = mundus_world::TerrainEditBlockers {
                heights: local_blockers(source.blocked_heights.get(&key), &field),
                paint: local_blockers(source.blocked_paint.get(&key), &field),
            };
            let local =
                crate::editor::terrain::local_overrides(&key, &field, &source.owned, &blocked)?;
            fields.push(mundus_world::InstalledTerrain {
                space: room.to_owned(),
                key: key.clone(),
                terrain: field.terrain,
                palette: field
                    .palette
                    .iter()
                    .filter_map(|(&slot, layer)| source.can_reference_layer(layer).then_some(slot))
                    .collect(),
                local,
                blocked,
            });
        }
        rooms.insert(
            room.to_owned(),
            PackageTerrainBinding::Prepared(Arc::new(PackageTerrainRoom {
                key,
                layout,
                cell_origin: field.cell_origin,
                grid: field.grid,
                palette: Arc::new(field.palette),
                appearance,
                editable: source.is_some(),
                inspect_samples,
            })),
        );
    }
    let editor = match editor {
        Some((profile, directory, source)) if !fields.is_empty() => {
            let editable_rooms = rooms
                .iter()
                .filter_map(|(name, binding)| match binding {
                    PackageTerrainBinding::Prepared(room) => Some((name.clone(), Arc::clone(room))),
                    PackageTerrainBinding::Removed => None,
                })
                .collect();
            Some(PackageTerrainEditor::new(
                world,
                fields,
                editable_rooms,
                profile,
                directory,
                source,
            )?)
        }
        _ => None,
    };
    Ok((rooms, editor))
}

fn local_blockers(
    coordinates: Option<&BTreeSet<[i64; 2]>>,
    field: &mundus_cook::terrain_input::TerrainField,
) -> BTreeSet<[u32; 2]> {
    coordinates
        .into_iter()
        .flatten()
        .filter_map(|&coordinate| field.local_coordinate(coordinate))
        .collect()
}
