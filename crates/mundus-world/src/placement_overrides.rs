//! Per-placement mod records and atomic reconciliation against a known, complete base scene.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;

use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use crate::native_world::GeometryLookup;
use crate::placement_pages::placement_cell;
use crate::{
    NativeWorld, Placement, Record, Space, SpaceScene, WorldError, decode, encode, invalid,
    resource_io, resource_validation, validate_id,
};

pub fn key(world: &str, space: &str, id: &str) -> Result<String, WorldError> {
    for field in [world, space, id] {
        validate_id(field)?;
    }
    let key = format!("placement-overrides/{world}/{space}/{id}.json");
    mundus_vfs::validate_key(&key).map_err(|err| resource_io(&key, err))?;
    Ok(key)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlacementOverride {
    Put { placement: Placement },
    Remove {},
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OverrideRecord {
    version: u32,
    world: String,
    space: String,
    id: String,
    change: PlacementOverride,
}

impl Record for OverrideRecord {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "placement override";

    fn version(&self) -> u32 {
        self.version
    }
}

impl PlacementOverride {
    pub(crate) fn row(&self) -> Option<&Placement> {
        match self {
            Self::Put { placement } => Some(placement),
            Self::Remove {} => None,
        }
    }

    fn validate(&self, id: &str) -> Result<(), WorldError> {
        if let Some(row) = self.row() {
            if row.id != id || !row.pose.is_valid() {
                return Err(invalid("placement override ID or pose mismatch"));
            }
            validate_id(&row.base)?;
        }
        Ok(())
    }

    pub fn into_bytes(self, world: &str, space: &str, id: &str) -> Result<Vec<u8>, WorldError> {
        key(world, space, id)?;
        self.validate(id)?;
        encode(&OverrideRecord {
            version: OverrideRecord::CURRENT_VERSION,
            world: world.into(),
            space: space.into(),
            id: id.into(),
            change: self,
        })
    }
}

struct Winner {
    fingerprint: ResourceFingerprint,
    change: PlacementOverride,
}

/// Revisions issued by the caller. Base covers the world geometry and complete unoverlaid
/// scene; mounts covers the ordered mounts, discovered IDs and any loose resource changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacementSource {
    pub base: u64,
    pub mounts: u64,
}

/// Both sides are in the same world and space. Their home cells use the placement-pages
/// signed 256 m grid. A missing side means the placement has no owner on that side.
#[derive(Debug)]
pub struct PlacementChange {
    pub id: String,
    pub before: Option<Placement>,
    pub after: Option<Placement>,
}

/// One committed source transition, qualified by the world and space that own its cells.
pub struct PlacementChanges {
    pub world: String,
    pub space: String,
    pub changes: Vec<PlacementChange>,
}

impl PlacementChange {
    pub fn old_cell(&self) -> Option<[i128; 2]> {
        self.before.as_ref().map(placement_cell)
    }

    pub fn new_cell(&self) -> Option<[i128; 2]> {
        self.after.as_ref().map(placement_cell)
    }
}

pub struct PlacementOverridePlan {
    predecessor: Arc<()>,
    source: PlacementSource,
    updates: Vec<(String, Option<Winner>)>,
    changes: Vec<PlacementChange>,
    payload_bytes_read: u64,
}

impl PlacementOverridePlan {
    pub fn payload_bytes_read(&self) -> u64 {
        self.payload_bytes_read
    }
}

/// A caller that owns the complete, unoverlaid resident scene can retain this resolver
/// across mod changes. Placement page metadata alone cannot establish this base.
pub struct ResidentPlacementOverrides<'a> {
    world: &'a NativeWorld,
    space: &'a Space,
    geometry: Arc<GeometryLookup>,
    base: HashMap<&'a str, &'a Placement>,
    base_generation: u64,
    mount_generation: Option<u64>,
    predecessor: Arc<()>,
    winners: BTreeMap<String, Winner>,
}

impl<'a> ResidentPlacementOverrides<'a> {
    pub fn new(
        world: &'a NativeWorld,
        complete_base: &'a SpaceScene,
        base_generation: u64,
    ) -> Result<Self, WorldError> {
        let space = world.require_space(&complete_base.space)?;
        complete_base.validate()?;
        let geometry = world.geometry_lookup();
        complete_base.check_in_space(
            space,
            world.representation,
            |id| geometry.base(world, id),
            |id| geometry.mesh(world, id),
        )?;
        let base = complete_base
            .placements
            .iter()
            .map(|p| (p.id.as_str(), p))
            .collect();
        Ok(Self {
            world,
            space,
            geometry,
            base,
            base_generation,
            mount_generation: None,
            predecessor: Arc::new(()),
            winners: BTreeMap::new(),
        })
    }

    pub fn effective(&self, id: &str) -> Option<&Placement> {
        match self.winners.get(id) {
            Some(winner) => winner.change.row(),
            None => self.base.get(id).copied(),
        }
    }

    pub(crate) fn scope(&self) -> (&NativeWorld, &Space) {
        (self.world, self.space)
    }

    pub(crate) fn matches_base(&self, scene: &SpaceScene) -> bool {
        scene.space == self.space.id
            && scene.placements.len() == self.base.len()
            && scene
                .placements
                .iter()
                .all(|p| self.base.get(p.id.as_str()).copied() == Some(p))
    }

    pub(crate) fn effective_rows(&self) -> impl Iterator<Item = &Placement> {
        self.base
            .iter()
            .filter(|(id, _)| !self.winners.contains_key(**id))
            .map(|(_, p)| *p)
            .chain(self.winners.values().filter_map(|w| w.change.row()))
    }

    pub(crate) fn revisions(&self) -> (u64, Option<u64>) {
        (self.base_generation, self.mount_generation)
    }

    pub(crate) fn winner_stamp(&self, plan: Option<&PlacementOverridePlan>) -> [u8; 32] {
        let mut entries: BTreeMap<_, _> = self
            .winners
            .iter()
            .map(|(id, w)| (id.as_str(), w.fingerprint))
            .collect();
        if let Some(plan) = plan {
            for (id, winner) in &plan.updates {
                match winner {
                    Some(w) => {
                        entries.insert(id.as_str(), w.fingerprint);
                    }
                    None => {
                        entries.remove(id.as_str());
                    }
                }
            }
        }
        let mut hash = blake3::Hasher::new_derive_key("mundus.placement-override-winners/v1");
        for (id, fp) in entries {
            hash.update(&(id.len() as u64).to_le_bytes());
            hash.update(id.as_bytes());
            hash.update(&fp.len.to_le_bytes());
            hash.update(&fp.digest);
        }
        *hash.finalize().as_bytes()
    }

    /// The winning mod record, including an explicit Remove of an absent base placement.
    pub fn winner_fingerprint(&self, id: &str) -> Option<ResourceFingerprint> {
        self.winners.get(id).map(|winner| winner.fingerprint)
    }

    /// Supply the complete set of current override IDs for this space from the source owner.
    /// Each current and previously mounted key is checked, including withdrawals. A packed
    /// winner with unchanged content needs no payload read. The caller fences mutable loose
    /// sources by advancing the mounts revision before applying their result.
    pub fn prepare(
        &self,
        vfs: &Vfs,
        current_ids: &BTreeSet<String>,
        source: PlacementSource,
        max_payload_bytes: u64,
    ) -> Result<PlacementOverridePlan, WorldError> {
        if source.base != self.base_generation
            || self.mount_generation.is_some_and(|g| g > source.mounts)
        {
            return Err(invalid("stale placement override source"));
        }
        let mut plan = PlacementOverridePlan {
            predecessor: self.predecessor.clone(),
            source,
            updates: Vec::new(),
            changes: Vec::new(),
            payload_bytes_read: 0,
        };
        let ids = current_ids
            .iter()
            .chain(self.winners.keys().filter(|id| !current_ids.contains(*id)));
        for id in ids {
            let key = key(&self.world.id, &self.space.id, id)?;
            let remaining = max_payload_bytes - plan.payload_bytes_read;
            let current = match vfs.resource_fingerprint(&key, remaining) {
                Ok(read) => {
                    plan.payload_bytes_read += read.payload_bytes_read;
                    Some(read.fingerprint)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(resource_io(&key, error)),
            };
            if current.is_some() != current_ids.contains(id) {
                return Err(resource_validation(
                    &key,
                    invalid("placement override discovery changed"),
                ));
            }
            if current == self.winner_fingerprint(id) {
                continue;
            }
            if self.mount_generation == Some(source.mounts) {
                return Err(resource_validation(
                    &key,
                    invalid("placement override changed without a new source revision"),
                ));
            }
            let winner = if let Some(fingerprint) = current {
                let remaining = max_payload_bytes - plan.payload_bytes_read;
                if fingerprint.len > remaining {
                    return Err(WorldError::ReadGrant {
                        key,
                        required_bytes: fingerprint.len,
                        available_bytes: remaining,
                    });
                }
                let read = vfs
                    .read_range_exact_measured(&key, 0..fingerprint.len, fingerprint.len)
                    .map_err(|error| resource_io(&key, error))?;
                plan.payload_bytes_read += read.payload_bytes_read;
                let change = self
                    .decode_winner(id, &read.bytes, fingerprint)
                    .map_err(|error| resource_validation(&key, error))?;
                Some(Winner {
                    fingerprint,
                    change,
                })
            } else {
                None
            };
            let after = match &winner {
                Some(winner) => winner.change.row(),
                None => self.base.get(id.as_str()).copied(),
            };
            let before = self.effective(id);
            if before != after {
                plan.changes.push(PlacementChange {
                    id: id.clone(),
                    before: before.cloned(),
                    after: after.cloned(),
                });
            }
            plan.updates.push((id.clone(), winner));
        }
        Ok(plan)
    }

    fn decode_winner(
        &self,
        id: &str,
        bytes: &[u8],
        fingerprint: ResourceFingerprint,
    ) -> Result<PlacementOverride, WorldError> {
        decode_winner(
            self.world,
            self.space,
            &self.geometry,
            id,
            bytes,
            fingerprint,
        )
    }
}

pub(crate) fn decode_winner(
    world: &NativeWorld,
    space: &Space,
    geometry: &GeometryLookup,
    id: &str,
    bytes: &[u8],
    fingerprint: ResourceFingerprint,
) -> Result<PlacementOverride, WorldError> {
    if blake3::hash(bytes).as_bytes() != &fingerprint.digest {
        return Err(invalid("placement override changed during read"));
    }
    let record: OverrideRecord = decode(bytes)?;
    if record.world != world.id || record.space != space.id || record.id != id {
        return Err(invalid("placement override record does not match its key"));
    }
    record.change.validate(id)?;
    if let Some(row) = record.change.row() {
        row.check_pose(
            row.pose,
            space,
            |id| geometry.base(world, id),
            |id| geometry.mesh(world, id),
        )?;
    }
    Ok(record.change)
}

impl ResidentPlacementOverrides<'_> {
    /// Commit all changes together after checking the owner's live revisions. Concurrent
    /// plans from the same predecessor cannot overwrite one another.
    pub fn apply(
        &mut self,
        plan: PlacementOverridePlan,
        live: PlacementSource,
    ) -> Result<PlacementChanges, WorldError> {
        self.commit_with(plan, live, |_| Ok(()))
            .map(|(changes, ())| changes)
    }

    pub(crate) fn commit_with<T>(
        &mut self,
        plan: PlacementOverridePlan,
        live: PlacementSource,
        commit: impl FnOnce(&PlacementChanges) -> Result<T, WorldError>,
    ) -> Result<(PlacementChanges, T), WorldError> {
        if plan.source != live || !Arc::ptr_eq(&self.predecessor, &plan.predecessor) {
            return Err(invalid("stale placement override plan"));
        }
        let changes = PlacementChanges {
            world: self.world.id.clone(),
            space: self.space.id.clone(),
            changes: plan.changes,
        };
        let committed = commit(&changes)?;
        for (id, winner) in plan.updates {
            if let Some(winner) = winner {
                self.winners.insert(id, winner);
            } else {
                self.winners.remove(&id);
            }
        }
        self.predecessor = Arc::new(());
        self.mount_generation = Some(live.mounts);
        Ok((changes, committed))
    }
}
