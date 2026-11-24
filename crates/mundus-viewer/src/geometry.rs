pub(crate) mod forest;
mod main_detail;
pub(crate) mod paired_cards;
mod retention;
mod visual_tier;
pub(crate) use main_detail::{ForestDistanceBands, MainDetailLod, MainVisualLods};
pub(crate) mod shadow;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap},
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
    frame_budget::FrameBudget,
    memory::staging::{self, StagingCost},
    stream::{PlacementDemand, Stream},
    texture::Budgets,
};
use bevy::{
    app::AppExit,
    asset::{AssetEvent, RenderAssetUsages},
    mesh::{Indices, VertexAttributeValues, skinning::SkinnedMeshInverseBindposes},
    pbr::{MAX_JOINTS, PairedIndexCertificate, PairedIndexSource},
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
        render_resource::{IndexFormat, PrimitiveTopology},
        renderer::RenderDevice,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::Vfs;
use mundus_world::{MeshAsset, MeshGeometry, PreparedSkinRig, WorldIndex};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Demand {
    main: Option<usize>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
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
pub(crate) struct SpatialLods {
    levels: [Option<(Tier, AssetId<Mesh>, f32)>; 3],
    diameter: f32,
}

pub(crate) type RigidShadowLevels = [Option<(AssetId<Mesh>, f32)>; 4];
pub(crate) type PlanarLodLeases = [Option<(usize, AssetId<Mesh>)>; 4];

impl SpatialLods {
    pub fn handles(&self) -> [Option<AssetId<Mesh>>; 3] {
        self.levels.map(|level| level.map(|(_, handle, _)| handle))
    }

    pub fn choose(&self, pixels: u32) -> Option<(Tier, AssetId<Mesh>)> {
        let mut best = None;
        for &(tier, id, error) in self.levels.iter().flatten() {
            best = Some((tier, id));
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
}

struct MeshRange {
    range: Range<u64>,
    resource_len: u64,
    bytes: u64,
    read_bound: u64,
}

enum Stage {
    Reading(Task<(io::Result<DecodedMesh>, u64)>),
    Uploading {
        mesh: Handle<Mesh>,
        skin: Option<PreparedSkin>,
        state: UploadState,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadState {
    Waiting,
    Ready,
    /// The source is gone and the current device owns no allocation for it.
    Unallocated(UploadDiscard),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UploadDiscard {
    Canceled,
    Rejected,
    DeviceLost,
}

struct Job {
    allocation: Reservation,
    admission_priority: ManagedMeshPriority,
    wanted: usize,
    stale: bool,
    host_retained_bytes: u64,
    stage: Stage,
}

struct MeshTrace {
    out: BufWriter<File>,
    attachments: MeshAttachments,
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
}

impl StartupMeshSlot {
    pub(super) fn ready(&self) -> bool {
        self.required
            .zip(self.selected)
            .is_some_and(|(required, selected)| selected <= required)
            && self.selected_handle.is_some()
            && self.selected_handle == self.bound_handle
            && self.draws > 0
            && self.confirmed_draws == self.draws
    }
}

#[derive(Resource)]
pub struct MeshStream {
    vfs: Arc<Vfs>,
    index: Arc<WorldIndex>,
    slots: HashMap<String, usize>,
    demand: BTreeMap<usize, Demand>,
    // One pinned coarse plus at most one selected detail per demanded asset.
    live: BTreeMap<Tier, Loaded>,
    // Optional previous detail. It is unavailable to direct draws and yields
    // to active allocations. Retirement waits for render acknowledgement.
    retained: BTreeMap<usize, RetainedDetail>,
    retained_bytes: u64,
    retained_budget: u64,
    main_detail: main_detail::MainDetail,
    shadow: shadow::Prefetch,
    forest: Option<forest::ForestMeshes>,
    // Populated only by fresh, validated mesh decodes when the mirror requests authored LODs.
    pub(crate) planar_sources: Option<std::collections::HashSet<AssetId<Mesh>>>,
    cooked_bounds: Option<HashMap<AssetId<Mesh>, shadow::CookedMeshBounds>>,
    // The asset ID addresses the real render allocation. Dropping strong
    // main-world handles triggers Unused, which Bevy needs to free the slices.
    retired: Vec<(Reservation, AssetId<Mesh>, bool)>,
    native_mesh_reclaim: retention::NativeMeshReclaim,
    job: Option<Job>,
    held: BTreeMap<usize, usize>,
    failed_detail: BTreeMap<usize, usize>,
    budgets: Budgets,
    memory: Option<crate::memory::Account>,
    memory_leases: HashMap<u64, crate::memory::Lease>,
    memory_coverage: Option<Tier>,
    schedule_budget: Duration,
    ready_deferred: bool,
    max_buffer_size: Option<u64>,
    delay: Duration,
    frame: u64,
    generation: u64,
    full_detail_revision: u64,
    authored_stock_revision: u64,
    trace: Option<MeshTrace>,
    trace_error: Option<io::Error>,
}

impl MeshStream {
    pub fn new(
        vfs: Arc<Vfs>,
        index: Arc<WorldIndex>,
        budgets: Budgets,
        delay: Duration,
        evidence: Option<(&Path, MeshAttachments)>,
    ) -> io::Result<Self> {
        let mut slots = HashMap::with_capacity(index.meshes.len());
        for (slot, mesh) in index.meshes.iter().enumerate() {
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
        let trace = evidence.map(|(dir, attachments)| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut out = BufWriter::new(File::create(dir.join("meshes.csv"))?);
            writeln!(out,"frame,event,mesh,generation,main_lod,portal_lod,lod,start,end,logical_bytes,read_bound,payload_bytes_read,gpu_reserved_bytes,gpu_budget,read_budget,mesh_handle,space,placement,base,material_handle,x,y,z,qx,qy,qz,qw,instances,allocation_origin,allocation_owner,shadow_reserved_bytes,shadow_budget")?;
            Ok(MeshTrace { out, attachments })
        }).transpose()?;
        Ok(Self {
            vfs,
            index,
            slots,
            demand: default(),
            live: default(),
            retained: default(),
            retained_bytes: 0,
            retained_budget: 0,
            main_detail: default(),
            shadow: default(),
            forest: None,
            planar_sources: None,
            cooked_bounds: None,
            retired: default(),
            native_mesh_reclaim: default(),
            job: None,
            held: default(),
            failed_detail: default(),
            budgets,
            memory: None,
            memory_leases: HashMap::new(),
            memory_coverage: None,
            schedule_budget: Duration::from_micros(DEFAULT_MESH_SCHEDULE_BUDGET_US.get()),
            ready_deferred: false,
            max_buffer_size: None,
            delay,
            frame: 0,
            generation: 0,
            full_detail_revision: 0,
            authored_stock_revision: 0,
            trace,
            trace_error: None,
        })
    }

    pub fn settled(&self) -> bool {
        self.job.is_none() && self.retired.is_empty() && !self.ready_deferred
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
    pub fn with_retained_detail_budget(mut self, bytes: u64) -> Self {
        self.retained_budget = bytes;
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
            || self.index.meshes.get(slot)?.skin.is_some()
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
                (loaded.mesh.id() == mesh && loaded.allocation.authored_bytes_current)
                    .then_some((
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
    pub fn released(&self, id: &str) -> bool {
        self.slots.get(id).is_some_and(|slot| {
            !self.demand.contains_key(slot)
                && self.active(*slot).is_none()
                && !self.retained.contains_key(slot)
                && !self.shadow.loaded.contains_key(slot)
                && !self.retired.iter().any(|(r, ..)| r.tier.slot == *slot)
                && !self
                    .job
                    .as_ref()
                    .is_some_and(|j| j.allocation.tier.slot == *slot)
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
        let asset = &self.index.meshes[slot];
        let active = self.active(slot);
        // Exact per-placement view demand controls the finest active LOD. A
        // conservative batch bound may refine up to it. Finer standby detail
        // remains warm until the slot's demand promotes it.
        let retained = self.retained.get(&slot).map(|r| &r.loaded).filter(|l| {
            l.allocation.owner != shadow::Owner::MainDetail
                && active.is_some_and(|a| l.allocation.tier.level > a.allocation.tier.level)
        });
        let mut levels = [
            self.live.get(&coarse),
            active.filter(|l| l.allocation.tier != coarse),
            retained,
        ]
        .map(|entry| {
            entry.map(|l| {
                let tier = l.allocation.tier;
                (tier, l.mesh.id(), asset.lods[tier.level].error)
            })
        });
        levels
            .sort_unstable_by_key(|entry| std::cmp::Reverse(entry.map(|(tier, _, _)| tier.level)));
        SpatialLods {
            levels,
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
        let asset = &self.index.meshes[slot];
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
        Some(slot)
    }

    pub(crate) fn rigid_shadow_levels(&self, id: &str) -> Option<RigidShadowLevels> {
        let slot = *self.slots.get(id)?;
        (self.demand.contains_key(&slot) && self.index.meshes[slot].skin.is_none()).then(|| {
            let [a, b, c] = self.spatial_lods(slot).levels;
            let extra = self
                .shadow
                .confirmed(slot)
                .or_else(|| self.main_detail_for_shadow(slot))
                .map(|l| {
                    let tier = l.allocation.tier;
                    (
                        tier,
                        l.mesh.id(),
                        self.index.meshes[slot].lods[tier.level].error,
                    )
                });
            let mut levels = [a, b, c, extra];
            if extra.is_some() {
                levels
                    .sort_unstable_by_key(|e| std::cmp::Reverse(e.map(|(tier, _, _)| tier.level)));
            }
            levels.map(|entry| entry.map(|(_, id, error)| (id, error)))
        })
    }

    pub fn confirmed_handle(&self, tier: Tier) -> &Handle<Mesh> {
        &self.confirmed(tier).expect("confirmed draw tier").mesh
    }

    pub(crate) fn confirmed_full_detail_mesh(&self, slot: usize) -> Option<AssetId<Mesh>> {
        self.confirmed(Tier { slot, level: 0 })
            .map(|loaded| loaded.mesh.id())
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
                        !entry.idle
                            || self
                                .main_detail_lod(tier.slot)
                                .is_some_and(|lod| lod.tier == tier)
                    })
                    .map(|allocation| &allocation.loaded),
            )
            .filter_map(|loaded| {
                let Tier { slot, level } = loaded.allocation.tier;
                let asset = &self.index.meshes[slot];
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
                let asset = self.index.meshes.get(slot)?;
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
        let mut changed = false;
        if let Some(job) = &mut self.job
            && matches!(&job.stage, Stage::Uploading { mesh, .. } if mesh.id() == id)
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
            .chain(
                self.forest
                    .iter_mut()
                    .flat_map(|forest| forest.loaded.values_mut()),
            )
        {
            if loaded.mesh.id() == id {
                changed |= std::mem::take(&mut loaded.allocation.authored_bytes_current);
            }
        }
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

    fn mark_full_detail_change(&mut self, tier: Tier) {
        if tier.level == 0 && tier.slot < self.index.meshes.len() {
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
        if self.index.meshes[slot].skin.is_some() {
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
        let lods = &self.index.meshes[slot].lods;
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
        &self.index.meshes[slot].id
    }

    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }
    pub(crate) fn selected_skin(&self, slot: usize) -> Option<&PreparedSkin> {
        self.active(slot)?.skin.as_ref()
    }
    pub(crate) fn startup_slot(
        &self,
        slot: usize,
        bound: Option<AssetId<Mesh>>,
        draws: impl ExactSizeIterator<Item = (Option<u32>, Option<AssetId<Mesh>>)>,
    ) -> StartupMeshSlot {
        let selected = self.active(slot);
        let id = selected.map(|loaded| loaded.mesh.id());
        let draw_count = draws.len();
        let mut confirmed_draws_by_lod = BTreeMap::new();
        let choices = self.spatial_lods(slot);
        for (pixels, physical) in draws {
            let expected = match pixels {
                Some(pixels) => choices.choose(pixels),
                None => selected.map(|l| (l.allocation.tier, l.mesh.id())),
            };
            if let Some((tier, handle)) = expected
                && Some(handle) == physical
            {
                *confirmed_draws_by_lod.entry(tier.level).or_insert(0) += 1;
            }
        }
        StartupMeshSlot {
            id: self.index.meshes[slot].id.clone(),
            required: self.demand.get(&slot).and_then(|d| d.main),
            selected: selected.map(|l| l.allocation.tier.level),
            selected_handle: id.map(handle_text),
            bound_handle: bound.map(handle_text),
            draws: draw_count,
            confirmed_draws: confirmed_draws_by_lod.values().sum(),
            confirmed_draws_by_lod,
            held_lod: self.held.get(&slot).copied(),
            failed_lod: self.failed_detail.get(&slot).copied(),
        }
    }

    pub(crate) fn main_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.demand
            .iter()
            .filter_map(|(&slot, d)| d.main.map(|_| slot))
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.trace {
            trace.out.flush()?;
        }
        Ok(())
    }
    pub(crate) fn coarse(&self, slot: usize) -> usize {
        self.index.meshes[slot].lods.len() - 1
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
            .chain(std::iter::once(self.shadow.loaded_bytes))
            .chain(
                self.forest
                    .iter()
                    .flat_map(|forest| forest.loaded.values())
                    .map(|l| l.allocation.bytes),
            )
            .chain(self.retired.iter().map(|(r, ..)| r.bytes))
            .chain(self.job.iter().map(|j| j.allocation.bytes))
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

    fn collect(&mut self, projected: &PlacementDemand) -> io::Result<()> {
        let mut changes = Vec::new();
        for (&slot, pixels) in &projected.meshes {
            let asset = &self.index.meshes[slot];
            let mut next = Demand {
                spatial: self.retained_budget != 0
                    && asset.skin.is_none()
                    && projected.spatial_meshes.contains(&slot),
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
            if self.demand.insert(slot, next) != Some(next) {
                changes.push((slot, next.level()));
            }
        }
        changes.sort_unstable_by_key(|&(slot, _)| slot);
        self.demand.retain(|slot, _| {
            let keep = projected.meshes.contains_key(slot);
            if !keep {
                changes.push((*slot, self.index.meshes[*slot].lods.len() - 1));
            }
            keep
        });
        if changes.is_empty() {
            return Ok(());
        }
        for (slot, level) in changes {
            self.held.remove(&slot);
            self.failed_detail.remove(&slot);
            self.main_detail.failed.remove(&slot);
            self.note("demand", Tier { slot, level }, None, None, 0, None);
        }
        self.check_main_budget()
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
                    self.index.meshes[slot].id
                )));
            }
            let range = self.mesh_range(coarse);
            let read = range.read_bound;
            if read > self.budgets.read_bytes {
                return Err(io::Error::other(format!(
                    "main room mesh {} needs a {read}-byte coarse read, budget {}",
                    self.index.meshes[slot].id, self.budgets.read_bytes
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
        if let Some(lease) = self.memory_leases.get_mut(&r.generation) {
            lease.retire();
        }
        self.mark_full_detail_change(r.tier);
        let id = loaded.mesh.id();
        self.revoke_paired_indices(id);
        self.revoke_cooked_bounds(id);
        self.retired.push((r, id, false));
        self.note(event, r.tier, Some(r), Some(id), 0, None);
    }

    fn reconcile_with_budget(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        self.ready_deferred = false;
        self.reconcile_shadow(budget);
        self.reconcile_retained(budget);
        self.reconcile_forest_geometry();
        let remove: Vec<_> = self
            .live
            .keys()
            .copied()
            .filter(|t| {
                self.demand.get(&t.slot).is_none_or(|d| {
                    d.level() == self.coarse(t.slot) && t.level != self.coarse(t.slot)
                })
            })
            .collect();
        for tier in remove {
            let gone = !self.demand.contains_key(&tier.slot);
            if gone {
                let loaded = self.live.remove(&tier).expect("selected allocation");
                self.retire(loaded, "evict");
            } else {
                self.displace_detail(tier);
                self.note_current(tier.slot, "downgrade");
            }
        }
    }

    fn note_current(&mut self, slot: usize, event: &str) {
        if let Some(l) = self.active(slot) {
            let (r, id) = (l.allocation, l.mesh.id());
            self.note(event, r.tier, Some(r), Some(id), 0, None);
        }
    }

    fn upload_is_stale(&self, job: &Job) -> bool {
        let r = job.allocation;
        let tier = r.tier;
        // Coarse is required by every consumer, independently of its detail request.
        job.stale
            || match r.owner {
                shadow::Owner::Shadow => self.shadow.wanted.get(&tier.slot) != Some(&tier.level),
                shadow::Owner::Forest => {
                    !r.authored_bytes_current || !self.wants_forest_geometry(tier)
                }
                shadow::Owner::MainDetail => {
                    !r.authored_bytes_current || !self.wants_main_detail(tier, r.bytes)
                }
                shadow::Owner::Visible => self.demand.get(&tier.slot).is_none_or(|d| {
                    tier.level != self.coarse(tier.slot) && d.level() != job.wanted
                }),
            }
    }

    fn should_cancel_managed_upload(
        &self,
        job: &Job,
        status: Option<ManagedMeshUploadStatus>,
    ) -> bool {
        self.upload_is_stale(job)
            || !job.allocation.authored_bytes_current
            || (matches!(status, Some(ManagedMeshUploadStatus::Deferred { .. }))
                && job.admission_priority == ManagedMeshPriority::Ordinary
                && self.has_uncovered_main_coverage(job.allocation.bytes))
    }

    fn has_uncovered_main_coverage(&self, deferred_bytes: u64) -> bool {
        let Some(account) = &self.memory else {
            return false;
        };
        // Cancellation can return this job's logical charge without releasing
        // existing mesh slices or consuming backing for another view.
        let available = account.coverage_free().saturating_add(deferred_bytes);
        self.main_slots()
            .filter(|&slot| self.active(slot).is_none())
            .any(|slot| {
                let tier = Tier {
                    slot,
                    level: self.coarse(slot),
                };
                if self.failed_detail.get(&slot) == Some(&tier.level) || !self.device_fits(tier) {
                    return false;
                }
                let range = self.mesh_range(tier);
                range.bytes <= available
                    && range.read_bound <= self.budgets.read_bytes
                    && self
                        .staging_cost(tier, &range, self.shadow.certifies_pair(tier))
                        .and_then(StagingCost::host_peak_bytes)
                        .is_some_and(|peak| account.can_request_coverage(range.bytes, peak))
            })
    }

    /// Returns whether the allocator has committed this exact mesh ID.
    fn sync_managed_upload(&mut self, gate: &mut ManagedMeshUpload) -> bool {
        if self.memory.is_none() {
            return true;
        }
        let Some(job) = &self.job else {
            gate.clear_request();
            return false;
        };
        let Stage::Uploading {
            mesh,
            state: UploadState::Waiting,
            ..
        } = &job.stage
        else {
            gate.clear_request();
            return false;
        };
        let id = mesh.id();
        gate.request(id, job.admission_priority);
        let discard = match gate.status(id) {
            Some(ManagedMeshUploadStatus::Allocated) => return true,
            Some(ManagedMeshUploadStatus::Canceled) => UploadDiscard::Canceled,
            Some(ManagedMeshUploadStatus::Rejected) => UploadDiscard::Rejected,
            Some(ManagedMeshUploadStatus::DeviceLost) => UploadDiscard::DeviceLost,
            status @ (None | Some(ManagedMeshUploadStatus::Deferred { .. })) => {
                if self.should_cancel_managed_upload(job, status) {
                    gate.cancel(id);
                }
                return false;
            }
        };
        let Stage::Uploading { state, .. } = &mut self.job.as_mut().unwrap().stage else {
            unreachable!("managed upload observed above")
        };
        *state = UploadState::Unallocated(discard);
        gate.clear_request();
        false
    }

    fn fail_pending_mesh(
        &mut self,
        r: Reservation,
        wanted: usize,
        id: Option<AssetId<Mesh>>,
        payload: u64,
        error: io::Error,
    ) -> io::Result<()> {
        let tier = r.tier;
        let event = match r.owner {
            shadow::Owner::Forest => {
                self.fail_forest_geometry(tier);
                "forest_error"
            }
            shadow::Owner::MainDetail => {
                self.fail_main_detail(tier);
                "main_detail_error"
            }
            _ if r.origin == shadow::Owner::Shadow || r.owner == shadow::Owner::Shadow => {
                self.shadow.failed.insert(tier.slot, tier.level);
                "shadow_error"
            }
            _ if tier.level != self.coarse(tier.slot) => {
                self.failed_detail.insert(tier.slot, wanted);
                "detail_error"
            }
            _ => return Err(error),
        };
        warn!(
            "mesh {} LOD {} unavailable ({event}): {error}",
            self.asset(tier.slot).id,
            tier.level
        );
        self.note(event, tier, Some(r), id, payload, None);
        Ok(())
    }

    fn poll(
        &mut self,
        meshes: &mut Assets<Mesh>,
        inverse_bindposes: &mut Assets<SkinnedMeshInverseBindposes>,
    ) -> io::Result<()> {
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.allocation.owner != shadow::Owner::Forest)
        {
            self.retarget_optional_read();
        }
        let Some(mut job) = self.job.take() else {
            return Ok(());
        };
        let r = job.allocation;
        let tier = r.tier;
        job.stale = self.upload_is_stale(&job);
        match &mut job.stage {
            Stage::Reading(task) => {
                if let Some((result, payload)) = block_on(poll_once(task)) {
                    if job.stale {
                        drop(result);
                        self.memory_leases.remove(&r.generation);
                        self.note("discard_read", tier, Some(r), None, payload, None);
                        return Ok(());
                    }
                    let decoded = match result {
                        Ok(mesh) => mesh,
                        Err(error) => {
                            self.memory_leases.remove(&r.generation);
                            return self.fail_pending_mesh(r, job.wanted, None, payload, error);
                        }
                    };
                    let handle = if r.owner == shadow::Owner::Forest {
                        meshes.add(decoded.mesh)
                    } else {
                        self.add_decoded_mesh(meshes, tier, decoded.mesh)
                    };
                    let id = handle.id();
                    if r.owner != shadow::Owner::Forest
                        && let Some(sources) = &mut self.planar_sources
                    {
                        sources.insert(id);
                    }
                    if decoded.skin.is_none() && decoded.paired_indices.is_none() {
                        job.host_retained_bytes = 0;
                    }
                    if let Some((indices, digest)) = decoded.paired_indices {
                        let certificate = PairedIndexCertificate {
                            generation: r.generation,
                            count: u32::try_from(indices.len())
                                .expect("paired index count bounded by the original"),
                            digest: *digest.as_bytes(),
                        };
                        self.shadow.paired_indices.insert(
                            id,
                            PairedIndexSource {
                                certificate,
                                indices: Some(indices),
                            },
                        );
                    }
                    job.stage = Stage::Uploading {
                        mesh: handle,
                        skin: decoded.skin.map(|(rig, matrices)| PreparedSkin {
                            rig: Arc::new(rig),
                            inverse_bindposes: inverse_bindposes.add(matrices),
                        }),
                        state: UploadState::Waiting,
                    };
                    self.job = Some(job);
                    self.note("read", tier, Some(r), Some(id), payload, None);
                    return Ok(());
                }
            }
            Stage::Uploading {
                mesh,
                skin,
                state: UploadState::Unallocated(discard),
            } => {
                let id = mesh.id();
                // The renderer has dropped its source and owns no slices on the
                // current device. Unpublished sidecars are private to this job.
                drop(meshes.remove(id));
                if let Some(skin) = skin.take() {
                    drop(inverse_bindposes.remove(skin.inverse_bindposes.id()));
                    drop(skin);
                }
                if let Some(sources) = &mut self.planar_sources {
                    sources.remove(&id);
                }
                self.revoke_paired_indices(id);
                self.revoke_cooked_bounds(id);
                self.memory_leases.remove(&r.generation);
                if *discard == UploadDiscard::Rejected && !job.stale {
                    return self.fail_pending_mesh(
                        r,
                        job.wanted,
                        Some(id),
                        0,
                        io::Error::other("mesh allocator rejected upload"),
                    );
                }
                let event = if *discard == UploadDiscard::DeviceLost {
                    "upload_device_lost"
                } else {
                    "discard_upload"
                };
                self.note(event, tier, Some(r), Some(id), 0, None);
                return Ok(());
            }
            Stage::Uploading {
                mesh,
                skin,
                state: UploadState::Ready,
            } => {
                let next = Loaded {
                    allocation: r,
                    mesh: mesh.clone(),
                    skin: skin.take(),
                };
                if job.stale {
                    self.retire(next, "discard_gpu");
                    return Ok(());
                }
                match r.owner {
                    shadow::Owner::Shadow => self.publish_shadow(next, "shadow_publish"),
                    shadow::Owner::Forest => self.publish_forest_geometry(next),
                    shadow::Owner::MainDetail => {
                        self.publish_main_detail(next, "main_detail_publish")
                    }
                    shadow::Owner::Visible => self.publish_confirmed(next, None),
                }
                return Ok(());
            }
            // A pending upload remains charged until the renderer either proves
            // it was discarded or verifies the allocated mesh and its slices.
            Stage::Uploading {
                state: UploadState::Waiting,
                ..
            } => {}
        }
        self.job = Some(job);
        Ok(())
    }

    fn poll_started_coverage(
        &mut self,
        previous_generation: u64,
        meshes: &mut Assets<Mesh>,
        inverse_bindposes: &mut Assets<SkinnedMeshInverseBindposes>,
    ) -> io::Result<()> {
        if self.job.as_ref().is_some_and(|job| {
            job.allocation.generation != previous_generation
                && job.admission_priority == ManagedMeshPriority::Coverage
                && matches!(job.stage, Stage::Reading(_))
        }) {
            return self.poll(meshes, inverse_bindposes);
        }
        Ok(())
    }

    fn hold(&mut self, tier: Tier) {
        if self.held.insert(tier.slot, tier.level) != Some(tier.level) {
            self.note("budget_hold", tier, None, None, 0, None);
        }
    }

    fn schedule_with_budget(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        if let Some(tier) = self.memory_coverage
            && (!self
                .demand
                .get(&tier.slot)
                .is_some_and(|d| d.main.is_some())
                || self.active(tier.slot).is_some())
        {
            self.clear_memory_coverage();
        }
        // Retiring allocations remain charged through the renderer fence. New
        // work can use independent headroom while those allocations drain.
        if self.max_buffer_size.is_none() || self.job.is_some() {
            return;
        }
        self.clear_memory_coverage();
        let mut growth_free = self.free_gpu_bytes();
        let coverage_free = self
            .memory
            .as_ref()
            .map_or(growth_free, crate::memory::Account::coverage_free);
        let mut order: Vec<_> = self
            .demand
            .iter()
            .map(|(&slot, &d)| ((self.active(slot).is_some(), d.main.is_none(), slot), d))
            .collect();
        order.sort_unstable_by_key(|(priority, _)| *priority);
        let mut waiting_for_coarse = false;
        for ((_, _, slot), d) in order {
            // Transfers preserve the physical reservation but can change which
            // detail handles are reclaimable for the next candidate.
            let shadow_bytes = self.shadow.loaded_bytes;
            let current = self.active(slot).map(|l| l.allocation.tier);
            let coarse = self.coarse(slot);
            let cold_main = current.is_none() && d.main.is_some();
            if !cold_main && self.memory_coverage.is_some() {
                break;
            }
            let free = if cold_main {
                coverage_free
            } else {
                growth_free
            };
            let reclaimable = free + self.retained_bytes + shadow_bytes;
            if cold_main && self.memory.is_some() {
                let tier = Tier {
                    slot,
                    level: coarse,
                };
                let range = self.mesh_range(tier);
                if range.bytes > free
                    && range.read_bound <= self.budgets.read_bytes
                    && self.device_fits(tier)
                    && self.failed_detail.get(&slot) != Some(&coarse)
                {
                    if self.memory_coverage.is_none()
                        && let Some(peak) = self
                            .staging_cost(tier, &range, self.shadow.certifies_pair(tier))
                            .and_then(StagingCost::host_peak_bytes)
                        && self.request_memory_coverage(tier, range.bytes, peak)
                    {
                        growth_free = self.free_gpu_bytes();
                    }
                    self.hold(tier);
                    waiting_for_coarse = true;
                    continue;
                }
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
            let wanted = if current.is_some() { d.level() } else { coarse };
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
                    let retained = self
                        .retained
                        .get(&slot)
                        .is_some_and(|r| r.loaded.allocation.tier == tier);
                    (retained
                        || (range.bytes <= reclaimable
                            && range.read_bound <= self.budgets.read_bytes
                            && self.device_fits(tier)
                            && !self.live.contains_key(&tier)))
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
                    if self.release_forest_bytes(bytes.saturating_sub(free)) {
                        return;
                    }
                    if shadow_bytes > 0 {
                        self.release_shadow_bytes(bytes.saturating_sub(free));
                        return;
                    }
                    if self.retained_bytes > 0 {
                        self.release_retained_bytes(bytes.saturating_sub(free));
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
                    if shadow_bytes > 0
                        && let Some(bytes) = after_release
                        && bytes > free
                    {
                        self.release_shadow_bytes(bytes - free);
                        return;
                    }
                    if self.retained_bytes > 0
                        && let Some(bytes) = after_release
                        && bytes > free
                    {
                        self.release_retained_bytes(bytes - free);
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
                    if shadow_bytes > 0 {
                        self.release_shadow_bytes(range.bytes - free);
                    } else {
                        self.release_retained_bytes(range.bytes - free);
                    }
                    return;
                }
                if self.start(tier, wanted, shadow::Owner::Visible, range) {
                    self.held.remove(&slot);
                    return;
                }
                self.hold(tier);
                if cold_main {
                    waiting_for_coarse = true;
                    growth_free = self.free_gpu_bytes();
                }
            }
            if self.ready_deferred {
                return;
            }
        }
        if self.memory_coverage.is_none() {
            self.schedule_shadow(growth_free);
        }
    }

    fn clear_memory_coverage(&mut self) {
        if self.memory_coverage.take().is_some()
            && let Some(account) = &self.memory
        {
            account.set_staged_coverage_need(None);
        }
    }

    fn request_memory_coverage(&mut self, tier: Tier, bytes: u64, peak: u64) -> bool {
        if self.memory_coverage.is_none()
            && let Some(account) = &self.memory
            && account.can_request_coverage(bytes, peak)
        {
            account.set_staged_coverage_need(Some((bytes, peak)));
            self.memory_coverage = Some(tier);
            return true;
        }
        false
    }

    fn transfer_ready(
        &mut self,
        slot: usize,
        transfer: fn(&mut Self, usize),
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
    ) {
        let done = budget.run(|| {
            transfer(self, slot);
            Some(())
        });
        self.ready_deferred |= done.is_none();
    }

    fn fall_back(&mut self, detail: Tier) {
        let old = self.live.remove(&detail).expect("selected detail");
        self.retire(old, "retire");
        self.note_current(detail.slot, "downgrade");
    }

    fn reclaim_memory(&mut self, texture_standby: bool) {
        let bytes = self.memory.as_ref().map_or(0, crate::memory::Account::pressure);
        if bytes == 0 || !self.retired.is_empty() {
            return;
        }
        self.release_retained_bytes(bytes);
        if !self.retired.is_empty() {
            return;
        }
        self.release_shadow_bytes(bytes);
        if !self.retired.is_empty() || texture_standby || self.release_forest_bytes(bytes) {
            return;
        }
        let detail = self.live.iter()
            .filter(|(tier, _)| tier.level != self.coarse(tier.slot))
            .max_by_key(|(_, loaded)| loaded.allocation.bytes)
            .map(|(&tier, _)| tier);
        if let Some(detail) = detail {
            self.fall_back(detail);
        }
    }

    fn start(
        &mut self,
        tier: Tier,
        wanted: usize,
        owner: shadow::Owner,
        mesh_range: MeshRange,
    ) -> bool {
        let certify = owner != shadow::Owner::Forest && self.shadow.certifies_pair(tier);
        let bytes = mesh_range.bytes;
        let admission_priority = if owner == shadow::Owner::Visible
            && self.active(tier.slot).is_none()
            && self
                .demand
                .get(&tier.slot)
                .is_some_and(|d| d.main.is_some())
        {
            ManagedMeshPriority::Coverage
        } else {
            ManagedMeshPriority::Ordinary
        };
        let host_retained_bytes = if let Some(account) = &self.memory {
            let Some((cost, peak)) = self
                .staging_cost(tier, &mesh_range, certify)
                .and_then(|cost| Some((cost, cost.host_peak_bytes()?)))
            else {
                return false;
            };
            let cold_main = admission_priority == ManagedMeshPriority::Coverage;
            let lease = if cold_main {
                account.reserve_coverage_staged(bytes, peak, cost.gpu_upload_bytes)
            } else {
                account.reserve_staged(bytes, peak, cost.gpu_upload_bytes)
            };
            let Some(lease) = lease else {
                if cold_main {
                    self.request_memory_coverage(tier, bytes, peak);
                }
                return false;
            };
            if cold_main {
                self.memory_coverage = None;
            }
            self.memory_leases.insert(self.generation + 1, lease);
            cost.host_retained_bytes
        } else {
            0
        };
        let vfs = self.vfs.clone();
        let index = self.index.clone();
        let forest = (owner == shadow::Owner::Forest).then(|| {
            self.forest
                .as_ref()
                .expect("registered forest tier")
                .catalog
                .clone()
        });
        let delay = self.delay;
        let MeshRange {
            range,
            resource_len,
            read_bound,
            ..
        } = mesh_range;
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let asset = forest::registered_asset(&index, forest.as_deref(), tier.slot);
            let read = {
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.worker.geometry.read").entered();
                match crate::residency::read_range(
                    &vfs,
                    &asset.key,
                    range,
                    resource_len,
                    read_bound,
                ) {
                    Ok(read) => read,
                    Err(e) => return (Err(e), 0),
                }
            };
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.geometry.decode_mesh").entered();
            let geometry = asset
                .decode_lod(tier.level, &read.bytes)
                .map_err(io::Error::other);
            let mesh = geometry.and_then(|geometry| {
                let indices = certify
                    .then(|| paired_cards::indices(&geometry))
                    .flatten()
                    .map(|indices| {
                        let digest = paired_cards::index_digest(&indices);
                        (indices, digest)
                    });
                let mut mesh = render_mesh(geometry)?;
                mesh.paired_indices = indices;
                Ok(mesh)
            });
            (mesh, read.payload_bytes_read)
        });
        self.generation += 1;
        let allocation = Reservation {
            tier,
            generation: self.generation,
            bytes,
            origin: owner,
            owner,
            authored_bytes_current: true,
        };
        self.job = Some(Job {
            allocation,
            admission_priority,
            wanted,
            stale: false,
            host_retained_bytes,
            stage: Stage::Reading(task),
        });
        self.note("request", tier, Some(allocation), None, 0, None);
        true
    }

    pub fn attachments<'a>(
        &mut self,
        tier: Tier,
        space: &str,
        members: impl ExactSizeIterator<Item = (&'a mundus_world::Placement, AssetId<StandardMaterial>)>,
    ) {
        let Some(trace) = &self.trace else { return };
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.attachment_log").entered();
        let l = self.confirmed(tier).expect("attached confirmed mesh");
        let generation = Some(l.allocation);
        let id = l.mesh.id();
        match trace.attachments {
            MeshAttachments::Summary => self.note(
                "attach_group",
                tier,
                generation,
                Some(id),
                0,
                Some(format_args!("{space},,,,,,,,,,,{}", members.len())),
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
                        Some(format_args!(
                            "{space},{},{},{},{x},{y},{z},{qx},{qy},{qz},{qw},1",
                            p.id,
                            p.base,
                            handle_text(mat)
                        )),
                    );
                }
            }
        }
    }

    fn note(
        &mut self,
        event: &str,
        tier: Tier,
        allocation: Option<Reservation>,
        mesh: Option<AssetId<Mesh>>,
        read: u64,
        attachment: Option<std::fmt::Arguments<'_>>,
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
        let reserved = self.reserved();
        let generation = allocation.map_or(0, |r| r.generation);
        let origin = allocation.map_or("", |r| r.origin.name());
        let owner = allocation.map_or("", |r| r.owner.name());
        let shadow_reserved = self.shadow_reserved();
        let shadow_budget = self.shadow.budget;
        let demand = self.demand.get(&tier.slot).copied().unwrap_or_default();
        let number = |x: Option<usize>| x.map(|x| x.to_string()).unwrap_or_default();
        let fields = attachment.unwrap_or(format_args!(",,,,,,,,,,,"));
        let asset = forest::registered_asset(
            &self.index,
            self.forest.as_ref().map(|forest| forest.catalog.as_ref()),
            tier.slot,
        );
        let gpu_limit = self.gpu_limit();
        if let Err(e) = writeln!(
            self.trace.as_mut().expect("trace exists").out,
            "{},{event},{},{generation},{},{},{},{},{},{bytes},{bound},{read},{reserved},{},{},{},{fields},{origin},{owner},{shadow_reserved},{shadow_budget}",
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
    })
}

pub fn update(
    mut stream: ResMut<Stream>,
    mut projected: ResMut<PlacementDemand>,
    mut forest: Option<ResMut<crate::stream::forest_projection::ForestProjectionCache>>,
    mut textures: Option<ResMut<crate::texture::TextureStream>>,
    mut geometry: ResMut<MeshStream>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut inverse_bindposes: ResMut<Assets<SkinnedMeshInverseBindposes>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.geometry").entered();
    geometry.frame += 1;
    let mut budget = FrameBudget::new(geometry.schedule_budget, Instant::now);
    if let Err(err) = geometry.collect(&projected).and_then(|()| {
        geometry.reconcile_with_budget(&mut budget);
        geometry.poll(&mut meshes, &mut inverse_bindposes)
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
    );
    if (revoked.contains(&true) || scoped_revoked)
        && let Err(err) = geometry.collect(&projected)
    {
        error!("mesh streaming: {err}");
        exit.write(AppExit::error());
        return;
    }
    if let Err(err) = stream.bind_geometry(&mut geometry, &projected, &mut commands) {
        error!("mesh draw LOD trace: {err}");
        exit.write(AppExit::error());
        return;
    }
    // Shared shadow or secondary-eye bindings can change a certified page
    // during this pass. Rebind its original main demand before extraction.
    if restore_scoped_mesh_demand(
        &stream,
        &geometry,
        &mut projected,
        forest.as_deref_mut(),
        textures.as_deref_mut(),
    ) && let Err(err) = geometry
        .collect(&projected)
        .and_then(|()| stream.bind_geometry(&mut geometry, &projected, &mut commands))
    {
        error!("mesh streaming recovery: {err}");
        exit.write(AppExit::error());
        return;
    }
    if geometry.memory_coverage.is_none() {
        geometry.schedule_main_detail(&mut budget);
        geometry.schedule_forest_geometry(&mut budget);
    }
    // Small cold reads can finish during binding and reach this frame's extract.
    // The single upload slot and its reservation still belong to the same job.
    if let Err(err) =
        geometry.poll_started_coverage(previous_generation, &mut meshes, &mut inverse_bindposes)
    {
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
) -> bool {
    let Some(cache) = cache else { return false };
    if !cache
        .scoped
        .revoke_mesh_backing(stream, geometry)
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
    let allocated = managed
        .as_deref_mut()
        .is_none_or(|gate| stream.sync_managed_upload(gate));
    if allocated
        && let Some(Job {
            allocation,
            host_retained_bytes,
            stage:
                Stage::Uploading {
                    mesh,
                    skin,
                    state: UploadState::Waiting,
                },
            ..
        }) = &stream.job
    {
        let (r, id) = (*allocation, mesh.id());
        let retained_skin = if skin.is_some() {
            *host_retained_bytes
        } else {
            0
        };
        if let (Some(render), Some(vertices), Some(indices)) = (
            meshes.get(id),
            allocator.mesh_vertex_slice(&id),
            allocator.mesh_index_slice(&id),
        ) {
            let asset = stream.asset(r.tier.slot);
            let lod = &asset.lods[r.tier.level];
            if render.vertex_count != lod.vertices
                || render.layout.0.layout().array_stride != asset.vertex_stride()
                || render.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX) != asset.skin.is_some()
                || render.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT) != asset.skin.is_some()
                || !matches!(render.buffer_info,RenderMeshBufferInfo::Indexed {count,index_format:IndexFormat::Uint32} if count==lod.indices)
                || vertices.range.end - vertices.range.start < lod.vertices
                || indices.range.end - indices.range.start < lod.indices
            {
                if r.owner == shadow::Owner::Forest {
                    stream.reject_forest_upload();
                    return;
                }
                if r.owner == shadow::Owner::MainDetail || r.origin == shadow::Owner::MainDetail {
                    stream.reject_main_detail_upload();
                    return;
                }
                if r.origin == shadow::Owner::Shadow {
                    stream.reject_shadow_upload();
                    return;
                }
                error!("GPU mesh buffers differ from requested LOD");
                world.write_message(AppExit::error());
                return;
            }
            if let Some(Job {
                stage: Stage::Uploading { state, .. },
                ..
            }) = &mut stream.job
            {
                *state = UploadState::Ready;
            }
            if let Some(gate) = managed.as_deref_mut() {
                gate.clear_request();
            }
            let paired_bytes = stream
                .shadow
                .paired_indices
                .get(&id)
                .and_then(|source| source.indices.as_deref())
                .map_or(0, |indices| size_of_val(indices) as u64);
            if let Some(lease) = stream.memory_leases.get_mut(&r.generation) {
                let (upload, paired) = lease.confirm_upload_with_optional_host(
                    retained_skin + paired_bytes,
                    0,
                    paired_bytes,
                );
                if let Some(upload) = upload {
                    queue.on_submitted_work_done(move || drop(upload));
                }
                if let Some(paired) = paired {
                    stream
                        .shadow
                        .paired_host_leases
                        .insert(r.generation, (id, paired));
                }
            }
            stream.note("gpu_ready", r.tier, Some(r), Some(id), 0, None);
        }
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
