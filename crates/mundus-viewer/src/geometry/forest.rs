//! Exact HLOD geometry requests in the ordinary shared mesh stream.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::time::Instant;

use bevy::prelude::*;
use mundus_vfs::ResourceFingerprint;
use mundus_world::hlod::HlodLevel;
use mundus_world::hlod::forest_geometry::{ForestGeometry, ForestGeometryVariant};
use mundus_world::{MeshAsset, NativeWorld};

use crate::frame_budget::FrameBudget;

use super::shadow::Owner;
use super::{Loaded, MeshStream, Stage, Tier};

/// An exact packed mesh tier. Distinct views requesting this key use one reservation
/// and receive the same confirmed immutable allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ForestMeshKey {
    tier: Tier,
    catalog: ResourceFingerprint,
}

pub(super) fn registered_asset<'a>(
    index: &'a NativeWorld,
    forest: Option<&'a ForestGeometry>,
    slot: usize,
) -> &'a MeshAsset {
    if let Some(asset) = index.meshes().get(slot) {
        asset
    } else {
        &forest.expect("registered forest tier").assets()[slot - index.meshes().len()].mesh
    }
}

pub(super) struct ForestMeshes {
    pub(super) catalog: Arc<ForestGeometry>,
    wanted: BTreeSet<Tier>,
    upper_wanted: BTreeSet<Tier>,
    upper_lead: BTreeSet<Tier>,
    upper_demand_revision: Arc<()>,
    failed: BTreeSet<Tier>,
    pub(super) loaded: BTreeMap<Tier, Loaded>,
}

impl MeshStream {
    pub(crate) fn forest_geometry_manifest(&self) -> Option<ResourceFingerprint> {
        Some(self.forest.as_ref()?.catalog.fingerprint())
    }

    /// Install one authored catalog from the stream's current source. A prepared
    /// catalog may have cloned the immutable VFS handle before making the scene.
    /// Ordinary mesh slots and their pinned final tiers remain those of NativeWorld.
    pub(crate) fn install_forest_geometry(
        &mut self,
        catalog: impl Into<Arc<ForestGeometry>>,
    ) -> io::Result<()> {
        let catalog = catalog.into();
        if self.forest.is_some()
            || !(catalog.matches_source(&self.vfs, &self.index)
                || catalog.matches_placement_source(&self.vfs, &self.index))
            || catalog
                .assets()
                .iter()
                .any(|asset| self.slots.contains_key(&asset.mesh.id))
            || self
                .index
                .meshes()
                .len()
                .checked_add(catalog.assets().len())
                .is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "forest geometry is incompatible with the current mesh registry",
            ));
        }
        self.forest = Some(ForestMeshes {
            catalog,
            wanted: BTreeSet::new(),
            upper_wanted: BTreeSet::new(),
            upper_lead: BTreeSet::new(),
            upper_demand_revision: Arc::default(),
            failed: BTreeSet::new(),
            loaded: BTreeMap::new(),
        });
        Ok(())
    }

    pub(crate) fn forest_geometry_variant(
        &self,
        base: &str,
        level: HlodLevel,
    ) -> Option<(ForestMeshKey, ForestGeometryVariant<'_>)> {
        let catalog = &self.forest.as_ref()?.catalog;
        let variant = catalog.variant(base, level)?;
        let tier = Tier {
            slot: self.index.meshes().len() + variant.ordinal,
            level: variant.level.variant_lod,
        };
        Some((
            ForestMeshKey {
                tier,
                catalog: catalog.fingerprint(),
            },
            variant,
        ))
    }

    /// Submit the exact tiers used or being prepared by the lower forest frontier.
    pub(crate) fn set_forest_geometry_demand(
        &mut self,
        tiers: impl IntoIterator<Item = ForestMeshKey>,
    ) -> io::Result<()> {
        let wanted = self.resolve_forest_demand(tiers)?;
        if let Some(forest) = &mut self.forest {
            forest.wanted = wanted;
        }
        Ok(())
    }

    pub(crate) fn set_upper_forest_geometry_demand(
        &mut self,
        tiers: impl IntoIterator<Item = ForestMeshKey>,
    ) -> io::Result<()> {
        self.set_upper_forest_geometry_demand_with_lead(tiers, [])
    }

    pub(crate) fn set_upper_forest_geometry_demand_with_lead(
        &mut self,
        tiers: impl IntoIterator<Item = ForestMeshKey>,
        lead: impl IntoIterator<Item = ForestMeshKey>,
    ) -> io::Result<()> {
        let wanted = self.resolve_forest_demand(tiers)?;
        let mut lead = self.resolve_forest_demand(lead)?;
        lead.retain(|tier| wanted.contains(tier));
        if let Some(forest) = &mut self.forest {
            if wanted == forest.upper_wanted && lead == forest.upper_lead {
                return Ok(());
            }
            if bevy::log::tracing::enabled!(bevy::log::Level::DEBUG) {
                let ordinary_meshes = self.index.meshes().len();
                let describe = |tier: &Tier| {
                    let mesh = &forest.catalog.assets()[tier.slot - ordinary_meshes].mesh;
                    (mesh.id.as_str(), tier.level)
                };
                debug!(
                    added = ?wanted.difference(&forest.upper_wanted).map(describe).collect::<Vec<_>>(),
                    withdrawn = ?forest.upper_wanted.difference(&wanted).map(describe).collect::<Vec<_>>(),
                    lead = ?lead.iter().map(describe).collect::<Vec<_>>(),
                    "forest runtime mesh tier demand changed"
                );
            }
            forest.upper_wanted = wanted;
            forest.upper_lead = lead;
            forest.upper_demand_revision = Arc::default();
        }
        Ok(())
    }

    /// Identifies this catalog's current upper demand publication across all writers.
    pub(crate) fn upper_forest_geometry_demand_revision(&self) -> Option<&Arc<()>> {
        Some(&self.forest.as_ref()?.upper_demand_revision)
    }

    pub(crate) fn upper_forest_geometry_preparing(&self, key: ForestMeshKey) -> bool {
        self.current_forest_key(key) && self.jobs.contains_key(&key.tier)
    }

    fn resolve_forest_demand(
        &self,
        tiers: impl IntoIterator<Item = ForestMeshKey>,
    ) -> io::Result<BTreeSet<Tier>> {
        tiers
            .into_iter()
            .map(|key| {
                self.current_forest_key(key)
                    .then_some(key.tier)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unknown forest geometry tier key",
                        )
                    })
            })
            .collect()
    }

    pub(crate) fn confirmed_forest_geometry(&self, key: ForestMeshKey) -> Option<&Handle<Mesh>> {
        self.forest.as_ref()?.wants(key.tier).then_some(())?;
        self.resident_forest_geometry(key)
    }

    /// Validate already-owned backing without adding acquisition demand.
    pub(crate) fn resident_forest_geometry(&self, key: ForestMeshKey) -> Option<&Handle<Mesh>> {
        if !self.current_forest_key(key) {
            return None;
        }
        let forest = self.forest.as_ref()?;
        let loaded = forest.loaded.get(&key.tier)?;
        loaded
            .allocation
            .authored_bytes_current
            .then_some(&loaded.mesh)
    }

    fn current_forest_key(&self, key: ForestMeshKey) -> bool {
        let Some(ordinal) = key.tier.slot.checked_sub(self.index.meshes().len()) else {
            return false;
        };
        self.forest.as_ref().is_some_and(|forest| {
            forest.catalog.fingerprint() == key.catalog
                && forest
                    .catalog
                    .assets()
                    .get(ordinal)
                    .is_some_and(|asset| key.tier.level < asset.mesh.lods.len())
        })
    }

    pub(super) fn asset(&self, slot: usize) -> &MeshAsset {
        registered_asset(
            &self.index,
            self.forest.as_ref().map(|forest| forest.catalog.as_ref()),
            slot,
        )
    }

    pub(super) fn wants_forest_geometry(&self, tier: Tier) -> bool {
        self.forest
            .as_ref()
            .is_some_and(|forest| forest.wants(tier))
    }

    pub(super) fn publish_forest_geometry(&mut self, loaded: Loaded) {
        let tier = loaded.allocation.tier;
        let id = loaded.mesh.id();
        let allocation = loaded.allocation;
        let previous = self
            .forest
            .as_mut()
            .expect("forest tier registered")
            .loaded
            .insert(tier, loaded);
        debug_assert!(
            previous.is_none(),
            "one physical allocation per forest tier"
        );
        if previous.is_some_and(|previous| previous.mesh.id() != id) {
            self.note_mesh_retirement();
        }
        self.note("forest_publish", tier, Some(allocation), Some(id), 0, None);
    }

    pub(super) fn fail_forest_geometry(&mut self, tier: Tier) {
        self.forest
            .as_mut()
            .expect("forest tier registered")
            .failed
            .insert(tier);
    }

    pub(super) fn reject_forest_upload(&mut self, job: super::Job) {
        let allocation = job.allocation;
        let Stage::Uploading { mesh, skin, .. } = job.stage else {
            unreachable!("observed forest GPU mesh");
        };
        let tier = allocation.tier;
        warn!(
            "optional forest mesh {} tier {} failed GPU validation",
            self.asset(tier.slot).id,
            tier.level
        );
        self.fail_forest_geometry(tier);
        self.note(
            "forest_error",
            tier,
            Some(allocation),
            Some(mesh.id()),
            0,
            None,
        );
        self.retire(
            Loaded {
                allocation,
                mesh,
                skin,
            },
            "forest_retire",
        );
    }

    pub(super) fn invalidate_forest_mesh(&mut self, id: AssetId<Mesh>) -> bool {
        let Some(tier) = self.forest.as_ref().and_then(|forest| {
            forest
                .loaded
                .iter()
                .find_map(|(&tier, loaded)| (loaded.mesh.id() == id).then_some(tier))
        }) else {
            return false;
        };
        self.retire_forest_geometry(tier);
        true
    }

    /// Existing ordinary coverage has first claim on the common GPU budget.
    pub(super) fn release_forest_bytes(&mut self, bytes: u64) -> bool {
        let Some(forest) = self.forest.as_ref() else {
            return false;
        };
        let candidates = forest.loaded.iter().rev();
        let unused = candidates.clone().filter(|(tier, _)| !forest.wants(**tier));
        let used = candidates.filter(|(tier, _)| forest.wants(**tier));
        let mut released = 0;
        let mut tiers = Vec::new();
        for (&tier, loaded) in unused.chain(used) {
            if released >= bytes {
                break;
            }
            tiers.push(tier);
            released += loaded.allocation.bytes;
        }
        for tier in tiers {
            self.retire_forest_geometry(tier);
        }
        released != 0
    }

    fn retire_forest_geometry(&mut self, tier: Tier) {
        let loaded = self
            .forest
            .as_mut()
            .expect("forest tier registered")
            .loaded
            .remove(&tier)
            .expect("resident forest tier");
        self.retire(loaded, "forest_retire");
    }

    pub(super) fn schedule_forest_geometry(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        if self.ready_deferred || !self.can_start_mesh(super::ManagedMeshPriority::Ordinary) {
            return;
        }
        let Some(forest) = self.forest.as_ref() else {
            return;
        };
        let tiers = forest
            .upper_lead
            .iter()
            .chain(&forest.wanted)
            .chain(&forest.upper_wanted);
        if let Some((tier, range)) = self.forest_candidate(forest, tiers) {
            self.start_forest_candidate(tier, range, budget);
        }
    }

    pub(super) fn start_forest_lead(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> bool {
        let Some(forest) = self.forest.as_ref() else {
            return false;
        };
        if !self.can_start_mesh(super::ManagedMeshPriority::Ordinary)
            || forest
                .upper_lead
                .iter()
                .any(|tier| self.jobs.contains_key(tier))
        {
            return false;
        }
        let Some((tier, range)) = self.forest_candidate(forest, &forest.upper_lead) else {
            return false;
        };
        self.start_forest_candidate(tier, range, budget)
    }

    pub(super) fn forest_lead_for_apply(&self) -> Option<Tier> {
        self.forest
            .as_ref()?
            .upper_lead
            .iter()
            .copied()
            .find(|tier| {
                self.jobs.get(tier).is_some_and(|job| {
                    matches!(job.stage, Stage::Reading(_) | Stage::Decoded(..))
                        && !job.stale
                        && !job.discard_for_backing
                })
            })
    }

    fn forest_candidate<'a>(
        &self,
        forest: &ForestMeshes,
        tiers: impl IntoIterator<Item = &'a Tier>,
    ) -> Option<(Tier, super::MeshRange)> {
        let free = self.free_gpu_bytes();
        tiers.into_iter().copied().find_map(|tier| {
            if self.jobs.contains_key(&tier)
                || forest.loaded.contains_key(&tier)
                || forest.failed.contains(&tier)
            {
                return None;
            }
            let range = self.mesh_range(tier);
            (range.bytes <= free
                && range.read_bound <= self.budgets.read_bytes
                && self.device_fits(tier))
            .then_some((tier, range))
        })
    }

    fn start_forest_candidate(
        &mut self,
        tier: Tier,
        range: super::MeshRange,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> bool {
        if budget.run(|| Some(self.start(tier, tier.level, Owner::Forest, range))) != Some(true) {
            return false;
        }
        let lead = self
            .forest
            .as_ref()
            .is_some_and(|forest| forest.upper_lead.contains(&tier));
        debug!(
            mesh = %self.asset(tier.slot).id,
            level = tier.level,
            generation = self.generation,
            lead,
            "forest mesh tier worker admitted"
        );
        true
    }
}

impl ForestMeshes {
    fn wants(&self, tier: Tier) -> bool {
        self.wanted.contains(&tier) || self.upper_wanted.contains(&tier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{Demand, ManagedMeshPriority, UploadState};
    use bevy::tasks::{IoTaskPool, TaskPool};
    use mundus_vfs::{Mount, Vfs};
    use mundus_world::{NativeWorld, WORLD_INDEX_KEY, WorldIndex};
    use std::time::Duration;

    fn expanded_forest_inputs() -> (Arc<Vfs>, Arc<NativeWorld>) {
        let packs =
            std::env::var_os("MUNDUS_FOREST_ADMISSION_PACK").expect("expanded Coastal pack list");
        let mounts = std::env::split_paths(&packs)
            .map(|path| Mount::packed(&path).unwrap())
            .collect();
        let vfs = Arc::new(Vfs::new(mounts));
        let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let index = crate::test_content::world(&vfs, header);
        IoTaskPool::get_or_init(TaskPool::default);
        (vfs, index)
    }

    #[test]
    #[ignore = "requires a packed expanded Coastal world with current far-forest assets"]
    fn upper_demand_revision_changes_only_with_the_published_sets() {
        let (vfs, index) = expanded_forest_inputs();
        let catalog = ForestGeometry::open(
            Arc::new(vfs.as_ref().clone()),
            index.clone(),
            "forest-far",
            "settings/forest-far-lods.json",
            1 << 20,
        )
        .unwrap()
        .unwrap();
        let mut stream = MeshStream::new(vfs, index, default(), Duration::ZERO, None).unwrap();
        assert!(stream.upper_forest_geometry_demand_revision().is_none());
        stream.install_forest_geometry(catalog).unwrap();
        let first = stream
            .upper_forest_geometry_demand_revision()
            .unwrap()
            .clone();
        let key = stream
            .forest_geometry_variant("valley-oak-crown", HlodLevel::Cell512)
            .unwrap()
            .0;
        stream
            .set_upper_forest_geometry_demand_with_lead([key], [key])
            .unwrap();
        let lead = stream
            .upper_forest_geometry_demand_revision()
            .unwrap()
            .clone();
        assert!(!Arc::ptr_eq(&first, &lead));
        stream
            .set_upper_forest_geometry_demand_with_lead([key, key], [key])
            .unwrap();
        stream.set_forest_geometry_demand([key]).unwrap();
        let mut invalid = key;
        invalid.tier.level = usize::MAX;
        assert!(stream.set_upper_forest_geometry_demand([invalid]).is_err());
        assert!(Arc::ptr_eq(
            &lead,
            stream.upper_forest_geometry_demand_revision().unwrap()
        ));

        stream.set_upper_forest_geometry_demand([key]).unwrap();
        let wanted = stream
            .upper_forest_geometry_demand_revision()
            .unwrap()
            .clone();
        assert!(!Arc::ptr_eq(&lead, &wanted));
        stream.set_upper_forest_geometry_demand([]).unwrap();
        assert!(!Arc::ptr_eq(
            &wanted,
            stream.upper_forest_geometry_demand_revision().unwrap()
        ));
    }

    #[test]
    #[ignore = "requires a packed expanded Coastal world with current far-forest assets"]
    fn current_forest_progress_follows_cold_coverage_and_precedes_covered_refinements() {
        let (vfs, index) = expanded_forest_inputs();
        for (covered, lead, all_projected) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let catalog = ForestGeometry::open(
                vfs.clone(),
                index.clone(),
                "forest-far",
                "settings/forest-far-lods.json",
                1 << 20,
            )
            .unwrap()
            .unwrap();
            let (_, memory) = crate::memory::install(&mut App::new(), Default::default());
            let mut stream =
                MeshStream::new(vfs.clone(), index.clone(), default(), Duration::ZERO, None)
                    .unwrap()
                    .with_memory(memory);
            stream.install_forest_geometry(catalog).unwrap();
            stream.max_buffer_size = Some(u64::MAX);
            let (forest, _) = stream
                .forest_geometry_variant("valley-oak-crown", HlodLevel::Cell512)
                .unwrap();
            let (earlier_key, _) = stream
                .forest_geometry_variant("coast-spruce-crown", HlodLevel::Cell512)
                .unwrap();
            if lead {
                stream
                    .set_upper_forest_geometry_demand_with_lead([earlier_key, forest], [forest])
                    .unwrap();
            } else {
                stream.set_upper_forest_geometry_demand([forest]).unwrap();
            }
            let preparation_slots = stream.mesh_start_room(ManagedMeshPriority::Coverage);
            let ordinary: Vec<_> = index
                .meshes
                .iter()
                .enumerate()
                .filter(|(_, asset)| asset.skin.is_none() && asset.lods.len() > 1)
                .take(preparation_slots + 1)
                .map(|(slot, _)| slot)
                .collect();
            assert_eq!(ordinary.len(), preparation_slots + 1);
            let projected = *ordinary.last().unwrap();
            let broad = ordinary[0];
            let mut meshes = Assets::default();
            for slot in ordinary {
                stream.demand.insert(
                    slot,
                    Demand {
                        main: Some(0),
                        main_projected: all_projected || (lead && slot == projected),
                        ..default()
                    },
                );
                if covered {
                    stream.confirm_test_lod(&mut meshes, slot, stream.coarse(slot));
                }
            }
            stream.schedule();
            if lead && preparation_slots >= 4 {
                let job = &stream.jobs[&forest.tier];
                let projected = Tier {
                    slot: projected,
                    level: stream.coarse(projected),
                };
                let broad = Tier {
                    slot: broad,
                    level: stream.coarse(broad),
                };
                assert_eq!(job.allocation.owner, Owner::Forest);
                assert_eq!(job.admission_priority, ManagedMeshPriority::Ordinary);
                assert!(!stream.jobs.contains_key(&earlier_key.tier));
                assert_eq!(stream.jobs.len(), preparation_slots);
                if all_projected {
                    assert_eq!(job.allocation.generation, preparation_slots as u64 - 1);
                    assert!(stream.jobs.values().any(|coverage| {
                        coverage.admission_priority == ManagedMeshPriority::Coverage
                            && coverage.allocation.generation > job.allocation.generation
                    }));
                } else {
                    assert_eq!(stream.jobs[&projected].allocation.generation, 1);
                    assert_eq!(stream.jobs[&broad].allocation.generation, 2);
                    assert_eq!(job.allocation.generation, 3);
                    assert_eq!(
                        stream
                            .ordered_jobs_for_apply(Some(forest.tier))
                            .take(3)
                            .collect::<Vec<_>>(),
                        [projected, broad, forest.tier]
                    );
                }
                assert_eq!(stream.forest_lead_for_apply(), Some(forest.tier));
                stream
                    .set_upper_forest_geometry_demand([earlier_key, forest])
                    .unwrap();
                assert!(stream.forest_lead_for_apply().is_none());
            } else if covered {
                let job = &stream.jobs[&forest.tier];
                assert_eq!(job.allocation.owner, Owner::Forest);
                assert_eq!(job.admission_priority, ManagedMeshPriority::Ordinary);
                assert!(
                    stream
                        .jobs
                        .values()
                        .all(|other| job.allocation.generation <= other.allocation.generation)
                );
                assert_eq!(stream.jobs.len(), preparation_slots - 1);
            } else {
                assert!(!stream.jobs.contains_key(&forest.tier));
                assert_eq!(stream.jobs.len(), preparation_slots);
                assert!(
                    stream
                        .jobs
                        .values()
                        .all(|job| job.admission_priority == ManagedMeshPriority::Coverage)
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a packed expanded Coastal world with current far-forest assets"]
    fn packed_forest_mesh_is_shared_reused_and_keeps_ordinary_lod2() {
        let (vfs, index) = expanded_forest_inputs();
        let catalog = ForestGeometry::open(
            vfs.clone(),
            index.clone(),
            "forest-far",
            "settings/forest-far-lods.json",
            1 << 20,
        )
        .unwrap()
        .unwrap();
        let mut stream = MeshStream::new(vfs, index, default(), Duration::ZERO, None).unwrap();
        stream.install_forest_geometry(catalog).unwrap();
        stream.max_buffer_size = Some(u64::MAX);
        let (key, variant) = stream
            .forest_geometry_variant("valley-oak-trunk", HlodLevel::Cell128)
            .unwrap();
        let ordinary = stream.slots[&variant.asset.source_mesh];
        assert_eq!(stream.coarse(ordinary), 2);
        let same_key = stream
            .forest_geometry_variant("valley-oak-trunk", HlodLevel::Cell128)
            .unwrap()
            .0;
        let coarser_key = stream
            .forest_geometry_variant("valley-oak-trunk", HlodLevel::Cell256)
            .unwrap()
            .0;
        assert_eq!(key, same_key);
        assert_ne!(key, coarser_key);
        stream.set_forest_geometry_demand([key, same_key]).unwrap();
        let mut budget = FrameBudget::new(Duration::MAX, Instant::now);
        stream.schedule_forest_geometry(&mut budget);
        let expected = stream.mesh_range(key.tier).bytes;
        assert_eq!(stream.reserved(), expected);
        let mut meshes = Assets::default();
        let mut skin = Assets::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            stream.poll(&mut meshes, &mut skin).unwrap();
            assert!(stream.confirmed_forest_geometry(key).is_none());
            let job = stream.only_job_mut().expect("pending packed forest mesh");
            if let Stage::Uploading { state, .. } = &mut job.stage {
                *state = UploadState::Ready;
                break;
            }
            assert!(
                Instant::now() < deadline,
                "packed forest mesh did not decode"
            );
            std::thread::yield_now();
        }
        // Simulate the render acknowledgement. The actual decode and shared
        // reservation above run through the native MeshStream path.
        stream.poll(&mut meshes, &mut skin).unwrap();
        let id = stream.confirmed_forest_geometry(key).unwrap().id();
        assert_eq!(stream.confirmed_forest_geometry(same_key).unwrap().id(), id);
        assert!(stream.confirmed_forest_geometry(coarser_key).is_none());
        assert_eq!(stream.reserved(), expected);
        assert_eq!(stream.coarse(ordinary), 2);
        assert!(stream.planar_tier_signature().is_empty());
        stream.schedule_forest_geometry(&mut budget);
        assert!(
            stream.jobs.is_empty(),
            "a second consumer added a duplicate mesh job"
        );

        let backing_revision = stream.forest_model_backing_revision();
        stream.set_forest_geometry_demand([]).unwrap();
        assert!(stream.confirmed_forest_geometry(key).is_none());
        assert_eq!(stream.resident_forest_geometry(key).unwrap().id(), id);
        assert_eq!(stream.forest_model_backing_revision(), backing_revision);
        stream.reconcile();
        assert!(stream.retired.is_empty());
        stream.set_forest_geometry_demand([key]).unwrap();
        assert_eq!(stream.confirmed_forest_geometry(key).unwrap().id(), id);
        stream.schedule_forest_geometry(&mut budget);
        assert!(
            stream.jobs.is_empty(),
            "restored demand requeued a resident mesh"
        );

        stream.set_forest_geometry_demand([]).unwrap();
        assert!(stream.release_forest_bytes(expected));
        assert!(stream.resident_forest_geometry(key).is_none());
        assert_ne!(stream.forest_model_backing_revision(), backing_revision);
        assert_eq!(stream.retired[0].1, id);
        assert_eq!(
            stream.reserved(),
            expected,
            "retirement still owns the reservation"
        );
    }
}
