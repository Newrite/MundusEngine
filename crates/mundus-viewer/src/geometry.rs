pub(crate) mod compact_shadow_sources;
pub(crate) mod forest;
mod main_detail;
pub(crate) mod paired_cards;
mod pipeline;
mod retention;
mod visual_tier;
pub(crate) use main_detail::{ForestDistanceBands, MainDetailLod, MainVisualLods};
pub(crate) use retention::{
    NATIVE_RECLAIM_PROBES_PER_EXTRACT, NativeMeshBacking, native_mesh_backing, native_mesh_ready,
};
pub(crate) mod shadow;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Write},
    num::NonZeroU64,
    ops::Range,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    config::{DEFAULT_MESH_SCHEDULE_BUDGET_US, MeshAttachments},
    frame_budget::{FrameBudget, PublicationBudget, Publisher, StreamingPhase},
    memory::staging::{self, StagingCost},
    stream::{PlacementDemand, Stream, ViewPixels},
    texture::Budgets,
};
use bevy::{
    app::AppExit,
    asset::{AssetEvent, RenderAssetUsages},
    mesh::{Indices, VertexAttributeValues, skinning::SkinnedMeshInverseBindposes},
    pbr::{AuthoredOpaqueShadowTier, MAX_JOINTS, PairedIndexCertificate, PairedIndexSource},
    prelude::*,
    render::{
        MainWorld,
        mesh::{
            RenderMesh, RenderMeshBufferInfo,
            allocator::{
                ManagedMeshPriority, ManagedMeshUpload, ManagedMeshUploadStatus, MeshAllocator,
            },
        },
        render_asset::RenderAssets,
        render_resource::{IndexFormat, PrimitiveTopology, WgpuFeatures},
        renderer::RenderDevice,
    },
};
use mundus_vfs::Vfs;
use mundus_world::{MeshAsset, MeshGeometry, NativeWorld, PlacementPageId, PreparedSkinRig};
use pipeline::{Job, Stage};
#[cfg(test)]
use pipeline::{UploadDiscard, UploadState};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Demand {
    main: Option<usize>,
    main_projected: bool,
    portal: Option<usize>,
    spatial: bool,
}
impl Demand {
    fn level(self) -> usize {
        self.main
            .into_iter()
            .chain(self.portal)
            .min()
            .expect("resident mesh")
    }

    fn add(&mut self, main: bool, level: usize) {
        let value = if main {
            &mut self.main
        } else {
            &mut self.portal
        };
        *value = Some(value.map_or(level, |old| old.min(level)));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tier {
    slot: usize,
    pub(crate) level: usize,
}

#[derive(Clone, Copy)]
struct Reservation {
    tier: Tier,
    generation: u64,
    bytes: u64,
    origin: shadow::Owner,
    owner: shadow::Owner,
    authored_bytes_current: bool,
}

struct Loaded {
    allocation: Reservation,
    mesh: Handle<Mesh>,
    skin: Option<PreparedSkin>,
}

struct RetainedDetail {
    loaded: Loaded,
    since: u64,
}

/// Coarse-to-fine snapshot for all physical draws of one mesh slot. Construct
/// it once per group; no residency lookup is needed for unchanged bindings.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct SpatialLods {
    levels: [Option<(Tier, AssetId<Mesh>, f32)>; 3],
    retained_detail: Option<(Tier, AssetId<Mesh>, f32)>,
    independent_shadow_lod: bool,
    diameter: f32,
}

pub(crate) type RigidShadowLevels = [Option<(AssetId<Mesh>, f32)>; 4];
pub(crate) type PlanarLodLeases = [Option<(usize, AssetId<Mesh>)>; 4];

impl SpatialLods {
    pub fn handles(&self) -> [Option<AssetId<Mesh>>; 3] {
        self.levels.map(|level| level.map(|(_, handle, _)| handle))
    }

    pub fn choose(&self, pixels: u32) -> Option<(Tier, AssetId<Mesh>)> {
        self.projected_tier(pixels).map(|(tier, id, _)| (tier, id))
    }

    pub(crate) fn retained_handle(&self) -> Option<AssetId<Mesh>> {
        self.retained_detail.map(|(_, id, _)| id)
    }

    pub(crate) fn for_draw(
        &self,
        pixels: u32,
        color_visible: bool,
        shadows: bool,
        current: Option<AssetId<Mesh>>,
    ) -> Option<(Tier, AssetId<Mesh>)> {
        let (tier, id, error) = self.projected_tier(pixels)?;
        // The direct color views choose against their current footprint. For
        // a hidden draw, preserve a confirmed binding unless the stock caster
        // approximation is clearly sufficient or a finer tier is needed.
        if !color_visible
            && (!shadows
                || self.independent_shadow_lod
                || error * pixels as f32 > self.diameter * 0.75)
            && let Some((old, handle, _)) = self
                .levels
                .iter()
                .flatten()
                .copied()
                .chain(self.retained_detail)
                .find(|(old, handle, _)| Some(*handle) == current && old.level <= tier.level)
        {
            return Some((old, handle));
        }
        Some((tier, id))
    }

    fn projected_tier(&self, pixels: u32) -> Option<(Tier, AssetId<Mesh>, f32)> {
        let mut best = None;
        for &(tier, id, error) in self.levels.iter().flatten() {
            best = Some((tier, id, error));
            if error * pixels as f32 <= self.diameter {
                break;
            }
        }
        best
    }
}

pub(crate) struct PreparedSkin {
    pub rig: Arc<PreparedSkinRig>,
    pub inverse_bindposes: Handle<SkinnedMeshInverseBindposes>,
}

struct DecodedMesh {
    mesh: Mesh,
    skin: Option<(PreparedSkinRig, SkinnedMeshInverseBindposes)>,
    paired_indices: Option<(Arc<[u32]>, blake3::Hash)>,
    compact_source: Option<compact_shadow_sources::StockBytes>,
}

#[derive(Clone)]
struct MeshRange {
    range: Range<u64>,
    resource_len: u64,
    bytes: u64,
    read_bound: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CoverageCandidate {
    tier: Tier,
    gpu_bytes: u64,
    host_peak: u64,
}

struct MeshTrace {
    out: BufWriter<File>,
    pipeline: BufWriter<File>,
    started: Instant,
    attachments: MeshAttachments,
}

/// Local reservation totals are stable for a geometry binding pass.
#[derive(Clone, Copy)]
pub(super) struct MeshTraceReservations {
    gpu: u64,
    shadow: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StartupMeshSlot {
    pub id: String,
    pub required: Option<usize>,
    pub selected: Option<usize>,
    pub selected_handle: Option<String>,
    pub bound_handle: Option<String>,
    pub draws: usize,
    pub confirmed_draws: usize,
    pub confirmed_draws_by_lod: BTreeMap<usize, usize>,
    pub held_lod: Option<usize>,
    pub failed_lod: Option<usize>,
    pub(crate) material_lods: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum StartupMeshSelection {
    Shared,
    Spatial {
        pixels: u32,
        visible: bool,
        shadows: bool,
    },
    Material {
        wanted: usize,
    },
    Separate {
        color: Option<AssetId<Mesh>>,
        material_lods: bool,
    },
}

impl StartupMeshSlot {
    pub(super) fn ready(&self) -> bool {
        self.required
            .zip(self.selected)
            .is_some_and(|(required, selected)| selected <= required)
            && self.selected_handle.is_some()
            && (self.material_lods || self.selected_handle == self.bound_handle)
            && self.draws > 0
            && self.confirmed_draws == self.draws
    }
}

#[derive(Resource)]
pub struct MeshStream {
    vfs: Arc<Vfs>,
    index: Arc<NativeWorld>,
    slots: HashMap<String, usize>,
    demand: BTreeMap<usize, Demand>,
    placement_demand_revision: Option<u64>,
    binding_changes: HashSet<usize>,
    // One pinned coarse plus at most one selected detail per demanded asset.
    live: BTreeMap<Tier, Loaded>,
    // The active tier differs from the ordinary view demand, including withdrawal.
    unmatched_visible_slots: BTreeSet<usize>,
    // The view policy exposes at most one optional detail per slot. Other
    // exact tiers can stay dormant under the same shared account.
    retained: BTreeMap<usize, RetainedDetail>,
    retained_bytes: u64,
    retained_dirty: BTreeSet<usize>,
    retained_reclaim: retention::RetainedReclaim,
    standby: retention::DormantMeshes,
    main_detail: main_detail::MainDetail,
    compact_shadow_sources: Option<HashMap<AssetId<Mesh>, compact_shadow_sources::StockTier>>,
    shadow: shadow::Prefetch,
    forest: Option<forest::ForestMeshes>,
    // Populated only by fresh, validated mesh decodes when the mirror requests authored LODs.
    pub(crate) planar_sources: Option<std::collections::HashSet<AssetId<Mesh>>>,
    cooked_bounds: Option<HashMap<AssetId<Mesh>, shadow::CookedMeshBounds>>,
    // The asset ID addresses the real render allocation. Dropping strong
    // main-world handles triggers Unused, which Bevy needs to free the slices.
    retired: Vec<(Reservation, AssetId<Mesh>, bool)>,
    native_mesh_reclaim: retention::NativeMeshReclaim,
    jobs: BTreeMap<Tier, Job>,
    backing_recovery: Option<Tier>,
    confirmed_requests: Vec<AssetId<Mesh>>,
    held: BTreeMap<usize, usize>,
    failed_detail: BTreeMap<usize, usize>,
    budgets: Budgets,
    memory: Option<crate::memory::Account>,
    memory_leases: HashMap<u64, crate::memory::Lease>,
    memory_coverage: Vec<CoverageCandidate>,
    schedule_budget: Duration,
    ready_deferred: bool,
    max_buffer_size: Option<u64>,
    delay: Duration,
    frame: u64,
    generation: u64,
    full_detail_revision: u64,
    authored_stock_revision: u64,
    mesh_retirement_revision: u64,
    trace: Option<MeshTrace>,
    trace_error: Option<io::Error>,
}

impl MeshStream {
    pub(crate) fn for_scene(
        vfs: Arc<Vfs>,
        scene: &crate::SceneIndex,
        budgets: Budgets,
        delay: Duration,
        evidence: Option<(&Path, MeshAttachments)>,
    ) -> io::Result<Self> {
        Self::new(vfs, scene.0.clone(), budgets, delay, evidence)
    }

    pub(crate) fn set_surface_index(&mut self, index: Arc<NativeWorld>) {
        self.main_detail.update_material_slots(&index, &self.slots);
        self.index = index;
        self.update_shadow_materials();
    }

    pub fn new(
        vfs: Arc<Vfs>,
        index: Arc<NativeWorld>,
        budgets: Budgets,
        delay: Duration,
        evidence: Option<(&Path, MeshAttachments)>,
    ) -> io::Result<Self> {
        let mut slots = HashMap::with_capacity(index.meshes().len());
        for (slot, mesh) in index.meshes().iter().enumerate() {
            if let Some(layout) = mesh.skin
                && u64::from(layout.joint_count) > MAX_JOINTS as u64
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "mesh {} needs {} skin joints, renderer supports {MAX_JOINTS}",
                        mesh.id, layout.joint_count
                    ),
                ));
            }
            slots.insert(mesh.id.clone(), slot);
        }
        let main_detail = main_detail::MainDetail::new(&index, &slots);
        let trace = evidence.map(|(dir, attachments)| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut out = BufWriter::new(File::create(dir.join("meshes.csv"))?);
            writeln!(out,"frame,event,mesh,generation,main_lod,portal_lod,lod,start,end,logical_bytes,read_bound,payload_bytes_read,gpu_reserved_bytes,gpu_budget,read_budget,mesh_handle,space,placement,base,material_handle,x,y,z,qx,qy,qz,qw,instances,allocation_origin,allocation_owner,shadow_reserved_bytes")?;
            let mut pipeline = BufWriter::new(File::create(dir.join("mesh-pipeline.csv"))?);
            writeln!(pipeline, "frame,event,mesh,lod,generation,elapsed_us,workers,decoded,uploading,confirmed,coverage,queued_us,read_start_us,read_end_us,decode_start_us,decode_end_us")?;
            Ok(MeshTrace { out, pipeline, started: Instant::now(), attachments })
        }).transpose()?;
        Ok(Self {
            vfs,
            index,
            slots,
            demand: default(),
            placement_demand_revision: None,
            binding_changes: default(),
            live: default(),
            unmatched_visible_slots: default(),
            retained: default(),
            retained_bytes: 0,
            retained_dirty: default(),
            retained_reclaim: default(),
            standby: default(),
            main_detail,
            compact_shadow_sources: None,
            shadow: default(),
            forest: None,
            planar_sources: None,
            cooked_bounds: None,
            retired: default(),
            native_mesh_reclaim: default(),
            jobs: BTreeMap::new(),
            backing_recovery: None,
            confirmed_requests: Vec::new(),
            held: default(),
            failed_detail: default(),
            budgets,
            memory: None,
            memory_leases: HashMap::new(),
            memory_coverage: default(),
            schedule_budget: Duration::from_micros(DEFAULT_MESH_SCHEDULE_BUDGET_US.get()),
            ready_deferred: false,
            max_buffer_size: None,
            delay,
            frame: 0,
            generation: 0,
            full_detail_revision: 0,
            authored_stock_revision: 0,
            mesh_retirement_revision: 0,
            trace,
            trace_error: None,
        })
    }

    pub fn settled(&self) -> bool {
        self.jobs.is_empty() && self.retired.is_empty() && !self.ready_deferred
    }
    pub(crate) fn with_memory(mut self, account: crate::memory::Account) -> Self {
        self.memory = Some(account);
        self
    }

    fn gpu_limit(&self) -> u64 {
        self.memory
            .as_ref()
            .map_or(self.budgets.gpu_bytes, crate::memory::Account::allowance)
    }

    fn free_gpu_bytes(&self) -> u64 {
        self.memory.as_ref().map_or_else(
            || self.budgets.gpu_bytes.saturating_sub(self.reserved()),
            crate::memory::Account::free,
        )
    }
    pub fn with_schedule_budget(mut self, micros: NonZeroU64) -> Self {
        self.schedule_budget = Duration::from_micros(micros.get());
        self
    }
    pub fn draw_level(&self, id: &str, pixels: Option<u32>) -> Option<usize> {
        Some(
            self.selected_for_draw(*self.slots.get(id)?, pixels)?
                .0
                .level,
        )
    }
    pub fn handle(&self, id: &str, level: usize) -> Option<AssetId<Mesh>> {
        Some(self.confirmed_asset(id, level)?.id())
    }

    pub(crate) fn confirmed_asset(&self, id: &str, level: usize) -> Option<&Handle<Mesh>> {
        Some(
            &self
                .confirmed(Tier {
                    slot: *self.slots.get(id)?,
                    level,
                })?
                .mesh,
        )
    }

    /// Whether this exact lower forest binding still has current authored bytes.
    /// Optional draw roles can stop while the underlying allocation remains valid.
    pub(crate) fn resident_forest_stock_mesh(
        &self,
        asset: &str,
        level: usize,
        mesh: AssetId<Mesh>,
    ) -> bool {
        let Some(&slot) = self.slots.get(asset) else {
            return false;
        };
        let tier = Tier { slot, level };
        self.confirmed(tier)
            .into_iter()
            .chain(self.shadow.loaded.get(&slot).map(|entry| &entry.loaded))
            .any(|loaded| {
                loaded.allocation.tier == tier
                    && loaded.allocation.authored_bytes_current
                    && loaded.mesh.id() == mesh
            })
            || self.standby.handle(tier) == Some(mesh)
    }

    /// Find the exact current authored ordinary allocation already bound by
    /// the source draw. A retired handle cannot certify standby even if its
    /// GPU storage has not drained. This never adds demand or uploads a tier.
    pub(crate) fn confirmed_forest_source_mesh(
        &self,
        vfs: &Arc<Vfs>,
        slot: usize,
        mesh: AssetId<Mesh>,
    ) -> Option<(usize, &Handle<Mesh>, u64)> {
        if !Arc::ptr_eq(vfs, &self.vfs)
            || !self.vfs.is_packed_snapshot()
            || self.index.meshes().get(slot)?.skin.is_some()
        {
            return None;
        }
        self.live
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .map(|(_, loaded)| loaded)
            .chain(self.retained.get(&slot).map(|retained| &retained.loaded))
            .chain(self.shadow.confirmed(slot))
            .find_map(|loaded| {
                (loaded.mesh.id() == mesh && loaded.allocation.authored_bytes_current).then_some((
                    loaded.allocation.tier.level,
                    &loaded.mesh,
                    loaded.allocation.bytes,
                ))
            })
    }
    pub fn budget_held(&self, id: &str) -> bool {
        self.slots
            .get(id)
            .is_some_and(|s| self.held.contains_key(s))
    }
    pub(crate) fn demand_withdrawn(&self, id: &str) -> bool {
        self.slots.get(id).is_some_and(|slot| {
            !self.demand.contains_key(slot)
                && self.active(*slot).is_none()
                && !self.retained.contains_key(slot)
                && !self.shadow.loaded.contains_key(slot)
                && !self.has_pending_slot(*slot)
        })
    }

    pub(crate) fn standby_handle(&self, id: &str, level: usize) -> Option<AssetId<Mesh>> {
        self.standby.handle(Tier {
            slot: *self.slots.get(id)?,
            level,
        })
    }

    pub(crate) fn retirement_pending(&self, id: AssetId<Mesh>) -> bool {
        self.retired.iter().any(|(_, retired, _)| *retired == id)
    }

    #[cfg(test)]
    fn released(&self, id: &str) -> bool {
        self.demand_withdrawn(id)
            && self.slots.get(id).is_some_and(|slot| {
                !self.standby.contains_slot(*slot)
                    && !self.retired.iter().any(|(r, ..)| r.tier.slot == *slot)
            })
    }

    fn active(&self, slot: usize) -> Option<&Loaded> {
        self.live
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .next()
            .map(|(_, l)| l)
    }
    pub fn selected(&self, slot: usize) -> Option<(Tier, &Handle<Mesh>)> {
        let loaded = self.active(slot)?;
        Some((loaded.allocation.tier, &loaded.mesh))
    }
    fn confirmed(&self, tier: Tier) -> Option<&Loaded> {
        self.live.get(&tier).or_else(|| {
            let cached = &self.retained.get(&tier.slot)?.loaded;
            (cached.allocation.tier == tier).then_some(cached)
        })
    }
    pub fn spatial_lods(&self, slot: usize) -> SpatialLods {
        let coarse = Tier {
            slot,
            level: self.coarse(slot),
        };
        let asset = &self.index.meshes()[slot];
        let active = self.active(slot);
        // Exact per-placement view demand controls the finest active LOD. A
        // conservative batch bound may refine up to it. Finer standby detail
        // remains warm until the slot's demand promotes it.
        let retained = self
            .retained
            .get(&slot)
            .map(|r| &r.loaded)
            .filter(|l| l.allocation.owner != shadow::Owner::MainDetail);
        let retained_visible = retained
            .filter(|l| active.is_some_and(|a| l.allocation.tier.level > a.allocation.tier.level));
        let ready = |l: &Loaded| {
            let tier = l.allocation.tier;
            (tier, l.mesh.id(), asset.lods[tier.level].error)
        };
        let mut levels = [
            self.live.get(&coarse),
            active.filter(|l| l.allocation.tier != coarse),
            retained_visible,
        ]
        .map(|entry| entry.map(ready));
        levels
            .sort_unstable_by_key(|entry| std::cmp::Reverse(entry.map(|(tier, _, _)| tier.level)));
        SpatialLods {
            levels,
            retained_detail: retained
                .filter(|l| retained_visible.is_none() && l.allocation.authored_bytes_current)
                .map(ready),
            independent_shadow_lod: self.shadow.has_caster_lod(slot),
            diameter: mesh_diameter(asset),
        }
    }

    /// The shared authored allocations, including standby visual/shadow detail, in coarse-to-fine order.
    pub(crate) fn resident_shadow_levels(
        &self,
        id: &str,
        levels: &mut Vec<(usize, AssetId<Mesh>, f32)>,
    ) -> Option<usize> {
        levels.clear();
        let slot = *self.slots.get(id)?;
        self.collect_resident_shadow_levels(slot, levels);
        Some(slot)
    }

    fn collect_resident_shadow_levels(
        &self,
        slot: usize,
        levels: &mut Vec<(usize, AssetId<Mesh>, f32)>,
    ) {
        let asset = &self.index.meshes()[slot];
        if asset.skin.is_none() && !self.shadow_mesh_bytes_tainted(slot) {
            let live = self
                .live
                .range(
                    Tier { slot, level: 0 }..=Tier {
                        slot,
                        level: usize::MAX,
                    },
                )
                .map(|(_, loaded)| loaded);
            for loaded in live
                .chain(self.retained.get(&slot).map(|entry| &entry.loaded))
                .chain(self.shadow.confirmed(slot))
            {
                let level = loaded.allocation.tier.level;
                if loaded.allocation.authored_bytes_current {
                    levels.push((level, loaded.mesh.id(), asset.lods[level].error));
                }
            }
            levels.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
        }
    }

    /// Export authored alternatives for each currently drawable opaque stock family.
    /// Forest packet allocations have their own source authority.
    pub(crate) fn opaque_shadow_families(
        &self,
        families: &mut Vec<Vec<AuthoredOpaqueShadowTier>>,
        compact_sources_only: bool,
    ) {
        let mut previous = None;
        let mut count = 0;
        let mut resident = Vec::new();
        for tier in self.live.keys() {
            if previous == Some(tier.slot) || tier.slot >= self.index.meshes().len() {
                continue;
            }
            previous = Some(tier.slot);
            if self.has_binding_materials(tier.slot) {
                continue;
            }
            let asset = &self.index.meshes()[tier.slot];
            if asset.lods.len() < 2 {
                continue;
            }
            resident.clear();
            self.collect_resident_shadow_levels(tier.slot, &mut resident);
            if compact_sources_only {
                resident
                    .retain(|(_, mesh, _)| self.compact_shadow_source_generation(*mesh).is_some());
            }
            if resident.is_empty() || compact_sources_only && resident.len() < 2 {
                continue;
            }
            if families.len() == count {
                families.push(Vec::new());
            }
            let levels = &mut families[count];
            levels.clear();
            levels.extend(
                asset
                    .lods
                    .iter()
                    .enumerate()
                    .rev()
                    .filter_map(|(level, lod)| {
                        let mesh = resident
                            .iter()
                            .find_map(|&(current, mesh, _)| (current == level).then_some(mesh));
                        (mesh.is_some() || !compact_sources_only).then_some(
                            AuthoredOpaqueShadowTier {
                                level,
                                mesh,
                                error: lod.error,
                                indices: lod.indices,
                            },
                        )
                    }),
            );
            count += 1;
        }
        families.truncate(count);
    }

    pub(crate) fn stock_meshes_pending(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub(crate) fn rigid_shadow_levels(&self, id: &str) -> Option<RigidShadowLevels> {
        let slot = *self.slots.get(id)?;
        let asset = &self.index.meshes()[slot];
        // The authored errors bound comparisons only within the current
        // cooked family. A live edit can change either end of a pair.
        if !self.demand.contains_key(&slot)
            || asset.skin.is_some()
            || self.shadow_mesh_bytes_tainted(slot)
        {
            return None;
        }
        let spatial = self.spatial_lods(slot);
        let [a, b, c] = spatial.levels;
        let extra = self
            .shadow
            .confirmed(slot)
            .or_else(|| self.main_detail_for_shadow(slot))
            .map(|l| {
                let tier = l.allocation.tier;
                (tier, l.mesh.id(), asset.lods[tier.level].error)
            });
        let mut levels = [a, b, c, extra];
        // A retained tier can still be the entity's stock caster source.
        if let Some(held) = spatial.retained_detail
            && let Some(entry) = levels.iter_mut().find(|entry| entry.is_none())
        {
            *entry = Some(held);
        }
        levels.sort_unstable_by_key(|e| std::cmp::Reverse(e.map(|(tier, _, _)| tier.level)));
        Some(levels.map(|entry| entry.map(|(_, id, error)| (id, error))))
    }

    pub fn confirmed_handle(&self, tier: Tier) -> &Handle<Mesh> {
        &self.confirmed(tier).expect("confirmed draw tier").mesh
    }

    pub(crate) fn representation_tiers(&self, slot: usize) -> Vec<(Tier, Handle<Mesh>)> {
        self.representation_handles(slot)
            .map(|(tier, mesh)| (tier, mesh.clone()))
            .collect()
    }

    pub(crate) fn representation_handles(
        &self,
        slot: usize,
    ) -> impl Iterator<Item = (Tier, &Handle<Mesh>)> {
        (0..self.index.meshes()[slot].lods.len()).filter_map(move |level| {
            let tier = Tier { slot, level };
            let loaded = self.confirmed(tier).or_else(|| {
                self.shadow
                    .confirmed(slot)
                    .filter(|loaded| loaded.allocation.tier == tier)
            })?;
            loaded
                .allocation
                .authored_bytes_current
                .then_some((tier, &loaded.mesh))
        })
    }

    pub(crate) fn confirmed_full_detail_mesh(&self, slot: usize) -> Option<AssetId<Mesh>> {
        self.confirmed(Tier { slot, level: 0 })
            .map(|loaded| loaded.mesh.id())
    }

    #[cfg(feature = "render-debug")]
    pub(crate) fn diagnostic_mesh_tiers(
        &self,
    ) -> impl Iterator<Item = (AssetId<Mesh>, &str, usize, u64)> {
        self.live.values()
            .chain(self.retained.values().map(|detail| &detail.loaded))
            .chain(self.shadow.loaded.values().map(|entry| &entry.loaded))
            .chain(self.forest.iter().flat_map(|forest| forest.loaded.values()))
            .map(|loaded| {
                let allocation = loaded.allocation;
                (loaded.mesh.id(), self.asset(allocation.tier.slot).id.as_str(),
                    allocation.tier.level, allocation.generation)
            })
    }

    /// Confirmed logical tiers for a one-shot join against the actual shadow draw.
    pub(crate) fn shadow_capture_tiers(
        &self,
    ) -> impl Iterator<Item = (AssetId<Mesh>, usize, usize, &MeshAsset)> {
        self.live
            .values()
            .chain(self.retained.values().map(|detail| &detail.loaded))
            .chain(
                self.shadow
                    .loaded
                    .values()
                    .filter(|entry| {
                        let tier = entry.loaded.allocation.tier;
                        !self.shadow.idle.contains(&tier.slot)
                            || self
                                .main_detail_lod(tier.slot)
                                .is_some_and(|lod| lod.tier == tier)
                    })
                    .map(|allocation| &allocation.loaded),
            )
            .filter_map(|loaded| {
                let Tier { slot, level } = loaded.allocation.tier;
                let asset = &self.index.meshes()[slot];
                asset
                    .skin
                    .is_none()
                    .then_some((loaded.mesh.id(), slot, level, asset))
            })
    }

    /// Smallest authored index count that ordinary cross-view or direct
    /// color selection may bind for each current stock mesh family.
    pub(crate) fn authored_stock_index_floors(&self) -> BTreeMap<AssetId<Mesh>, u32> {
        let loaded = || {
            self.live
                .values()
                .chain(self.retained.values().map(|detail| &detail.loaded))
                .chain(self.shadow.loaded.values().map(|shadow| &shadow.loaded))
        };
        let mut floors = BTreeMap::new();
        for lease in loaded() {
            let slot = lease.allocation.tier.slot;
            let count = floors.entry(slot).or_insert_with(|| {
                let asset = self.index.meshes().get(slot)?;
                if asset.skin.is_some() {
                    return None;
                }
                asset.lods.iter().map(|lod| lod.indices).min()
            });
            if !lease.allocation.authored_bytes_current {
                *count = None;
            }
        }
        loaded()
            .filter_map(|lease| {
                let count = floors.get(&lease.allocation.tier.slot).copied().flatten()?;
                (count > 0).then_some((lease.mesh.id(), count))
            })
            .collect()
    }

    pub(crate) fn authored_stock_revision(&self) -> u64 {
        self.authored_stock_revision
    }

    /// A changed stamp can invalidate dormant model backing. Demand-only
    /// changes and transitions between resident mesh owners preserve it.
    pub(crate) fn forest_model_backing_revision(&self) -> (u64, u64) {
        (self.authored_stock_revision, self.mesh_retirement_revision)
    }

    fn note_mesh_retirement(&mut self) {
        self.mesh_retirement_revision = self
            .mesh_retirement_revision
            .checked_add(1)
            .expect("mesh retirement revision");
    }

    pub(crate) fn shadow_mesh_bytes_tainted(&self, slot: usize) -> bool {
        self.live
            .range(
                Tier { slot, level: 0 }..=Tier {
                    slot,
                    level: usize::MAX,
                },
            )
            .map(|(_, loaded)| loaded)
            .chain(
                self.retained
                    .get(&slot)
                    .map(|detail| &detail.loaded)
                    .filter(|loaded| loaded.allocation.owner != shadow::Owner::MainDetail),
            )
            .chain(self.shadow.loaded.get(&slot).map(|shadow| &shadow.loaded))
            .any(|loaded| !loaded.allocation.authored_bytes_current)
    }

    fn taint_authored_mesh(&mut self, id: AssetId<Mesh>) {
        let mut changed = self.invalidate_standby_mesh(id);
        if let Some(job) = self
            .jobs
            .values_mut()
            .find(|job| job.stage.asset_id() == Some(id))
        {
            changed |= std::mem::take(&mut job.allocation.authored_bytes_current);
        }
        for loaded in self
            .live
            .values_mut()
            .chain(self.retained.values_mut().map(|detail| &mut detail.loaded))
            .chain(
                self.shadow
                    .loaded
                    .values_mut()
                    .map(|shadow| &mut shadow.loaded),
            )
        {
            if loaded.mesh.id() == id {
                if std::mem::take(&mut loaded.allocation.authored_bytes_current) {
                    self.binding_changes.insert(loaded.allocation.tier.slot);
                    changed = true;
                }
                if loaded.allocation.owner == shadow::Owner::MainDetail {
                    self.retained_dirty.insert(loaded.allocation.tier.slot);
                }
            }
        }
        changed |= self.invalidate_forest_mesh(id);
        if changed {
            self.authored_stock_revision = self
                .authored_stock_revision
                .checked_add(1)
                .expect("authored mesh change revision");
        }
    }

    pub(crate) fn full_detail_revision(&self) -> u64 {
        self.full_detail_revision
    }

    pub(crate) fn binding_changes(&self) -> &HashSet<usize> {
        &self.binding_changes
    }

    pub(crate) fn has_applied_placement_demand(&self, revision: u64) -> bool {
        self.placement_demand_revision == Some(revision)
    }

    pub(crate) fn clear_binding_changes(&mut self) {
        self.binding_changes.clear();
    }

    fn note_stock_residency_change(&mut self, tier: Tier) {
        if tier.slot >= self.index.meshes().len() {
            return;
        }
        self.binding_changes.insert(tier.slot);
        if tier.level == 0 {
            self.full_detail_revision = self
                .full_detail_revision
                .checked_add(1)
                .expect("full-detail mesh residency revision");
        }
    }

    pub(crate) fn selected_for_draw(
        &self,
        slot: usize,
        pixels: Option<u32>,
    ) -> Option<(Tier, &Handle<Mesh>)> {
        let Some(pixels) = pixels else {
            return self.selected(slot);
        };
        let (tier, _) = self.spatial_lods(slot).choose(pixels)?;
        Some((tier, self.confirmed_handle(tier)))
    }

    pub(crate) fn planar_lod_leases(&self, slot: usize) -> PlanarLodLeases {
        let Some(cooked) = self.planar_sources.as_ref() else {
            return [None; 4];
        };
        if self.index.meshes()[slot].skin.is_some() {
            return [None; 4];
        }
        let coarse = Tier {
            slot,
            level: self.coarse(slot),
        };
        [
            self.live.get(&coarse),
            self.active(slot)
                .filter(|lease| lease.allocation.tier != coarse),
            self.retained.get(&slot).map(|detail| &detail.loaded),
            self.shadow.confirmed(slot),
        ]
        .map(|entry| {
            let lease = entry?;
            let id = lease.mesh.id();
            (lease.allocation.authored_bytes_current && cooked.contains(&id))
                .then_some((lease.allocation.tier.level, id))
        })
    }

    pub(crate) fn planar_lod_choice(
        &self,
        slot: usize,
        leases: PlanarLodLeases,
        source: AssetId<Mesh>,
        pixels_per_meter: f64,
    ) -> Option<(usize, usize, AssetId<Mesh>)> {
        if !pixels_per_meter.is_finite() || pixels_per_meter <= 0.0 {
            return None;
        }
        let candidates = leases.into_iter().flatten();
        let (from, _) = candidates.clone().find(|&(_, id)| id == source)?;
        let lods = &self.index.meshes()[slot].lods;
        // Every authored error is measured from LOD0. Choose relative to that
        // common mesh, independently of the current shared draw assignment.
        let (to, target) = visual_tier::select(candidates, |level| {
            f64::from(lods[level].error) * pixels_per_meter <= 1.0
        })?;
        (from != to && source != target).then_some((from, to, target))
    }

    pub(crate) fn planar_tier_signature(&self) -> Vec<(usize, PlanarLodLeases)> {
        self.main_slots()
            .map(|slot| (slot, self.planar_lod_leases(slot)))
            .collect()
    }

    pub(crate) fn asset_name(&self, slot: usize) -> &str {
        &self.index.meshes()[slot].id
    }

    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }
    pub(crate) fn selected_skin(&self, slot: usize) -> Option<&PreparedSkin> {
        self.active(slot)?.skin.as_ref()
    }

    pub(crate) fn startup_material_color_satisfies(
        &self,
        slot: usize,
        mesh: Option<AssetId<Mesh>>,
        wanted: usize,
    ) -> bool {
        self.representation_handles(slot)
            .any(|(tier, handle)| tier.level <= wanted && Some(handle.id()) == mesh)
    }

    pub(crate) fn startup_slot(
        &self,
        slot: usize,
        bound: Option<AssetId<Mesh>>,
        draws: impl ExactSizeIterator<Item = (Option<AssetId<Mesh>>, StartupMeshSelection)>,
    ) -> StartupMeshSlot {
        let selected = self.active(slot);
        let id = selected.map(|loaded| loaded.mesh.id());
        let draw_count = draws.len();
        let mut confirmed_draws_by_lod = BTreeMap::new();
        let choices = self.spatial_lods(slot);
        let mut material_lods = false;
        let representation_level = |mesh: AssetId<Mesh>| {
            // Include retained and extra shadow handles as they can remain the
            // actual stock or color binding while another tier is active.
            choices
                .levels
                .iter()
                .flatten()
                .copied()
                .chain(choices.retained_detail)
                .find(|&(_, id, _)| id == mesh)
                .map(|(tier, _, _)| tier.level)
                .or_else(|| {
                    self.retained
                        .get(&slot)
                        .map(|r| &r.loaded)
                        .into_iter()
                        .chain(self.shadow.confirmed(slot))
                        .find(|loaded| loaded.mesh.id() == mesh)
                        .map(|loaded| loaded.allocation.tier.level)
                })
        };
        for (physical, selection) in draws {
            material_lods |= matches!(
                selection,
                StartupMeshSelection::Material { .. }
                    | StartupMeshSelection::Separate {
                        material_lods: true,
                        ..
                    },
            );
            let Some(physical) = physical else {
                continue;
            };
            let level = match selection {
                StartupMeshSelection::Shared => selected
                    .filter(|loaded| loaded.mesh.id() == physical)
                    .map(|loaded| loaded.allocation.tier.level),
                StartupMeshSelection::Spatial {
                    pixels,
                    visible,
                    shadows,
                } => choices
                    .for_draw(pixels, visible, shadows, Some(physical))
                    .filter(|&(_, id)| id == physical)
                    .map(|(tier, _)| tier.level),
                StartupMeshSelection::Material { wanted } => self
                    .representation_handles(slot)
                    .find(|(tier, mesh)| tier.level <= wanted && mesh.id() == physical)
                    .map(|(tier, _)| tier.level),
                StartupMeshSelection::Separate { color, .. } => {
                    // Stock is shared with other views and the caster floor.
                    // Validate both identities here. Render coverage owns the
                    // authored detail threshold for its current raster scope.
                    representation_level(physical)
                        .and_then(|_| representation_level(color.unwrap_or(physical)))
                }
            };
            if let Some(level) = level {
                *confirmed_draws_by_lod.entry(level).or_insert(0) += 1;
            }
        }
        StartupMeshSlot {
            id: self.index.meshes()[slot].id.clone(),
            required: self.demand.get(&slot).and_then(|d| d.main),
            selected: selected.map(|l| l.allocation.tier.level),
            selected_handle: id.map(handle_text),
            bound_handle: bound.map(handle_text),
            draws: draw_count,
            confirmed_draws: confirmed_draws_by_lod.values().sum(),
            confirmed_draws_by_lod,
            held_lod: self.held.get(&slot).copied(),
            failed_lod: self.failed_detail.get(&slot).copied(),
            material_lods,
        }
    }

    pub(crate) fn main_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.demand
            .iter()
            .filter_map(|(&slot, d)| d.main.map(|_| slot))
    }

    pub(crate) fn startup_main_residency(&self) -> (usize, usize) {
        self.demand
            .iter()
            .fold((0, 0), |(ready, total), (&slot, demand)| {
                let Some(required) = demand.main else {
                    return (ready, total);
                };
                let resident = self
                    .active(slot)
                    .is_some_and(|mesh| mesh.allocation.tier.level <= required);
                (ready + usize::from(resident), total + 1)
            })
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.trace {
            trace.out.flush()?;
            trace.pipeline.flush()?;
        }
        Ok(())
    }
    pub(crate) fn coarse(&self, slot: usize) -> usize {
        self.index.meshes()[slot].lods.len() - 1
    }

    // Bevy allocates distinct vertex and index buffers for large meshes.
    // Each buffer must fit the adapter independently of the total byte budget.
    fn device_fits(&self, tier: Tier) -> bool {
        let asset = self.asset(tier.slot);
        let lod = &asset.lods[tier.level];
        let vertices = u64::from(lod.vertices) * asset.vertex_stride();
        let indices = u64::from(lod.indices) * size_of::<u32>() as u64;
        self.max_buffer_size
            .is_some_and(|limit| vertices.max(indices) <= limit)
    }
    fn reserved(&self) -> u64 {
        self.live
            .values()
            .map(|l| l.allocation.bytes)
            .chain(std::iter::once(self.retained_bytes))
            .chain(std::iter::once(self.standby.bytes))
            .chain(std::iter::once(self.shadow.loaded_bytes))
            .chain(
                self.forest
                    .iter()
                    .flat_map(|forest| forest.loaded.values())
                    .map(|l| l.allocation.bytes),
            )
            .chain(self.retired.iter().map(|(r, ..)| r.bytes))
            .chain(self.jobs.values().map(|j| j.allocation.bytes))
            .sum()
    }
    fn mesh_range(&self, tier: Tier) -> MeshRange {
        let mesh = self.asset(tier.slot);
        let range = mesh.range(tier.level).expect("validated mesh range");
        // Only vertex and index buffers consume the geometry budget. The range and
        // its physical read bound also cover the rig payload of a weighted mesh.
        let bytes = mesh
            .geometry_bytes(tier.level)
            .expect("validated mesh geometry");
        let resource_len = mesh.byte_len().expect("validated mesh size");
        let read_bound =
            Vfs::range_read_bound(range.clone(), resource_len).expect("valid range bound");
        MeshRange {
            range,
            resource_len,
            bytes,
            read_bound,
        }
    }

    fn staging_cost(
        &self,
        tier: Tier,
        range: &MeshRange,
        certify_pair: bool,
    ) -> Option<StagingCost> {
        let read = Vfs::range_read_memory_bound(range.range.clone(), range.resource_len)?;
        staging::mesh(self.asset(tier.slot), tier.level, read, certify_pair)
    }

    fn collect_if_changed(&mut self, projected: &PlacementDemand) -> io::Result<()> {
        if self.placement_demand_revision != Some(projected.aggregate_revision) {
            let changes = projected.mesh_changes_since(self.placement_demand_revision);
            self.collect(projected, changes)?;
            self.placement_demand_revision = Some(projected.aggregate_revision);
        }
        Ok(())
    }

    fn collect(
        &mut self,
        projected: &PlacementDemand,
        changed_slots: Option<&[usize]>,
    ) -> io::Result<()> {
        let mut changes = Vec::new();
        let mut coverage_changed = false;
        let mut apply = |slot: usize, pixels: &ViewPixels| {
            let asset = &self.index.meshes()[slot];
            let mut next = Demand {
                main_projected: pixels.main_room().is_some_and(|size| size > 0),
                spatial: asset.skin.is_none() && projected.spatial_meshes.contains(&slot),
                ..default()
            };
            for (main, size) in [(true, pixels.main_room()), (false, pixels.portal)] {
                if let Some(size) = size {
                    next.add(
                        main,
                        if size == 0 {
                            self.coarse(slot)
                        } else {
                            projected_level(asset, size)
                        },
                    );
                }
            }
            let old = self.demand.insert(slot, next);
            let main = next.main.is_some();
            let main_changed = main != old.is_some_and(|demand| demand.main.is_some());
            let level = next.level();
            coverage_changed |= main_changed;
            // Projection can change admission priority without withdrawing any
            // representation or changing the requested tier.
            if main_changed
                || old
                    .is_none_or(|demand| demand.level() != level || demand.spatial != next.spatial)
            {
                changes.push((slot, level));
            }
        };
        if let Some(slots) = changed_slots {
            for &slot in slots {
                if let Some(pixels) = projected.meshes.get(&slot) {
                    apply(slot, pixels);
                }
            }
        } else {
            for (&slot, pixels) in &projected.meshes {
                apply(slot, pixels);
            }
        }
        changes.sort_unstable_by_key(|&(slot, _)| slot);
        let mut removed = |slot: usize, demand: &Demand| {
            coverage_changed |= demand.main.is_some();
            changes.push((slot, self.index.meshes()[slot].lods.len() - 1));
        };
        if let Some(slots) = changed_slots {
            for &slot in slots {
                if !projected.meshes.contains_key(&slot)
                    && let Some(demand) = self.demand.remove(&slot)
                {
                    removed(slot, &demand);
                }
            }
        } else {
            self.demand.retain(|&slot, demand| {
                let keep = projected.meshes.contains_key(&slot);
                if !keep {
                    removed(slot, demand);
                }
                keep
            });
        }
        debug!(target: "mundus_viewer::stream::binding_work", frame = self.frame,
            previous_revision = ?self.placement_demand_revision,
            revision = projected.aggregate_revision,
            refresh_reason = if changed_slots.is_some() {
                "sampled"
            } else if self.placement_demand_revision.is_none() {
                "initial"
            } else if projected.aggregate_revision.checked_sub(1)
                .is_some_and(|revision| projected.mesh_changes_since(Some(revision)).is_some())
            {
                "skipped_sampled"
            } else if projected.uses_radial_demand() {
                "entered_sampled"
            } else {
                "exact"
            },
            visited = changed_slots.map_or(projected.meshes.len(), <[usize]>::len),
            sampled_delta = changed_slots.is_some(), changed = changes.len(),
            "mesh demand applied");
        if changes.is_empty() {
            return Ok(());
        }
        for (slot, level) in changes {
            self.binding_changes.insert(slot);
            if self.retained.contains_key(&slot) {
                self.retained_dirty.insert(slot);
            }
            if self.shadow.loaded.contains_key(&slot) {
                self.shadow.dirty.insert(slot);
            }
            self.held.remove(&slot);
            self.failed_detail.remove(&slot);
            self.main_detail.failed.remove(&slot);
            self.refresh_visible_work(slot);
            self.refresh_standby_demand(slot);
            self.note("demand", Tier { slot, level }, None, None, 0, None);
        }
        self.refresh_coverage_wave();
        if coverage_changed {
            self.check_main_budget()?;
        }
        Ok(())
    }

    fn check_main_budget(&self) -> io::Result<()> {
        let mut total = 0u128;
        for (&slot, demand) in &self.demand {
            if demand.main.is_none() {
                continue;
            }
            let coarse = Tier {
                slot,
                level: self.coarse(slot),
            };
            if let Some(limit) = self.max_buffer_size
                && !self.device_fits(coarse)
            {
                return Err(io::Error::other(format!(
                    "main room mesh {} coarse vertex or index buffer exceeds device max_buffer_size {limit}",
                    self.index.meshes()[slot].id
                )));
            }
            let range = self.mesh_range(coarse);
            let read = range.read_bound;
            if read > self.budgets.read_bytes {
                return Err(io::Error::other(format!(
                    "main room mesh {} needs a {read}-byte coarse read, budget {}",
                    self.index.meshes()[slot].id,
                    self.budgets.read_bytes
                )));
            }
            total += u128::from(range.bytes);
        }
        if self.memory.is_none() && total > u128::from(self.budgets.gpu_bytes) {
            return Err(io::Error::other(format!(
                "main room coarse meshes need {total} GPU bytes, budget {}",
                self.budgets.gpu_bytes
            )));
        }
        Ok(())
    }

    fn retire(&mut self, loaded: Loaded, event: &str) {
        let r = loaded.allocation;
        self.note_mesh_retirement();
        if let Some(lease) = self.memory_leases.get_mut(&r.generation) {
            lease.retire();
        }
        self.note_stock_residency_change(r.tier);
        let id = loaded.mesh.id();
        self.revoke_paired_indices(id);
        self.revoke_cooked_bounds(id);
        self.retired.push((r, id, false));
        self.note(event, r.tier, Some(r), Some(id), 0, None);
    }

    fn refresh_visible_work(&mut self, slot: usize) {
        let requested = self.demand.get(&slot).map(|demand| demand.level());
        let active = self.active(slot).map(|loaded| loaded.allocation.tier.level);
        if requested == active {
            self.unmatched_visible_slots.remove(&slot);
        } else {
            self.unmatched_visible_slots.insert(slot);
        }
    }

    fn reconcile_with_budget(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        self.ready_deferred = false;
        self.reconcile_shadow(budget);
        self.reconcile_retained(budget);
        let changes: Vec<_> = self
            .unmatched_visible_slots
            .iter()
            .copied()
            .filter_map(|slot| {
                let coarse = self.coarse(slot);
                match self.demand.get(&slot) {
                    None => Some((slot, None)),
                    Some(demand) if demand.level() == coarse => Some((slot, Some(coarse))),
                    Some(_) => None,
                }
            })
            .collect();
        for (slot, keep) in changes {
            while let Some(tier) = self.active(slot).map(|loaded| loaded.allocation.tier) {
                if let Some(coarse) = keep {
                    if tier.level == coarse {
                        break;
                    }
                    self.displace_detail(tier);
                    self.note_current(slot, "downgrade");
                } else {
                    let loaded = self.live.remove(&tier).expect("selected allocation");
                    self.preserve_standby(loaded, "evict");
                }
            }
            self.refresh_visible_work(slot);
        }
    }

    fn note_current(&mut self, slot: usize, event: &str) {
        if let Some(l) = self.active(slot) {
            let (r, id) = (l.allocation, l.mesh.id());
            self.note(event, r.tier, Some(r), Some(id), 0, None);
        }
    }

    fn hold(&mut self, tier: Tier) {
        if self.held.insert(tier.slot, tier.level) != Some(tier.level) {
            self.note("budget_hold", tier, None, None, 0, None);
        }
    }

    fn schedule_with_budget(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        // Retiring allocations remain charged through the renderer fence. New
        // work can use independent headroom while those allocations drain.
        if self.max_buffer_size.is_none() {
            return;
        }
        // Confirmed warm transfers use the same frame budget as other handoffs,
        // independently of read and upload positions.
        self.restore_standby(budget);
        self.refresh_coverage_wave();
        if !self.can_start_mesh(ManagedMeshPriority::Coverage) {
            self.set_coverage_wave(Vec::new());
            return;
        }
        let mut order: Vec<_> = self
            .unmatched_visible_slots
            .iter()
            .chain(
                self.held
                    .keys()
                    .filter(|&slot| !self.unmatched_visible_slots.contains(slot)),
            )
            .filter_map(|&slot| {
                let d = *self.demand.get(&slot)?;
                let current = self.active(slot).map(|l| l.allocation.tier);
                Some(((current.is_some(), d.main.is_none(), slot), d, current))
            })
            .collect();
        order.sort_unstable_by_key(|&((covered, portal_only, slot), d, _)| {
            (
                covered,
                portal_only,
                !portal_only && !d.main_projected,
                slot,
            )
        });
        // Finishing existing handoffs and submitting new reads each get a
        // time allowance. Busy publication can continue to feed idle workers.
        let mut read_budget = FrameBudget::new(budget.limit, Instant::now);
        let managed_coverage = if let Some(account) = self.memory.clone() {
            let cold_count =
                order.partition_point(|&((covered, portal_only, _), ..)| !covered && !portal_only);
            self.schedule_coverage_wave(
                &account,
                order[..cold_count].iter().map(|&((_, _, slot), ..)| slot),
                budget,
                &mut read_budget,
            );
            if !self.memory_coverage.is_empty() {
                return;
            }
            cold_count
        } else {
            0
        };
        let mut waiting_for_coarse = false;
        let mut attempted_caster_geometry = false;
        let mut free = self.free_gpu_bytes();
        for ((_, _, slot), d, current) in order.into_iter().skip(managed_coverage) {
            // Cold coverage gets first use of the shared workers and leases.
            // Give current caster geometry a turn before covered refinement.
            if current.is_some() && !attempted_caster_geometry {
                attempted_caster_geometry = true;
                if !waiting_for_coarse && !self.ready_deferred {
                    self.schedule_caster_geometry(budget);
                    free = self.free_gpu_bytes();
                }
            }
            if self.has_pending_visible_slot(slot) {
                continue;
            }
            // Transfers preserve the physical reservation but can change which
            // detail handles are reclaimable for the next candidate.
            let shadow_bytes = self.shadow.loaded_bytes;
            let coarse = self.coarse(slot);
            let cold_main = current.is_none() && d.main.is_some();
            let priority = if cold_main {
                ManagedMeshPriority::Coverage
            } else {
                ManagedMeshPriority::Ordinary
            };
            if !self.can_start_mesh(priority) {
                break;
            }
            let reclaimable = free
                .saturating_add(self.retained_bytes)
                .saturating_add(self.standby.bytes)
                .saturating_add(shadow_bytes);
            let wanted = if current.is_some() { d.level() } else { coarse };
            let exact = Tier {
                slot,
                level: wanted,
            };
            if self.standby.contains(exact) {
                // The warmed tier was deferred, or its pinned coarse was
                // restored earlier this update. Never duplicate its backing.
                continue;
            }
            // Cold coverage may start a real read alongside deferred handle
            // swaps. Keep their confirmed targets safe from pressure eviction.
            if self.ready_deferred {
                if current.is_some() {
                    break; // All remaining slots already have visible coverage.
                }
                let required = self
                    .mesh_range(Tier {
                        slot,
                        level: coarse,
                    })
                    .bytes;
                if required > free {
                    continue;
                }
            }
            if self.failed_detail.get(&slot) == Some(&wanted) {
                continue;
            }
            if current.is_some_and(|t| t.level == wanted) {
                self.held.remove(&slot);
                continue;
            }
            if current.is_some() && waiting_for_coarse {
                self.hold(Tier {
                    slot,
                    level: wanted,
                });
                continue;
            }
            let best = (wanted..=coarse)
                .map(|level| Tier { slot, level })
                .find_map(|tier| {
                    let range = self.mesh_range(tier);
                    let pending = self.jobs.contains_key(&tier);
                    let retained = self
                        .retained
                        .get(&slot)
                        .is_some_and(|r| r.loaded.allocation.tier == tier);
                    (pending
                        || retained
                        || (range.bytes <= reclaimable
                            && range.read_bound <= self.budgets.read_bytes
                            && self.device_fits(tier)
                            && !self.live.contains_key(&tier)
                            && !self.standby.contains(tier)))
                    .then_some((tier, range))
                });
            if current.is_none() && best.is_none() {
                // A new room's coarse takes priority over optional detail. The
                // displaced room can immediately use its pinned coarse handle.
                let range = self.mesh_range(Tier {
                    slot,
                    level: coarse,
                });
                let bytes = range.bytes;
                if bytes <= self.gpu_limit()
                    && range.read_bound <= self.budgets.read_bytes
                    && self.device_fits(Tier {
                        slot,
                        level: coarse,
                    })
                {
                    waiting_for_coarse = true;
                    if !self.retired.is_empty() {
                        self.hold(Tier {
                            slot,
                            level: coarse,
                        });
                        continue;
                    }
                    if self.reclaim_standby(bytes.saturating_sub(free)) {
                        return;
                    }
                    if self.release_forest_bytes(bytes.saturating_sub(free)) {
                        return;
                    }
                    if shadow_bytes > 0 {
                        self.release_shadow_bytes(bytes.saturating_sub(free));
                        return;
                    }
                    if self.release_retained_bytes(bytes.saturating_sub(free)) {
                        return;
                    }
                    if let Some(t) = self
                        .live
                        .keys()
                        .rev()
                        .copied()
                        .find(|t| t.level != self.coarse(t.slot))
                    {
                        self.fall_back(t);
                        return;
                    }
                }
            }
            let Some((tier, range)) = best.filter(|(tier, _)| {
                current.is_none_or(|c| c.level < wanted || tier.level < c.level)
            }) else {
                // A tight transient budget can fit a better detail after its
                // predecessor is freed. The pinned coarse covers the gap.
                if self.retired.is_empty()
                    && let Some(t) = current.filter(|t| t.level != coarse)
                {
                    let reclaimed = self.live[&t].allocation.bytes;
                    let end = if t.level < wanted { coarse } else { t.level };
                    let after_release = (wanted..end).find_map(|level| {
                        let range = self.mesh_range(Tier { slot, level });
                        (range.bytes <= reclaimable + reclaimed
                            && range.read_bound <= self.budgets.read_bytes
                            && self.device_fits(Tier { slot, level }))
                        .then_some(range.bytes)
                    });
                    if let Some(bytes) = after_release
                        && bytes > free
                        && self.reclaim_standby(bytes - free)
                    {
                        return;
                    }
                    if shadow_bytes > 0
                        && let Some(bytes) = after_release
                        && bytes > free
                    {
                        self.release_shadow_bytes(bytes - free);
                        return;
                    }
                    if let Some(bytes) = after_release
                        && bytes > free
                        && self.release_retained_bytes(bytes - free)
                    {
                        return;
                    }
                    if t.level < wanted || after_release.is_some() {
                        self.fall_back(t);
                        return;
                    }
                }
                self.hold(Tier {
                    slot,
                    level: wanted,
                });
                continue;
            };
            if self.jobs.contains_key(&tier) {
                self.retarget_optional_read(tier);
                continue;
            }
            if self
                .shadow
                .loaded
                .get(&slot)
                .is_some_and(|entry| entry.loaded.allocation.tier == tier)
            {
                self.held.remove(&slot);
                self.transfer_ready(slot, Self::promote_shadow, budget);
            } else if self
                .retained
                .get(&slot)
                .is_some_and(|r| r.loaded.allocation.tier == tier)
            {
                self.held.remove(&slot);
                self.transfer_ready(slot, Self::reuse_detail, budget);
            } else {
                if range.bytes > free {
                    if !self.retired.is_empty() {
                        self.hold(tier);
                        continue;
                    }
                    self.held.remove(&slot);
                    if self.reclaim_standby(range.bytes - free) {
                        return;
                    }
                    if shadow_bytes > 0 {
                        self.release_shadow_bytes(range.bytes - free);
                    } else {
                        self.release_retained_bytes(range.bytes - free);
                    }
                    return;
                }
                let Some(started) = read_budget
                    .run(|| Some(self.start(tier, wanted, shadow::Owner::Visible, range)))
                else {
                    break;
                };
                free = self.free_gpu_bytes();
                if started {
                    self.held.remove(&slot);
                    continue;
                }
                self.hold(tier);
                waiting_for_coarse |= cold_main;
            }
            if self.ready_deferred {
                return;
            }
        }
        if !attempted_caster_geometry && !waiting_for_coarse && !self.ready_deferred {
            self.schedule_caster_geometry(budget);
        }
    }

    fn schedule_caster_geometry(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        self.schedule_shadow_with_budget(self.free_gpu_bytes(), budget);
        self.schedule_forest_geometry(budget);
    }

    fn still_needs_coverage(&self, tier: Tier) -> bool {
        self.demand
            .get(&tier.slot)
            .is_some_and(|d| d.main.is_some())
            && self.active(tier.slot).is_none()
            && !self.has_pending_visible_slot(tier.slot)
            && !self.jobs.contains_key(&tier)
            && !self.standby.contains(tier)
            && self.failed_detail.get(&tier.slot) != Some(&tier.level)
    }

    fn refresh_coverage_wave(&mut self) {
        if self
            .memory_coverage
            .iter()
            .any(|c| !self.still_needs_coverage(c.tier))
        {
            let current = self
                .memory_coverage
                .iter()
                .copied()
                .filter(|c| self.still_needs_coverage(c.tier))
                .collect();
            self.set_coverage_wave(current);
        }
    }

    fn set_coverage_wave(&mut self, candidates: Vec<CoverageCandidate>) {
        if self.memory_coverage.is_empty() && candidates.is_empty() {
            return;
        }
        let need = (!candidates.is_empty()).then(|| {
            candidates.iter().fold((0, 0), |(gpu, host), c| {
                (gpu + c.gpu_bytes, host + c.host_peak)
            })
        });
        if self.memory_coverage != candidates {
            trace!(count = candidates.len(), ?need, "staged mesh coverage wave");
        }
        self.memory
            .as_ref()
            .expect("managed coverage wave")
            .set_staged_coverage_need(need);
        self.memory_coverage = candidates;
    }

    fn schedule_coverage_wave(
        &mut self,
        account: &crate::memory::Account,
        cold_slots: impl Iterator<Item = usize>,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        read_budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        let mut remaining = self.mesh_start_room(ManagedMeshPriority::Coverage);
        let mut missed = Vec::new();
        let mut cost = (0_u64, 0_u64);
        let mut free = account.coverage_free();
        let mut attempted_lead = false;
        for slot in cold_slots {
            if remaining == 0 {
                break;
            }
            let tier = Tier {
                slot,
                level: self.coarse(slot),
            };
            if !self.still_needs_coverage(tier) {
                continue;
            }
            let range = self.mesh_range(tier);
            if range.read_bound > self.budgets.read_bytes || !self.device_fits(tier) {
                continue;
            }
            let started = if range.bytes <= free {
                let Some(started) = read_budget.run(|| {
                    Some(self.start(tier, tier.level, shadow::Owner::Visible, range.clone()))
                }) else {
                    break;
                };
                started
            } else {
                false
            };
            if started {
                remaining -= 1;
                self.held.remove(&slot);
                // Prefer projected coverage, but give the active forest cut a
                // turn before coverage takes the last ordinary preparation slot.
                if !attempted_lead
                    && remaining > 1
                    && (!self.demand[&slot].main_projected || remaining == 2)
                    && self.memory_coverage.is_empty()
                    && missed.is_empty()
                {
                    attempted_lead = true;
                    if self.start_forest_lead(budget) {
                        remaining -= 1;
                    }
                }
                free = account.coverage_free();
                continue;
            }
            self.hold(tier);
            if missed.len() >= remaining {
                if free == 0 {
                    break;
                }
                continue;
            }
            let Some(host_peak) = self
                .staging_cost(tier, &range, self.shadow.certifies_pair(tier))
                .and_then(StagingCost::host_peak_bytes)
            else {
                continue;
            };
            if let Some(gpu) = cost.0.checked_add(range.bytes)
                && let Some(host) = cost.1.checked_add(host_peak)
                && account.can_request_coverage(gpu, host)
            {
                cost = (gpu, host);
                missed.push(CoverageCandidate {
                    tier,
                    gpu_bytes: range.bytes,
                    host_peak,
                });
            }
        }
        // Actual coverage admissions reset this account's claim. Publish only
        // blocked requests the remaining preparation slots can accommodate.
        missed.truncate(remaining);
        self.set_coverage_wave(missed);
    }

    fn transfer_ready(
        &mut self,
        slot: usize,
        transfer: fn(&mut Self, usize),
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) -> bool {
        let done = budget.run(|| {
            transfer(self, slot);
            Some(())
        });
        self.ready_deferred |= done.is_none();
        done.is_some()
    }

    fn fall_back(&mut self, detail: Tier) {
        let old = self.live.remove(&detail).expect("selected detail");
        self.retire(old, "retire");
        self.note_current(detail.slot, "downgrade");
        self.refresh_visible_work(detail.slot);
        self.refresh_standby_demand(detail.slot);
    }

    fn reclaim_memory(&mut self, texture_standby: bool) {
        self.refresh_coverage_wave();
        let bytes = self
            .memory
            .as_ref()
            .map_or(0, crate::memory::Account::pressure);
        if bytes == 0 || !self.retired.is_empty() {
            return;
        }
        if self.reclaim_standby(bytes) {
            return;
        }
        if self.release_retained_bytes(bytes) {
            return;
        }
        self.release_shadow_bytes(bytes);
        if !self.retired.is_empty() || texture_standby || self.release_forest_bytes(bytes) {
            return;
        }
        let detail = self
            .live
            .iter()
            .filter(|(tier, _)| tier.level != self.coarse(tier.slot))
            .max_by_key(|(_, loaded)| loaded.allocation.bytes)
            .map(|(&tier, _)| tier);
        if let Some(detail) = detail {
            self.fall_back(detail);
        }
    }

    pub fn attachments<'a>(
        &mut self,
        tier: Tier,
        space: &str,
        reservations: &mut Option<MeshTraceReservations>,
        members: impl ExactSizeIterator<Item = (&'a mundus_world::Placement, AssetId<StandardMaterial>)>,
    ) {
        let Some(mode) = self.trace.as_ref().map(|trace| trace.attachments) else {
            return;
        };
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.attachment_log").entered();
        let reservations = *reservations.get_or_insert_with(|| self.trace_reservations());
        let l = self.confirmed(tier).expect("attached confirmed mesh");
        let generation = Some(l.allocation);
        let id = l.mesh.id();
        match mode {
            MeshAttachments::Summary => self.note(
                "attach_group",
                tier,
                generation,
                Some(id),
                0,
                Some((
                    format_args!("{space},,,,,,,,,,,{}", members.len()),
                    reservations,
                )),
            ),
            MeshAttachments::Placements => {
                for (p, mat) in members {
                    let [x, y, z] = p.pose.translation;
                    let [qx, qy, qz, qw] = p.pose.rotation;
                    self.note(
                        "attach",
                        tier,
                        generation,
                        Some(id),
                        0,
                        Some((
                            format_args!(
                                "{space},{},{},{},{x},{y},{z},{qx},{qy},{qz},{qw},1",
                                p.id,
                                p.base,
                                handle_text(mat)
                            ),
                            reservations,
                        )),
                    );
                }
            }
        }
    }

    fn trace_reservations(&self) -> MeshTraceReservations {
        MeshTraceReservations {
            gpu: self.reserved(),
            shadow: self.shadow_reserved(),
        }
    }

    fn note(
        &mut self,
        event: &str,
        tier: Tier,
        allocation: Option<Reservation>,
        mesh: Option<AssetId<Mesh>>,
        read: u64,
        attachment: Option<(std::fmt::Arguments<'_>, MeshTraceReservations)>,
    ) {
        if self.trace.is_none() {
            return;
        }
        let MeshRange {
            range,
            read_bound: bound,
            ..
        } = self.mesh_range(tier);
        let bytes = range.end - range.start;
        let MeshTraceReservations {
            gpu: reserved,
            shadow: shadow_reserved,
        } = attachment.map_or_else(
            || self.trace_reservations(),
            |(_, reservations)| reservations,
        );
        let generation = allocation.map_or(0, |r| r.generation);
        let origin = allocation.map_or("", |r| r.origin.name());
        let owner = allocation.map_or("", |r| r.owner.name());
        let demand = self.demand.get(&tier.slot).copied().unwrap_or_default();
        let number = |x: Option<usize>| x.map(|x| x.to_string()).unwrap_or_default();
        let fields = attachment.map_or(format_args!(",,,,,,,,,,,"), |(fields, _)| fields);
        let asset = forest::registered_asset(
            &self.index,
            self.forest.as_ref().map(|forest| forest.catalog.as_ref()),
            tier.slot,
        );
        // The shared allowance can change on another thread during this pass.
        let gpu_limit = self.gpu_limit();
        if let Err(e) = writeln!(
            self.trace.as_mut().expect("trace exists").out,
            "{},{event},{},{generation},{},{},{},{},{},{bytes},{bound},{read},{reserved},{},{},{},{fields},{origin},{owner},{shadow_reserved}",
            self.frame,
            asset.id,
            number(demand.main),
            number(demand.portal),
            tier.level,
            range.start,
            range.end,
            gpu_limit,
            self.budgets.read_bytes,
            mesh.map(handle_text).unwrap_or_default()
        ) {
            self.trace_error = Some(e);
        }
    }
}

pub(crate) fn handle_text<A: Asset>(id: AssetId<A>) -> String {
    match id {
        AssetId::Index { index, .. } => index.to_bits().to_string(),
        AssetId::Uuid { uuid } => uuid.to_string(),
    }
}

fn mesh_diameter(asset: &MeshAsset) -> f32 {
    (Vec3::from_array(asset.bounds.max) - Vec3::from_array(asset.bounds.min)).max_element()
}

fn projected_level(asset: &MeshAsset, pixels: u32) -> usize {
    (0..asset.lods.len())
        .rfind(|&level| asset.lods[level].error * pixels as f32 <= mesh_diameter(asset))
        .unwrap_or(0)
}

fn render_mesh(geometry: MeshGeometry) -> io::Result<DecodedMesh> {
    let mut positions = Vec::with_capacity(geometry.vertices.len());
    let mut normals = Vec::with_capacity(geometry.vertices.len());
    let mut uv = Vec::with_capacity(geometry.vertices.len());
    for v in geometry.vertices {
        positions.push(v.position);
        normals.push(v.normal);
        uv.push(v.uv);
    }
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uv)
    .with_inserted_indices(Indices::U32(geometry.indices));
    if !geometry.tangents.is_empty() {
        mesh.insert_attribute(Mesh::ATTRIBUTE_TANGENT, geometry.tangents);
    }
    let skin = if let Some(skin) = geometry.skin {
        let (rig, matrices) = skin.rig.prepare().map_err(io::Error::other)?;
        let (joints, weights): (Vec<_>, Vec<_>) = skin
            .influences
            .into_iter()
            .map(|v| (v.joints, v.weights))
            .unzip();
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_JOINT_INDEX,
            VertexAttributeValues::Uint16x4(joints),
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT, weights);
        Some((rig, SkinnedMeshInverseBindposes::from(matrices)))
    } else {
        None
    };
    Ok(DecodedMesh {
        mesh,
        skin,
        paired_indices: None,
        compact_source: None,
    })
}

pub fn update(
    mut stream: ResMut<Stream>,
    mut projected: ResMut<PlacementDemand>,
    mut forest: Option<ResMut<crate::stream::forest_projection::ForestProjectionCache>>,
    mut textures: Option<ResMut<crate::texture::TextureStream>>,
    mut color_lods: Option<ResMut<bevy::pbr::StaticColorLods>>,
    device: Option<Res<RenderDevice>>,
    mut geometry: ResMut<MeshStream>,
    mut publication: Option<ResMut<PublicationBudget>>,
    phase: Option<Res<StreamingPhase>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut inverse_bindposes: ResMut<Assets<SkinnedMeshInverseBindposes>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.geometry").entered();
    let color_lods = color_lods.as_deref_mut().filter(|_| {
        device.as_ref().is_some_and(|device| {
            device.features().contains(WgpuFeatures::IMMEDIATES)
                && device.limits().max_immediate_size >= 8
                && !bevy::render::storage_buffers_are_unsupported(&device.limits())
        })
    });
    let mut color_lods = color_lods;
    geometry.frame += 1;
    let phase = phase.as_deref().copied().unwrap_or_default();
    let mut budget = FrameBudget::new(phase.allowance(geometry.schedule_budget), Instant::now);
    if let Err(err) = geometry.collect_if_changed(&projected).and_then(|()| {
        geometry.reconcile_with_budget(&mut budget);
        geometry.poll_with_budget(
            &mut meshes,
            &mut inverse_bindposes,
            &mut budget,
            publication.as_deref_mut(),
            None,
        )
    }) {
        error!("mesh streaming: {err}");
        exit.write(AppExit::error());
        return;
    }
    geometry.reclaim_memory(
        textures
            .as_ref()
            .is_some_and(|stream| stream.has_memory_standby()),
    );
    let previous_generation = geometry.generation;
    geometry.schedule_with_budget(&mut budget);
    geometry.reclaim_paired_host(&mut budget);
    let revoked = projected.restore_if_forest_meshes_revoked(&stream, &geometry);
    if revoked.contains(&true) {
        if let Some(cache) = &mut forest {
            for pass in crate::stream::forest_projection::ForestProjectionPass::ALL {
                if revoked[pass.index()] {
                    cache.revoke_current(pass);
                }
            }
        }
    }
    let scoped_revoked = restore_scoped_mesh_demand(
        &stream,
        &geometry,
        &mut projected,
        forest.as_deref_mut(),
        textures.as_deref_mut(),
        |_, _| {},
    );
    if (revoked.contains(&true) || scoped_revoked)
        && let Err(err) = geometry.collect_if_changed(&projected)
    {
        error!("mesh streaming: {err}");
        exit.write(AppExit::error());
        return;
    }
    if let Err(err) = stream.bind_geometry_with_color(
        &mut geometry,
        &projected,
        textures.as_deref(),
        &mut commands,
        color_lods.as_deref_mut(),
        phase,
        Instant::now,
    ) {
        error!("mesh draw LOD trace: {err}");
        exit.write(AppExit::error());
        return;
    }
    // Shared bindings can change the standby witness. Restore ordinary
    // main binding for the pages released by the revoked roots. Repair uses
    // the same published mesh choices as the first bind. Reconcile the new
    // aggregate demand afterward so it can drive later acquisition.
    let mut released_pages = BTreeSet::new();
    if restore_scoped_mesh_demand(
        &stream,
        &geometry,
        &mut projected,
        forest.as_deref_mut(),
        textures.as_deref_mut(),
        |room, page| {
            released_pages.insert((room, page));
        },
    ) && let Err(err) = stream
        .restore_main_geometry(
            &released_pages,
            &mut geometry,
            &projected,
            textures.as_deref(),
            &mut commands,
            color_lods.as_deref_mut(),
        )
        .and_then(|()| geometry.collect_if_changed(&projected))
    {
        error!("mesh streaming recovery: {err}");
        exit.write(AppExit::error());
        return;
    }
    if geometry.memory_coverage.is_empty() {
        geometry.schedule_main_detail(&mut budget);
    }
    // Small cold reads can finish during binding and reach this frame's extract.
    if let Err(err) = geometry.poll_with_budget(
        &mut meshes,
        &mut inverse_bindposes,
        &mut budget,
        publication.as_deref_mut(),
        Some(previous_generation),
    ) {
        error!("mesh streaming: {err}");
        exit.write(AppExit::error());
        return;
    }
    if let Some(err) = geometry.trace_error.take() {
        error!("mesh trace: {err}");
        exit.write(AppExit::error());
    }
}

fn restore_scoped_mesh_demand(
    stream: &Stream,
    geometry: &MeshStream,
    demand: &mut PlacementDemand,
    cache: Option<&mut crate::stream::forest_projection::ForestProjectionCache>,
    textures: Option<&mut crate::texture::TextureStream>,
    release_main_page: impl FnMut(Entity, PlacementPageId),
) -> bool {
    let Some(cache) = cache else { return false };
    if !cache
        .scoped
        .revoke_mesh_backing(stream, geometry, release_main_page)
        .contains(&true)
    {
        return false;
    }
    demand.restore_update_scopes(stream, cache);
    if let Some(textures) = textures {
        textures.apply_placement_demand(demand, Some(cache));
    }
    true
}

#[derive(Resource)]
struct AuthoredMeshTracking;

pub(crate) fn install_authored_mesh_tracking(app: &mut App) {
    if !app.world().contains_resource::<AuthoredMeshTracking>() {
        app.insert_resource(AuthoredMeshTracking).add_systems(
            PostUpdate,
            track_authored_mesh_changes.after(bevy::asset::AssetEventSystems),
        );
    }
}

/// Keep the packed allocation proof current for both color and shadow scopes.
pub(crate) fn track_authored_mesh_changes(
    mut events: MessageReader<AssetEvent<Mesh>>,
    mut meshes: ResMut<MeshStream>,
) {
    for event in events.read() {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = *event {
            meshes.taint_authored_mesh(id);
        }
    }
}

pub fn observe_gpu(
    mut world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    device: Res<RenderDevice>,
    queue: Res<bevy::render::renderer::RenderQueue>,
    extracted: Res<bevy::render::render_asset::ExtractedAssets<RenderMesh>>,
    mut managed: Option<ResMut<ManagedMeshUpload>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.geometry").entered();
    let texture_standby = world
        .get_resource::<crate::texture::TextureStream>()
        .is_some_and(crate::texture::TextureStream::has_memory_standby);
    let mut stream = world.resource_mut::<MeshStream>();
    let limit = device.limits().max_buffer_size;
    if stream.max_buffer_size.replace(limit) != Some(limit)
        && let Err(error) = stream.check_main_budget()
    {
        error!("mesh streaming: {error}");
        world.write_message(AppExit::error());
        return;
    }
    if let Err(error) =
        stream.observe_pending_meshes(managed.as_deref_mut(), &meshes, &allocator, &queue)
    {
        error!("mesh streaming: {error}");
        world.write_message(AppExit::error());
        return;
    }
    if device.is_changed() {
        stream.invalidate_standby_device();
    }
    stream.reclaim_native_retained(
        texture_standby,
        device.is_changed(),
        &meshes,
        &allocator,
        &extracted,
    );
    let mut released = Vec::new();
    let mut native_finished = None;
    for i in (0..stream.retired.len()).rev() {
        let (r, id, unused_extracted) = stream.retired[i];
        if !unused_extracted && extracted.removed.contains(&id) {
            stream.retired[i].2 = true;
        }
        // A temporarily absent modified mesh can still have deferred preparation.
        // The first Unused extract precedes the render schedule that cancels it.
        if (stream.memory.is_none() || unused_extracted)
            && meshes.get(id).is_none()
            && allocator.mesh_vertex_slice(&id).is_none()
            && allocator.mesh_index_slice(&id).is_none()
        {
            stream.retired.swap_remove(i);
            if let Some(lease) = stream.memory_leases.remove(&r.generation) {
                released.push(lease);
            }
            if let Some(finished) =
                stream.observe_native_mesh_detachment(r.generation, id, &allocator)
            {
                native_finished = Some(finished);
            }
            stream.note("gpu_release", r.tier, Some(r), Some(id), 0, None);
        }
    }
    if !released.is_empty() || native_finished.is_some() {
        queue.on_submitted_work_done(move || {
            drop(released);
            if let Some(finished) = native_finished {
                finished.store(true, std::sync::atomic::Ordering::Release);
            }
        });
    }
}
