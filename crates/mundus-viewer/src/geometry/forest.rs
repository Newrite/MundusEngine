//! Exact HLOD geometry requests in the ordinary shared mesh stream.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::time::Instant;

use bevy::prelude::*;
use mundus_vfs::ResourceFingerprint;
use mundus_world::hlod::HlodLevel;
use mundus_world::hlod::forest_geometry::{ForestGeometry, ForestGeometryVariant};
use mundus_world::{MeshAsset, WorldIndex};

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
    index: &'a WorldIndex,
    forest: Option<&'a ForestGeometry>,
    slot: usize,
) -> &'a MeshAsset {
    if let Some(asset) = index.meshes.get(slot) {
        asset
    } else {
        &forest.expect("registered forest tier").assets()[slot - index.meshes.len()].mesh
    }
}

pub(super) struct ForestMeshes {
    pub(super) catalog: Arc<ForestGeometry>,
    wanted: BTreeSet<Tier>,
    upper_wanted: BTreeSet<Tier>,
    failed: BTreeSet<Tier>,
    pub(super) loaded: BTreeMap<Tier, Loaded>,
}

impl MeshStream {
    pub(crate) fn forest_geometry_manifest(&self) -> Option<ResourceFingerprint> {
        Some(self.forest.as_ref()?.catalog.fingerprint())
    }

    /// Install one authored catalog from the stream's current packed source snapshot.
    /// Ordinary mesh slots and their pinned final tiers remain those of WorldIndex.
    pub(crate) fn install_forest_geometry(&mut self, catalog: ForestGeometry) -> io::Result<()> {
        if self.forest.is_some()
            || !catalog.matches_source(&self.vfs, &self.index)
            || catalog
                .assets()
                .iter()
                .any(|asset| self.slots.contains_key(&asset.mesh.id))
            || self
                .index
                .meshes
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
            catalog: Arc::new(catalog),
            wanted: BTreeSet::new(),
            upper_wanted: BTreeSet::new(),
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
            slot: self.index.meshes.len() + variant.ordinal,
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
        let wanted = self.resolve_forest_demand(tiers)?;
        if let Some(forest) = &mut self.forest {
            if wanted != forest.upper_wanted
                && bevy::log::tracing::enabled!(bevy::log::Level::DEBUG)
            {
                let ordinary_meshes = self.index.meshes.len();
                let describe = |tier: &Tier| {
                    let mesh = &forest.catalog.assets()[tier.slot - ordinary_meshes].mesh;
                    (mesh.id.as_str(), tier.level)
                };
                debug!(
                    added = ?wanted.difference(&forest.upper_wanted).map(describe).collect::<Vec<_>>(),
                    withdrawn = ?forest.upper_wanted.difference(&wanted).map(describe).collect::<Vec<_>>(),
                    "forest runtime mesh tier demand changed"
                );
            }
            forest.upper_wanted = wanted;
        }
        Ok(())
    }

    pub(crate) fn upper_forest_geometry_preparing(&self) -> bool {
        self.forest.as_ref().is_some_and(|forest| {
            forest
                .upper_wanted
                .iter()
                .any(|tier| self.jobs.contains_key(tier))
        })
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
        if !self.current_forest_key(key) {
            return None;
        }
        let forest = self.forest.as_ref()?;
        let loaded = forest.loaded.get(&key.tier)?;
        (forest.wants(key.tier) && loaded.allocation.authored_bytes_current).then_some(&loaded.mesh)
    }

    fn current_forest_key(&self, key: ForestMeshKey) -> bool {
        let Some(ordinal) = key.tier.slot.checked_sub(self.index.meshes.len()) else {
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

    pub(super) fn reconcile_forest_geometry(&mut self) {
        let Some(forest) = self.forest.as_mut() else {
            return;
        };
        let stale: Vec<_> = forest
            .loaded
            .iter()
            .filter_map(|(&tier, loaded)| {
                (!forest.wants(tier) || !loaded.allocation.authored_bytes_current).then_some(tier)
            })
            .collect();
        for tier in stale {
            self.retire_forest_geometry(tier);
        }
    }

    /// Existing ordinary coverage has first claim on the common GPU budget.
    pub(super) fn release_forest_bytes(&mut self, bytes: u64) -> bool {
        let Some(forest) = self.forest.as_ref() else {
            return false;
        };
        let mut released = 0;
        let mut tiers = Vec::new();
        for (&tier, loaded) in forest.loaded.iter().rev() {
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
        let free = self.free_gpu_bytes();
        let tier = forest
            .wanted
            .iter()
            .chain(&forest.upper_wanted)
            .copied()
            .find_map(|tier| {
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
            });
        if let Some((tier, range)) = tier {
            if budget.run(|| Some(self.start(tier, tier.level, Owner::Forest, range))) == Some(true)
            {
                debug!(
                    mesh = %self.asset(tier.slot).id,
                    level = tier.level,
                    generation = self.generation,
                    "forest mesh tier worker admitted"
                );
            }
        }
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
    use mundus_world::WORLD_INDEX_KEY;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    #[ignore = "requires a packed expanded Coastal world with current far-forest assets"]
    fn current_forest_progress_follows_cold_coverage_and_precedes_covered_refinements() {
        let path = PathBuf::from(
            std::env::var_os("MUNDUS_FOREST_ADMISSION_PACK").expect("expanded Coastal pack"),
        );
        let vfs = Arc::new(Vfs::new(vec![Mount::packed(&path).unwrap()]));
        let index = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        IoTaskPool::get_or_init(TaskPool::default);
        for covered in [false, true] {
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
            stream.set_upper_forest_geometry_demand([forest]).unwrap();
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
            let mut meshes = Assets::default();
            for slot in ordinary {
                stream.demand.insert(
                    slot,
                    Demand {
                        main: Some(0),
                        ..default()
                    },
                );
                if covered {
                    stream.confirm_test_lod(&mut meshes, slot, stream.coarse(slot));
                }
            }
            stream.schedule();
            if covered {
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
    #[ignore = "requires the Coastal packs and the regenerated recipe and far-geometry overlays"]
    fn packed_forest_mesh_is_shared_withdrawn_and_keeps_ordinary_lod2() {
        let root =
            PathBuf::from(std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("MundusEngine root"));
        let authored = PathBuf::from(
            std::env::var_os("MUNDUS_FOREST_FAR_PACKS")
                .expect("recipe-pack and far-pack directory"),
        );
        let mounts = [
            root.join("target/cooked-placement-pages/coastal-pack"),
            root.join("artifacts/rtgi-120/far-sun-runtime/spawn-pack"),
            root.join("artifacts/rtgi-120/sun-horizon-wide/union-pack"),
            authored.join("recipe-pack"),
            authored.join("far-pack"),
        ]
        .map(|path| Mount::packed(&path).unwrap());
        let vfs = Arc::new(Vfs::new(mounts.to_vec()));
        let index = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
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
        IoTaskPool::get_or_init(TaskPool::default);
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

        stream.set_forest_geometry_demand([]).unwrap();
        assert!(stream.confirmed_forest_geometry(key).is_none());
        stream.reconcile_forest_geometry();
        assert_eq!(stream.retired[0].1, id);
        assert_eq!(
            stream.reserved(),
            expected,
            "retirement still owns the reservation"
        );
    }
}
