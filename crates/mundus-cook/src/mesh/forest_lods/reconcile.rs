//! Incremental far-geometry repair against one immutable authored mount stack.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::Arc,
};

use mundus_vfs::{
    DeltaPublication, DeltaPublishStats, Mount, ResourceFingerprint, Vfs, publish_delta_if_current,
};
use mundus_world::hlod::donors::{DonorCoverage, ResolvedDonor};
use mundus_world::hlod::forest_geometry::{
    FOREST_GEOMETRY_VERSION, FOREST_RECIPE_BYTES, ForestGeometry, ForestGeometryAsset,
    ForestGeometryFingerprint, ForestGeometryManifest, ForestGeometryRecipe,
    ForestGeometrySelection, forest_distance_bands,
};
use mundus_world::{NativeWorld, WORLD_INDEX_KEY, WorldError, WorldIndex, WorldRepresentation};

use super::{RemainingBytes, build_asset, write_staged};

pub struct ForestGeometryRepair {
    /// Exact authored stack with the verified private mount appended if needed.
    pub vfs: Arc<Vfs>,
    pub manifest: ResourceFingerprint,
    pub reused_assets: usize,
    pub rebuilt_assets: Vec<String>,
    pub source_payload_bytes: u64,
    pub publication: Option<DeltaPublishStats>,
}

/// Reuse current far geometry or repair only stale donors. `output` must be the
/// dedicated private pack for this recipe, checked against all authored roots
/// with `hlod::dedicated_output`. Keep the original mount order and exclude
/// prior private mounts from `mounts`. Run this on a worker. `current` must be
/// cheap and stay false after revocation. Fence admission with the same source
/// request after this call before replacing any live catalog.
pub fn reconcile(
    mounts: &[Mount],
    recipe_key: &str,
    output: &Path,
    max_record_bytes: u64,
    current: impl Fn() -> bool,
) -> Result<ForestGeometryRepair, WorldError> {
    reconcile_with_world(mounts, recipe_key, output, max_record_bytes, None, current)
}

/// Accept the host's checked draw catalogue when Records and world assets are
/// mounted separately. The immutable packed header still owns spatial IDs.
pub fn reconcile_with_world(
    mounts: &[Mount],
    recipe_key: &str,
    output: &Path,
    max_record_bytes: u64,
    world: Option<&Arc<NativeWorld>>,
    current: impl Fn() -> bool,
) -> Result<ForestGeometryRepair, WorldError> {
    require_current(&current)?;
    let source = Arc::new(Vfs::new(mounts.to_vec()));
    if !source.is_packed_snapshot() {
        return Err(invalid(
            "forest geometry repair requires immutable packed donors",
        ));
    }
    let (recipe_body, recipe_bytes) = required_record(
        &source,
        recipe_key,
        max_record_bytes.min(FOREST_RECIPE_BYTES),
    )?;
    let recipe = ForestGeometryRecipe::decode(&recipe_bytes)?;
    let (bands_body, bands) = forest_distance_bands(&source)?.unzip();
    let manifest_grant = max_record_bytes - recipe_body.len;
    let (_, world_bytes) =
        required_record(&source, WORLD_INDEX_KEY, recipe.limits.world_bytes.get())?;
    let canonical = Arc::new(WorldIndex::from_bytes(&world_bytes)?);
    let world = match world {
        Some(world) if world.source_header() == &canonical => world.clone(),
        Some(_) => {
            return Err(invalid(
                "prepared far forest world differs from the packed header",
            ));
        }
        None => crate::records::cooked_world_view(&source, &canonical)
            .map_err(|error| io_error(WORLD_INDEX_KEY, error))?,
    };
    if recipe.world != world.id || world.representation != WorldRepresentation::Cooked {
        return Err(invalid(
            "forest geometry repair requires the exact cooked world",
        ));
    }
    let namespace = format!("forest-geometry/{}/{}", recipe.world, recipe.profile);
    let marker = format!("{namespace}/index.json");
    let prefix = format!("{namespace}/");
    if [WORLD_INDEX_KEY, recipe_key]
        .into_iter()
        .chain(world.spaces.iter().map(|space| space.scene.as_str()))
        .chain(world.meshes().iter().map(|mesh| mesh.key.as_str()))
        .chain(world.textures().iter().map(|texture| texture.key.as_str()))
        .any(|key| {
            key == namespace
                || key.starts_with(&prefix)
                || namespace
                    .strip_prefix(key)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
    {
        return Err(invalid(
            "authored forest inputs overlap their private geometry namespace",
        ));
    }
    let open = |vfs: &Arc<Vfs>| {
        ForestGeometry::open(
            vfs.clone(),
            world.clone(),
            &recipe.profile,
            recipe_key,
            max_record_bytes,
        )
    };
    if let Some(geometry) = current_geometry(open(&source))? {
        require_current(&current)?;
        return Ok(reused(source, geometry));
    }

    let private_mount = match Mount::packed_if_current(output, &current) {
        Ok(mount) => Some(mount),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(&marker, error)),
    };
    let mut private_assets = BTreeMap::new();
    let mut private_bodies = BTreeSet::new();
    let mut previous_marker = None;
    let mut effective = source.clone();
    if let Some(mount) = private_mount {
        let private = Vfs::new(vec![mount.clone()]);
        match read_manifest(&private, &recipe, &marker, manifest_grant)? {
            Some(Predecessor::Current(recorded)) => {
                private_bodies =
                    private_mesh_keys(&private, recorded.assets.values(), &namespace, &marker)?;
                previous_marker = Some(recorded.body);
                if recorded.distance_bands == bands_body {
                    private_assets = recorded.assets;
                }
                effective = with_private(&source, mount, &recipe.world, &recipe.profile, &marker)?;
                if let Some(geometry) = current_geometry(open(&effective))? {
                    require_current(&current)?;
                    return Ok(reused(effective, geometry));
                }
            }
            Some(Predecessor::Obsolete(body)) => {
                // Check namespace ownership before dropping obsolete private payloads.
                with_private(&source, mount, &recipe.world, &recipe.profile, &marker)?;
                previous_marker = Some(body);
                private_bodies = private
                    .keys()
                    .map_err(|error| io_error(&marker, error))?
                    .into_iter()
                    .filter(|key| key != &marker)
                    .collect();
            }
            None => return Err(invalid("private forest geometry pack lacks its manifest")),
        }
    }

    let mut authored_assets = match read_manifest(&source, &recipe, &marker, manifest_grant)? {
        Some(Predecessor::Current(recorded)) if recorded.distance_bands == bands_body => {
            recorded.assets
        }
        _ => BTreeMap::new(),
    };
    let selections: BTreeMap<_, _> = recipe
        .assets
        .iter()
        .map(|selection| (selection.base.as_str(), selection))
        .collect();
    let donors = recipe.resolve_donors(&source, &world)?;
    let DonorCoverage::Resolved(donors) = donors else {
        return Err(invalid(
            "forest geometry repair has unsupported effective donors",
        ));
    };
    let parent = output
        .parent()
        .ok_or_else(|| invalid("forest geometry cache needs an output parent"))?;
    let stage = tempfile::Builder::new()
        .prefix(".forest-geometry-")
        .tempdir_in(parent)
        .map_err(|error| io_error(&marker, error))?;
    let mut remaining = RemainingBytes {
        source: recipe.limits.source_bytes.get(),
        staged: recipe.limits.staged_bytes.get(),
    };
    let mut assets = Vec::new();
    let mut rebuilt_assets = Vec::new();
    let mut changed = Vec::new();
    for donor in donors.inputs() {
        require_current(&current)?;
        let base = &donor.base().id;
        let selection = selections[base.as_str()];
        if let Some(asset) = retain(
            private_assets.remove(base),
            &effective,
            &recipe,
            selection,
            donor,
        )? {
            charge(&mut remaining.staged, asset.mesh_body.len, &asset.mesh.key)?;
            private_bodies.remove(&asset.mesh.key);
            assets.push(asset);
        } else if let Some(asset) = retain(
            authored_assets.remove(base),
            &source,
            &recipe,
            selection,
            donor,
        )? {
            charge(&mut remaining.staged, asset.mesh_body.len, &asset.mesh.key)?;
            assets.push(asset);
        } else {
            let (asset, payload) = build_asset(
                &source,
                donor,
                selection,
                &namespace,
                &recipe,
                bands.as_ref(),
                &mut remaining,
            )
            .map_err(|error| invalid(format!("forest geometry donor {base}: {error}")))?;
            asset.validate_receipt(&recipe, selection, donor)?;
            write_staged(stage.path(), &asset.mesh.key, &payload)
                .map_err(|error| io_error(&asset.mesh.key, error))?;
            private_bodies.remove(&asset.mesh.key);
            changed.push(asset.mesh.key.clone());
            rebuilt_assets.push(base.clone());
            assets.push(asset);
        }
    }
    let source_payload_bytes = recipe.limits.source_bytes.get() - remaining.source;
    let reused_assets = assets.len() - rebuilt_assets.len();
    let manifest = ForestGeometryManifest {
        version: FOREST_GEOMETRY_VERSION,
        world: recipe.world,
        profile: recipe.profile.clone(),
        recipe: recipe_body.into(),
        distance_bands: bands_body,
        assets,
        source_payload_bytes,
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|source| WorldError::Json {
        record: "forest geometry manifest",
        source,
    })?;
    check_grant(&marker, bytes.len() as u64, manifest_grant)?;
    charge(&mut remaining.staged, bytes.len() as u64, &marker)?;
    write_staged(stage.path(), &marker, &bytes).map_err(|error| io_error(&marker, error))?;
    let expected = ResourceFingerprint::from_bytes(&bytes);
    let publication = publish_delta_if_current(
        &Vfs::new(vec![
            Mount::loose(stage.path()).map_err(|error| io_error(&marker, error))?,
        ]),
        output,
        DeltaPublication {
            marker: &marker,
            expected_marker: previous_marker,
            changed: &changed
                .iter()
                .map(String::as_str)
                .chain([marker.as_str()])
                .collect::<Vec<_>>(),
            removed: &private_bodies
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            aliases: &[],
            max_written_bytes: recipe.limits.write_bytes.get(),
        },
        &current,
    )
    .map_err(|error| io_error(&marker, error))?;
    let mount =
        Mount::packed_if_current(output, &current).map_err(|error| io_error(&marker, error))?;
    let private = Vfs::new(vec![mount.clone()]);
    if private
        .resource_fingerprint(&marker, 0)
        .map_err(|error| io_error(&marker, error))?
        .fingerprint
        != expected
    {
        return Err(io_error(
            &marker,
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "forest geometry repair superseded before verification",
            ),
        ));
    }
    private_mesh_keys(&private, &manifest.assets, &namespace, &marker)?;
    let vfs = with_private(&source, mount, &manifest.world, &manifest.profile, &marker)?;
    let geometry = open(&vfs)?
        .filter(|geometry| geometry.fingerprint() == expected)
        .ok_or_else(|| invalid("forest geometry repair was superseded before verification"))?;
    require_current(&current)?;
    Ok(ForestGeometryRepair {
        vfs,
        manifest: geometry.fingerprint(),
        reused_assets,
        rebuilt_assets,
        source_payload_bytes,
        publication: Some(publication),
    })
}

fn with_private(
    source: &Vfs,
    private: Mount,
    world: &str,
    profile: &str,
    marker: &str,
) -> Result<Arc<Vfs>, WorldError> {
    source
        .with_private_forest_geometry(private, world, profile)
        .map(Arc::new)
        .map_err(|error| io_error(marker, error))
}

fn reused(vfs: Arc<Vfs>, geometry: ForestGeometry) -> ForestGeometryRepair {
    ForestGeometryRepair {
        vfs,
        manifest: geometry.fingerprint(),
        reused_assets: geometry.assets().len(),
        rebuilt_assets: Vec::new(),
        source_payload_bytes: 0,
        publication: None,
    }
}

fn current_geometry(
    result: Result<Option<ForestGeometry>, WorldError>,
) -> Result<Option<ForestGeometry>, WorldError> {
    match result {
        Err(error) if stale(&error) || matches!(error, WorldError::Version { .. }) => Ok(None),
        other => other,
    }
}

fn retain(
    asset: Option<ForestGeometryAsset>,
    vfs: &Vfs,
    recipe: &ForestGeometryRecipe,
    selection: &ForestGeometrySelection,
    donor: &ResolvedDonor<'_>,
) -> Result<Option<ForestGeometryAsset>, WorldError> {
    let Some(asset) = asset else { return Ok(None) };
    match asset.validate_current(vfs, recipe, selection, donor) {
        Ok(()) => Ok(Some(asset)),
        Err(error) if stale(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn stale(error: &WorldError) -> bool {
    matches!(error, WorldError::Invalid(_))
        || matches!(error, WorldError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

struct Recorded {
    body: ResourceFingerprint,
    distance_bands: Option<ForestGeometryFingerprint>,
    assets: BTreeMap<String, ForestGeometryAsset>,
}

enum Predecessor {
    Current(Recorded),
    Obsolete(ResourceFingerprint),
}

fn read_manifest(
    vfs: &Vfs,
    recipe: &ForestGeometryRecipe,
    key: &str,
    grant: u64,
) -> Result<Option<Predecessor>, WorldError> {
    let Some((body, bytes)) = optional_record(vfs, key, grant)? else {
        return Ok(None);
    };
    let manifest = match ForestGeometryManifest::decode(&bytes) {
        Ok(manifest) => manifest,
        Err(WorldError::Version { .. }) => return Ok(Some(Predecessor::Obsolete(body))),
        Err(error) => return Err(error),
    };
    if manifest.world != recipe.world || manifest.profile != recipe.profile {
        return Err(invalid(
            "forest geometry predecessor does not match the repair scope",
        ));
    }
    let expected = manifest.assets.len();
    let assets: BTreeMap<_, _> = manifest
        .assets
        .into_iter()
        .map(|asset| (asset.base.clone(), asset))
        .collect();
    if assets.len() != expected {
        return Err(invalid("forest geometry predecessor has duplicate assets"));
    }
    Ok(Some(Predecessor::Current(Recorded {
        body,
        distance_bands: manifest.distance_bands,
        assets,
    })))
}

fn private_mesh_keys<'a>(
    vfs: &Vfs,
    assets: impl IntoIterator<Item = &'a ForestGeometryAsset>,
    namespace: &str,
    marker: &str,
) -> Result<BTreeSet<String>, WorldError> {
    let owned: BTreeSet<_> = assets
        .into_iter()
        .filter_map(|asset| {
            (!asset.base.contains('/')
                && asset.mesh.key == format!("{namespace}/{}.mesh", asset.base))
            .then_some(asset.mesh.key.as_str())
        })
        .collect();
    let mut bodies = BTreeSet::new();
    for key in vfs.keys().map_err(|error| io_error(marker, error))? {
        if key == marker {
            continue;
        }
        if !owned.contains(key.as_str()) {
            return Err(invalid(format!(
                "private forest geometry pack contains foreign key {key}"
            )));
        }
        bodies.insert(key);
    }
    Ok(bodies)
}

fn required_record(
    vfs: &Vfs,
    key: &str,
    grant: u64,
) -> Result<(ResourceFingerprint, Vec<u8>), WorldError> {
    optional_record(vfs, key, grant)?.ok_or_else(|| io_error(key, io::ErrorKind::NotFound.into()))
}

fn optional_record(
    vfs: &Vfs,
    key: &str,
    grant: u64,
) -> Result<Option<(ResourceFingerprint, Vec<u8>)>, WorldError> {
    let body = match vfs.resource_fingerprint(key, 0) {
        Ok(read) => read.fingerprint,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(key, error)),
    };
    check_grant(key, body.len, grant)?;
    let bytes = vfs
        .read_range_exact_measured(key, 0..body.len, body.len)
        .map_err(|error| io_error(key, error))?
        .bytes;
    Ok(Some((body, bytes)))
}

fn check_grant(key: &str, bytes: u64, available: u64) -> Result<(), WorldError> {
    if bytes <= available {
        Ok(())
    } else {
        Err(WorldError::ReadGrant {
            key: key.into(),
            required_bytes: bytes,
            available_bytes: available,
        })
    }
}

fn charge(remaining: &mut u64, bytes: u64, key: &str) -> Result<(), WorldError> {
    check_grant(key, bytes, *remaining)?;
    *remaining -= bytes;
    Ok(())
}

fn require_current(current: &impl Fn() -> bool) -> Result<(), WorldError> {
    current()
        .then_some(())
        .ok_or_else(|| io_error("forest geometry repair", io::ErrorKind::Interrupted.into()))
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}

fn io_error(key: &str, source: io::Error) -> WorldError {
    WorldError::Io {
        key: key.into(),
        source,
    }
}

#[cfg(test)]
mod tests;
