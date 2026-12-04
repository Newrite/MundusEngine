use super::shadow::Owner;
use super::visual_tier;
use super::{FrameBudget, Instant, Loaded, MeshStream, SpatialLods, Stage, Tier};
use crate::config::MainForestDistanceLod;
use bevy::{math::DVec3, prelude::*};
use mundus_world::{BaseAlpha, BaseGeometry, LodCategories, Placement};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
};

#[derive(Default)]
pub(super) struct MainDetail {
    enabled: bool,
    visual_projection: bool,
    forest: Option<ForestDistancePolicy>,
    material_slots: HashSet<usize>,
    wanted: HashMap<Tier, u128>,
    pub(super) failed: BTreeMap<usize, usize>,
}

impl MainDetail {
    pub(super) fn new(index: &mundus_world::NativeWorld, slots: &HashMap<String, usize>) -> Self {
        let mut detail = Self::default();
        detail.update_material_slots(index, slots);
        detail
    }

    pub(super) fn update_material_slots(
        &mut self,
        index: &mundus_world::NativeWorld,
        slots: &HashMap<String, usize>,
    ) {
        self.material_slots.clear();
        self.material_slots
            .extend(index.render_bases().iter().filter_map(|base| {
                let BaseGeometry::Mesh { mesh } = &base.geometry else {
                    return None;
                };
                (!base.lod_materials.is_empty()).then(|| slots[mesh])
            }));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainDetailLod {
    pub(crate) tier: Tier,
    pub(crate) ready: Option<AssetId<Mesh>>,
}

/// Confirmed authored geometry available to the main color view. A resident
/// tier becomes the visual choice only when the view's own policy selects it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainVisualLods {
    shared: [bool; 3],
    retained: Option<(Tier, AssetId<Mesh>)>,
    shadow: Option<(Tier, AssetId<Mesh>)>,
}

impl MainVisualLods {
    fn shared<'a>(
        self,
        spatial: &'a SpatialLods,
    ) -> impl Iterator<Item = (Tier, AssetId<Mesh>)> + Clone + 'a {
        spatial
            .levels
            .iter()
            .zip(self.shared)
            .filter_map(|(entry, current)| {
                entry.filter(|_| current).map(|(tier, id, _)| (tier, id))
            })
    }

    pub(crate) fn contains(
        self,
        spatial: &SpatialLods,
        middle: Option<MainDetailLod>,
        target: AssetId<Mesh>,
    ) -> bool {
        self.shared(spatial)
            .chain(self.retained)
            .chain(self.shadow)
            .any(|(_, id)| id == target)
            || middle.is_some_and(|lod| lod.ready == Some(target))
    }

    fn select(
        self,
        spatial: &SpatialLods,
        middle: Option<MainDetailLod>,
        exclude: Option<Tier>,
        acceptable: impl Fn(usize) -> bool,
    ) -> Option<(usize, AssetId<Mesh>)> {
        let candidates = self
            .shared(spatial)
            .chain(self.retained)
            .chain(self.shadow)
            .chain(middle.and_then(|lod| Some((lod.tier, lod.ready?))))
            .filter(|(tier, _)| Some(*tier) != exclude)
            .map(|(tier, id)| (tier.level, id));
        visual_tier::select(candidates, acceptable)
    }
}

struct ForestDistancePolicy {
    slots: HashSet<usize>,
    singleton_bases: HashSet<String>,
    bands: ForestDistanceBands,
}

#[derive(Clone, Copy)]
pub(crate) struct ForestDistanceBands {
    lod1_distance: f64,
    lod2_distance: f64,
}

impl ForestDistanceBands {
    pub(crate) fn distances(self) -> [f64; 2] {
        [self.lod1_distance, self.lod2_distance]
    }

    #[cfg(test)]
    fn level(self, eye: DVec3, bounds: [Vec3; 2]) -> u8 {
        self.level_with_motion(eye, bounds, 0.0)
    }

    pub(crate) fn level_with_motion(self, eye: DVec3, bounds: [Vec3; 2], motion: f64) -> u8 {
        let [min, max] = bounds.map(|bound| bound.as_dvec3());
        if !eye.is_finite() || !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
            return 0;
        }
        let squared = eye.distance_squared(eye.clamp(min, max));
        if squared >= (self.lod2_distance + motion).powi(2) {
            2
        } else if squared >= (self.lod1_distance + motion).powi(2) {
            1
        } else {
            0
        }
    }
}

fn lod_pixel_limit(error: f32, diameter: f32, window: u32) -> Option<u32> {
    let fits = |pixels| error * pixels as f32 <= diameter;
    if !fits(1) || fits(window) {
        return None;
    }
    // Invert the original f32 predicate, including rounding at a pixel boundary.
    let (mut fits_through, mut fails_from) = (1, window);
    while fails_from - fits_through > 1 {
        let pixels = fits_through + (fails_from - fits_through) / 2;
        if fits(pixels) {
            fits_through = pixels;
        } else {
            fails_from = pixels;
        }
    }
    Some(fits_through)
}

#[cfg(test)]
#[test]
fn radial_pixel_limit_matches_the_original_rounded_predicate() {
    assert_eq!(
        lod_pixel_limit(1.0, 16_777_216.0, 16_777_220),
        Some(16_777_217)
    );
    assert_eq!(lod_pixel_limit(2.0, 1.0, 10), None);
    assert_eq!(lod_pixel_limit(1.0, 10.0, 10), None);
}

impl MeshStream {
    pub(crate) fn radial_lod_pixel_limits(
        &self,
        slot: usize,
        spatial: &SpatialLods,
        shadows: bool,
        window: u32,
        limits: &mut Vec<u32>,
    ) {
        limits.clear();
        // Authored tiers include optional middle detail even before it is ready.
        // Its residency offer can change while the selected draw stays the same.
        limits.extend(
            self.index.meshes()[slot]
                .lods
                .iter()
                .filter_map(|lod| lod_pixel_limit(lod.error, spatial.diameter, window)),
        );
        if shadows && !spatial.independent_shadow_lod {
            limits.extend(
                spatial
                    .levels
                    .iter()
                    .flatten()
                    .filter_map(|&(_, _, error)| {
                        lod_pixel_limit(error, spatial.diameter * 0.75, window)
                    }),
            );
        }
        limits.sort_unstable();
        limits.dedup();
    }

    pub(crate) fn has_binding_materials(&self, slot: usize) -> bool {
        self.main_detail.material_slots.contains(&slot)
    }

    pub fn with_main_spatial_middle_lod(mut self, enabled: bool) -> Self {
        self.main_detail.enabled = enabled;
        self
    }

    pub fn with_main_spatial_visual_projection(mut self, enabled: bool) -> Self {
        self.main_detail.visual_projection = enabled;
        self
    }

    pub(crate) fn with_main_forest_distance_lod(
        mut self,
        policy: Option<&MainForestDistanceLod>,
    ) -> io::Result<Self> {
        if let Some(policy) = policy {
            let categories = LodCategories::read(&self.index, |key| self.vfs.read(key))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "main_forest_distance_lod requires {}",
                            LodCategories::key(&self.index.id)
                        ),
                    )
                })?;
            let category = categories.category(&policy.category).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "main_forest_distance_lod: unknown LOD category {}",
                        policy.category
                    ),
                )
            })?;
            for &slot in category.mesh_slots() {
                let mesh = &self.index.meshes()[slot];
                if mesh.skin.is_some() || self.coarse(slot) != 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "main_forest_distance_lod: mesh {} must be rigid with pinned LOD2",
                            mesh.id
                        ),
                    ));
                }
            }
            let slots: HashSet<_> = category.mesh_slots().iter().copied().collect();
            let singleton_bases = self
                .index
                .render_bases()
                .iter()
                .filter_map(|base| {
                    let BaseGeometry::Mesh { mesh } = &base.geometry else {
                        return None;
                    };
                    (slots.contains(self.slots.get(mesh)?)
                        && matches!(base.alpha, BaseAlpha::Opaque {} | BaseAlpha::Mask { .. }))
                    .then(|| base.id.clone())
                })
                .collect();
            self.main_detail.forest = Some(ForestDistancePolicy {
                slots,
                singleton_bases,
                bands: ForestDistanceBands {
                    lod1_distance: f64::from(policy.lod1_distance_m),
                    lod2_distance: f64::from(policy.lod2_distance_m),
                },
            });
        }
        Ok(self)
    }

    pub(crate) fn forest_distance_bands(&self, slot: usize) -> Option<ForestDistanceBands> {
        let forest = self.main_detail.forest.as_ref()?;
        forest.slots.contains(&slot).then_some(forest.bands)
    }

    pub(crate) fn allows_forest_singleton(&self, placement: &Placement) -> bool {
        placement.marker.is_none()
            && self
                .main_detail
                .forest
                .as_ref()
                .is_some_and(|forest| forest.singleton_bases.contains(&placement.base))
    }

    pub(crate) fn main_visual_lods(&self, spatial: &SpatialLods) -> Option<MainVisualLods> {
        if !self.main_detail.enabled || !self.main_detail.visual_projection {
            return None;
        }
        let slot = spatial.levels.iter().flatten().next()?.0.slot;
        let authored = |l: &Loaded| {
            l.allocation
                .authored_bytes_current
                .then_some((l.allocation.tier, l.mesh.id()))
        };
        let extra = |loaded: &Loaded| {
            let (tier, id) = authored(loaded)?;
            (!spatial
                .levels
                .iter()
                .flatten()
                .any(|(_, shared, _)| *shared == id))
            .then_some((tier, id))
        };
        let retained = self.retained.get(&slot).and_then(|r| extra(&r.loaded));
        let shadow = self.shadow.confirmed(slot).and_then(extra);
        if spatial.levels[1].is_none() && retained.is_none() && shadow.is_none() {
            return None;
        }
        Some(MainVisualLods {
            shared: spatial.levels.map(|entry| {
                entry.is_some_and(|(tier, id, _)| {
                    self.confirmed(tier)
                        .and_then(authored)
                        .is_some_and(|(_, handle)| handle == id)
                })
            }),
            retained,
            shadow,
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
        if pixels == 0 || !visual.shared(spatial).any(|(tier, _)| tier == source) {
            return (None, 0);
        }
        let lods = &self.index.meshes()[source.slot].lods;
        let fits = |tier: usize| lods[tier].error * pixels as f32 <= spatial.diameter;
        let target = visual.select(spatial, middle, None, fits);
        let savings = middle
            .filter(|lod| {
                !fits(self.coarse(source.slot))
                    && target.is_none_or(|(level, _)| level <= lod.tier.level)
            })
            .filter(|lod| fits(lod.tier.level))
            .map_or(0, |lod| {
                self.visual_middle_savings(visual, spatial, lod, instances, fits)
            });
        (
            target
                .filter(|(level, _)| *level != source.level)
                .map(|(_, id)| id),
            savings,
        )
    }

    pub(crate) fn main_forest_choice(
        &self,
        visual: MainVisualLods,
        spatial: &SpatialLods,
        middle: Option<MainDetailLod>,
        source: Tier,
        level: u8,
        instances: usize,
    ) -> (Option<AssetId<Mesh>>, u64) {
        let level = usize::from(level);
        let lods = &self.index.meshes()[source.slot].lods;
        if !visual.shared(spatial).any(|(tier, _)| tier == source) || level >= lods.len() {
            return (None, 0);
        }
        let target = visual.select(spatial, middle, None, |candidate| candidate <= level);
        let savings = middle
            .filter(|lod| lod.tier.level == level)
            .map_or(0, |lod| {
                self.visual_middle_savings(visual, spatial, lod, instances, |candidate| {
                    candidate <= level
                })
            });
        (
            target
                .filter(|(level, _)| *level != source.level)
                .map(|(_, id)| id),
            savings,
        )
    }

    /// Keep the optional middle allocation only for index work this color view would save.
    fn visual_middle_savings(
        &self,
        visual: MainVisualLods,
        spatial: &SpatialLods,
        middle: MainDetailLod,
        instances: usize,
        acceptable: impl Fn(usize) -> bool,
    ) -> u64 {
        let Some((fallback, _)) = visual.select(spatial, None, Some(middle.tier), acceptable)
        else {
            return 0;
        };
        let lods = &self.index.meshes()[middle.tier.slot].lods;
        u64::from(
            lods[fallback]
                .indices
                .saturating_sub(lods[middle.tier.level].indices),
        )
        .saturating_mul(instances as u64)
    }

    pub(crate) fn main_detail_lod(&self, slot: usize) -> Option<MainDetailLod> {
        if !self.main_detail.enabled
            || !(self.demand.get(&slot)?.spatial || self.forest_distance_bands(slot).is_some())
        {
            return None;
        }
        let active = self.active(slot)?;
        let material_replacement = self.main_detail.material_slots.contains(&slot)
            && self.forest_distance_bands(slot).is_some();
        let tier = Tier {
            slot,
            level: if material_replacement {
                1
            } else {
                active.allocation.tier.level + 1
            },
        };
        let asset = &self.index.meshes()[slot];
        if !active.allocation.authored_bytes_current
            || tier.level >= self.coarse(slot)
            || (!material_replacement
                && asset.lods[tier.level].indices >= asset.lods[tier.level - 1].indices)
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
        let asset = &self.index.meshes()[lod.tier.slot];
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

    pub(crate) fn request_main_detail(&mut self, tier: Tier, savings: u64) {
        if savings > 0 {
            *self.main_detail.wanted.entry(tier).or_default() += u128::from(savings);
        }
    }

    pub(crate) fn withdraw_main_detail(&mut self, tier: Tier, savings: u64) {
        if savings > 0
            && let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.main_detail.wanted.entry(tier)
        {
            let total = entry.get_mut();
            *total -= u128::from(savings);
            if *total == 0 {
                entry.remove();
            }
        }
    }

    pub(super) fn wants_main_detail(&self, tier: Tier) -> bool {
        self.main_detail.wanted.contains_key(&tier)
            && self.demand.get(&tier.slot).is_some_and(|d| {
                d.main.is_some() && (d.spatial || self.forest_distance_bands(tier.slot).is_some())
            })
            && self.active(tier.slot).is_some_and(|active| {
                active.allocation.tier.level < tier.level
                    || (self.main_detail.material_slots.contains(&tier.slot)
                        && self.forest_distance_bands(tier.slot).is_some())
            })
            && !self.retained.contains_key(&tier.slot)
    }

    pub(super) fn publish_main_detail(&mut self, mut loaded: Loaded, event: &str) {
        loaded.allocation.owner = Owner::MainDetail;
        let r = loaded.allocation;
        let id = loaded.mesh.id();
        self.insert_retained(loaded);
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
    pub(super) fn retarget_optional_read(&mut self, tier: Tier) {
        let job = &self.jobs[&tier];
        let r = job.allocation;
        if !matches!(r.owner, Owner::Shadow | Owner::MainDetail)
            || !r.authored_bytes_current
            || job.discard_for_backing
        {
            return;
        }
        let shadow_wants = self.shadow.wanted.get(&tier.slot) == Some(&tier.level);
        let main_wants = self.wants_main_detail(tier);
        let (owner, event) = if self
            .demand
            .get(&tier.slot)
            .is_some_and(|d| d.level() == tier.level)
            && !self.has_pending_visible_slot(tier.slot)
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
            && !self.jobs.values().any(|other| {
                other.allocation.tier.slot == tier.slot && other.allocation.owner == Owner::Shadow
            })
        {
            (Owner::Shadow, "main_detail_share_shadow")
        } else {
            return;
        };
        let job = self
            .jobs
            .get_mut(&tier)
            .expect("current optional mesh request");
        job.allocation.owner = owner;
        job.wanted = tier.level;
        job.stale = false;
        let id = job.stage.asset_id();
        let r = job.allocation;
        self.note(event, tier, Some(r), id, 0, None);
    }

    pub(super) fn schedule_main_detail(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        if self.ready_deferred {
            return;
        }
        let free = self.free_gpu_bytes();
        let can_start = self.can_start_mesh(super::ManagedMeshPriority::Ordinary);
        let next = self
            .main_detail
            .wanted
            .iter()
            .filter_map(|(&tier, &savings)| {
                if self.main_detail.failed.get(&tier.slot) == Some(&tier.level)
                    || self.jobs.contains_key(&tier)
                    || self.live.contains_key(&tier)
                    || self
                        .shadow
                        .loaded
                        .get(&tier.slot)
                        .is_some_and(|s| s.loaded.allocation.tier == tier)
                {
                    return None;
                }
                let range = self.mesh_range(tier);
                ((self.standby.contains(tier)
                    || (can_start
                        && range.bytes <= free
                        && range.read_bound <= self.budgets.read_bytes
                        && self.device_fits(tier)))
                    && self.wants_main_detail(tier))
                .then_some((tier, savings, range))
            })
            .max_by_key(|&(tier, savings, _)| (savings, std::cmp::Reverse(tier)));
        if let Some((tier, _, range)) = next {
            let admitted = budget.run(|| {
                if let Some(loaded) = self.take_standby(tier) {
                    self.publish_main_detail(loaded, "main_detail_reuse_standby");
                    return Some(true);
                }
                Some(self.start(tier, tier.level, Owner::MainDetail, range))
            });
            self.ready_deferred |= admitted.is_none();
        }
    }

    pub(super) fn fail_main_detail(&mut self, tier: Tier) {
        self.main_detail.failed.insert(tier.slot, tier.level);
    }

    pub(super) fn reject_main_detail_upload(&mut self, job: super::Job) {
        let r = job.allocation;
        let Stage::Uploading { mesh, skin, .. } = job.stage else {
            unreachable!("observed GPU mesh")
        };
        warn!(
            "optional main LOD {} of {} failed GPU validation",
            r.tier.level,
            self.index.meshes()[r.tier.slot].id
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
    use crate::geometry::{Job, ManagedMeshPriority, Reservation, UploadState, tests::stream};
    use bevy::tasks::{IoTaskPool, TaskPool};
    use std::time::Duration;

    fn visible() -> (MeshStream, Assets<Mesh>, Tier, AssetId<Mesh>, AssetId<Mesh>) {
        let mut stream = stream().with_main_spatial_middle_lod(true);
        let mut meshes = Assets::default();
        let tier = Tier { slot: 0, level: 1 };
        let bytes = stream.mesh_range(tier).bytes;
        stream.demand.get_mut(&0).unwrap().spatial = true;
        let coarse = stream.confirm_test_lod(&mut meshes, 0, 2);
        let fine = stream.confirm_test_lod(&mut meshes, 0, 0);
        stream.budgets.gpu_bytes = stream.reserved() + bytes;
        (stream, meshes, tier, coarse, fine)
    }

    #[test]
    fn replacing_one_page_offer_preserves_the_other_pages_for_that_mesh() {
        let (mut stream, _, tier, ..) = visible();
        stream.request_main_detail(tier, u64::MAX);
        stream.request_main_detail(tier, 9);
        stream.withdraw_main_detail(tier, u64::MAX);
        assert_eq!(stream.main_detail.wanted[&tier], 9);

        stream.request_main_detail(tier, 4);
        stream.withdraw_main_detail(tier, 9);
        assert_eq!(stream.main_detail.wanted[&tier], 4);
        stream.withdraw_main_detail(tier, 4);
        assert!(!stream.main_detail.wanted.contains_key(&tier));
    }

    #[test]
    fn replacing_a_sections_tier_keeps_the_other_sections_offer() {
        let (mut stream, _, near, ..) = visible();
        let far = Tier { level: 2, ..near };
        stream.request_main_detail(near, 11);
        stream.request_main_detail(near, 17);

        stream.withdraw_main_detail(near, 11);
        stream.request_main_detail(far, 23);
        stream.withdraw_main_detail(near, 17);
        assert_eq!(stream.main_detail.wanted, HashMap::from([(far, 23)]));
    }

    #[test]
    fn authored_forest_bands_use_the_nearest_world_bounds_and_inclusive_endpoints() {
        let (mut stream, _, _, _, _) = visible();
        let authored = tempfile::tempdir().unwrap();
        let path = authored.path().join(LodCategories::key(&stream.index.id));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"{"version":1,"world":"world","categories":[{"id":"near-trees","mesh_ids":["test"]}]}"#).unwrap();
        stream.vfs = std::sync::Arc::new(mundus_vfs::Vfs::new(vec![
            mundus_vfs::Mount::loose(authored.path()).unwrap(),
        ]));
        let policy = MainForestDistanceLod {
            category: "near-trees".into(),
            lod1_distance_m: 100.0,
            lod2_distance_m: 250.0,
        };
        let mut stream = stream.with_main_forest_distance_lod(Some(&policy)).unwrap();
        let bands = stream.forest_distance_bands(0).unwrap();
        assert!(stream.forest_distance_bands(1).is_none());
        for (nearest, expected) in [
            (100_f32.next_down(), 0),
            (100.0, 1),
            (250_f32.next_down(), 1),
            (250.0, 2),
        ] {
            let bounds = [Vec3::new(nearest, -2.0, -8.0), Vec3::new(500.0, 2.0, 8.0)];
            assert_eq!(bands.level(DVec3::ZERO, bounds), expected);
        }
        assert_eq!(
            bands.level(
                DVec3::ZERO,
                [Vec3::new(-1.0, 100.0, -1.0), Vec3::new(1.0, 105.0, 1.0)]
            ),
            1
        );
        // A slot represented only by eligible direct draws can request the
        // same optional middle mesh without enabling shared spatial LOD.
        stream.demand.get_mut(&0).unwrap().spatial = false;
        let middle = stream.main_detail_lod(0).unwrap();
        assert_eq!(middle.tier.level, 1);
        assert!(middle.ready.is_none());
        stream.request_main_detail(middle.tier, 1);
        assert!(stream.wants_main_detail(middle.tier));
        assert!(!stream.demand[&0].spatial);
    }

    #[test]
    fn forest_band_requests_middle_and_can_select_it_from_either_source() {
        let (stream, mut meshes, _, coarse, fine) = visible();
        let stream = stream.with_main_spatial_visual_projection(true);
        let spatial = stream.spatial_lods(0);
        let visual = stream.main_visual_lods(&spatial).unwrap();
        let (source, source_id) = spatial.choose(500).unwrap();
        let middle = stream.main_detail_lod(0);
        assert_eq!(source_id, fine);
        assert_eq!(
            stream.main_forest_choice(visual, &spatial, middle, source, 0, 17),
            (None, 0)
        );
        assert_eq!(
            stream.main_forest_choice(visual, &spatial, middle, source, 1, 17),
            (None, 102)
        );
        assert_eq!(
            stream.main_forest_choice(visual, &spatial, middle, source, 2, 17),
            (Some(coarse), 0)
        );
        let ready_middle = meshes.add(Mesh::from(Cuboid::default()));
        let middle = middle.map(|lod| MainDetailLod {
            ready: Some(ready_middle.id()),
            ..lod
        });
        assert_eq!(
            stream.main_forest_choice(visual, &spatial, middle, source, 1, 17),
            (Some(ready_middle.id()), 102)
        );
        let (source, source_id) = spatial.choose(3).unwrap();
        assert_eq!(source_id, coarse);
        assert_eq!(
            stream.main_forest_choice(visual, &spatial, middle, source, 1, 17),
            (Some(ready_middle.id()), 102)
        );
    }

    #[test]
    fn color_targets_stay_constant_when_the_radial_shadow_floor_changes_the_shared_mesh() {
        let (stream, _, _, coarse, fine) = visible();
        let stream = stream.with_main_spatial_visual_projection(true);
        let spatial = stream.spatial_lods(0);
        let visual = stream.main_visual_lods(&spatial).unwrap();
        let volume = crate::texture::TextureView::main(Transform::IDENTITY, UVec2::new(900, 600))
            .culling_volume()
            .unwrap();
        let bounds = [Vec3::splat(-1.), Vec3::splat(1.)];
        let bands = ForestDistanceBands {
            lod1_distance: 100.0,
            lod2_distance: 250.0,
        };
        let level = bands.level(DVec3::ZERO, bounds);
        assert_eq!(level, 0);
        let visible_pixels = 3;
        let without = spatial.choose(visible_pixels).unwrap();
        let with = spatial
            .choose(volume.with_shadow_draw_floor(bounds, 3., visible_pixels))
            .unwrap();
        assert_eq!((without.1, with.1), (coarse, fine));
        for (source, id) in [without, with] {
            let (near, _) = stream.main_forest_choice(visual, &spatial, None, source, level, 17);
            assert_eq!(near.unwrap_or(id), fine);
            let (color, _) =
                stream.main_visual_choice(visual, &spatial, None, source, visible_pixels, 17);
            assert_eq!(color.unwrap_or(id), coarse);
            let (pending_middle, demand) = stream.main_forest_choice(
                visual,
                &spatial,
                stream.main_detail_lod(0),
                source,
                1,
                17,
            );
            assert_eq!(demand, 102);
            assert_eq!(pending_middle.unwrap_or(id), fine);
        }
    }

    #[test]
    fn near_main_color_borrows_a_ready_finer_standby_without_promoting_the_shared_mesh() {
        let (stream, _, _, coarse, fine) = visible();
        let mut stream = stream.with_main_spatial_visual_projection(true);
        let tier = Tier { slot: 0, level: 0 };
        let loaded = stream.live.remove(&tier).unwrap();
        stream.insert_retained(loaded);
        let spatial = stream.spatial_lods(0);
        let (source, id) = spatial.choose(u32::MAX).unwrap();
        assert_eq!(id, coarse);
        let visual = stream.main_visual_lods(&spatial).unwrap();
        assert_eq!(
            stream
                .main_forest_choice(visual, &spatial, None, source, 0, 1)
                .0,
            Some(fine)
        );
        assert_eq!(stream.selected(0).unwrap().1.id(), coarse);
        stream.taint_authored_mesh(fine);
        assert!(stream.main_visual_lods(&spatial).is_none());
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
        let job = stream.only_job_mut().unwrap();
        assert!(job.allocation.tier == tier && job.allocation.owner == Owner::MainDetail);
        job.stage = Stage::Uploading {
            mesh,
            skin: None,
            state: UploadState::Ready,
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
        assert_eq!(stream.retired.last().map(|&(_, mesh, _)| mesh), Some(id));
    }

    #[test]
    fn shadow_upload_and_main_middle_use_one_allocation() {
        let (mut stream, mut meshes, tier, coarse, fine) = visible();
        stream.shadow.wanted.insert(0, 1);
        let bytes = stream.mesh_range(tier).bytes;
        stream.request_main_detail(tier, 102);
        let mesh = meshes.add(Mesh::from(Cuboid::default()));
        let id = mesh.id();
        let generation = stream.generation + 1;
        stream.generation = generation;
        stream.jobs.insert(
            tier,
            Job {
                admission_priority: ManagedMeshPriority::Ordinary,
                allocation: Reservation {
                    tier,
                    generation,
                    bytes,
                    origin: Owner::Shadow,
                    owner: Owner::Shadow,
                    authored_bytes_current: true,
                },
                wanted: 1,
                stale: false,
                discard_for_backing: false,
                host_retained_bytes: 0,
                stage: Stage::Uploading {
                    mesh,
                    skin: None,
                    state: UploadState::Ready,
                },
            },
        );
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
