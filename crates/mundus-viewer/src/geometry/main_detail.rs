use super::shadow::Owner;
use super::{FrameBudget, Instant, Loaded, MeshStream, RetainedDetail, SpatialLods, Stage, Tier};
use bevy::prelude::*;
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(super) struct MainDetail {
    enabled: bool,
    visual_projection: bool,
    wanted: HashMap<usize, (Tier, u64)>,
    pub(super) failed: BTreeMap<usize, usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainDetailLod {
    pub(crate) tier: Tier,
    pub(crate) ready: Option<AssetId<Mesh>>,
}

/// Authored readiness of each tier in the matching shared draw snapshot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainVisualLods([bool; 3]);

impl MeshStream {
    pub fn with_main_spatial_middle_lod(mut self, enabled: bool) -> Self {
        self.main_detail.enabled = enabled;
        self
    }

    pub fn with_main_spatial_visual_projection(mut self, enabled: bool) -> Self {
        self.main_detail.visual_projection = enabled;
        self
    }

    pub(crate) fn main_visual_lods(&self, spatial: &SpatialLods) -> Option<MainVisualLods> {
        (self.main_detail.enabled && self.main_detail.visual_projection).then(|| {
            MainVisualLods(spatial.levels.map(|entry| {
                entry
                    .and_then(|(tier, _, _)| self.confirmed(tier))
                    .is_some_and(|loaded| loaded.allocation.authored_bytes_current)
            }))
        })
    }

    pub(crate) fn main_visual_choice(
        &self,
        visual: MainVisualLods,
        spatial: &SpatialLods,
        middle: Option<MainDetailLod>,
        source: Tier,
        pixels: u32,
        instances: usize,
    ) -> (Option<AssetId<Mesh>>, u64) {
        let shared = spatial
            .levels
            .iter()
            .zip(visual.0)
            .filter_map(|(entry, authored)| {
                entry.filter(|_| authored).map(|(tier, id, _)| (tier, id))
            });
        if pixels == 0 || !shared.clone().any(|(tier, _)| tier == source) {
            return (None, 0);
        }
        let lods = &self.index.meshes[source.slot].lods;
        let fits = |tier: usize| lods[tier].error * pixels as f32 <= spatial.diameter;
        let optional = middle.and_then(|lod| Some((lod.tier, lod.ready?)));
        let ready = shared
            .chain(optional)
            .filter(|&(tier, _)| {
                tier.level > source.level
                    && fits(tier.level)
                    && lods[tier.level].indices < lods[source.level].indices
            })
            .max_by_key(|&(tier, _)| tier.level);
        let savings = middle
            .filter(|lod| {
                !fits(self.coarse(source.slot))
                    && ready.is_none_or(|(tier, _)| tier.level <= lod.tier.level)
            })
            .map_or(0, |lod| {
                self.main_detail_savings(lod, spatial, source, pixels, instances)
            });
        (ready.map(|(_, id)| id), savings)
    }

    pub(crate) fn main_detail_lod(&self, slot: usize) -> Option<MainDetailLod> {
        if !self.main_detail.enabled || !self.demand.get(&slot)?.spatial {
            return None;
        }
        let active = self.active(slot)?;
        let tier = Tier {
            slot,
            level: active.allocation.tier.level + 1,
        };
        let asset = &self.index.meshes[slot];
        if !active.allocation.authored_bytes_current
            || tier.level >= self.coarse(slot)
            || asset.lods[tier.level].indices >= asset.lods[tier.level - 1].indices
        {
            return None;
        }
        let ready = self
            .confirmed(tier)
            .or_else(|| {
                self.shadow
                    .confirmed(slot)
                    .filter(|l| l.allocation.tier == tier)
            })
            .filter(|l| l.allocation.authored_bytes_current)
            .map(|l| l.mesh.id());
        Some(MainDetailLod { tier, ready })
    }

    pub(crate) fn main_detail_savings(
        &self,
        lod: MainDetailLod,
        spatial: &SpatialLods,
        source: Tier,
        pixels: u32,
        instances: usize,
    ) -> u64 {
        if pixels == 0 || source.level >= lod.tier.level {
            return 0;
        }
        let asset = &self.index.meshes[lod.tier.slot];
        let target = &asset.lods[lod.tier.level];
        if target.error * pixels as f32 > spatial.diameter {
            return 0;
        }
        u64::from(
            asset.lods[source.level]
                .indices
                .saturating_sub(target.indices),
        )
        .saturating_mul(instances as u64)
    }

    pub(crate) fn begin_main_detail_demand(&mut self) {
        self.main_detail.wanted.clear();
    }

    pub(crate) fn request_main_detail(&mut self, tier: Tier, savings: u64) {
        if savings > 0 {
            let (_, total) = self
                .main_detail
                .wanted
                .entry(tier.slot)
                .or_insert((tier, 0));
            *total = total.saturating_add(savings);
        }
    }

    pub(super) fn wants_main_detail(&self, tier: Tier, bytes: u64) -> bool {
        self.main_detail
            .wanted
            .get(&tier.slot)
            .is_some_and(|&(wanted, _)| wanted == tier)
            && self
                .demand
                .get(&tier.slot)
                .is_some_and(|d| d.spatial && d.main.is_some())
            && self
                .active(tier.slot)
                .is_some_and(|active| active.allocation.tier.level < tier.level)
            && !self.retained.contains_key(&tier.slot)
            && bytes <= self.retained_budget.saturating_sub(self.retained_bytes)
    }

    pub(super) fn publish_main_detail(&mut self, mut loaded: Loaded, event: &str) {
        loaded.allocation.owner = Owner::MainDetail;
        let r = loaded.allocation;
        let id = loaded.mesh.id();
        self.retained_bytes += r.bytes;
        let previous = self.retained.insert(
            r.tier.slot,
            RetainedDetail {
                loaded,
                since: self.frame,
            },
        );
        debug_assert!(previous.is_none());
        self.note(event, r.tier, Some(r), Some(id), 0, None);
    }

    pub(super) fn main_detail_for_shadow(&self, slot: usize) -> Option<&Loaded> {
        let retained = &self.retained.get(&slot)?.loaded;
        (retained.allocation.owner == Owner::MainDetail
            && retained.allocation.authored_bytes_current
            && self.shadow.wanted.get(&slot) == Some(&retained.allocation.tier.level))
        .then_some(retained)
    }

    /// Optional consumers may take over one existing read without duplicating
    /// its reservation. An exact primary request always takes precedence.
    pub(super) fn retarget_optional_read(&mut self) {
        let Some(job) = self.job.as_ref() else { return };
        let r = job.allocation;
        let tier = r.tier;
        if r.owner == Owner::Visible || (r.owner == Owner::MainDetail && !r.authored_bytes_current)
        {
            return;
        }
        let shadow_wants = self.shadow.wanted.get(&tier.slot) == Some(&tier.level);
        let main_wants = r.authored_bytes_current && self.wants_main_detail(tier, r.bytes);
        let (owner, event) = if self
            .demand
            .get(&tier.slot)
            .is_some_and(|d| d.level() == tier.level)
        {
            (
                Owner::Visible,
                if r.owner == Owner::Shadow {
                    "shadow_promote"
                } else {
                    "main_detail_promote"
                },
            )
        } else if r.owner == Owner::Shadow && main_wants && (!shadow_wants || job.stale) {
            (Owner::MainDetail, "shadow_share_main_detail")
        } else if r.owner == Owner::MainDetail
            && !main_wants
            && shadow_wants
            && r.authored_bytes_current
            && self.shadow.admit
            && !self.shadow.loaded.contains_key(&tier.slot)
            && r.bytes <= self.shadow.budget.saturating_sub(self.shadow_reserved())
        {
            (Owner::Shadow, "main_detail_share_shadow")
        } else {
            return;
        };
        let job = self.job.as_mut().expect("current optional mesh request");
        job.allocation.owner = owner;
        job.wanted = tier.level;
        job.stale = false;
        let id = match &job.stage {
            Stage::Reading(_) => None,
            Stage::Uploading { mesh, .. } => Some(mesh.id()),
        };
        let r = job.allocation;
        self.note(event, tier, Some(r), id, 0, None);
    }

    pub(super) fn schedule_main_detail(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        if self.job.is_some() || !self.retired.is_empty() || self.ready_deferred {
            return;
        }
        let free = self.budgets.gpu_bytes - self.reserved();
        let next = self
            .main_detail
            .wanted
            .values()
            .filter(|&&(tier, _)| {
                if self.main_detail.failed.get(&tier.slot) == Some(&tier.level)
                    || self.live.contains_key(&tier)
                    || self
                        .shadow
                        .loaded
                        .get(&tier.slot)
                        .is_some_and(|s| s.loaded.allocation.tier == tier)
                {
                    return false;
                }
                let (_, bytes, read) = self.range_size(tier);
                bytes <= free
                    && read <= self.budgets.read_bytes
                    && self.device_fits(tier)
                    && self.wants_main_detail(tier, bytes)
            })
            .max_by_key(|&&(tier, savings)| (savings, std::cmp::Reverse(tier.slot)))
            .copied();
        if let Some((tier, _)) = next {
            let admitted = budget.run(|| {
                self.start(tier, tier.level, Owner::MainDetail);
                Some(())
            });
            self.ready_deferred |= admitted.is_none();
        }
    }

    pub(super) fn fail_main_detail(&mut self, tier: Tier) {
        self.main_detail.failed.insert(tier.slot, tier.level);
    }

    pub(super) fn reject_main_detail_upload(&mut self) {
        let job = self.job.take().expect("pending main detail upload");
        let r = job.allocation;
        let Stage::Uploading { mesh, skin, .. } = job.stage else {
            unreachable!("observed GPU mesh")
        };
        warn!(
            "optional main LOD {} of {} failed GPU validation",
            r.tier.level, self.index.meshes[r.tier.slot].id
        );
        self.fail_main_detail(r.tier);
        if r.owner == Owner::Shadow || r.origin == Owner::Shadow {
            self.shadow.failed.insert(r.tier.slot, r.tier.level);
        }
        self.retire(
            Loaded {
                allocation: r,
                mesh,
                skin,
            },
            "main_detail_error",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{Job, Reservation, tests::stream};
    use bevy::tasks::{IoTaskPool, TaskPool};
    use std::time::Duration;

    fn visible() -> (MeshStream, Assets<Mesh>, Tier, AssetId<Mesh>, AssetId<Mesh>) {
        let mut stream = stream().with_main_spatial_middle_lod(true);
        let mut meshes = Assets::default();
        let tier = Tier { slot: 0, level: 1 };
        let bytes = stream.range_size(tier).1;
        stream.retained_budget = bytes;
        stream.demand.get_mut(&0).unwrap().spatial = true;
        let coarse = stream.confirm_test_lod(&mut meshes, 0, 2);
        let fine = stream.confirm_test_lod(&mut meshes, 0, 0);
        stream.budgets.gpu_bytes = stream.reserved() + bytes;
        (stream, meshes, tier, coarse, fine)
    }

    #[test]
    fn main_visual_uses_coarse_when_it_fits_without_requesting_middle() {
        let (stream, mut meshes, _, coarse, fine) = visible();
        let mut stream = stream.with_main_spatial_visual_projection(true);
        let spatial = stream.spatial_lods(0);
        let visual = stream.main_visual_lods(&spatial).unwrap();
        let (source, id) = spatial.choose(500).unwrap();
        let middle = stream.main_detail_lod(0);
        assert_eq!(id, fine);
        assert_eq!(
            stream.main_visual_choice(visual, &spatial, middle, source, 3, 17),
            (Some(coarse), 0)
        );
        assert_eq!(
            stream.main_visual_choice(visual, &spatial, middle, source, 50, 17),
            (None, 102)
        );
        assert_eq!(
            stream.main_visual_choice(visual, &spatial, middle, source, 500, 17),
            (None, 0)
        );
        let ready_middle = meshes.add(Mesh::from(Cuboid::default()));
        let middle = middle.map(|lod| MainDetailLod {
            ready: Some(ready_middle.id()),
            ..lod
        });
        assert_eq!(
            stream.main_visual_choice(visual, &spatial, middle, source, 50, 17),
            (Some(ready_middle.id()), 102)
        );
        assert_eq!(
            stream.main_visual_choice(visual, &spatial, middle, source, 3, 17),
            (Some(coarse), 0)
        );
        assert_eq!(stream.spatial_lods(0).choose(500).unwrap().1, fine);

        stream.taint_authored_mesh(coarse);
        let visual = stream.main_visual_lods(&spatial).unwrap();
        assert_eq!(
            stream.main_visual_choice(visual, &spatial, middle, source, 3, 17),
            (Some(ready_middle.id()), 0)
        );
    }

    #[test]
    fn middle_uses_existing_projection_and_is_only_ready_after_ack() {
        IoTaskPool::get_or_init(TaskPool::default);
        let (mut stream, mut meshes, tier, coarse, fine) = visible();
        let lod = stream.main_detail_lod(0).unwrap();
        let spatial = stream.spatial_lods(0);
        let source = |pixels| spatial.choose(pixels).unwrap().0;
        assert_eq!(
            stream.main_detail_savings(lod, &spatial, source(500), 500, 17),
            0
        );
        assert_eq!(
            stream.main_detail_savings(lod, &spatial, source(3), 3, 17),
            0
        );
        let savings = stream.main_detail_savings(lod, &spatial, source(50), 50, 17);
        assert_eq!(savings, 102);
        stream.request_main_detail(tier, savings);
        stream.schedule_main_detail(&mut FrameBudget::new(Duration::MAX, Instant::now));
        assert!(stream.main_detail_lod(0).unwrap().ready.is_none());
        let mesh = meshes.add(Mesh::from(Cuboid::default()));
        let id = mesh.id();
        let job = stream.job.as_mut().unwrap();
        assert!(job.allocation.tier == tier && job.allocation.owner == Owner::MainDetail);
        job.stage = Stage::Uploading {
            mesh,
            skin: None,
            ready: true,
        };
        let reserved = stream.reserved();
        stream.poll(&mut meshes, &mut Assets::default()).unwrap();
        assert_eq!(stream.main_detail_lod(0).unwrap().ready, Some(id));
        assert_eq!(stream.selected(0).unwrap().1.id(), fine);
        assert_eq!(
            stream.spatial_lods(0).handles(),
            [Some(coarse), Some(fine), None]
        );
        assert!(
            !stream
                .rigid_shadow_levels("test")
                .unwrap()
                .iter()
                .flatten()
                .any(|&(id_, _)| id_ == id)
        );
        assert_eq!(stream.reserved(), reserved);
        stream.release_retained_bytes(stream.retained_bytes);
        assert!(stream.main_detail_lod(0).unwrap().ready.is_none());
        assert_eq!(stream.reserved(), reserved);
        assert_eq!(stream.retired.last().map(|&(_, mesh)| mesh), Some(id));
    }

    #[test]
    fn shadow_upload_and_main_middle_use_one_allocation() {
        let (mut stream, mut meshes, tier, coarse, fine) = visible();
        stream.shadow.wanted.insert(0, 1);
        stream.shadow.budget = stream.range_size(tier).1;
        stream.request_main_detail(tier, 102);
        let mesh = meshes.add(Mesh::from(Cuboid::default()));
        let id = mesh.id();
        let generation = stream.generation + 1;
        stream.generation = generation;
        stream.job = Some(Job {
            allocation: Reservation {
                tier,
                generation,
                bytes: stream.shadow.budget,
                origin: Owner::Shadow,
                owner: Owner::Shadow,
                authored_bytes_current: true,
            },
            wanted: 1,
            stale: false,
            stage: Stage::Uploading {
                mesh,
                skin: None,
                ready: true,
            },
        });
        let reserved = stream.reserved();
        stream.schedule_main_detail(&mut FrameBudget::new(Duration::MAX, Instant::now));
        stream.poll(&mut meshes, &mut Assets::default()).unwrap();
        assert_eq!(stream.main_detail_lod(0).unwrap().ready, Some(id));
        assert_eq!(stream.shadow.confirmed(0).unwrap().mesh.id(), id);
        assert_eq!(stream.retained_bytes, 0);
        stream.shadow.wanted.clear();
        stream.reconcile();
        assert!(stream.shadow.confirmed(0).is_none());
        assert_eq!(stream.main_detail_lod(0).unwrap().ready, Some(id));
        assert_eq!(
            stream.spatial_lods(0).handles(),
            [Some(coarse), Some(fine), None]
        );
        assert_eq!(stream.shadow_reserved(), 0);
        assert_eq!(stream.reserved(), reserved);
        assert_eq!(stream.generation, generation);
    }
}
