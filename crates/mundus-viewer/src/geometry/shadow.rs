//! Low-priority geometry for the main exterior's last directional cascade.
//! No shadow-owned handle is visible to camera or portal LOD selection.
use super::*;
use crate::{
    Pilot,
    config::StaticShadowLod,
    render::{Surface, shadow_lod::within_error},
};
use bevy::{
    light::CascadeShadowConfig,
    light::Cascades,
    render::{occlusion_culling::OcclusionCulling, view::NoIndirectDrawing},
};
use mundus_world::{BaseAlpha, BaseGeometry, Bounds, shadow_geometry::ShadowLayout};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::atomic::{AtomicBool, Ordering},
};

/// Revocable bounds authority for one rigid tier inserted from validated cooked bytes.
#[derive(Clone)]
pub(crate) struct CookedMeshBounds(Arc<CookedMeshBoundsGeneration>);

struct CookedMeshBoundsGeneration {
    tier: Tier,
    bounds: Bounds,
    current: AtomicBool,
}

impl CookedMeshBounds {
    pub(crate) fn is_current(&self) -> bool {
        self.0.current.load(Ordering::Acquire)
    }

    pub(crate) fn bounds(&self) -> Option<Bounds> {
        self.is_current().then_some(self.0.bounds)
    }

    pub(crate) fn same_asset(&self, other: &Self) -> bool {
        self.0.tier.slot == other.0.tier.slot
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Visible,
    Shadow,
    MainDetail,
    Forest,
}
impl Owner {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Shadow => "shadow",
            Self::MainDetail => "main_detail",
            Self::Forest => "forest",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ShadowView {
    room: Entity,
    camera: Entity,
    sun: Entity,
}

pub(super) struct ShadowAllocation {
    pub(super) loaded: Loaded,
    view: Option<ShadowView>,
}

const SHADOW_RECLAIM_PER_UPDATE: usize = 16;

#[derive(Default)]
pub(super) struct Prefetch {
    pub(super) paired_tier: Option<Tier>,
    paired_c2: BTreeSet<Tier>,
    paired_c2_category: BTreeSet<usize>,
    paired_c3: BTreeSet<usize>,
    paired_mirror_c3: BTreeSet<usize>,
    pub(super) paired_indices: HashMap<AssetId<Mesh>, PairedIndexSource>,
    // Only confirmed, charged CPU payloads. Generation order visits older sources first.
    pub(super) paired_host_leases: BTreeMap<u64, (AssetId<Mesh>, crate::memory::Lease)>,
    retiring_paired_host: VecDeque<(Arc<[u32]>, crate::memory::Lease)>,
    error_texels: f32,
    slots: Vec<usize>,
    retain_ready: bool,
    view: Option<ShadowView>,
    pub(super) wanted: BTreeMap<usize, usize>,
    pub(super) loaded: BTreeMap<usize, ShadowAllocation>,
    pub(super) idle: BTreeSet<usize>,
    pub(super) dirty: BTreeSet<usize>,
    pub(super) loaded_bytes: u64,
    pub(super) failed: BTreeMap<usize, usize>,
    pub(super) admit: bool,
    materials: HashMap<usize, Vec<TierShadowMaterial>>,
    categories: Option<mundus_world::LodCategories>,
    far_vegetation: BTreeSet<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TierShadowMaterial {
    Opaque,
    Mask(usize),
    Unsupported,
}

impl TierShadowMaterial {
    pub(crate) fn compatible(self, target: Self) -> bool {
        self != Self::Unsupported && self == target
    }
}

impl MeshStream {
    pub(crate) fn install_shadow_materials(&mut self) {
        match mundus_world::LodCategories::read(&self.index, |key| self.vfs.read(key)) {
            Ok(categories) => self.shadow.categories = categories,
            Err(error) => warn!(%error, "forests were unavailable for compact C3 casters"),
        }
        self.update_shadow_materials();
    }

    pub(super) fn update_shadow_materials(&mut self) {
        self.shadow.far_vegetation =
            self.shadow
                .categories
                .as_ref()
                .map_or_else(BTreeSet::new, |categories| {
                    mundus_world::shadow_geometry::far_vegetation_slots(&self.index, categories)
                });
        self.shadow.materials.clear();
        let slot_of = |base: &mundus_world::BaseObject| match &base.geometry {
            BaseGeometry::Mesh { mesh } => self.slots.get(mesh).copied(),
            BaseGeometry::Primitive { .. } | BaseGeometry::MeshParts { .. } => None,
        };
        let parts = || (0..self.index.bases().len()).flat_map(|slot| self.index.draw_parts(slot));
        let changed: BTreeSet<_> = parts()
            .filter(|base| !base.lod_materials.is_empty())
            .filter_map(slot_of)
            .collect();
        let mut masks = HashMap::new();
        for base in parts() {
            let Some(slot) = slot_of(base).filter(|slot| changed.contains(slot)) else {
                continue;
            };
            let materials = (0..self.index.meshes()[slot].lods.len()).map(|level| {
                let material = base.material_at(level);
                match (material.alpha, material.base_color_texture) {
                    (BaseAlpha::Opaque {}, _) => TierShadowMaterial::Opaque,
                    (BaseAlpha::Mask { cutoff }, Some(texture)) => {
                        let next = masks.len();
                        TierShadowMaterial::Mask(
                            *masks.entry((cutoff.to_bits(), texture)).or_insert(next),
                        )
                    }
                    _ => TierShadowMaterial::Unsupported,
                }
            });
            match self.shadow.materials.entry(slot) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(materials.collect());
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    for (shared, alias) in entry.get_mut().iter_mut().zip(materials) {
                        if *shared != alias {
                            *shared = TierShadowMaterial::Unsupported;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn shadow_materials(&self, mesh: &str) -> &[TierShadowMaterial] {
        self.slots
            .get(mesh)
            .and_then(|slot| self.shadow.materials.get(slot))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn shadow_material(&self, mesh: AssetId<Mesh>) -> Option<TierShadowMaterial> {
        let (asset, level) = self.caster_asset(mesh)?;
        self.shadow_materials(&asset.id).get(level).copied()
    }

    pub(super) fn has_far_vegetation_caster(&self, slot: usize) -> bool {
        self.shadow.far_vegetation.contains(&slot)
    }
}

pub(crate) fn enable_cooked_bounds(app: &mut App) {
    app.world_mut()
        .resource_mut::<MeshStream>()
        .cooked_bounds
        .get_or_insert_with(HashMap::new);
}

pub(crate) fn install(app: &mut App, policy: &StaticShadowLod) {
    if policy.prepares_paired_masks() {
        let mut meshes = app.world_mut().resource_mut::<MeshStream>();
        let tier = |id: &str, level: usize| {
            let slot = *meshes.slots.get(id)?;
            let asset = &meshes.index.meshes()[slot];
            (asset.skin.is_none() && level < asset.lods.len()).then_some(Tier { slot, level })
        };
        let paired_tier = policy
            .paired_mask_indices
            .as_ref()
            .and_then(|card| tier(&card.mesh_id, card.level));
        let paired_c2 = policy
            .paired_mask_c2_mesh_ids
            .iter()
            .filter_map(|id| tier(id, 0))
            .collect();
        let paired_c3 = policy
            .paired_mask_c3_mesh_ids
            .iter()
            .filter_map(|id| tier(id, 0).map(|tier| tier.slot))
            .collect();
        let paired_c2_category = if policy.paired_mask_c2_category {
            let selected = policy
                .mesh_ids
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>();
            (0..meshes.index.bases().len())
                .flat_map(|slot| meshes.index.draw_parts(slot))
                .filter_map(|base| {
                    let (id, layout) = ShadowLayout::for_base(base).ok()?;
                    (layout == ShadowLayout::PositionUv && selected.contains(id))
                        .then(|| tier(id, 0).map(|tier| tier.slot))
                        .flatten()
                })
                .collect()
        } else {
            BTreeSet::new()
        };
        let paired_mirror_c3 = policy
            .paired_mask_mirror_c3_mesh_ids
            .iter()
            .filter_map(|id| tier(id, 0).map(|tier| tier.slot))
            .collect();
        meshes.shadow.paired_tier = paired_tier;
        meshes.shadow.paired_c2 = paired_c2;
        meshes.shadow.paired_c2_category = paired_c2_category;
        meshes.shadow.paired_c3 = paired_c3;
        meshes.shadow.paired_mirror_c3 = paired_mirror_c3;
    }
    if policy.prepares_paired_masks()
        || app.world().resource::<MeshStream>().cooked_bounds.is_some()
    {
        install_source_invalidation(app);
    }
    if !policy.prefetch {
        return;
    }
    let mut meshes = app.world_mut().resource_mut::<MeshStream>();
    meshes.shadow.slots = policy
        .mesh_ids
        .iter()
        .filter_map(|id| meshes.slots.get(id).copied())
        .filter(|&s| meshes.index.meshes()[s].skin.is_none())
        .collect();
    meshes.shadow.retain_ready = policy.retain_ready_tiers;
    if meshes.shadow.slots.is_empty() {
        return;
    }
    meshes.shadow.error_texels = policy.error_texels(3);
    app.add_systems(
        Update,
        update_view
            .after(crate::stream::update_placement_demand)
            .before(super::update),
    );
}

#[derive(Resource, Default)]
struct ShadowSourceInvalidation;

pub(crate) fn install_source_invalidation(app: &mut App) {
    if app.world().contains_resource::<ShadowSourceInvalidation>() {
        return;
    }
    app.init_resource::<ShadowSourceInvalidation>().add_systems(
        PostUpdate,
        invalidate_modified_shadow_mesh.after(bevy::asset::AssetEventSystems),
    );
}

fn invalidate_modified_shadow_mesh(
    mut events: MessageReader<AssetEvent<Mesh>>,
    mut meshes: ResMut<MeshStream>,
) {
    for event in events.read() {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = *event {
            meshes.revoke_paired_indices(id);
            meshes.revoke_cooked_bounds(id);
        }
    }
}

impl Prefetch {
    pub(super) fn has_caster_lod(&self, slot: usize) -> bool {
        self.slots.contains(&slot)
    }
}

impl MeshStream {
    pub(super) fn revoke_paired_indices(&mut self, id: AssetId<Mesh>) {
        let Some(source) = self.shadow.paired_indices.remove(&id) else {
            return;
        };
        let Some((_, lease)) = self
            .shadow
            .paired_host_leases
            .remove(&source.certificate.generation)
        else {
            return;
        };
        let indices = source.indices.expect("paired host lease owns a payload");
        self.retire_paired_host_payload(indices, lease);
    }

    fn retire_paired_host_payload(
        &mut self,
        mut indices: Arc<[u32]>,
        mut lease: crate::memory::Lease,
    ) {
        // Exclusive Arc access also rules out a Weak owner retaining the allocation.
        if Arc::get_mut(&mut indices).is_some() {
            drop(indices);
            drop(lease);
        } else {
            lease.retire();
            self.shadow.retiring_paired_host.push_back((indices, lease));
        }
    }

    pub(super) fn reclaim_paired_host(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        if !self.shadow.retiring_paired_host.is_empty() {
            let _ = budget.run(|| {
                let (mut indices, lease) = self.shadow.retiring_paired_host.pop_front()?;
                if Arc::get_mut(&mut indices).is_some() {
                    drop(indices);
                    drop(lease);
                } else {
                    self.shadow.retiring_paired_host.push_back((indices, lease));
                }
                Some(())
            });
        }
        if self.shadow.paired_host_leases.is_empty()
            || self
                .memory
                .as_ref()
                .is_none_or(|account| account.host_reclaim_pressure() == 0)
        {
            return;
        }
        let _ = budget.run(|| {
            let (_, (id, lease)) = self.shadow.paired_host_leases.pop_first()?;
            let source = self
                .shadow
                .paired_indices
                .get_mut(&id)
                .or_else(|| self.standby.paired_source_mut(id))
                .expect("charged paired source");
            // Stop creating upload borrows while the current render owner drains.
            let indices = source
                .indices
                .take()
                .expect("paired host lease owns a payload");
            self.retire_paired_host_payload(indices, lease);
            Some(())
        });
    }

    pub(super) fn add_decoded_mesh(
        &mut self,
        meshes: &mut Assets<Mesh>,
        tier: Tier,
        mesh: Mesh,
    ) -> Handle<Mesh> {
        let handle = meshes.add(mesh);
        let asset = &self.index.meshes()[tier.slot];
        if let Some(receipts) = self.cooked_bounds.as_mut()
            && asset.skin.is_none()
        {
            let old = receipts.insert(
                handle.id(),
                CookedMeshBounds(Arc::new(CookedMeshBoundsGeneration {
                    tier,
                    bounds: asset.bounds,
                    current: AtomicBool::new(true),
                })),
            );
            debug_assert!(
                old.is_none(),
                "validated decode allocates a new mesh handle"
            );
            if let Some(old) = old {
                old.0.current.store(false, Ordering::Release);
            }
        }
        handle
    }

    pub(super) fn revoke_cooked_bounds(&mut self, id: AssetId<Mesh>) {
        self.revoke_compact_shadow_source(id);
        if let Some(receipt) = self
            .cooked_bounds
            .as_mut()
            .and_then(|receipts| receipts.remove(&id))
        {
            receipt.0.current.store(false, Ordering::Release);
        }
    }

    /// Resolve one currently decoded rigid tier against the selected placement's mesh resource.
    pub(crate) fn cooked_packed_tier(
        &self,
        pages: &mundus_world::PlacementPages,
        id: AssetId<Mesh>,
        slot: usize,
    ) -> Option<(usize, CookedMeshBounds)> {
        let (vfs, index) = pages.source();
        if self.standby.contains_mesh(id)
            || !Arc::ptr_eq(index, &self.index)
            || !self.vfs.is_packed_snapshot()
            || !vfs.is_packed_snapshot()
        {
            return None;
        }
        let receipt = self.cooked_bounds.as_ref()?.get(&id)?;
        if !receipt.is_current() || receipt.0.tier.slot != slot {
            return None;
        }
        let key = &index.meshes().get(slot)?.key;
        let source = vfs.resource_fingerprint(key, 0).ok()?.fingerprint;
        (self.vfs.resource_fingerprint(key, 0).ok()?.fingerprint == source)
            .then(|| (receipt.0.tier.level, receipt.clone()))
    }

    pub(crate) fn cooked_shadow_bounds(
        &self,
    ) -> impl Iterator<Item = (AssetId<Mesh>, CookedMeshBounds)> + '_ {
        self.shadow_capture_tiers()
            .filter_map(|(id, slot, level, _)| {
                let receipt = self.cooked_bounds.as_ref()?.get(&id)?;
                (receipt.0.tier == Tier { slot, level } && receipt.is_current())
                    .then(|| (id, receipt.clone()))
            })
    }

    pub(crate) fn paired_shadow_source(&self) -> Option<AssetId<Mesh>> {
        self.paired_source_for(self.shadow.paired_tier?)
    }

    pub(crate) fn paired_c2_shadow_sources(&self) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
        self.shadow
            .paired_c2
            .iter()
            .filter_map(|&tier| self.paired_source_for(tier))
    }

    /// Confirmed authored handles potentially used by a physical C2 draw.
    /// The render side still selects the effective mesh of its current stock bin.
    pub(crate) fn visit_paired_c2_category_sources(
        &self,
        mut visit: impl FnMut(AssetId<Mesh>, usize, bool),
    ) {
        let mut levels = Vec::new();
        for &slot in &self.shadow.paired_c2_category {
            if !self.demand.contains_key(&slot) {
                continue;
            }
            let _ = self.resident_shadow_levels(&self.index.meshes()[slot].id, &mut levels);
            for &(level, id, _) in &levels {
                visit(id, level, self.shadow.paired_indices.contains_key(&id));
            }
        }
    }

    pub(crate) fn paired_c3_shadow_sources(&self) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
        self.paired_shadow_tiers(&self.shadow.paired_c3)
    }

    pub(crate) fn paired_mirror_c3_shadow_sources(
        &self,
    ) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
        self.paired_shadow_tiers(&self.shadow.paired_mirror_c3)
    }

    fn paired_shadow_tiers<'a>(
        &'a self,
        slots: &'a BTreeSet<usize>,
    ) -> impl Iterator<Item = AssetId<Mesh>> + 'a {
        slots
            .iter()
            .filter_map(|&slot| self.rigid_shadow_levels(&self.index.meshes()[slot].id))
            .flatten()
            .flatten()
            .filter_map(|(id, _)| self.shadow.paired_indices.contains_key(&id).then_some(id))
    }

    /// Current certificates also cover idle allocations. Draw eligibility is
    /// determined separately from the lifetime of any cached index buffer.
    pub(crate) fn paired_index_sources(
        &self,
    ) -> impl Iterator<Item = (AssetId<Mesh>, &PairedIndexSource)> + '_ {
        self.shadow
            .paired_indices
            .iter()
            .map(|(&id, source)| (id, source))
    }

    /// Shared alternate-index ceiling for the direct view scopes. Each payload
    /// is half its distinct source index allocation in the stock geometry budget.
    pub(crate) fn paired_gpu_bytes(&self) -> u64 {
        self.gpu_limit() / 2
    }

    fn paired_source_for(&self, tier: Tier) -> Option<AssetId<Mesh>> {
        let loaded = self.confirmed(tier).or_else(|| {
            self.shadow
                .confirmed(tier.slot)
                .filter(|loaded| loaded.allocation.tier == tier)
        })?;
        let id = loaded.mesh.id();
        let certificate = self.shadow.paired_indices.get(&id)?.certificate;
        if certificate.generation != loaded.allocation.generation
            || !loaded.allocation.authored_bytes_current
        {
            return None;
        }
        self.rigid_shadow_levels(&self.index.meshes()[tier.slot].id)?
            .into_iter()
            .flatten()
            .any(|(handle, _)| handle == id)
            .then_some(id)
    }
}

type DirectView = (With<NoIndirectDrawing>, Without<OcclusionCulling>);

fn update_view(
    mut meshes: ResMut<MeshStream>,
    stream: Res<Stream>,
    demand: Res<PlacementDemand>,
    surface: Res<Surface>,
    pilot: Res<Pilot>,
    cameras: Query<&Camera, DirectView>,
    lights: Query<(&DirectionalLight, &CascadeShadowConfig, &Cascades)>,
) {
    let main = surface.main_camera;
    let sun = stream.exterior_sun(&pilot.space);
    let mut texel = sun.and_then(|sun| {
        let (light, config, cascades) = lights.get(sun).ok()?;
        // Cascades are from the last completed PostUpdate; Bevy retains old
        // entries when a light is disabled. The render path checks again using
        // this frame's extracted cascade before performing any replacement.
        if !light.shadow_maps_enabled
            || config.bounds.len() <= 3
            || !cameras.get(main).ok()?.is_active
        {
            return None;
        }
        Some(cascades.cascades.get(&main)?.get(3)?.texel_size)
    });
    let meshes = &mut *meshes;
    if meshes.shadow.retain_ready {
        let owner = texel.and_then(|size| {
            (size.is_finite() && size > 0.).then_some(ShadowView {
                room: stream.ready_shadow_room(&pilot.space, main)?,
                camera: main,
                sun: sun?,
            })
        });
        meshes.set_shadow_view(owner);
        if owner.is_none() {
            texel = None;
        }
    }
    let s = &mut meshes.shadow;
    s.admit = texel.is_some()
        && stream.loading().is_none()
        && stream.motion_ready(&pilot.space)
        && surface
            .terrain_eye
            .as_ref()
            .is_none_or(|(space, _)| stream.ready(space));
    for i in 0..s.slots.len() {
        let slot = s.slots[i];
        let main_pixels = demand.meshes.get(&slot).and_then(|d| d.main_room());
        let main_draw = texel.is_some()
            && main_pixels.is_some_and(|p| p > 0 || s.retain_ready)
            && stream.has_static_mesh_draw(&pilot.space, slot);
        let target = texel.and_then(|texel| {
            let pixels = main_pixels?;
            if pixels == 0 || !main_draw {
                return None;
            }
            let asset = &meshes.index.meshes()[slot];
            let source = projected_level(asset, pixels);
            let coarsest = asset.lods.len() - 1;
            let target = (source + 1..=coarsest).rev().find(|&level| {
                within_error(
                    asset.lods[source].error,
                    asset.lods[level].error,
                    texel,
                    s.error_texels,
                )
            });
            target.filter(|&t| t != coarsest)
        });
        s.set_target(slot, target, main_draw);
    }
    s.failed
        .retain(|slot, level| s.wanted.get(slot) == Some(level));
}

impl Prefetch {
    /// Existing explicit diagnostics include the proof in their original grant.
    pub(super) fn certifies_pair(&self, tier: Tier) -> bool {
        self.paired_tier == Some(tier)
            || self.paired_c2.contains(&tier)
            || self.paired_c3.contains(&tier.slot)
            || self.paired_mirror_c3.contains(&tier.slot)
    }

    pub(super) fn offers_optional_c2_pair(&self, tier: Tier) -> bool {
        self.paired_c2_category.contains(&tier.slot) && !self.certifies_pair(tier)
    }

    fn set_target(&mut self, slot: usize, target: Option<usize>, main_draw: bool) {
        let previous = if let Some(level) = target {
            self.wanted.insert(slot, level)
        } else {
            self.wanted.remove(&slot)
        };
        if let Some(allocation) = self.loaded.get(&slot) {
            let keep_ready =
                self.retain_ready && target.is_none() && main_draw && allocation.view == self.view;
            let changed = if keep_ready {
                self.idle.insert(slot)
            } else {
                self.idle.remove(&slot)
            };
            if previous != target || changed {
                self.dirty.insert(slot);
            }
        }
    }

    pub(super) fn confirmed(&self, slot: usize) -> Option<&Loaded> {
        let entry = self.loaded.get(&slot)?;
        (!self.retain_ready || (self.view.is_some() && self.view == entry.view))
            .then_some(&entry.loaded)
    }
}

impl MeshStream {
    fn set_shadow_view(&mut self, owner: Option<ShadowView>) {
        if self.shadow.view != owner {
            self.shadow.view = owner;
            self.shadow.idle.clear();
            self.shadow.dirty.extend(self.shadow.loaded.keys().copied());
            self.binding_changes
                .extend(self.shadow.loaded.keys().copied());
            self.shadow.failed.clear();
            for job in self
                .jobs
                .values_mut()
                .filter(|job| job.allocation.owner == Owner::Shadow)
            {
                job.stale = true;
            }
        }
    }

    pub(super) fn reject_shadow_upload(&mut self, job: super::Job) {
        let r = job.allocation;
        let Stage::Uploading { mesh, skin, .. } = job.stage else {
            unreachable!("observed GPU mesh")
        };
        let id = mesh.id();
        warn!(
            "optional shadow LOD {} of {} failed GPU validation",
            r.tier.level,
            self.index.meshes()[r.tier.slot].id
        );
        self.shadow.failed.insert(r.tier.slot, r.tier.level);
        self.note("shadow_error", r.tier, Some(r), Some(id), 0, None);
        self.retire(
            Loaded {
                allocation: r,
                mesh,
                skin,
            },
            "shadow_retire",
        );
    }

    pub(super) fn shadow_reserved(&self) -> u64 {
        self.shadow.loaded_bytes
            + self
                .jobs
                .values()
                .map(|j| j.allocation)
                .chain(self.retired.iter().map(|(r, ..)| *r))
                .filter(|r| r.owner == Owner::Shadow)
                .map(|r| r.bytes)
                .sum::<u64>()
    }

    pub(super) fn demote_or_preserve(&mut self, loaded: Loaded, event: &str) {
        let tier = loaded.allocation.tier;
        if self.shadow.wanted.get(&tier.slot) == Some(&tier.level)
            && !self.shadow.loaded.contains_key(&tier.slot)
            && loaded.allocation.authored_bytes_current
        {
            self.note_stock_residency_change(tier);
            self.publish_shadow(loaded, "shadow_demote");
        } else {
            self.preserve_standby(loaded, event);
        }
    }

    pub(super) fn publish_shadow(&mut self, mut loaded: Loaded, event: &str) {
        loaded.allocation.owner = Owner::Shadow;
        let (r, id) = (loaded.allocation, loaded.mesh.id());
        let previous = self.shadow.loaded.insert(
            r.tier.slot,
            ShadowAllocation {
                loaded,
                view: self.shadow.view,
            },
        );
        debug_assert!(previous.is_none());
        self.binding_changes.insert(r.tier.slot);
        self.shadow.dirty.insert(r.tier.slot);
        self.shadow.loaded_bytes += r.bytes;
        self.note(event, r.tier, Some(r), Some(id), 0, None);
    }

    pub(super) fn promote_shadow(&mut self, slot: usize) {
        let mut next = self.take_shadow(slot);
        next.allocation.owner = Owner::Visible;
        // The ownership event is written after insertion so total reservation
        // includes this same physical buffer throughout the exchange.
        self.publish_confirmed(next, Some("shadow_promote"));
        self.held.remove(&slot);
    }

    pub(super) fn reconcile_shadow(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        let mut promote = Vec::new();
        let mut retire = Vec::new();
        for slot in std::mem::take(&mut self.shadow.dirty) {
            let entry = &self.shadow.loaded[&slot];
            let level = entry.loaded.allocation.tier.level;
            if self.demand.get(&slot).is_some_and(|d| d.level() == level) {
                promote.push(slot);
            } else if self.shadow.confirmed(slot).is_none()
                || (!self.shadow.idle.contains(&slot)
                    && self.shadow.wanted.get(&slot) != Some(&level))
            {
                retire.push(slot);
            }
        }
        for slot in promote {
            if !self.transfer_ready(slot, Self::promote_shadow, budget) {
                self.shadow.dirty.insert(slot);
            }
        }
        for slot in retire {
            let r = self.shadow.loaded[&slot].loaded.allocation;
            if r.authored_bytes_current && self.wants_main_detail(r.tier) {
                if !self.transfer_ready(slot, Self::retain_shadow_for_main_detail, budget) {
                    self.shadow.dirty.insert(slot);
                }
            } else {
                let loaded = self.take_shadow(slot);
                self.preserve_standby(loaded, "shadow_retire");
            }
        }
    }

    fn retain_shadow_for_main_detail(&mut self, slot: usize) {
        let loaded = self.take_shadow(slot);
        self.publish_main_detail(loaded, "shadow_share_main_detail");
    }

    fn take_shadow(&mut self, slot: usize) -> Loaded {
        self.binding_changes.insert(slot);
        self.shadow.idle.remove(&slot);
        self.shadow.dirty.remove(&slot);
        let loaded = self
            .shadow
            .loaded
            .remove(&slot)
            .expect("confirmed shadow allocation")
            .loaded;
        self.shadow.loaded_bytes -= loaded.allocation.bytes;
        loaded
    }

    fn retire_shadow(&mut self, slot: usize) -> u64 {
        let loaded = self.take_shadow(slot);
        let bytes = loaded.allocation.bytes;
        self.retire(loaded, "shadow_retire");
        bytes
    }

    pub(super) fn release_shadow_bytes(&mut self, mut bytes: u64) {
        for _ in 0..SHADOW_RECLAIM_PER_UPDATE {
            if bytes == 0 {
                break;
            }
            let Some(slot) = self
                .shadow
                .idle
                .last()
                .copied()
                .or_else(|| self.shadow.loaded.last_key_value().map(|(&slot, _)| slot))
            else {
                break;
            };
            bytes = bytes.saturating_sub(self.retire_shadow(slot));
        }
    }

    pub(super) fn schedule_shadow_with_budget(
        &mut self,
        free: u64,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        if !self.shadow.admit || self.shadow.wanted.is_empty() {
            return;
        }
        let can_start = self.can_start_mesh(super::ManagedMeshPriority::Ordinary);
        for (&slot, &level) in &self.shadow.wanted {
            let tier = Tier { slot, level };
            // A shadow tier can replace an already published caster while
            // independent color requests continue using their coverage tiers.
            if self.confirmed(tier).is_some()
                || self.active(slot).is_none()
                || self.jobs.contains_key(&tier)
                || self.jobs.values().any(|job| {
                    job.allocation.tier.slot == slot && job.allocation.owner == Owner::Shadow
                })
                || self.demand.get(&slot).is_none_or(|d| d.main.is_none())
                || self.shadow.loaded.contains_key(&slot)
                || self.shadow.failed.get(&slot) == Some(&level)
            {
                continue;
            }
            let range = self.mesh_range(tier);
            let bytes = range.bytes;
            if self.standby.contains(tier) {
                let done = budget.run(|| {
                    let loaded = self.take_standby(tier)?;
                    self.publish_shadow(loaded, "shadow_reuse_standby");
                    Some(())
                });
                self.ready_deferred |= done.is_none();
                return;
            }
            if !can_start || range.read_bound > self.budgets.read_bytes || !self.device_fits(tier) {
                continue;
            }
            if let Some(account) = &self.memory
                && self
                    .staging_cost(tier, &range, self.shadow.certifies_pair(tier))
                    .and_then(|cost| cost.host_peak_bytes())
                    .is_none_or(|peak| peak > account.host_headroom(bytes, false))
            {
                continue;
            }
            if bytes <= free {
                self.start(tier, level, Owner::Shadow, range);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::tasks::{IoTaskPool, TaskPool};

    fn view() -> ShadowView {
        let mut world = World::new();
        ShadowView {
            room: world.spawn_empty().id(),
            camera: world.spawn_empty().id(),
            sun: world.spawn_empty().id(),
        }
    }

    fn pair(generation: u64) -> PairedIndexSource {
        let indices = Arc::<[u32]>::from([0, 1, 2]);
        PairedIndexSource {
            certificate: PairedIndexCertificate {
                generation,
                count: 3,
                digest: *super::paired_cards::index_digest(&indices).as_bytes(),
            },
            indices: Some(indices),
        }
    }

    #[test]
    fn paired_shadow_source_rejects_retired_modified_or_removed_mesh_ids() {
        let (mut stream, _assets) = warm(1);
        let tier = Tier { slot: 0, level: 3 };
        let id = stream.confirmed_handle(tier).id();
        let generation = stream.confirmed(tier).unwrap().allocation.generation;
        stream.shadow.paired_tier = Some(tier);
        stream.shadow.paired_indices.insert(id, pair(generation));
        assert_eq!(stream.paired_shadow_source(), Some(id));
        let source = stream.shadow.paired_indices.get_mut(&id).unwrap();
        let certificate = source.certificate;
        drop(source.indices.take());
        assert_eq!(stream.paired_shadow_source(), Some(id));
        assert_eq!(stream.shadow.paired_indices[&id].certificate, certificate);
        stream
            .shadow
            .paired_indices
            .insert(id, pair(generation + 1));
        assert!(stream.paired_shadow_source().is_none());
        stream.shadow.paired_indices.remove(&id);
        stream
            .shadow
            .paired_indices
            .insert(AssetId::default(), pair(generation));
        assert!(stream.paired_shadow_source().is_none());
        let mut app = App::new();
        app.insert_resource(stream)
            .add_message::<AssetEvent<Mesh>>()
            .add_systems(Update, invalidate_modified_shadow_mesh);
        for event in [AssetEvent::Modified { id }, AssetEvent::Removed { id }] {
            app.world_mut()
                .resource_mut::<MeshStream>()
                .shadow
                .paired_indices
                .insert(id, pair(generation));
            app.world_mut().write_message(event);
            app.update();
            assert!(
                app.world()
                    .resource::<MeshStream>()
                    .paired_shadow_source()
                    .is_none()
            );
        }
    }

    #[test]
    fn paired_host_trim_waits_for_exclusive_ownership_and_keeps_the_certified_mesh() {
        let (mut stream, _assets) = warm(1);
        let settings = crate::memory::Settings {
            host_limit_bytes: NonZeroU64::new(48),
            streaming_limit_bytes: NonZeroU64::new(1024),
            ..Default::default()
        };
        let (texture, mesh) = crate::memory::install(&mut App::new(), settings);
        stream = stream.with_memory(mesh.clone());
        let tier = Tier { slot: 0, level: 3 };
        let loaded = stream.confirmed(tier).unwrap();
        let (id, generation) = (loaded.mesh.id(), loaded.allocation.generation);
        let source = pair(generation);
        let certificate = source.certificate;
        let render = source.indices.as_ref().unwrap().clone();
        let weak = Arc::downgrade(&render);
        stream.shadow.paired_indices.insert(id, source);
        stream.shadow.paired_tier = Some(tier);

        let mut required = texture.reserve_staged(32, 20, 0).unwrap();
        assert!(required.confirm_upload(20, 8).is_none());
        let mut mesh_lease = mesh.reserve_staged(64, 24, 8).unwrap();
        let (upload, payload) = mesh_lease.confirm_upload_with_optional_host(12, 0, 12);
        stream
            .shadow
            .paired_host_leases
            .insert(generation, (id, payload.unwrap()));
        stream.memory_leases.insert(generation, mesh_lease);
        let host = mesh.host_headroom(0, false);
        let gpu = mesh.allowance();
        let reclaim = |stream: &mut MeshStream| {
            stream.reclaim_paired_host(&mut FrameBudget::new(Duration::MAX, Instant::now));
        };
        // Even with queue bytes in flight, the live payloads fit under the cap.
        reclaim(&mut stream);
        assert_eq!(mesh.host_headroom(0, false), host);
        assert!(stream.shadow.paired_indices[&id].indices.is_some());

        assert!(texture.can_request_coverage(4, 20));
        texture.set_staged_coverage_need(Some((4, 20)));
        assert_eq!(mesh.host_reclaim_pressure(), 4);
        reclaim(&mut stream);
        assert_eq!(mesh.host_headroom(0, false), host);
        assert!(stream.shadow.paired_indices[&id].indices.is_none());
        assert_eq!(mesh.host_reclaim_pressure(), 0);
        assert_eq!(stream.shadow.retiring_paired_host.len(), 1);
        drop(render);
        reclaim(&mut stream);
        assert_eq!(mesh.host_headroom(0, false), host);
        drop(weak);
        reclaim(&mut stream);
        assert_eq!(mesh.host_headroom(0, false), host + 12);
        assert_eq!(mesh.host_reclaim_pressure(), 0);
        assert!(stream.shadow.retiring_paired_host.is_empty());
        assert_eq!(stream.shadow.paired_indices[&id].certificate, certificate);
        assert_eq!(stream.paired_shadow_source(), Some(id));
        assert!(stream.memory_leases.contains_key(&generation));
        texture.set_staged_coverage_need(None);
        assert_eq!(mesh.allowance(), gpu);
        reclaim(&mut stream);
        assert_eq!(mesh.host_headroom(0, false), host + 12);
        drop(upload);
        assert_eq!(mesh.host_headroom(0, false), host + 20);
    }

    #[test]
    fn expanded_vertices_revoke_cooked_bounds_until_a_fresh_decode() {
        use bevy::asset::{AssetApp, AssetPlugin};

        let fixture = mundus_world::WorldIndex::from_bytes(include_bytes!(
            "../../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let asset = fixture
            .meshes
            .into_iter()
            .find(|mesh| mesh.id == "sculpture")
            .unwrap();
        let bytes =
            include_bytes!("../../../../data/portal-lab/world/portal-lab/meshes/sculpture.mesh");
        let decode = || {
            let range = asset.range(0).unwrap();
            let geometry = asset
                .decode_lod(0, &bytes[range.start as usize..range.end as usize])
                .unwrap();
            render_mesh(geometry).unwrap().mesh
        };
        let tier = Tier { slot: 0, level: 0 };
        let mut stream = super::super::tests::stream();
        super::super::tests::edit_mesh_headers(&mut stream, |meshes| meshes[0] = asset.clone());
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .insert_resource(stream)
            .add_systems(
                PostUpdate,
                invalidate_modified_shadow_mesh.after(bevy::asset::AssetEventSystems),
            );
        enable_cooked_bounds(&mut app);
        let publish = |app: &mut App, mesh: Mesh| {
            app.world_mut()
                .resource_scope(|world, mut stream: Mut<MeshStream>| {
                    let allocation = Reservation {
                        tier,
                        generation: 0,
                        bytes: stream.mesh_range(tier).bytes,
                        origin: Owner::Visible,
                        owner: Owner::Visible,
                        authored_bytes_current: true,
                    };
                    let mesh = stream.add_decoded_mesh(
                        &mut world.resource_mut::<Assets<Mesh>>(),
                        tier,
                        mesh,
                    );
                    let id = mesh.id();
                    stream.live.insert(
                        tier,
                        Loaded {
                            allocation,
                            mesh,
                            skin: None,
                        },
                    );
                    id
                })
        };
        let receipt = |app: &App, id| {
            app.world()
                .resource::<MeshStream>()
                .cooked_shadow_bounds()
                .find_map(|(handle, receipt)| (handle == id).then_some(receipt))
        };

        let id = publish(&mut app, decode());
        app.update();
        let saved = receipt(&app, id).expect("resident decoded bounds");
        assert_eq!(saved.bounds(), Some(asset.bounds));
        {
            let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
            let mut mesh = meshes.get_mut(id).unwrap();
            let old_indices = mesh.indices().unwrap().len();
            let VertexAttributeValues::Float32x3(values) =
                mesh.attribute(Mesh::ATTRIBUTE_POSITION).unwrap()
            else {
                panic!("cooked positions")
            };
            let mut positions = values.clone();
            positions[0][2] = asset.bounds.max[2] + 10.;
            mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
            assert_eq!(mesh.indices().unwrap().len(), old_indices);
        }
        app.update();
        assert!(
            saved.bounds().is_none(),
            "in-flight receipt must be revoked"
        );
        assert_eq!(
            app.world()
                .resource::<MeshStream>()
                .shadow_capture_tiers()
                .count(),
            1
        );
        assert!(
            receipt(&app, id).is_none(),
            "cold proof must reject modified resident tier"
        );

        // A later registration event for the same handle cannot mint authority.
        app.world_mut().write_message(AssetEvent::Added { id });
        app.update();
        assert!(receipt(&app, id).is_none());
        let fresh = publish(&mut app, decode());
        app.update();
        assert_ne!(fresh, id);
        assert_eq!(receipt(&app, fresh).unwrap().bounds(), Some(asset.bounds));
        assert!(saved.bounds().is_none());
    }

    #[test]
    fn paired_c2_publishes_three_resident_families_and_revokes_a_retired_source() {
        let (mut stream, _assets) = warm(3);
        let mut expected = BTreeSet::new();
        for slot in 0..3 {
            let name = format!("crown-{slot}");
            super::super::tests::edit_mesh_headers(&mut stream, |meshes| {
                meshes[slot].id = name.clone()
            });
            stream.slots.insert(name, slot);
            let tier = Tier { slot, level: 0 };
            let id = stream.confirmed_handle(tier).id();
            let generation = stream.confirmed(tier).unwrap().allocation.generation;
            expected.insert(id);
            stream.shadow.paired_c2.insert(tier);
            stream.shadow.paired_indices.insert(id, pair(generation));
        }
        let resident =
            |stream: &MeshStream| stream.paired_c2_shadow_sources().collect::<BTreeSet<_>>();
        assert_eq!(resident(&stream), expected);
        let old = stream.live.remove(&Tier { slot: 1, level: 0 }).unwrap();
        let id = old.mesh.id();
        expected.remove(&id);
        stream.retire(old, "evict");
        assert_eq!(resident(&stream), expected);
        assert!(!stream.shadow.paired_indices.contains_key(&id));
    }

    #[test]
    fn c2_category_offers_optional_pairs_for_each_current_resident_level() {
        let (mut stream, _assets) = warm(2);
        for slot in 0..2 {
            let name = format!("mask-{slot}");
            super::super::tests::edit_mesh_headers(&mut stream, |meshes| {
                meshes[slot].id = name.clone()
            });
            stream.slots.insert(name, slot);
        }
        stream.shadow.paired_c2_category.insert(0);
        let level0 = Tier { slot: 0, level: 0 };
        let last = Tier { slot: 0, level: 3 };
        let other = Tier { slot: 1, level: 0 };
        assert!(stream.shadow.offers_optional_c2_pair(level0));
        assert!(stream.shadow.offers_optional_c2_pair(last));
        assert!(!stream.shadow.offers_optional_c2_pair(other));
        assert!(
            !stream.shadow.certifies_pair(last),
            "ordinary admission has its original grant"
        );
        let (old, current) = (
            stream.confirmed_handle(level0).id(),
            stream.confirmed_handle(last).id(),
        );
        let generation = stream.confirmed(last).unwrap().allocation.generation;
        stream
            .shadow
            .paired_indices
            .insert(current, pair(generation));

        let offered = |stream: &MeshStream| {
            let mut levels = BTreeSet::new();
            stream.visit_paired_c2_category_sources(|id, level, certified| {
                levels.insert((id, level, certified));
            });
            levels
        };
        assert!(offered(&stream).contains(&(old, 0, false)));
        assert!(offered(&stream).contains(&(current, 3, true)));
        assert!(
            !offered(&stream)
                .iter()
                .any(|(id, _, _)| *id == stream.confirmed_handle(other).id())
        );
        assert!(stream.paired_c3_shadow_sources().next().is_none());
        stream.revoke_paired_indices(current);
        assert!(offered(&stream).contains(&(current, 3, false)));
        let coarsest = stream
            .live
            .get_mut(&last)
            .expect("coarse source remains live");
        coarsest.allocation.authored_bytes_current = false;
        assert!(
            offered(&stream).is_empty(),
            "overridden geometry stays on exact stock"
        );
    }

    #[test]
    fn paired_main_c3_certifies_resident_tiers_and_revokes_a_foreign_shadow_tier() {
        let (mut stream, _assets) = warm(1);
        stream.shadow.paired_c3.insert(0);
        let shadow = stream.shadow.confirmed(0).unwrap();
        let (shadow, generation) = (shadow.mesh.id(), shadow.allocation.generation);
        stream
            .shadow
            .paired_indices
            .insert(shadow, pair(generation));
        let resident =
            |stream: &MeshStream| stream.paired_c3_shadow_sources().collect::<BTreeSet<_>>();
        let mut expected = BTreeSet::from([shadow]);
        for level in [0, 3] {
            let tier = Tier { slot: 0, level };
            assert!(stream.shadow.certifies_pair(tier));
            let loaded = stream.confirmed(tier).unwrap();
            let (id, generation) = (loaded.mesh.id(), loaded.allocation.generation);
            expected.insert(id);
            stream.shadow.paired_indices.insert(id, pair(generation));
        }
        assert_eq!(resident(&stream), expected);
        assert!(stream.paired_c2_shadow_sources().next().is_none());
        let previous = stream.shadow.view.unwrap();
        stream.set_shadow_view(Some(ShadowView {
            room: previous.camera,
            ..previous
        }));
        expected.remove(&shadow);
        assert_eq!(resident(&stream), expected);
    }

    fn warm(slots: usize) -> (MeshStream, Assets<Mesh>) {
        let mut s = super::super::tests::stream();
        let mut assets = Assets::default();
        s.shadow.retain_ready = true;
        s.shadow.admit = true;
        s.set_shadow_view(Some(view()));
        let mut asset = s.index.meshes[0].clone();
        asset.lods.insert(
            2,
            mundus_world::MeshLod {
                vertices: 6,
                indices: 9,
                error: 0.05,
            },
        );
        super::super::tests::edit_mesh_headers(&mut s, |meshes| *meshes = vec![asset; slots]);
        for slot in 0..slots {
            s.demand.insert(
                slot,
                Demand {
                    main: Some(1),
                    ..default()
                },
            );
            s.confirm_test_lod(&mut assets, slot, 3);
            s.confirm_test_lod(&mut assets, slot, 1);
            s.shadow.set_target(slot, Some(1), true);
            s.demand.get_mut(&slot).unwrap().main = Some(0);
            s.confirm_test_lod(&mut assets, slot, 0);
            assert!(s.shadow.confirmed(slot).is_some());
        }
        (s, assets)
    }

    #[test]
    fn ready_shadow_tier_survives_main_downshift_and_returns_without_upload() {
        let (mut s, mut assets) = warm(1);
        let middle = s.shadow.confirmed(0).unwrap().mesh.id();
        let bytes = s.shadow_reserved();
        let generation = s.generation;
        s.shadow.set_target(0, None, true);
        s.demand.get_mut(&0).unwrap().main = Some(3);
        s.reconcile();
        assert_eq!(s.shadow_reserved(), bytes);
        assert!(s.retired.iter().all(|(_, id, _)| *id != middle));
        assert!(!s.spatial_lods(0).handles().contains(&Some(middle)));
        s.shadow.set_target(0, Some(1), true);
        s.demand.get_mut(&0).unwrap().main = Some(0);
        s.confirm_test_lod(&mut assets, 0, 0);
        s.reconcile();
        let candidates = s.rigid_shadow_levels("test").unwrap();
        assert!(candidates.iter().flatten().any(|(id, _)| *id == middle));
        assert_eq!(
            s.generation,
            generation + 1,
            "only the visible source was uploaded"
        );
        s.demand.get_mut(&0).unwrap().main = Some(1);
        s.shadow.dirty.insert(0);
        s.reconcile();
        assert_eq!(s.selected(0).unwrap().1.id(), middle);
        assert_eq!(s.shadow_reserved(), 0);
    }

    #[test]
    fn portal_coverage_preempts_idle_before_wanted_and_waits_for_release() {
        IoTaskPool::get_or_init(TaskPool::default);
        let (mut s, _assets) = warm(2);
        let idle = s.shadow.confirmed(0).unwrap().mesh.id();
        let wanted = s.shadow.confirmed(1).unwrap().mesh.id();
        s.shadow.set_target(0, None, true);
        let asset = s.index.meshes[0].clone();
        super::super::tests::edit_mesh_headers(&mut s, |meshes| meshes.push(asset));
        s.demand.insert(
            2,
            Demand {
                portal: Some(3),
                ..default()
            },
        );
        s.budgets.gpu_bytes = s.reserved();
        s.schedule();
        assert_eq!(s.retired.len(), 1);
        assert_eq!(s.retired[0].1, idle);
        assert_eq!(s.shadow.confirmed(1).unwrap().mesh.id(), wanted);
        assert_eq!(s.reserved(), s.budgets.gpu_bytes);
        s.schedule();
        assert!(s.jobs.is_empty());
        s.retired.clear(); // Render acknowledgement of both freed allocator slices.
        s.schedule();
        let tier = s.only_job().unwrap().allocation.tier;
        assert_eq!((tier.slot, tier.level), (2, 3));
        assert!(s.reserved() <= s.budgets.gpu_bytes);
    }

    #[test]
    fn foreign_room_or_portal_only_slot_cannot_use_retained_shadow_allocation() {
        for portal_only in [true, false] {
            let (mut s, _assets) = warm(1);
            let old = s.shadow.confirmed(0).unwrap().mesh.id();
            s.shadow.set_target(0, None, true);
            if portal_only {
                s.demand.insert(
                    0,
                    Demand {
                        portal: Some(0),
                        ..default()
                    },
                );
                s.shadow.set_target(0, None, false);
            } else {
                let old_owner = s.shadow.view.unwrap();
                s.set_shadow_view(Some(ShadowView {
                    room: old_owner.camera,
                    ..old_owner
                }));
                s.shadow.set_target(0, Some(1), true);
                assert!(s.shadow.confirmed(0).is_none());
            }
            s.reconcile();
            assert!(s.shadow.loaded.is_empty());
            assert_eq!(s.retired[0].1, old);
            assert!(
                s.rigid_shadow_levels("test")
                    .unwrap()
                    .iter()
                    .flatten()
                    .all(|(id, _)| *id != old)
            );
        }
    }

    #[test]
    fn different_target_replaces_idle_tier_after_real_retirement() {
        IoTaskPool::get_or_init(TaskPool::default);
        let (mut s, _assets) = warm(1);
        let old = s.shadow.confirmed(0).unwrap().mesh.id();
        let bytes = s.shadow_reserved();
        let limit = s.reserved();
        s.budgets.gpu_bytes = limit;
        s.shadow.set_target(0, None, true);
        s.shadow.set_target(0, Some(2), true);
        s.reconcile();
        s.schedule();
        assert!(s.jobs.is_empty());
        assert_eq!(s.retired[0].1, old);
        assert_eq!(s.shadow_reserved(), bytes);
        s.retired.clear();
        s.schedule();
        let tier = s.only_job().unwrap().allocation.tier;
        assert_eq!((tier.slot, tier.level), (0, 2));
        assert!(s.reserved() <= limit);
    }

    #[test]
    fn optional_shadow_request_waits_for_shared_headroom_without_evicting_ready_tiers() {
        IoTaskPool::get_or_init(TaskPool::default);
        let (mut s, mut meshes) = warm(2);
        let idle = s.shadow.confirmed(0).unwrap().mesh.id();
        let wanted = s.shadow.confirmed(1).unwrap().mesh.id();
        s.shadow.set_target(0, None, true);
        let mesh = s.index.meshes[0].clone();
        super::super::tests::edit_mesh_headers(&mut s, |meshes| meshes.push(mesh));
        s.demand.insert(
            2,
            Demand {
                main: Some(0),
                ..default()
            },
        );
        s.confirm_test_lod(&mut meshes, 2, 3);
        s.confirm_test_lod(&mut meshes, 2, 0);
        s.shadow.set_target(2, Some(1), true);
        let limit = s.reserved();
        s.budgets.gpu_bytes = limit;
        s.schedule();
        assert!(s.jobs.is_empty() && s.retired.is_empty());
        assert_eq!(s.shadow.confirmed(0).unwrap().mesh.id(), idle);
        assert_eq!(s.shadow.confirmed(1).unwrap().mesh.id(), wanted);
        s.budgets.gpu_bytes += s.mesh_range(Tier { slot: 2, level: 1 }).bytes;
        s.schedule();
        let request = s.only_job().unwrap().allocation;
        assert_eq!(
            (request.tier.slot, request.tier.level, request.owner),
            (2, 1, Owner::Shadow)
        );
        assert_eq!(s.reserved(), s.budgets.gpu_bytes);
    }

    #[test]
    fn covered_shadow_caster_prefetches_while_an_unrelated_color_tier_is_pending() {
        IoTaskPool::get_or_init(TaskPool::default);
        let (mut stream, mut meshes) = warm(1);
        let asset = stream.index.meshes[0].clone();
        super::super::tests::edit_mesh_headers(&mut stream, |meshes| meshes.push(asset));
        stream.demand.get_mut(&0).unwrap().main = Some(2);
        assert_eq!(stream.active(0).unwrap().allocation.tier.level, 0);

        stream.demand.insert(
            1,
            Demand {
                main: Some(0),
                ..default()
            },
        );
        stream.confirm_test_lod(&mut meshes, 1, 3);
        stream.confirm_test_lod(&mut meshes, 1, 0);
        stream.shadow.set_target(1, Some(1), true);
        let free = stream.free_gpu_bytes();
        let mut budget = FrameBudget::new(Duration::from_secs(1), Instant::now);
        stream.schedule_shadow_with_budget(free, &mut budget);

        let allocation = stream.only_job().unwrap().allocation;
        assert_eq!(allocation.tier, Tier { slot: 1, level: 1 });
        assert_eq!(allocation.owner, Owner::Shadow);
        assert_eq!(stream.active(0).unwrap().allocation.tier.level, 0);
    }

    #[test]
    fn shadow_prefetch_can_use_a_slot_before_covered_color_refinement() {
        IoTaskPool::get_or_init(TaskPool::default);
        let mut stream = super::super::tests::stream();
        let mut meshes = Assets::default();
        let asset = stream.index.meshes[0].clone();
        super::super::tests::edit_mesh_headers(&mut stream, |meshes| *meshes = vec![asset; 96]);
        for slot in 0..stream.index.meshes.len() {
            stream.demand.insert(
                slot,
                Demand {
                    main: Some(0),
                    ..default()
                },
            );
            stream.confirm_test_lod(&mut meshes, slot, 2);
        }
        stream.confirm_test_lod(&mut meshes, 0, 0);
        stream.shadow.admit = true;
        stream.shadow.set_target(0, Some(1), true);

        stream.schedule();

        let shadow = &stream.jobs[&Tier { slot: 0, level: 1 }];
        assert_eq!(shadow.allocation.owner, Owner::Shadow);
        assert!(
            stream
                .jobs
                .values()
                .any(|job| job.allocation.owner == Owner::Visible)
        );
    }
}
