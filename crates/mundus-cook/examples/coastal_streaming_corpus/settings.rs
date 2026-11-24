use std::fs;
use std::path::Path;

use mundus_vfs::{Mount, Vfs};
use mundus_world::{PackedPlacementStartup, WORLD_INDEX_KEY, WorldIndex};
use serde_json::Value;

use super::Error;

/// Preserve the original render settings and expand the authored source read grants
/// needed by the ordinary cooker, game startup and editor baseline verifier.
pub fn fit_authoring_grants(
    authoring: &Path,
    index: &WorldIndex,
    placements: usize,
) -> Result<(), Error> {
    let source = Vfs::new(vec![Mount::loose(authoring)?]);
    let world_bytes = source.resource_len(WORLD_INDEX_KEY)?;
    update(
        authoring,
        PackedPlacementStartup::KEY,
        &[
            ("/budget/world_bytes", world_bytes),
            ("/budget/max_placements", placements as u64),
        ],
    )?;
    update(
        authoring,
        "settings/forest-far-lods.json",
        &[("/limits/world_bytes", world_bytes)],
    )?;

    let asset_count = (index.meshes.len() + index.textures.len()) as u64;
    let mut asset_lengths = index.meshes.iter().map(|mesh| mesh.byte_len()).chain(
        index
            .textures
            .iter()
            .map(|texture| texture.layout().map(|layout| layout.byte_len())),
    );
    let input_bytes = asset_lengths
        .try_fold(world_bytes, |total, len| total.checked_add(len?))
        .ok_or("invalid editor input lengths")?;

    // A provenance entry stores its JSON key, a u64 length and 32 u8 digest bytes.
    // Count every possible loose input with room for the largest encoded entry.
    let mut provenance_bytes = 192u64;
    for key in source.keys()? {
        provenance_bytes = provenance_bytes
            .checked_add(serde_json::to_string(&key)?.len() as u64 + 192)
            .ok_or("editor provenance length exceeds u64")?;
    }
    update(
        authoring,
        "settings/forest-node-packets.json",
        &[
            ("/limits/editor_source/world_bytes", world_bytes),
            ("/limits/editor_source/provenance_bytes", provenance_bytes),
            ("/limits/editor_source/raw_input_bytes", input_bytes),
            ("/limits/editor_source/asset_resources", asset_count),
            ("/limits/editor_source/placements", placements as u64),
        ],
    )
}

fn update(authoring: &Path, key: &str, grants: &[(&str, u64)]) -> Result<(), Error> {
    let path = authoring.join(key);
    let mut record: Value = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut changed = false;
    for &(field, required) in grants {
        let value = record
            .pointer_mut(field)
            .ok_or_else(|| format!("invalid grant {key}{field}"))?;
        let granted = value
            .as_u64()
            .ok_or_else(|| format!("invalid grant {key}{field}"))?;
        if required > granted {
            *value = required.into();
            changed = true;
        }
    }
    if changed {
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        fs::write(path, bytes)?;
    }
    Ok(())
}
