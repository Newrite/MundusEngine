//! Resolve a selected World record into the checked installed room graph.

use std::{cell::Cell, collections::BTreeMap, io, ops::Range, sync::Arc};

use crate::placement_input::{EffectivePlacements, PlacementHistory};
use mundus_records::{PackageId, PortalKey, SpaceKey, WorldKey, storage::RecordStore};
use mundus_vfs::Vfs;
use mundus_world::{
    GraphPortal, GraphSceneSource, GraphSpace, Portal, PortalEndpoint, Space, SpatialGraphBindings,
    SpatialGraphInputs, SpawnPoint, WorldError, WorldIndex,
    records_native::spatial::{PortalDefinition, SpaceDefinition, SpatialDefinitions},
};

pub struct PreparedSpatialGraph {
    pub source_header: Arc<WorldIndex>,
    pub header: Arc<WorldIndex>,
    pub bindings: Arc<SpatialGraphBindings>,
}

pub fn project(
    assets: &Vfs,
    owners: &BTreeMap<PackageId, Range<usize>>,
    store: &RecordStore,
    key: &WorldKey,
    placements: &EffectivePlacements,
    host_grant: u64,
) -> Result<PreparedSpatialGraph, WorldError> {
    project_with_placement_history(assets, owners, store, key, placements, host_grant, None)
}

pub fn project_with_placement_history(
    assets: &Vfs,
    owners: &BTreeMap<PackageId, Range<usize>>,
    store: &RecordStore,
    key: &WorldKey,
    placements: &EffectivePlacements,
    host_grant: u64,
    history: Option<&PlacementHistory>,
) -> Result<PreparedSpatialGraph, WorldError> {
    let definitions = SpatialDefinitions::read(store)?;
    let world = definitions
        .worlds
        .get(key)
        .ok_or_else(|| invalid(format!("selected World {key} is missing or removed")))?;
    let source = Sources {
        assets,
        owners,
        host_grant,
        retained: Cell::new(0),
    };
    let (source_mount, bytes) = source.read(key.origin(), &world.header)?;
    let source_header = Arc::new(WorldIndex::from_bytes(&bytes)?);
    source.retain(&world.header, bytes.len() as u64)?;
    drop(bytes);
    if source_header.id != world.id {
        return Err(invalid(format!(
            "World {key} from {} selects header {:?} for a different world {}",
            world.provider, world.header, source_header.id
        )));
    }

    let mut rooms = BTreeMap::new();
    let mut effective_spaces = Vec::new();
    let mut sun = BTreeMap::new();
    let mut scenes = BTreeMap::new();
    let canonical_scenes: BTreeMap<_, _> = source_header
        .spaces
        .iter()
        .enumerate()
        .map(|(index, space)| (space.scene.as_str(), (index, space)))
        .collect();
    for (space_key, space) in definitions
        .spaces
        .iter()
        .filter(|(_, space)| &space.world == key)
    {
        let canonical = space
            .scene
            .as_deref()
            .filter(|_| space_key.origin() == key.origin())
            .and_then(|path| canonical_scenes.get(path).copied());
        let id = canonical.map_or_else(
            || runtime_id("space", space_key.origin(), space_key.local().get()),
            |(_, space)| space.id.clone(),
        );
        rooms.insert(space_key.clone(), id.clone());
        let scene_key = if let Some((_, canonical)) = canonical {
            canonical.scene.clone()
        } else {
            let scene = project_scene(&source, space_key, space)?;
            scenes.insert(id.clone(), scene);
            format!("prepared-spaces/{id}.json")
        };
        let environment = &definitions.environments[&space.environment];
        sun.insert(id.clone(), environment.sun);
        effective_spaces.push((
            canonical.map_or(usize::MAX, |(position, _)| position),
            Space {
                id: id.clone(),
                scene: scene_key,
                bounds: space.bounds,
            },
            GraphSpace {
                key: space_key.clone(),
                room: id,
                label: space.id.clone(),
                provider: space.provider.clone(),
                environment: space.environment.clone(),
                environment_provider: environment.provider.clone(),
            },
        ));
    }
    // Keep established canonical room sizes, ordinals and cache addresses; new
    // entries follow accepted key order. Display names do not affect either.
    effective_spaces.sort_by_key(|(position, _, _)| *position);
    let (spaces, space_bindings): (Vec<_>, Vec<_>) = effective_spaces
        .into_iter()
        .map(|(_, space, binding)| (space, binding))
        .unzip();
    let (portals, portal_bindings) = project_portals(&definitions, &rooms, key, &source_header)?;
    let spawn = SpawnPoint {
        space: rooms
            .get(&world.start_space)
            .ok_or_else(|| {
                invalid(format!(
                    "World {key} starts in Space {} outside its accepted graph",
                    world.start_space
                ))
            })?
            .clone(),
        pose: world.start_pose,
    };
    let mut projected = WorldIndex {
        spawn,
        spaces,
        portals,
        ..source_header.as_ref().clone()
    };
    crate::placement_projection::extend_record_bases(&mut projected, placements, &rooms)?;
    if let Some(history) = history {
        crate::placement_projection::extend_preview_bases(&mut projected, store, history, &rooms)?;
    }
    let header = if projected == *source_header {
        Arc::clone(&source_header)
    } else {
        Arc::new(projected)
    };
    let bindings = SpatialGraphBindings::new(SpatialGraphInputs {
        world: key.clone(),
        provider: world.provider.clone(),
        source_key: world.header.clone(),
        source_mount,
        source_header: source_header.clone(),
        header: header.clone(),
        spaces: space_bindings,
        portals: portal_bindings,
        space_owners: definitions
            .spaces
            .into_iter()
            .map(|(key, space)| (key, space.world))
            .collect(),
        sun,
        scenes,
    })?;
    Ok(PreparedSpatialGraph {
        source_header,
        header,
        bindings: Arc::new(bindings),
    })
}

fn project_scene(
    source: &Sources<'_>,
    space_key: &SpaceKey,
    space: &SpaceDefinition,
) -> Result<GraphSceneSource, WorldError> {
    if let Some(key) = &space.scene {
        let (mount, scoped) = source.locate(space_key.origin(), key)?;
        let io = |error| WorldError::Io {
            key: format!("{space_key}/{key}"),
            source: error,
        };
        let fingerprint = scoped
            .resource_fingerprint(key, source.host_grant.saturating_sub(source.retained.get()))
            .map_err(io)?
            .fingerprint;
        if scoped.resource_len(key).map_err(io)? != fingerprint.len {
            return Err(invalid(format!(
                "Space {space_key} scene {key:?} changed while accepting the source"
            )));
        }
        return Ok(GraphSceneSource::Backed {
            mount,
            key: key.clone(),
            label: space.id.clone(),
            fingerprint,
        });
    }
    Ok(GraphSceneSource::Empty)
}

fn project_portals(
    definitions: &SpatialDefinitions,
    rooms: &BTreeMap<SpaceKey, String>,
    world: &WorldKey,
    source: &WorldIndex,
) -> Result<(Vec<Portal>, Vec<GraphPortal>), WorldError> {
    let canonical: BTreeMap<_, _> = source
        .portals
        .iter()
        .enumerate()
        .map(|(index, portal)| (portal.id.as_str(), index))
        .collect();
    let mut result = Vec::new();
    for (key, portal) in &definitions.portals {
        let (Some(a), Some(b)) = (rooms.get(&portal.a.space), rooms.get(&portal.b.space)) else {
            if rooms.contains_key(&portal.a.space) || rooms.contains_key(&portal.b.space) {
                return Err(invalid(format!(
                    "Portal {key} from {} crosses worlds",
                    portal.provider
                )));
            }
            continue;
        };
        let position = (key.origin() == world.origin())
            .then(|| canonical.get(portal.id.as_str()).copied())
            .flatten();
        let id = position.map_or_else(
            || runtime_id("portal", key.origin(), key.local().get()),
            |_| portal.id.clone(),
        );
        result.push((
            position.unwrap_or(usize::MAX),
            portal_row(key, portal, id, a, b),
        ));
    }
    result.sort_by_key(|(position, _)| *position);
    Ok(result.into_iter().map(|(_, pair)| pair).unzip())
}

fn portal_row(
    key: &PortalKey,
    portal: &PortalDefinition,
    id: String,
    a: &str,
    b: &str,
) -> (Portal, GraphPortal) {
    (
        Portal {
            id: id.clone(),
            a: PortalEndpoint {
                space: a.to_owned(),
                pose: portal.a.pose,
            },
            b: PortalEndpoint {
                space: b.to_owned(),
                pose: portal.b.pose,
            },
            frame_half_size: portal.frame_half_size,
            half_size: portal.half_size,
        },
        GraphPortal {
            key: key.clone(),
            id,
            label: portal.id.clone(),
            provider: portal.provider.clone(),
            ends: [portal.a.space.clone(), portal.b.space.clone()],
            priority: portal.priority,
        },
    )
}

fn runtime_id(kind: &str, owner: &PackageId, local: u32) -> String {
    let digest = blake3::derive_key("mundus.spatial-room-package/v1", owner.as_str().as_bytes());
    format!(
        "{kind}-{}-{local:08x}",
        blake3::Hash::from_bytes(digest).to_hex()
    )
}

struct Sources<'a> {
    assets: &'a Vfs,
    owners: &'a BTreeMap<PackageId, Range<usize>>,
    host_grant: u64,
    retained: Cell<u64>,
}

impl Sources<'_> {
    fn retain(&self, key: &str, wire_bytes: u64) -> Result<(), WorldError> {
        let resident = wire_bytes.saturating_mul(3);
        self.admit(key, resident)?;
        self.retained.set(self.retained.get() + resident);
        Ok(())
    }

    fn admit(&self, key: &str, bytes: u64) -> Result<(), WorldError> {
        let remaining = self.host_grant.saturating_sub(self.retained.get());
        if bytes > remaining {
            return Err(WorldError::ReadGrant {
                key: key.to_owned(),
                required_bytes: bytes,
                available_bytes: remaining,
            });
        }
        Ok(())
    }

    fn locate(&self, owner: &PackageId, key: &str) -> Result<(usize, Vfs), WorldError> {
        let mounts = self.owners.get(owner).ok_or_else(|| {
            invalid(format!(
                "spatial source {key:?} has no asset mounts for {owner}"
            ))
        })?;
        let io = |source| WorldError::Io {
            key: format!("{owner}/{key}"),
            source,
        };
        let mount = self
            .assets
            .winning_authored_mount(key, mounts.clone())
            .map_err(io)?
            .ok_or_else(|| {
                io(io::Error::new(
                    io::ErrorKind::NotFound,
                    "spatial source is missing",
                ))
            })?;
        let assets = self
            .assets
            .authored_layer(mount)
            .ok_or_else(|| invalid("spatial source mount is outside its accepted profile"))?;
        Ok((mount, assets))
    }

    fn read(&self, owner: &PackageId, key: &str) -> Result<(usize, Vec<u8>), WorldError> {
        let (mount, assets) = self.locate(owner, key)?;
        let io = |source| WorldError::Io {
            key: format!("{owner}/{key}"),
            source,
        };
        let len = assets.resource_len(key).map_err(io)?;
        // The serialized input, integrity window and decoded metadata can overlap.
        let bound =
            Vfs::range_read_memory_bound(0..len, len).expect("complete resource byte range");
        let bytes = len
            .saturating_mul(4)
            .saturating_add(bound.verification_scratch_bytes);
        self.admit(key, bytes)?;
        let data = assets
            .read_range_exact_measured(key, 0..len, len)
            .map_err(io)?;
        Ok((mount, data.bytes))
    }
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}

#[cfg(test)]
mod tests;
