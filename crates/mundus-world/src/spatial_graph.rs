//! Typed installed graph and sealed inputs for package-owned rooms.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use mundus_records::{PackageId, PortalKey, SpaceEnvironmentKey, SpaceKey, WorldKey};
use mundus_vfs::{ResourceFingerprint, Vfs, validate_key};
use serde::Serialize;

use crate::{
    Space, SpaceScene, Sun, WORLD_FORMAT_VERSION, WorldError, WorldIndex, invalid, resource_io,
};

#[derive(Debug, Serialize)]
pub struct GraphSpace {
    pub key: SpaceKey,
    pub room: String,
    pub label: String,
    pub provider: PackageId,
    pub environment: SpaceEnvironmentKey,
    pub environment_provider: PackageId,
}

#[derive(Debug, Serialize)]
pub struct GraphPortal {
    pub key: PortalKey,
    pub id: String,
    pub label: String,
    pub provider: PackageId,
    pub ends: [SpaceKey; 2],
    pub priority: u32,
}

/// An empty package room or a source pinned to its exact authored mount.
#[derive(Debug)]
pub enum GraphSceneSource {
    Empty,
    Backed {
        mount: usize,
        key: String,
        label: String,
        fingerprint: ResourceFingerprint,
    },
}

/// All graph metadata belongs to the same accepted header and profile.
#[derive(Debug)]
pub struct SpatialGraphBindings {
    world: WorldKey,
    provider: PackageId,
    source_key: String,
    source_mount: usize,
    source_header: Arc<WorldIndex>,
    source_room_slots: BTreeMap<String, usize>,
    header: Arc<WorldIndex>,
    room_slots: BTreeMap<String, usize>,
    spaces: BTreeMap<String, GraphSpace>,
    space_ids: BTreeMap<SpaceKey, String>,
    space_owners: BTreeMap<SpaceKey, WorldKey>,
    portals: BTreeMap<String, GraphPortal>,
    sun: BTreeMap<String, Option<Sun>>,
    scenes: BTreeMap<String, GraphSceneSource>,
}

pub struct SpatialGraphInputs {
    pub world: WorldKey,
    pub provider: PackageId,
    pub source_key: String,
    pub source_mount: usize,
    pub source_header: Arc<WorldIndex>,
    pub header: Arc<WorldIndex>,
    pub spaces: Vec<GraphSpace>,
    pub portals: Vec<GraphPortal>,
    pub space_owners: BTreeMap<SpaceKey, WorldKey>,
    pub sun: BTreeMap<String, Option<Sun>>,
    pub scenes: BTreeMap<String, GraphSceneSource>,
}

impl SpatialGraphBindings {
    pub fn new(inputs: SpatialGraphInputs) -> Result<Self, WorldError> {
        let SpatialGraphInputs {
            world,
            provider,
            source_key,
            source_mount,
            source_header,
            header,
            spaces,
            portals,
            space_owners,
            sun,
            scenes,
        } = inputs;
        header.validate()?;
        if source_header.id != header.id
            || source_header.version != header.version
            || source_header.representation != header.representation
            || !header.record_bases.starts_with(&source_header.record_bases)
            || source_header.meshes != header.meshes
            || source_header.textures != header.textures
        {
            return Err(invalid(
                "spatial graph changed the source world's native descriptors",
            ));
        }
        mundus_vfs::validate_key(&source_key).map_err(|error| invalid(error.to_string()))?;
        let mut ids = BTreeMap::new();
        let mut by_room = BTreeMap::new();
        for space in spaces {
            if space_owners.get(&space.key) != Some(&world)
                || ids.insert(space.key.clone(), space.room.clone()).is_some()
                || by_room.insert(space.room.clone(), space).is_some()
            {
                return Err(invalid("duplicate typed Space or runtime room"));
            }
        }
        if by_room.len() != header.spaces.len()
            || header
                .spaces
                .iter()
                .any(|space| !by_room.contains_key(&space.id))
        {
            return Err(invalid(
                "typed Space owners do not match the projected rooms",
            ));
        }
        let mut portal_keys = BTreeSet::new();
        let mut by_endpoint = BTreeMap::new();
        for portal in portals {
            if !portal_keys.insert(portal.key.clone())
                || by_endpoint.insert(portal.id.clone(), portal).is_some()
            {
                return Err(invalid("duplicate typed Portal or runtime portal"));
            }
        }
        if by_endpoint.len() != header.portals.len()
            || header.portals.iter().any(|portal| {
                by_endpoint.get(&portal.id).is_none_or(|binding| {
                    ids.get(&binding.ends[0]) != Some(&portal.a.space)
                        || ids.get(&binding.ends[1]) != Some(&portal.b.space)
                })
            })
        {
            return Err(invalid(
                "typed Portal ends do not match the projected graph",
            ));
        }
        for (room, sun) in &sun {
            if !by_room.contains_key(room) {
                return Err(invalid(format!("environment for unknown room {room}")));
            }
            if let Some(sun) = sun {
                sun.validate(room)?;
            }
        }
        for (room, scene) in &scenes {
            let space = by_room
                .get(room)
                .ok_or_else(|| invalid(format!("prepared scene does not belong to room {room}")))?;
            if let GraphSceneSource::Backed { key, label, .. } = scene {
                validate_key(key).map_err(|error| resource_io(key, error))?;
                if label != &space.label {
                    return Err(invalid(format!(
                        "prepared scene {key} has the wrong label for room {room}"
                    )));
                }
            }
        }
        let source_room_slots = source_header
            .spaces
            .iter()
            .enumerate()
            .map(|(slot, room)| (room.id.clone(), slot))
            .collect();
        let room_slots = header
            .spaces
            .iter()
            .enumerate()
            .map(|(slot, room)| (room.id.clone(), slot))
            .collect();
        Ok(Self {
            world,
            provider,
            source_key,
            source_mount,
            source_header,
            source_room_slots,
            header,
            room_slots,
            spaces: by_room,
            space_ids: ids,
            space_owners,
            portals: by_endpoint,
            sun,
            scenes,
        })
    }

    pub fn world_key(&self) -> &WorldKey {
        &self.world
    }

    pub fn provider(&self) -> &PackageId {
        &self.provider
    }

    pub fn source_key(&self) -> Option<&str> {
        Some(&self.source_key)
    }

    pub fn source_mount(&self) -> Option<usize> {
        Some(self.source_mount)
    }

    pub fn header(&self) -> &Arc<WorldIndex> {
        &self.header
    }

    pub fn source_header(&self) -> &Arc<WorldIndex> {
        &self.source_header
    }

    pub fn source_space(&self, room: &str) -> Option<&Space> {
        Some(&self.source_header.spaces[*self.source_room_slots.get(room)?])
    }

    pub(crate) fn space_slot(&self, room: &str) -> Option<usize> {
        self.room_slots.get(room).copied()
    }

    pub fn spaces(&self) -> impl Iterator<Item = &GraphSpace> {
        self.spaces.values()
    }

    pub fn portals(&self) -> impl Iterator<Item = &GraphPortal> {
        self.portals.values()
    }

    pub fn room_for(&self, key: &SpaceKey) -> Option<&str> {
        self.space_ids.get(key).map(String::as_str)
    }

    pub fn space_world(&self, key: &SpaceKey) -> Option<&WorldKey> {
        self.space_owners.get(key)
    }

    pub fn space_key(&self, room: &str) -> Option<&SpaceKey> {
        Some(&self.spaces.get(room)?.key)
    }

    pub fn portal_key(&self, id: &str) -> Option<&PortalKey> {
        Some(&self.portals.get(id)?.key)
    }

    pub fn portal_priority(&self, id: &str) -> u32 {
        self.portals.get(id).map_or(0, |portal| portal.priority)
    }

    pub fn prepared_scene_fingerprint(&self, room: &str) -> Option<ResourceFingerprint> {
        let mut hash = blake3::Hasher::new_derive_key("mundus.graph-scene-source/v1");
        let len = match self.scenes.get(room)? {
            GraphSceneSource::Empty => {
                hash.update(&[0]);
                0
            }
            GraphSceneSource::Backed {
                key,
                label,
                fingerprint,
                ..
            } => {
                hash.update(&[1]);
                hash.update(key.as_bytes());
                hash.update(&[0]);
                hash.update(label.as_bytes());
                hash.update(&[0]);
                hash.update(&fingerprint.digest);
                fingerprint.len
            }
        };
        Some(ResourceFingerprint {
            len,
            digest: *hash.finalize().as_bytes(),
        })
    }

    pub(crate) fn read_scene(
        &self,
        assets: &Vfs,
        room: &str,
        remaining: &mut u64,
    ) -> Result<Option<(SpaceScene, u64)>, WorldError> {
        let Some(scene) = self.scenes.get(room) else {
            return Ok(None);
        };
        let (mut scene, read_bytes) = match scene {
            GraphSceneSource::Empty => (
                SpaceScene {
                    version: WORLD_FORMAT_VERSION,
                    space: room.to_owned(),
                    placements: Vec::new(),
                    terrain: None,
                    terrain_pages: None,
                    sun: None,
                    water_surfaces: Vec::new(),
                    grass_patches: Vec::new(),
                },
                0,
            ),
            GraphSceneSource::Backed {
                mount,
                key,
                label,
                fingerprint,
            } => {
                let source = assets.authored_layer(*mount).ok_or_else(|| {
                    invalid(format!(
                        "prepared scene {key} lost its pinned authoring mount"
                    ))
                })?;
                if fingerprint.len > *remaining {
                    return Err(WorldError::ReadGrant {
                        key: key.clone(),
                        required_bytes: fingerprint.len,
                        available_bytes: *remaining,
                    });
                }
                let read = source
                    .read_range_exact_measured(key, 0..fingerprint.len, fingerprint.len)
                    .map_err(|error| resource_io(key, error))?;
                if ResourceFingerprint::from_bytes(&read.bytes) != *fingerprint {
                    return Err(invalid(format!(
                        "prepared scene {key} changed during preparation"
                    )));
                }
                *remaining = remaining.saturating_sub(read.payload_bytes_read);
                let scene = SpaceScene::from_bytes(&read.bytes)?;
                if scene.space != *label {
                    return Err(invalid(format!(
                        "prepared scene {key} declares {}, expected {label}",
                        scene.space
                    )));
                }
                (scene, read.payload_bytes_read)
            }
        };
        room.clone_into(&mut scene.space);
        Ok(Some((scene, read_bytes)))
    }

    pub fn effective_sun(&self, room: &str, fallback: Option<Sun>) -> Option<Sun> {
        self.sun.get(room).copied().unwrap_or(fallback)
    }

    pub fn rooms_with_projected_metadata(&self) -> impl Iterator<Item = &str> {
        self.scenes.keys().map(String::as_str)
    }
}
