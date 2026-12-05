mod pressure;
mod retention;
mod tail;
#[cfg(test)]
mod tests;
#[cfg(feature = "tracy")]
mod trace_file;
mod view;

#[cfg(not(feature = "tracy"))]
use std::fs::File as TraceFile;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufWriter, Write},
    num::NonZeroU64,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    asset::AssetEvent,
    image::ImageSampler,
    pbr::ForestCanopyMaskBinding,
    prelude::*,
    render::{
        MainWorld,
        render_asset::{ExtractedAssets, RenderAssets},
        render_resource::TextureId,
        renderer::{RenderAdapter, RenderDevice},
        texture::GpuImage,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
    time::Real,
};
use mundus_vfs::{RangeRead, Vfs};
use mundus_world::{MipTail, PlacementPages, TextureAsset, TextureFormat, TextureLayout};

pub use crate::residency::Budgets;
use crate::{
    Pilot,
    config::texture_retention::TextureRetention,
    frame_budget::{PublicationBudget, Publisher, StreamingPhase},
    memory::{
        Account,
        staging::{self, TextureRowPitch},
    },
    stream::{
        PlacementDemand, Stream,
        forest_projection::{ForestProjectionCache, ForestProjectionPass},
        material_textures::{MaterialTextures, bind_material_image, material_image},
    },
};
use pressure::{PressureReplacement, PressureScan};
use retention::{HeldTextures, Hold, RetentionFrame, RoomTextures, StandbyTextures};
pub(crate) use tail::ResidentShadowTail;
#[cfg(feature = "tracy")]
use trace_file::TraceFile;
pub(crate) use view::{CullingVolume, RadialDemand};
pub use view::{SubjectBounds, TextureView};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Demand {
    main: Option<u32>,
    portal: Option<u32>,
    pixels: u32,
    surrounding_coverage: bool,
}

impl Demand {
    fn requested(self) -> Option<u32> {
        self.main.into_iter().chain(self.portal).min()
    }

    fn add(&mut self, main: bool, pixels: u32, mip: u32) {
        let field = if main {
            &mut self.main
        } else {
            &mut self.portal
        };
        *field = Some(field.map_or(mip, |old| old.min(mip)));
        self.pixels = self.pixels.max(pixels);
    }
}

struct Metadata {
    asset: TextureAsset,
    layout: TextureLayout,
    split_mips: u32,
}

impl Metadata {
    fn split_mips(layout: TextureLayout) -> u32 {
        let mut split = 0;
        let mut previous_bytes = 0;
        for mip in 0..layout.mip_count() {
            let Some(bytes) = layout
                .tail(mip)
                .and_then(|tail| Vfs::range_read_bound(tail.range, layout.byte_len()))
            else {
                break;
            };
            // Separate coverage only when it saves a packed verification read.
            // Otherwise a finer first tail avoids a second image and upload.
            if mip > 0 && bytes < previous_bytes {
                split |= 1 << (mip - 1);
            }
            previous_bytes = bytes;
        }
        split
    }

    fn coverage_mip(&self, pixels: u32) -> Option<u32> {
        let mip = self.mip(pixels);
        (self.split_mips & (1 << mip) != 0).then_some(mip + 1)
    }

    fn mip(&self, pixels: u32) -> u32 {
        let longest = self.asset.width.max(self.asset.height);
        (longest / pixels.max(1))
            .max(1)
            .ilog2()
            .min(self.layout.mip_count() - 1)
    }

    fn is_color_baseline(&self, mip: u32, max_edge: u32) -> bool {
        let edge = self.asset.width.max(self.asset.height);
        self.asset.format == TextureFormat::BaseColorSrgb
            && (edge >> mip).max(1) <= max_edge
            && (mip == 0 || edge >> (mip - 1) > max_edge)
    }
}

#[derive(Clone)]
pub(crate) struct TextureRefinementSources {
    metadata: Arc<[Metadata]>,
    lod_material_slots: Arc<BTreeMap<usize, BTreeSet<usize>>>,
}

impl TextureRefinementSources {
    pub(crate) fn texture(&self, slot: usize, pixels: u32) -> bool {
        self.metadata[slot].coverage_mip(pixels).is_some()
    }

    pub(crate) fn mesh_textures(
        &self,
        slot: usize,
        pixels: u32,
    ) -> impl Iterator<Item = usize> + '_ {
        self.lod_material_slots
            .get(&slot)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&texture| self.texture(texture, pixels))
    }
}

/// One request reserves a complete GPU texture and its read and upload staging.
struct Admission {
    mip: u32,
    tail: MipTail,
    payload: u64,
    read_bound: u64,
    terminal: bool,
    staging: Option<StagingBytes>,
}

struct StagingBytes {
    host_peak: u64,
    upload: u64,
}

#[derive(Clone, Copy)]
enum StagingPurpose {
    Ordinary,
    CurrentDemand { resident_mip: Option<u32> },
    Coverage,
    Replacement,
}

impl StagingPurpose {
    fn note_host_denial(self, account: &Account, mip: u32, host_peak: u64) {
        if let Self::CurrentDemand { resident_mip } = self
            && resident_mip.is_none_or(|current| mip < current)
        {
            account.note_host_candidate_denial(host_peak);
        }
    }
}

#[derive(Clone, Copy)]
struct AdmissionLimits<'a> {
    read_bytes: u64,
    device_dimension: u32,
    staging: Option<(&'a Account, TextureRowPitch)>,
}

impl AdmissionLimits<'_> {
    fn stage(
        self,
        layout: TextureLayout,
        mut admission: Admission,
        purpose: StagingPurpose,
    ) -> Option<Admission> {
        if let Some((account, row_pitch)) = self.staging {
            let headroom = match purpose {
                StagingPurpose::Ordinary | StagingPurpose::CurrentDemand { .. } => {
                    Some(account.host_headroom(admission.payload, false))
                }
                StagingPurpose::Coverage => None,
                StagingPurpose::Replacement => Some(account.host_headroom(admission.payload, true)),
            };
            if headroom.is_some_and(|bytes| admission.payload > bytes) {
                purpose.note_host_denial(account, admission.mip, admission.payload);
                return None;
            }
            let read =
                Vfs::range_read_memory_bound(admission.tail.range.clone(), layout.byte_len())?;
            let cost = staging::texture(&admission.tail, read, row_pitch)?;
            let host_peak = cost.host_peak_bytes()?;
            if !headroom.map_or_else(
                || account.can_request_coverage(admission.payload, host_peak),
                |bytes| host_peak <= bytes,
            ) {
                purpose.note_host_denial(account, admission.mip, host_peak);
                return None;
            }
            admission.staging = Some(StagingBytes {
                host_peak,
                upload: cost.gpu_upload_bytes,
            });
        }
        Some(admission)
    }

    fn tails(self, layout: TextureLayout, desired: u32) -> impl Iterator<Item = Admission> {
        (desired..layout.mip_count()).filter_map(move |mip| {
            let tail = layout.tail(mip)?;
            let payload = tail.range.end - tail.range.start;
            let read_bound = Vfs::range_read_bound(tail.range.clone(), layout.byte_len())?;
            (read_bound <= self.read_bytes && tail.width.max(tail.height) <= self.device_dimension)
                .then_some(Admission {
                    mip,
                    tail,
                    payload,
                    read_bound,
                    terminal: mip == layout.mip_count() - 1,
                    staging: None,
                })
        })
    }
}

// One terminal replacement can make progress for any resident when this
// much backing is free. Actual tail charges always use the authored format.
const MAX_TERMINAL_BYTES: u64 = 4;
const MIN_TERMINAL_BYTES: u64 = 2;

#[derive(Clone, Copy)]
struct GpuCapacity {
    transient_free: u64,
    steady_free: u64,
    other_can_downgrade: bool,
}

impl GpuCapacity {
    fn fits(&self, bytes: u64, terminal: bool) -> bool {
        let spare = if !terminal || self.other_can_downgrade {
            MAX_TERMINAL_BYTES
        } else {
            0
        };
        bytes <= self.transient_free
            && self
                .steady_free
                .checked_sub(bytes)
                .is_some_and(|remaining| remaining >= spare)
    }
}

fn admit(
    layout: TextureLayout,
    desired: u32,
    gpu: GpuCapacity,
    limits: AdmissionLimits<'_>,
) -> Option<Admission> {
    admit_for(layout, desired, gpu, limits, StagingPurpose::Ordinary)
}

fn admit_for(
    layout: TextureLayout,
    desired: u32,
    gpu: GpuCapacity,
    limits: AdmissionLimits<'_>,
    purpose: StagingPurpose,
) -> Option<Admission> {
    limits
        .tails(layout, desired)
        .filter(|a| gpu.fits(a.payload, a.terminal))
        .find_map(|a| limits.stage(layout, a, purpose))
}

pub(crate) struct StartupMip<'a> {
    pub slot: usize,
    pub id: &'a str,
    pub role: TextureFormat,
    pub required: u32,
    pub allocation: Option<(u32, AssetId<Image>, TextureId)>,
    pub budget_hold: bool,
}

struct Tier {
    slot: usize,
    mip: u32,
    bytes: u64,
    terminal: bool,
}

struct Upload {
    image: Handle<Image>,
    confirmed: Option<TextureId>,
    digest: blake3::Hash,
    authored_bytes_current: bool,
    discard_backing: bool,
}

struct TailRead {
    read: RangeRead,
    digest: blake3::Hash,
    completed_at: Option<Instant>,
}

struct TextureTrace {
    writer: BufWriter<TraceFile>,
    started: Instant,
}

type ReadJob = Job<Task<io::Result<TailRead>>>;

// Bound bookkeeping if reads or renderer acknowledgements stop making
// progress. The normal intake limits are the staging time and byte budgets
// and the shared memory leases. Workers can complete many small reads between
// updates, so worker count does not determine an update's handoff volume.
const MAX_TEXTURE_STAGE_JOBS: usize = 64;
const TEXTURE_STAGE_BUDGET: Duration = Duration::from_micros(1000);

#[derive(Default)]
struct TextureStaging {
    bytes: u64,
    elapsed: Duration,
}

struct AppliedPlacementDemand {
    revision: u64,
    floors: [Option<Arc<BTreeMap<usize, u32>>>; 2],
    refined_pixels: Option<Arc<BTreeMap<usize, u32>>>,
}

impl AppliedPlacementDemand {
    fn matches(
        &self,
        revision: u64,
        floors: [Option<&Arc<BTreeMap<usize, u32>>>; 2],
        refined_pixels: Option<&Arc<BTreeMap<usize, u32>>>,
    ) -> bool {
        self.revision == revision
            && self
                .floors
                .iter()
                .zip(floors)
                .all(|(old, new)| same_pixel_map(old.as_ref(), new))
            && same_pixel_map(self.refined_pixels.as_ref(), refined_pixels)
    }

    fn changed_slots(
        &self,
        changed_textures: &[usize],
        changed_meshes: &[usize],
        lod_material_slots: &BTreeMap<usize, BTreeSet<usize>>,
        floors: [Option<&Arc<BTreeMap<usize, u32>>>; 2],
        refined_pixels: Option<&Arc<BTreeMap<usize, u32>>>,
    ) -> BTreeSet<usize> {
        let mut slots = BTreeSet::from_iter(changed_textures.iter().copied());
        for mesh in changed_meshes {
            if let Some(textures) = lod_material_slots.get(mesh) {
                slots.extend(textures);
            }
        }
        for (old, new) in self.floors.iter().zip(floors) {
            extend_pixel_changes(&mut slots, old.as_ref(), new);
        }
        extend_pixel_changes(&mut slots, self.refined_pixels.as_ref(), refined_pixels);
        slots
    }
}

fn same_pixel_map(
    old: Option<&Arc<BTreeMap<usize, u32>>>,
    new: Option<&Arc<BTreeMap<usize, u32>>>,
) -> bool {
    match (old, new) {
        (Some(old), Some(new)) => Arc::ptr_eq(old, new),
        (None, None) => true,
        _ => false,
    }
}

fn extend_pixel_changes(
    changed: &mut BTreeSet<usize>,
    old: Option<&Arc<BTreeMap<usize, u32>>>,
    new: Option<&Arc<BTreeMap<usize, u32>>>,
) {
    if same_pixel_map(old, new) {
        return;
    }
    let mut before = old.into_iter().flat_map(|map| map.iter()).peekable();
    let mut after = new.into_iter().flat_map(|map| map.iter()).peekable();
    while let (Some((&old_slot, &old_pixels)), Some((&new_slot, &new_pixels))) =
        (before.peek().copied(), after.peek().copied())
    {
        if old_slot < new_slot {
            changed.insert(old_slot);
            before.next();
        } else if new_slot < old_slot {
            changed.insert(new_slot);
            after.next();
        } else {
            if old_pixels != new_pixels {
                changed.insert(new_slot);
            }
            before.next();
            after.next();
        }
    }
    changed.extend(before.map(|(&slot, _)| slot));
    changed.extend(after.map(|(&slot, _)| slot));
}

fn index_lod_texture_sources(
    material_slots: &BTreeMap<usize, BTreeSet<usize>>,
) -> BTreeMap<usize, Vec<usize>> {
    let mut sources = BTreeMap::<_, Vec<_>>::new();
    for (&mesh, textures) in material_slots {
        for &slot in textures {
            sources.entry(slot).or_default().push(mesh);
        }
    }
    sources
}

#[derive(Default)]
struct TextureDemandWork {
    visited: usize,
    changed_goals: usize,
    removed: usize,
}

struct Job<T> {
    memory: Option<crate::memory::Lease>,
    tier: Tier,
    requested: u32,
    replacement: Option<PressureReplacement>,
    stale: Option<StaleReason>,
    stage: T,
}

#[derive(Clone, Copy)]
enum StaleReason {
    DemandLost,
    IncumbentCoversDemand,
    IncumbentCoversMip,
    Pressure,
    ReplacementDemandChanged,
    ReplacementRoomChanged,
    ReplacementRoleChanged,
    ReplacementIncumbentChanged,
    ReplacementBytesChanged,
    GpuDescriptorInvalid,
    Withdrawn,
    SourceReplaced,
}

impl StaleReason {
    fn label(self) -> &'static str {
        match self {
            Self::DemandLost => "demand_lost",
            Self::IncumbentCoversDemand => "incumbent_covers_demand",
            Self::IncumbentCoversMip => "incumbent_covers_mip",
            Self::Pressure => "pressure",
            Self::ReplacementDemandChanged => "replacement_demand_changed",
            Self::ReplacementRoomChanged => "replacement_room_changed",
            Self::ReplacementRoleChanged => "replacement_role_changed",
            Self::ReplacementIncumbentChanged => "replacement_incumbent_changed",
            Self::ReplacementBytesChanged => "replacement_bytes_changed",
            Self::GpuDescriptorInvalid => "gpu_descriptor_invalid",
            Self::Withdrawn => "withdrawn",
            Self::SourceReplaced => "source_replaced",
        }
    }
}

impl<T> Job<T> {
    fn update_staleness(
        &mut self,
        demands: &BTreeMap<usize, Demand>,
        resident: &BTreeMap<usize, Allocation>,
        demand_room: Option<(Entity, u64)>,
        under_pressure: bool,
    ) {
        if self.stale.is_some() {
            return;
        }
        let demand = demands.get(&self.tier.slot);
        let current = resident.get(&self.tier.slot);
        let requested = demand.and_then(|d| d.requested());
        let retain_refinement = !under_pressure && demand.is_some_and(|d| d.surrounding_coverage);
        self.stale = match self.replacement {
            Some(replacement) => {
                if requested != Some(self.requested) {
                    Some(StaleReason::ReplacementDemandChanged)
                } else {
                    replacement.stale_reason(demand_room, demand, current)
                }
            }
            // A first tail provides coverage. Finish an in-flight refinement
            // after the eye turns away while memory allows keeping it.
            None => match (requested, current) {
                (None, _) => Some(StaleReason::DemandLost),
                (Some(required), Some(a)) if a.tier.mip <= required && !retain_refinement => {
                    Some(StaleReason::IncumbentCoversDemand)
                }
                (_, Some(a)) if a.tier.mip <= self.tier.mip => {
                    Some(StaleReason::IncumbentCoversMip)
                }
                (_, Some(a)) if under_pressure && self.tier.bytes > a.tier.bytes => {
                    Some(StaleReason::Pressure)
                }
                _ => None,
            },
        };
    }
}

struct Allocation {
    memory: Option<crate::memory::Lease>,
    tier: Tier,
    image: Handle<Image>,
    gpu: TextureId,
    digest: blake3::Hash,
    authored_bytes_current: bool,
    last_main_use: Option<Duration>,
}

struct Retired {
    memory: Option<crate::memory::Lease>,
    tier: Tier,
    image: AssetId<Image>,
    gpu: TextureId,
    ordinary_pressure_frame: Option<u64>,
    unused_extracted: bool,
}

struct ReleaseFence {
    slots: Vec<usize>,
    bytes: u64,
    done: Arc<AtomicBool>,
}

impl ReleaseFence {
    fn pending(&self) -> bool {
        !self.done.load(Ordering::Acquire)
    }
}

// An Update unbind reaches AssetTracking in the next PreUpdate. RenderAssets
// removes the image after extraction, so the following Extract can observe it.
const ORDINARY_PRESSURE_ACK_FRAMES: u64 = 2;

#[derive(Clone, Copy)]
enum Retire {
    Evict,
    Superseded,
    StaleUpload(StaleReason),
    OrdinaryPressure,
    ShadowPressure,
    StandbyPressure,
    StandbyDiscard,
    StandbyInvalid,
    SourceReplaced,
}

impl Retire {
    fn event(self) -> &'static str {
        match self {
            Self::Evict => "evict",
            Self::Superseded => "retire",
            Self::StaleUpload(_) => "discard_gpu",
            Self::OrdinaryPressure => "texture_release_pressure",
            Self::ShadowPressure => "shadow_tail_release_pressure",
            Self::StandbyPressure => "texture_standby_release_pressure",
            Self::StandbyDiscard => "texture_standby_discard",
            Self::StandbyInvalid => "texture_standby_invalid",
            Self::SourceReplaced => "texture_source_replaced",
        }
    }
}

/// The current restored C3 source's request for existing authored mask tails.
pub(crate) struct ShadowTailRetention {
    pub(crate) bytes: NonZeroU64,
    pub(crate) slots: Arc<BTreeSet<usize>>,
    pub(crate) placements: Arc<PlacementPages>,
    pub(crate) room: Entity,
    pub(crate) sun: Entity,
}

#[derive(Default)]
struct IdleShadowTails {
    slots: Vec<usize>,
    bytes: u64,
    nonterminal: usize,
}

#[derive(Clone, Copy)]
struct MaterialBinding {
    main: bool,
    role: TextureFormat,
    material: AssetId<StandardMaterial>,
}

#[derive(Default)]
struct MaterialBindings {
    revision: Option<u64>,
    main_room: String,
    by_slot: BTreeMap<usize, Vec<MaterialBinding>>,
    dirty: BTreeSet<usize>,
}

impl MaterialBindings {
    fn refresh(&mut self, stream: &Stream, main_room: &str) {
        let revision = stream.texture_binding_revision();
        if self.revision == Some(revision) && self.main_room == main_room {
            return;
        }
        self.revision = Some(revision);
        main_room.clone_into(&mut self.main_room);
        self.by_slot.clear();
        for (room, slot, role, material) in stream.texture_bindings() {
            self.by_slot.entry(slot).or_default().push(MaterialBinding {
                main: room == main_room,
                role,
                material,
            });
            self.dirty.insert(slot);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShadowMaskBindingError {
    Foreign,
    Tainted,
    UntrustedPlaceholder,
}

pub(crate) fn is_white_base_color_placeholder(image: &Image) -> bool {
    let expected = Image::default_uninit();
    image.data.as_deref() == Some(&[255; 4][..])
        && image.texture_descriptor == expected.texture_descriptor
        && image.texture_view_descriptor == expected.texture_view_descriptor
        && image.asset_usage == expected.asset_usage
        && !image.copy_on_resize
        && matches!(image.sampler, ImageSampler::Default)
}

#[derive(Resource)]
pub struct TextureStream {
    vfs: Arc<Vfs>,
    metadata: Arc<[Metadata]>,
    demands: BTreeMap<usize, Demand>,
    applied_placement_demand: Option<AppliedPlacementDemand>,
    demand_room: Option<(Entity, u64)>,
    resident: BTreeMap<usize, Allocation>,
    standby: StandbyTextures,
    reuse: BTreeSet<usize>,
    pressure_deferred_reuse: BTreeSet<usize>,
    bindings: MaterialBindings,
    lod_material_slots: Arc<BTreeMap<usize, BTreeSet<usize>>>,
    lod_texture_sources: BTreeMap<usize, Vec<usize>>,
    lod_texture_revision: u64,
    authored_shadow_revision: u64,
    pub(crate) shadow_tail_retention: Option<ShadowTailRetention>,
    idle_shadow_tails: IdleShadowTails,
    room_textures: RoomTextures,
    held_textures: HeldTextures,
    retired: Vec<Retired>,
    release_fences: Vec<ReleaseFence>,
    reads: BTreeMap<usize, ReadJob>,
    staging: TextureStaging,
    uploads: BTreeMap<usize, Job<Upload>>,
    white_placeholder_tainted: bool,
    pressure_scan: PressureScan,
    minimum_coverage_claim: Option<usize>,
    read_ahead: bool,
    budgets: Budgets,
    memory: Option<crate::memory::Account>,
    device_dimension: u32,
    row_pitch: TextureRowPitch,
    delay: Duration,
    frame: u64,
    trace: Option<TextureTrace>,
    trace_error: Option<io::Error>,
    blocked: BTreeMap<usize, u32>,
}

impl TextureStream {
    pub fn new(
        vfs: Arc<Vfs>,
        assets: &[TextureAsset],
        budgets: Budgets,
        read_ahead: bool,
        delay: Duration,
        evidence: Option<&Path>,
    ) -> io::Result<Self> {
        let trace = evidence.map(|dir| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut writer = BufWriter::new(TraceFile::create(dir.join("textures.csv"))?);
            writeln!(writer, "frame,event,texture,main_mip,portal_mip,mip,width,height,mip_count,start,end,logical_bytes,read_bound,payload_bytes_read,gpu_texture,gpu_reserved_bytes,gpu_budget,read_budget,read_window,upload_window,elapsed_us,read_completed_us,stale_reason")?;
            Ok(TextureTrace { writer, started: Instant::now() })
        }).transpose()?;
        let metadata = assets
            .iter()
            .map(|asset| {
                let layout = asset.layout().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid texture dimensions")
                })?;
                Ok(Metadata {
                    asset: asset.clone(),
                    layout,
                    split_mips: Metadata::split_mips(layout),
                })
            })
            .collect::<io::Result<_>>()?;
        Ok(Self {
            vfs,
            metadata,
            demands: default(),
            applied_placement_demand: None,
            demand_room: None,
            resident: default(),
            standby: default(),
            reuse: default(),
            pressure_deferred_reuse: default(),
            bindings: default(),
            lod_material_slots: default(),
            lod_texture_sources: default(),
            lod_texture_revision: 0,
            authored_shadow_revision: 0,
            shadow_tail_retention: None,
            idle_shadow_tails: default(),
            room_textures: default(),
            held_textures: default(),
            retired: default(),
            release_fences: default(),
            reads: default(),
            staging: TextureStaging::default(),
            uploads: default(),
            white_placeholder_tainted: false,
            pressure_scan: default(),
            minimum_coverage_claim: None,
            read_ahead,
            budgets,
            memory: None,
            delay,
            device_dimension: 0,
            row_pitch: TextureRowPitch::FALLBACK,
            frame: 0,
            trace,
            trace_error: None,
            blocked: default(),
        })
    }

    pub fn settled(&self) -> bool {
        self.reads.is_empty()
            && self.uploads.is_empty()
            && self.retired.is_empty()
            && !self.pressure_scan.in_progress()
    }

    /// Resolve authored alternatives through the ordinary texture metadata and
    /// account. A visible mesh requests its alternative textures before a draw
    /// can switch to a material using them.
    pub(crate) fn with_lod_materials(mut self, index: &crate::SceneIndex) -> Self {
        self.set_lod_materials(index);
        self
    }

    pub(crate) fn set_lod_materials(&mut self, index: &crate::SceneIndex) {
        use mundus_world::BaseGeometry;
        let mut all_slots = BTreeMap::<_, BTreeSet<_>>::new();
        let parts = (0..index.0.render_bases().len()).flat_map(|base| index.0.draw_parts(base));
        for base in parts {
            let BaseGeometry::Mesh { mesh } = &base.geometry else {
                continue;
            };
            if base.lod_materials.is_empty() {
                continue;
            }
            let mesh_slots = all_slots.entry(index.2.meshes[mesh]).or_default();
            mesh_slots.extend(
                MaterialTextures::for_base(base, &index.2)
                    .iter()
                    .map(|(_, slot)| slot),
            );
            for &level in base.lod_materials.keys() {
                let textures = MaterialTextures::for_material(base.material_at(level), &index.2);
                mesh_slots.extend(textures.iter().map(|(_, slot)| slot));
            }
        }
        self.lod_texture_sources = index_lod_texture_sources(&all_slots);
        self.lod_material_slots = Arc::new(all_slots);
        self.lod_texture_revision += 1;
        self.applied_placement_demand = None;
    }

    pub(crate) fn refinement_sources(&self) -> TextureRefinementSources {
        TextureRefinementSources {
            metadata: self.metadata.clone(),
            lod_material_slots: self.lod_material_slots.clone(),
        }
    }

    pub(crate) fn lod_texture_revision(&self) -> u64 {
        self.lod_texture_revision
    }

    pub(crate) fn lod_texture_slots(&self, mesh: usize) -> impl Iterator<Item = usize> + '_ {
        self.lod_material_slots
            .get(&mesh)
            .into_iter()
            .flatten()
            .copied()
    }

    pub(crate) fn asset_descriptor(&self, slot: usize) -> Option<&TextureAsset> {
        self.metadata.get(slot).map(|metadata| &metadata.asset)
    }

    /// A validated Records publication changed the backing of this world
    /// slot. Nothing prepared against the earlier bytes may be rebound.
    pub(crate) fn invalidate_source(&mut self, slot: usize) {
        if let Some(read) = self.reads.get_mut(&slot) {
            read.stale = Some(StaleReason::SourceReplaced);
        }
        if let Some(upload) = self.uploads.get_mut(&slot) {
            upload.stale = Some(StaleReason::SourceReplaced);
            upload.stage.discard_backing = true;
        }
        if let Some(index) = self
            .held_textures
            .slots
            .iter()
            .position(|&(held, _)| held == slot)
        {
            self.release_held_texture(index, Retire::SourceReplaced);
        } else if let Some(old) = self.resident.remove(&slot) {
            if let Ok(index) = self.idle_shadow_tails.slots.binary_search(&slot) {
                self.idle_shadow_tails.slots.remove(index);
                self.idle_shadow_tails.bytes -= old.tier.bytes;
                self.idle_shadow_tails.nonterminal -= usize::from(!old.tier.terminal);
            }
            self.retire(old, Retire::SourceReplaced);
        }
        while let Some(mip) = self.standby.first_mip(slot) {
            let old = self
                .standby
                .remove(slot, mip)
                .expect("indexed standby tail");
            self.retire(old, Retire::StandbyInvalid);
        }
        self.reuse.remove(&slot);
        self.pressure_deferred_reuse.remove(&slot);
        self.blocked.remove(&slot);
        self.pressure_scan.rescan();
        self.bindings.dirty.insert(slot);
        self.authored_shadow_revision += 1;
        self.lod_texture_revision += 1;
    }

    pub(crate) fn lod_material_textures_ready(&self, textures: MaterialTextures) -> bool {
        textures
            .iter()
            .all(|(_, slot)| self.resident.contains_key(&slot))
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

    fn admission_limits(&self) -> AdmissionLimits<'_> {
        AdmissionLimits {
            read_bytes: self.budgets.read_bytes,
            device_dimension: self.device_dimension,
            staging: self
                .memory
                .as_ref()
                .map(|account| (account, self.row_pitch)),
        }
    }

    fn read_window(&self) -> usize {
        if self.read_ahead {
            MAX_TEXTURE_STAGE_JOBS
        } else {
            1
        }
    }

    fn upload_window(&self) -> usize {
        self.read_window()
    }

    pub(crate) fn has_memory_standby(&self) -> bool {
        self.standby.bytes != 0
            || self.held_textures.bytes != 0
            || self.idle_shadow_tails.bytes != 0
    }

    /// Allocations that can still become this slot's sampled mip tail.
    pub(crate) fn active_images(&self, slot: usize) -> [Option<AssetId<Image>>; 2] {
        [
            self.resident.get(&slot).map(|a| a.image.id()),
            self.uploads.get(&slot).map(|j| j.stage.image.id()),
        ]
    }

    /// The main image must still be canonical in this extraction. A previous
    /// mutation can have reused the same GPU texture and view.
    pub(crate) fn white_base_color_placeholder_current(&self, images: &Assets<Image>) -> bool {
        !self.white_placeholder_tainted
            && images
                .get(AssetId::<Image>::default())
                .is_some_and(is_white_base_color_placeholder)
    }

    /// Recognize the current base-color binding of a cooked canopy source.
    pub(crate) fn shadow_mask_binding(
        &self,
        slot: usize,
        image: AssetId<Image>,
        white_placeholder_current: bool,
    ) -> Result<ForestCanopyMaskBinding, ShadowMaskBindingError> {
        if !self
            .metadata
            .get(slot)
            .is_some_and(|meta| meta.asset.format == TextureFormat::BaseColorSrgb)
        {
            return Err(ShadowMaskBindingError::Foreign);
        }
        let resident = self.resident.get(&slot);
        if let Some(tail) = resident.filter(|tail| tail.image.id() == image) {
            return tail
                .authored_bytes_current
                .then_some(ForestCanopyMaskBinding::Authored {
                    image,
                    texture: tail.gpu,
                })
                .ok_or(ShadowMaskBindingError::Tainted);
        }
        if let Some(upload) = self
            .uploads
            .get(&slot)
            .filter(|job| job.stage.image.id() == image)
        {
            return upload
                .stage
                .authored_bytes_current
                .then_some(ForestCanopyMaskBinding::Pending)
                .ok_or(ShadowMaskBindingError::Tainted);
        }
        if image == AssetId::default() && resident.is_none() {
            return white_placeholder_current
                .then_some(ForestCanopyMaskBinding::WhitePlaceholder)
                .ok_or(ShadowMaskBindingError::UntrustedPlaceholder);
        }
        Err(ShadowMaskBindingError::Foreign)
    }

    pub(crate) fn confirmed_tail(&self, slot: usize) -> Option<(AssetId<Image>, TextureId, u32)> {
        let resident = self.resident.get(&slot)?;
        Some((resident.image.id(), resident.gpu, resident.tier.mip))
    }

    pub(crate) fn tail_preparing(&self, slot: usize) -> bool {
        self.pending_for_slot(slot).is_some_and(|(_, stale)| !stale)
    }

    pub(crate) fn authored_shadow_revision(&self) -> u64 {
        self.authored_shadow_revision
    }

    pub(crate) fn shadow_tail_bytes_tainted(&self, slot: usize) -> bool {
        self.resident
            .get(&slot)
            .is_some_and(|resident| !resident.authored_bytes_current)
    }

    fn taint_authored_image(&mut self, id: AssetId<Image>) {
        if id == AssetId::default() {
            self.white_placeholder_tainted = true;
            return;
        }
        if let Some(standby) = self.standby.remove_image(id) {
            self.retire(standby, Retire::StandbyInvalid);
        }
        if let Some(upload) = self
            .uploads
            .values_mut()
            .find(|job| job.stage.image.id() == id)
        {
            upload.stage.authored_bytes_current = false;
        }
        if let Some(resident) = self
            .resident
            .values_mut()
            .find(|tail| tail.image.id() == id)
        {
            self.authored_shadow_revision += u64::from(resident.authored_bytes_current);
            resident.authored_bytes_current = false;
        }
    }

    /// Capture-only provenance from the same publication used by material binding.
    pub(crate) fn shadow_tails(&self) -> impl Iterator<Item = (&str, ResidentShadowTail)> {
        self.resident.keys().filter_map(|&slot| {
            let source = &self.metadata[slot];
            if source.asset.format != TextureFormat::BaseColorSrgb {
                return None;
            }
            let (image, texture, base_mip) = self.confirmed_tail(slot)?;
            Some((
                source.asset.id.as_str(),
                ResidentShadowTail {
                    slot,
                    image,
                    texture,
                    base_mip,
                    tail: source.layout.tail(base_mip)?,
                    digest: self.resident.get(&slot)?.digest,
                },
            ))
        })
    }

    pub fn released(&self, slot: usize) -> bool {
        !self.demands.contains_key(&slot)
            && !self.resident.contains_key(&slot)
            && self.standby.first_mip(slot).is_none()
            && !self.retired.iter().any(|a| a.tier.slot == slot)
            && !self
                .release_fences
                .iter()
                .any(|fence| fence.pending() && fence.slots.contains(&slot))
            && !self.reads.contains_key(&slot)
            && !self.uploads.contains_key(&slot)
    }

    /// Discard reusable tails of a slot without active consumer demand.
    /// `released` also waits for the queue to acknowledge the retirement.
    pub(crate) fn discard_unused(&mut self, slot: usize) {
        if self.demands.contains_key(&slot) {
            return;
        }
        if let Some(read) = self.reads.get_mut(&slot) {
            read.stale.get_or_insert(StaleReason::Withdrawn);
        }
        if let Some(upload) = self.uploads.get_mut(&slot) {
            upload.stale.get_or_insert(StaleReason::Withdrawn);
            upload.stage.discard_backing = true;
        }
        if let Some(index) = self
            .held_textures
            .slots
            .iter()
            .position(|&(held, _)| held == slot)
        {
            self.release_held_texture(index, Retire::Evict);
        }
        while let Some(mip) = self.standby.first_mip(slot) {
            let old = self
                .standby
                .remove(slot, mip)
                .expect("indexed standby tail");
            self.retire(old, Retire::StandbyDiscard);
        }
        self.reuse.remove(&slot);
        self.pressure_deferred_reuse.remove(&slot);
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.trace {
            trace.writer.flush()?;
        }
        Ok(())
    }

    /// Actual published texture tails, including those held for off-camera casters.
    pub(crate) fn shadow_resident_mips(&self) -> impl Iterator<Item = (AssetId<Image>, &str, u32)> {
        self.resident.iter().filter_map(|(&slot, a)| {
            let asset = &self.metadata[slot].asset;
            (asset.format == TextureFormat::BaseColorSrgb).then_some((
                a.image.id(),
                asset.id.as_str(),
                a.tier.mip,
            ))
        })
    }

    pub(crate) fn startup_main_targets(&self) -> impl Iterator<Item = StartupMip<'_>> {
        self.demands
            .iter()
            .filter_map(|(&slot, demand)| self.startup_target(slot, demand.main?))
    }

    pub(crate) fn startup_main_target(&self, slot: usize) -> Option<StartupMip<'_>> {
        self.startup_target(slot, self.demands.get(&slot)?.main?)
    }

    fn startup_target(&self, slot: usize, required: u32) -> Option<StartupMip<'_>> {
        let allocation = self
            .resident
            .get(&slot)
            .map(|a| (a.tier.mip, a.image.id(), a.gpu));
        Some(StartupMip {
            slot,
            id: &self.metadata.get(slot)?.asset.id,
            role: self.metadata[slot].asset.format,
            required,
            allocation,
            budget_hold: self.blocked.contains_key(&slot),
        })
    }

    fn reserved_without_fences(&self) -> u64 {
        self.resident
            .values()
            .map(|a| a.tier.bytes)
            .chain(self.retired.iter().map(|a| a.tier.bytes))
            .chain(self.reads.values().map(|j| j.tier.bytes))
            .chain(self.uploads.values().map(|j| j.tier.bytes))
            .sum::<u64>()
            + self.standby.bytes
    }

    fn pending_release_bytes(&self) -> u64 {
        self.release_fences
            .iter()
            .filter(|fence| fence.pending())
            .map(|fence| fence.bytes)
            .sum()
    }

    fn reserved(&self) -> u64 {
        self.reserved_without_fences() + self.pending_release_bytes()
    }

    fn trace_reservation(&self) -> Option<u64> {
        self.trace.as_ref().map(|_| self.reserved_without_fences())
    }

    fn note(
        &mut self,
        event: &str,
        slot: usize,
        mip: Option<u32>,
        payload: u64,
        gpu: Option<TextureId>,
    ) {
        self.note_with_reservation(
            event,
            slot,
            mip,
            payload,
            gpu,
            self.trace_reservation(),
            None,
            None,
        );
    }

    /// A group can reuse its allocation subtotal while only demand, bindings,
    /// or acknowledgements change. Queue callbacks may still complete fences.
    fn note_with_reservation(
        &mut self,
        event: &str,
        slot: usize,
        mip: Option<u32>,
        payload: u64,
        gpu: Option<TextureId>,
        reservation: Option<u64>,
        read_completed: Option<Instant>,
        stale_reason: Option<StaleReason>,
    ) {
        let Some(reservation) = reservation else {
            return;
        };
        let reserved = reservation + self.pending_release_bytes();
        let meta = &self.metadata[slot];
        let demand = self.demands.get(&slot).copied().unwrap_or_default();
        let text = |n: Option<u32>| n.map(|x| x.to_string()).unwrap_or_default();
        let (w, h, count, start, end) = mip
            .and_then(|m| meta.layout.tail(m))
            .map_or((0, 0, 0, 0, 0), |t| {
                (t.width, t.height, t.mip_count, t.range.start, t.range.end)
            });
        let read_bound =
            Vfs::range_read_bound(start..end, meta.layout.byte_len()).unwrap_or_default();
        let gpu = gpu.map(|g| format!("{g:?}")).unwrap_or_default();
        let gpu_limit = self.gpu_limit();
        let read_window = self.read_window();
        let upload_window = self.upload_window();
        let trace = self.trace.as_mut().expect("checked trace");
        let elapsed_us = trace.started.elapsed().as_micros();
        let read_completed_us = read_completed
            .map(|at| {
                at.saturating_duration_since(trace.started)
                    .as_micros()
                    .to_string()
            })
            .unwrap_or_default();
        let stale_reason = stale_reason.map_or("", StaleReason::label);
        if let Err(e) = writeln!(
            trace.writer,
            "{},{},{},{},{},{},{w},{h},{count},{start},{end},{},{read_bound},{payload},{gpu},{reserved},{},{},{read_window},{upload_window},{elapsed_us},{read_completed_us},{stale_reason}",
            self.frame,
            event,
            meta.asset.id,
            text(demand.main),
            text(demand.portal),
            text(mip),
            end - start,
            gpu_limit,
            self.budgets.read_bytes
        ) {
            self.trace_error = Some(e);
        }
    }

    pub(crate) fn apply_placement_demand(
        &mut self,
        projected: &PlacementDemand,
        forest: Option<&ForestProjectionCache>,
    ) {
        let floors =
            ForestProjectionPass::ALL.map(|pass| projected.forest_texture_pixels(pass, forest));
        let revision = projected.aggregate_revision;
        let refined_pixels = projected.texture_refinements();
        let previous = self.applied_placement_demand.as_ref();
        if previous.is_some_and(|applied| applied.matches(revision, floors, refined_pixels)) {
            return;
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.texture.demand").entered();
        let full_floors = floors.map(|floor| floor.map(Arc::as_ref));
        let full_refinement = refined_pixels.map(Arc::as_ref);
        let dirty = match previous {
            None => Err("initial"),
            // Exact and sampled projection differ even where the underlying
            // numerical pixel maximum for a slot has not changed.
            Some(old) if old.refined_pixels.is_some() != refined_pixels.is_some() => {
                Err("projection_mode")
            }
            Some(old) if old.revision == revision => {
                Ok(old.changed_slots(&[], &[], &self.lod_material_slots, floors, refined_pixels))
            }
            Some(old) => match projected.texture_source_changes_since(old.revision) {
                Some((textures, meshes)) => Ok(old.changed_slots(
                    textures,
                    meshes,
                    &self.lod_material_slots,
                    floors,
                    refined_pixels,
                )),
                _ if old.revision.checked_add(1) == Some(revision) => Err("exact_projection"),
                _ => Err("skipped_revision"),
            },
        };
        let (source, work) = match dirty {
            Ok(slots) => (
                "delta",
                self.update_changed_demands(projected, full_floors, full_refinement, slots),
            ),
            Err(reason) => (
                reason,
                self.update_demand(projected, full_floors, full_refinement),
            ),
        };
        debug!(target: "mundus_viewer::stream::demand_work", revision, source,
            visited = work.visited, changed_goals = work.changed_goals,
            removed = work.removed, "texture demand goals updated");
        self.applied_placement_demand = Some(AppliedPlacementDemand {
            revision,
            floors: floors.map(|floor| floor.cloned()),
            refined_pixels: refined_pixels.cloned(),
        });
    }

    fn update_demand(
        &mut self,
        projected: &PlacementDemand,
        forest_floors: [Option<&BTreeMap<usize, u32>>; 2],
        refined_pixels: Option<&BTreeMap<usize, u32>>,
    ) -> TextureDemandWork {
        let mut slots = BTreeSet::from_iter(projected.textures.keys().copied());
        slots.extend(self.demands.keys());
        for floor in forest_floors.into_iter().flatten() {
            slots.extend(floor.keys());
        }
        if self.lod_material_slots.len() < projected.meshes.len() {
            for (mesh, textures) in self.lod_material_slots.iter() {
                if projected.meshes.contains_key(mesh) {
                    slots.extend(textures);
                }
            }
        } else {
            for mesh in projected.meshes.keys() {
                if let Some(textures) = self.lod_material_slots.get(mesh) {
                    slots.extend(textures);
                }
            }
        }
        self.update_changed_demands(projected, forest_floors, refined_pixels, slots)
    }

    fn update_changed_demands(
        &mut self,
        projected: &PlacementDemand,
        forest_floors: [Option<&BTreeMap<usize, u32>>; 2],
        refined_pixels: Option<&BTreeMap<usize, u32>>,
        slots: BTreeSet<usize>,
    ) -> TextureDemandWork {
        let mut work = TextureDemandWork {
            visited: slots.len(),
            ..TextureDemandWork::default()
        };
        let mut changes = Vec::new();
        for slot in slots {
            let floor = forest_floors
                .into_iter()
                .flatten()
                .filter_map(|floor| floor.get(&slot).copied())
                .max();
            if let Some(next) = self.projected_demand(slot, projected, floor, refined_pixels) {
                let old = self.demands.insert(slot, next);
                if old.is_none_or(|p| (p.main, p.portal) != (next.main, next.portal)) {
                    work.changed_goals += 1;
                    changes.push((slot, next.requested()));
                }
            } else if self.demands.remove(&slot).is_some() {
                work.removed += 1;
                changes.push((slot, None));
            }
        }
        self.record_demand_changes(changes);
        work
    }

    fn projected_demand(
        &self,
        slot: usize,
        projected: &PlacementDemand,
        forest_floor: Option<u32>,
        refined_pixels: Option<&BTreeMap<usize, u32>>,
    ) -> Option<Demand> {
        let (mut main, mut portal) = projected
            .textures
            .get(&slot)
            .map_or((None, None), |pixels| (pixels.main_room(), pixels.portal));
        if let Some(meshes) = self.lod_texture_sources.get(&slot) {
            for pixels in meshes.iter().filter_map(|mesh| projected.meshes.get(mesh)) {
                // Zero pins a coarse mesh without requesting its alternative textures.
                main = main.max(pixels.main_room().filter(|&size| size > 0));
                portal = portal.max(pixels.portal.filter(|&size| size > 0));
            }
        }
        let metadata = &self.metadata[slot];
        if let (Some(radial), Some(refined), None) = (main, refined_pixels, portal)
            && let Some(coverage_mip) = metadata.coverage_mip(radial)
            && forest_floor.is_none_or(|pixels| metadata.mip(pixels) >= coverage_mip)
        {
            // A coarser mip keeps useful coverage around the eye.
            // Full projected detail is offered by the current color views.
            let visible = refined.get(&slot).copied().unwrap_or(0);
            let detail = visible.max(forest_floor.unwrap_or(0));
            return Some(Demand {
                main: Some(coverage_mip.min(metadata.mip(detail))),
                portal: None,
                pixels: radial.div_ceil(2).max(detail),
                surrounding_coverage: visible == 0 && forest_floor.is_none(),
            });
        }
        let main = main.max(forest_floor);
        let mut next = Demand::default();
        if let Some(size) = main {
            next.add(true, size, metadata.mip(size));
        }
        if let Some(size) = portal {
            next.add(false, size, metadata.mip(size));
        }
        next.requested().is_some().then_some(next)
    }

    fn record_demand_changes(&mut self, changes: Vec<(usize, Option<u32>)>) {
        // Reclamation in this update must use the current main-view demand.
        if let Some(slot) = self.minimum_coverage_claim
            && self.demands.get(&slot).is_none_or(|d| d.main.is_none())
        {
            self.clear_minimum_coverage_claim();
        }
        if !changes.is_empty() {
            self.pressure_scan.rescan();
        }
        let reservation = (!changes.is_empty())
            .then(|| self.trace_reservation())
            .flatten();
        for (slot, mip) in changes {
            self.blocked.remove(&slot);
            self.pressure_deferred_reuse.remove(&slot);
            if mip.is_some_and(|mip| {
                self.resident.get(&slot).is_none_or(|a| a.tier.mip > mip)
                    && self.standby.sufficient_mip(slot, mip).is_some()
            }) {
                self.reuse.insert(slot);
            } else {
                self.reuse.remove(&slot);
            }
            let gpu = self.resident.get(&slot).map(|a| a.gpu);
            self.note_with_reservation("demand", slot, mip, 0, gpu, reservation, None, None);
        }
    }

    fn retire(&mut self, old: Allocation, reason: Retire) {
        let Allocation {
            tier,
            image,
            gpu,
            mut memory,
            authored_bytes_current,
            ..
        } = old;
        self.authored_shadow_revision += u64::from(!authored_bytes_current);
        if let Some(lease) = &mut memory {
            lease.retire();
        }
        let (slot, mip) = (tier.slot, tier.mip);
        if matches!(
            reason,
            Retire::Evict
                | Retire::Superseded
                | Retire::OrdinaryPressure
                | Retire::ShadowPressure
                | Retire::SourceReplaced
        ) {
            self.bindings.dirty.insert(slot);
        }
        self.retired.push(Retired {
            memory,
            tier,
            image: image.id(),
            gpu,
            ordinary_pressure_frame: matches!(
                reason,
                Retire::OrdinaryPressure | Retire::StandbyPressure
            )
            .then_some(self.frame),
            unused_extracted: false,
        });
        if let Retire::StaleUpload(stale_reason) = reason {
            self.note_with_reservation(
                reason.event(),
                slot,
                Some(mip),
                0,
                Some(gpu),
                self.trace_reservation(),
                None,
                Some(stale_reason),
            );
        } else {
            self.note(reason.event(), slot, Some(mip), 0, Some(gpu));
        }
    }

    fn park_or_retire(&mut self, old: Allocation, reason: Retire, can_keep: bool) {
        if !can_keep || old.memory.is_none() || !old.authored_bytes_current {
            self.retire(old, reason);
            return;
        }
        self.bindings.dirty.insert(old.tier.slot);
        self.park(old, None);
    }

    fn park(&mut self, old: Allocation, stale_reason: Option<StaleReason>) {
        let (slot, mip, gpu) = (old.tier.slot, old.tier.mip, old.gpu);
        if let Some(replaced) = self.standby.insert(old, self.frame) {
            self.retire(replaced, Retire::StandbyDiscard);
        }
        self.note_with_reservation(
            "texture_standby",
            slot,
            Some(mip),
            0,
            Some(gpu),
            self.trace_reservation(),
            None,
            stale_reason,
        );
    }

    // A sufficient prepared tail can supply coverage without I/O or uploads.
    fn promote_reusable(&mut self) {
        if self.reuse.is_empty() && self.pressure_deferred_reuse.is_empty() {
            return;
        }
        let under_pressure = self.memory.as_ref().is_some_and(|a| a.pressure() > 0);
        if !under_pressure {
            self.reuse.append(&mut self.pressure_deferred_reuse);
        }
        while let Some(slot) = self.reuse.pop_first() {
            let Some(requested) = self.demands.get(&slot).and_then(|d| d.requested()) else {
                continue;
            };
            let Some(mip) = self.standby.sufficient_mip(slot, requested) else {
                continue;
            };
            if let Some(current) = self.resident.get(&slot) {
                if current.tier.mip <= requested {
                    continue;
                }
                if under_pressure {
                    self.pressure_deferred_reuse.insert(slot);
                    continue;
                }
            }
            self.activate_standby(slot, mip);
        }
    }

    fn activate_standby(&mut self, slot: usize, mip: u32) -> bool {
        let Some(image) = self.standby.remove(slot, mip) else {
            return false;
        };
        let gpu = image.gpu;
        if let Some(old) = self.resident.insert(slot, image) {
            self.park_or_retire(old, Retire::Superseded, true);
        } else {
            self.lod_texture_revision += u64::from(self.lod_texture_sources.contains_key(&slot));
        }
        if self.minimum_coverage_claim == Some(slot) {
            self.clear_minimum_coverage_claim();
        }
        self.bindings.dirty.insert(slot);
        self.pressure_scan.rescan();
        self.blocked.remove(&slot);
        self.note("texture_reuse", slot, Some(mip), 0, Some(gpu));
        true
    }

    fn evict_unrequested(
        &mut self,
        mask_slots: Option<(&BTreeSet<usize>, NonZeroU64)>,
        ordinary: Option<RetentionFrame<'_>>,
        stream: Option<&Stream>,
    ) {
        let mut idle = IdleShadowTails::default();
        let mut bound = HeldTextures::default();
        let mut gone = Vec::new();
        let mut candidates = Vec::new();
        let has_binding = |slot| {
            self.memory.is_some()
                && (self.bindings.by_slot.contains_key(&slot)
                    || stream.is_some_and(|stream| stream.has_forest_texture_binding(slot)))
        };
        for (&slot, tail) in &self.resident {
            if self.demands.contains_key(&slot) {
                continue;
            }
            let bytes = tail.tier.bytes;
            if tail.authored_bytes_current
                && mask_slots.is_some_and(|(slots, cap)| {
                    slots.contains(&slot) && bytes <= cap.get() - idle.bytes
                })
            {
                idle.slots.push(slot);
                idle.bytes += bytes;
                idle.nonterminal += usize::from(!tail.tier.terminal);
                continue;
            }
            if let Some(frame) = &ordinary
                && tail.authored_bytes_current
                && let Some(last_use) = tail.last_main_use
                && self.room_textures.contains(slot)
            {
                let hold = if frame.now.saturating_sub(last_use)
                    < Duration::from_millis(u64::from(frame.settings.recent_ms))
                {
                    Some(Hold::Recent)
                } else if self.metadata[slot]
                    .is_color_baseline(tail.tier.mip, frame.settings.color_baseline_max_edge)
                    && self.room_textures.opaque(slot, frame.materials)
                {
                    Some(Hold::Baseline)
                } else {
                    None
                };
                if let Some(hold) = hold {
                    candidates.push((slot, hold, last_use, bytes));
                    continue;
                }
            }
            if tail.authored_bytes_current && has_binding(slot) {
                bound.push(tail, Hold::Bound);
            } else {
                gone.push(slot);
            }
        }
        let mut held = HeldTextures::default();
        if let Some(frame) = ordinary {
            candidates.sort_unstable_by_key(|&(slot, hold, age, _)| {
                (std::cmp::Reverse((hold, age)), slot)
            });
            for (slot, hold, _, bytes) in candidates {
                let tail = &self.resident[&slot];
                if bytes <= frame.settings.retained_bytes - held.bytes {
                    held.push(tail, hold);
                } else if has_binding(slot) {
                    bound.push(tail, Hold::Bound);
                } else {
                    gone.push(slot);
                }
            }
        }
        // Preferred retention wins under pressure. Ordinary bound tails
        // stay on the existing materials until a shared owner needs space.
        held.append(bound);
        let reservation = (!held.slots.is_empty() || !idle.slots.is_empty())
            .then(|| self.trace_reservation())
            .flatten();
        if reservation.is_some() {
            for slot in idle.slots.iter().copied() {
                // Resident slots are traversed in BTreeMap order.
                if self.idle_shadow_tails.slots.binary_search(&slot).is_err() {
                    let tail = &self.resident[&slot];
                    self.note_with_reservation(
                        "shadow_tail_hold",
                        slot,
                        Some(tail.tier.mip),
                        0,
                        Some(tail.gpu),
                        reservation,
                        None,
                        None,
                    );
                }
            }
        }
        self.idle_shadow_tails = idle;
        if reservation.is_some() && !held.slots.is_empty() {
            let old: BTreeMap<_, _> = self.held_textures.slots.iter().copied().collect();
            for &(slot, hold) in &held.slots {
                if old.get(&slot) != Some(&hold) {
                    let tail = &self.resident[&slot];
                    self.note_with_reservation(
                        hold.event(),
                        slot,
                        Some(tail.tier.mip),
                        0,
                        Some(tail.gpu),
                        reservation,
                        None,
                        None,
                    );
                }
            }
        }
        self.held_textures = held;
        let can_keep = !gone.is_empty() && self.memory.as_ref().is_some_and(|a| a.pressure() == 0);
        for slot in gone {
            self.lod_texture_revision += u64::from(self.lod_texture_sources.contains_key(&slot));
            let old = self.resident.remove(&slot).expect("resident slot");
            self.park_or_retire(old, Retire::Evict, can_keep);
        }
    }

    fn mark_current_textures(&mut self, now: Duration) {
        for (&slot, demand) in &self.demands {
            if demand.main.is_some()
                && self.room_textures.contains(slot)
                && let Some(tail) = self.resident.get_mut(&slot)
            {
                tail.last_main_use = Some(now);
            }
        }
    }

    fn release_idle_shadow_tails(&mut self) {
        for slot in std::mem::take(&mut self.idle_shadow_tails).slots {
            let old = self
                .resident
                .remove(&slot)
                .expect("resident idle mask tail");
            self.retire(old, Retire::ShadowPressure);
        }
    }

    fn reclaim_memory(&mut self) {
        let pressure = self
            .memory
            .as_ref()
            .map_or(0, crate::memory::Account::pressure);
        if pressure == 0 {
            return;
        }
        if let Some(old) = self.standby.reclaim() {
            self.retire(old, Retire::StandbyPressure);
        } else if let Some(last) = self.held_textures.slots.len().checked_sub(1) {
            self.release_held_texture(last, Retire::OrdinaryPressure);
        } else if let Some(slot) = self.idle_shadow_tails.slots.pop() {
            let old = self
                .resident
                .remove(&slot)
                .expect("resident idle mask tail");
            self.idle_shadow_tails.bytes -= old.tier.bytes;
            self.idle_shadow_tails.nonterminal -= usize::from(!old.tier.terminal);
            self.retire(old, Retire::ShadowPressure);
        }
    }

    fn release_held_texture(&mut self, index: usize, reason: Retire) -> (u64, usize) {
        let (slot, _) = self.held_textures.slots.remove(index);
        self.lod_texture_revision += u64::from(self.lod_texture_sources.contains_key(&slot));
        let old = self.resident.remove(&slot).expect("resident held texture");
        let bytes = old.tier.bytes;
        let nonterminal = usize::from(!old.tier.terminal);
        self.held_textures.bytes -= bytes;
        self.held_textures.nonterminal -= nonterminal;
        self.retire(old, reason);
        (bytes, nonterminal)
    }

    fn release_idle_for_camera(
        &mut self,
        payload: u64,
        terminal: bool,
        mut capacity: GpuCapacity,
        mut other_nonterminal: usize,
        pending_can_downgrade: bool,
        phase: StreamingPhase,
    ) {
        // The shared budget bounds residency. Bound only the retirement work
        // performed per update when a large incoming tail needs headroom.
        const STANDBY_RETIREMENTS_PER_UPDATE: usize = 8;
        let mut retired_standby = 0;
        let started = Instant::now();
        while !capacity.fits(payload, terminal) {
            if started.elapsed() >= phase.allowance(TEXTURE_STAGE_BUDGET) {
                break;
            }
            if self.standby.bytes != 0 {
                if !phase.is_initial_loading() && retired_standby == STANDBY_RETIREMENTS_PER_UPDATE
                {
                    break;
                }
                let old = self.standby.reclaim().expect("charged standby tail");
                capacity.transient_free += old.tier.bytes;
                capacity.steady_free += old.tier.bytes;
                self.retire(old, Retire::StandbyPressure);
                retired_standby += 1;
                continue;
            }
            let Some(last) = self.held_textures.slots.len().checked_sub(1) else {
                self.release_idle_shadow_tails();
                break;
            };
            let (bytes, nonterminal) = self.release_held_texture(last, Retire::OrdinaryPressure);
            capacity.transient_free += bytes;
            capacity.steady_free += bytes;
            other_nonterminal -= nonterminal;
            capacity.other_can_downgrade = other_nonterminal > 0 || pending_can_downgrade;
        }
    }

    #[cfg(test)]
    fn poll_jobs(
        &mut self,
        images: &mut Assets<Image>,
        publication: Option<&mut PublicationBudget>,
    ) -> io::Result<()> {
        self.poll_jobs_in(images, publication, StreamingPhase::Gameplay)
    }

    fn poll_jobs_in(
        &mut self,
        images: &mut Assets<Image>,
        publication: Option<&mut PublicationBudget>,
        phase: StreamingPhase,
    ) -> io::Result<()> {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.texture.poll").entered();
        let under_pressure = self.memory.as_ref().is_some_and(|a| a.pressure() > 0);
        for upload in self.uploads.values_mut() {
            upload.update_staleness(
                &self.demands,
                &self.resident,
                self.demand_room,
                under_pressure,
            );
            if upload.replacement.is_some() && !upload.stage.authored_bytes_current {
                upload
                    .stale
                    .get_or_insert(StaleReason::ReplacementBytesChanged);
            }
        }
        let confirmed: Vec<_> = self
            .uploads
            .iter()
            .filter_map(|(&slot, job)| job.stage.confirmed.map(|gpu| (slot, gpu)))
            .collect();
        for (slot, gpu) in confirmed {
            let job = self.uploads.remove(&slot).expect("confirmed upload");
            let Tier { slot, mip, .. } = job.tier;
            let next = Allocation {
                memory: job.memory,
                tier: job.tier,
                image: job.stage.image,
                gpu,
                digest: job.stage.digest,
                authored_bytes_current: job.stage.authored_bytes_current,
                last_main_use: None,
            };
            if let Some(reason) = job.stale {
                // Demand no longer authorizes this upload. Keep reusable backing
                // only from immutable sources, on its original managed lease.
                if !under_pressure
                    && job.replacement.is_none()
                    && self.vfs.is_packed_snapshot()
                    && next.memory.is_some()
                    && next.authored_bytes_current
                    && !job.stage.discard_backing
                    && !self.standby.contains(slot, mip)
                    && self.resident.get(&slot).is_none_or(|a| a.tier.mip != mip)
                {
                    self.park(next, Some(reason));
                    if self
                        .demands
                        .get(&slot)
                        .and_then(|d| d.requested())
                        .is_some_and(|wanted| {
                            mip <= wanted
                                && self.resident.get(&slot).is_none_or(|a| a.tier.mip > wanted)
                        })
                    {
                        self.reuse.insert(slot);
                    }
                } else {
                    self.retire(next, Retire::StaleUpload(reason));
                }
            } else {
                self.pressure_scan.rescan();
                let tainted = !next.authored_bytes_current;
                let old = self.resident.insert(slot, next);
                let old_tainted = old.as_ref().is_some_and(|old| !old.authored_bytes_current);
                self.authored_shadow_revision += u64::from(tainted != old_tainted);
                if old.is_none() {
                    self.lod_texture_revision +=
                        u64::from(self.lod_texture_sources.contains_key(&slot));
                }
                self.bindings.dirty.insert(slot);
                let event = match &old {
                    Some(_) if job.replacement.is_some() => "downgrade_pressure",
                    Some(a) => {
                        debug_assert!(a.tier.mip > mip);
                        "upgrade"
                    }
                    None => "bind",
                };
                if let Some(old) = old {
                    self.park_or_retire(
                        old,
                        Retire::Superseded,
                        job.replacement.is_none() && !under_pressure,
                    );
                }
                if job.replacement.is_some() {
                    self.resident
                        .get_mut(&slot)
                        .and_then(|a| a.memory.as_mut())
                        .expect("pressure replacement lease")
                        .finish_replacement();
                    if mip > job.requested {
                        self.blocked.insert(slot, job.requested);
                    }
                }
                self.note(event, slot, Some(mip), 0, Some(gpu));
            }
        }

        self.staging = TextureStaging::default();
        self.poll_reads(images, publication, phase, under_pressure)
    }

    fn poll_reads(
        &mut self,
        images: &mut Assets<Image>,
        mut publication: Option<&mut PublicationBudget>,
        phase: StreamingPhase,
        under_pressure: bool,
    ) -> io::Result<()> {
        if self.reads.is_empty() {
            return Ok(());
        }
        let mut slots = [0; MAX_TEXTURE_STAGE_JOBS];
        let slots = &mut slots[..self.reads.len()];
        for (slot, &pending) in slots.iter_mut().zip(self.reads.keys()) {
            *slot = pending;
        }
        slots.sort_unstable_by_key(|slot| {
            self.demands
                .get(slot)
                .map(|&d| self.work_priority(*slot, d))
        });
        let upload_window = self.upload_window();
        let started = Instant::now();
        for &slot in slots.iter() {
            let read = self.reads.get_mut(&slot).expect("pending read");
            read.update_staleness(
                &self.demands,
                &self.resident,
                self.demand_room,
                under_pressure,
            );
            let first_main = !self.resident.contains_key(&slot)
                && self.demands.get(&slot).is_some_and(|d| d.main.is_some());
            let reserve = usize::from(self.read_ahead && !first_main);
            let may_stage = self.uploads.len() < upload_window - reserve
                && (phase.is_initial_loading()
                    || self.staging.bytes == 0
                    || (read.tier.bytes
                        <= self.budgets.read_bytes.saturating_sub(self.staging.bytes)
                        && self.staging.elapsed + started.elapsed() < TEXTURE_STAGE_BUDGET));
            // A completed task keeps its lease while waiting for staging. Stale
            // work can drain independently and never consumes an upload slot.
            if !(read.stale.is_some() || may_stage) || !read.stage.is_finished() {
                continue;
            }
            if read.stale.is_none()
                && publication
                    .as_deref_mut()
                    .is_some_and(|budget| !budget.admit(Publisher::Texture))
            {
                continue;
            }
            let apply_started = Instant::now();
            let Some(result) = block_on(poll_once(&mut read.stage)) else {
                continue;
            };
            let stale = read.stale.is_some();
            if !stale {
                self.staging.bytes += read.tier.bytes;
            }
            let result = self.finish_read(slot, result, images);
            if !stale && let Some(budget) = publication.as_deref_mut() {
                budget.record(Publisher::Texture, apply_started.elapsed());
            }
            result?;
        }
        self.staging.elapsed += started.elapsed();
        Ok(())
    }

    fn finish_read(
        &mut self,
        slot: usize,
        result: io::Result<TailRead>,
        images: &mut Assets<Image>,
    ) -> io::Result<()> {
        let job = self.reads.remove(&slot).expect("completed read");
        let Tier { slot, mip, .. } = job.tier;
        if let Some(reason) = job.stale {
            match result {
                Ok(TailRead {
                    read, completed_at, ..
                }) => self.note_with_reservation(
                    "discard_read",
                    slot,
                    Some(mip),
                    read.payload_bytes_read,
                    None,
                    self.trace_reservation(),
                    completed_at,
                    Some(reason),
                ),
                Err(error) => {
                    debug!(
                        "discard stale texture {}: {error}",
                        self.metadata[slot].asset.id
                    );
                    self.note_with_reservation(
                        "discard_read_error",
                        slot,
                        Some(mip),
                        0,
                        None,
                        self.trace_reservation(),
                        None,
                        Some(reason),
                    );
                }
            }
            return Ok(());
        }
        let TailRead {
            read,
            digest,
            completed_at,
        } = result?;
        let tail = self.metadata[slot].layout.tail(mip).expect("scheduled mip");
        let image = images.add(tail::image_from_tail(&tail, read.bytes));
        #[cfg(feature = "tracy")]
        {
            let _milestone = info_span!(
                target: "mundus_texture_publication",
                "texture.image.stage",
                image = ?image.id()
            )
            .entered();
        }
        let previous = self.uploads.insert(
            slot,
            Job {
                memory: job.memory,
                tier: job.tier,
                requested: job.requested,
                replacement: job.replacement,
                stale: None,
                stage: Upload {
                    image,
                    confirmed: None,
                    digest,
                    authored_bytes_current: true,
                    discard_backing: false,
                },
            },
        );
        debug_assert!(previous.is_none());
        self.note_with_reservation(
            "read",
            slot,
            Some(mip),
            read.payload_bytes_read,
            None,
            self.trace_reservation(),
            completed_at,
            None,
        );
        Ok(())
    }

    fn work_priority(&self, slot: usize, demand: Demand) -> (u8, std::cmp::Reverse<u32>, usize) {
        let phase = if demand.main.is_none() {
            4
        } else if self.resident.contains_key(&slot) {
            if demand.surrounding_coverage { 3 } else { 2 }
        } else if self.metadata[slot].asset.format == TextureFormat::BaseColorSrgb {
            0
        } else {
            1
        };
        (phase, std::cmp::Reverse(demand.pixels), slot)
    }

    fn pending_for_slot(&self, slot: usize) -> Option<(u32, bool)> {
        self.reads
            .get(&slot)
            .map(|job| (job.tier.mip, job.stale.is_some()))
            .or_else(|| {
                self.uploads
                    .get(&slot)
                    .map(|job| (job.tier.mip, job.stale.is_some()))
            })
    }

    #[cfg(test)]
    fn schedule(&mut self) {
        self.schedule_in(StreamingPhase::Gameplay);
    }

    fn schedule_in(&mut self, phase: StreamingPhase) {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.texture.schedule").entered();
        self.clear_minimum_coverage_claim();
        let mut speculative = !self.reads.is_empty() || !self.uploads.is_empty();
        let read_window = self.read_window();
        if self.reads.len() >= read_window
            || (speculative && !self.read_ahead)
            || self.device_dimension == 0
            || self.reads.values().any(|j| j.replacement.is_some())
            || self.uploads.values().any(|j| j.replacement.is_some())
        {
            return;
        }
        if self.schedule_minimum_coverage() {
            return;
        }
        if !speculative && self.schedule_pressure_replacement() {
            return;
        }
        // Projection requests a minimum quality. A finer resident image
        // already contains the requested tail and lets sampling choose its mip.
        let mut order: Vec<_> = self
            .demands
            .iter()
            .filter(|&(&slot, &demand)| {
                demand.requested().is_some_and(|requested| {
                    self.resident
                        .get(&slot)
                        .is_none_or(|a| a.tier.mip > requested)
                })
            })
            .map(|(&slot, &demand)| (self.work_priority(slot, demand), demand))
            .collect();
        if order.is_empty() {
            return;
        }
        order.sort_unstable_by_key(|&(priority, _)| priority);
        let allows_growth = self
            .memory
            .as_ref()
            .is_none_or(crate::memory::Account::allows_growth);
        let mut transient_free = self.memory.as_ref().map_or_else(
            || self.budgets.gpu_bytes.saturating_sub(self.reserved()),
            crate::memory::Account::free,
        );
        if !allows_growth && transient_free < MIN_TERMINAL_BYTES {
            return;
        }
        let reclaiming: u64 = if self.room_textures.has_owner() || self.memory.is_some() {
            self.retired
                .iter()
                .filter(|tail| {
                    tail.ordinary_pressure_frame.is_some_and(|frame| {
                        self.frame.saturating_sub(frame) <= ORDINARY_PRESSURE_ACK_FRAMES
                    })
                })
                .map(|tail| tail.tier.bytes)
                .sum()
        } else {
            0
        };
        let resident_bytes =
            self.resident.values().map(|a| a.tier.bytes).sum::<u64>() + self.standby.bytes;
        // Either the current image or its pending replacement may survive (the
        // latter can still go stale). Preserve terminal headroom in both cases.
        let pending_tiers = self
            .reads
            .values()
            .map(|j| &j.tier)
            .chain(self.uploads.values().map(|j| &j.tier));
        let mut pending_growth: u64 = pending_tiers
            .clone()
            .map(|tier| {
                tier.bytes
                    .saturating_sub(self.resident.get(&tier.slot).map_or(0, |a| a.tier.bytes))
            })
            .sum();
        let mut pending_can_downgrade = pending_tiers.clone().any(|tier| !tier.terminal);
        let can_downgrade = self.resident.values().filter(|a| !a.tier.terminal).count();
        let started = Instant::now();
        let mut scheduled_bytes = 0_u64;
        let mut main_pending = false;
        for ((_, _, slot), demand) in order {
            if self.reads.len() >= read_window
                || (scheduled_bytes != 0
                    && started.elapsed() >= phase.allowance(TEXTURE_STAGE_BUDGET))
                || (main_pending && demand.main.is_none())
            {
                break;
            }
            let desired = demand.requested().expect("active demand");
            let previous = self.resident.get(&slot);
            let current = previous.map(|a| a.tier.mip);
            let first_main = current.is_none() && demand.main.is_some();
            if !first_main && self.read_ahead && self.reads.len() + 1 >= read_window {
                break;
            }
            if !allows_growth && current.is_some() {
                if current.is_some_and(|mip| mip > desired)
                    && self.blocked.insert(slot, desired) != Some(desired)
                {
                    self.note("budget_hold", slot, Some(desired), 0, None);
                }
                continue;
            }
            if let Some((mip, stale)) = self.pending_for_slot(slot) {
                // Let independent main requests progress, while a changing or
                // limited main tail still blocks lower-priority portal work.
                if stale || mip > desired {
                    if demand.main.is_none() {
                        break;
                    }
                    main_pending = true;
                }
                continue;
            }
            let meta = &self.metadata[slot];
            // The old image and pending retirements occupy the transient budget.
            // After the swap, this slot owns only the new allocation.
            let old_bytes = previous.map_or(0, |a| a.tier.bytes);
            let active_can_downgrade =
                can_downgrade - usize::from(previous.is_some_and(|a| !a.tier.terminal));
            let steady_free = self
                .gpu_limit()
                .saturating_sub(resident_bytes - old_bytes + pending_growth);
            let capacity = GpuCapacity {
                transient_free,
                steady_free,
                other_can_downgrade: active_can_downgrade > 0 || pending_can_downgrade,
            };
            let purpose = if speculative || (current.is_none() && demand.main.is_some()) {
                StagingPurpose::Ordinary
            } else {
                StagingPurpose::CurrentDemand {
                    resident_mip: current,
                }
            };
            let selected = admit_for(
                meta.layout,
                desired,
                capacity,
                self.admission_limits(),
                purpose,
            );
            let idle_bytes =
                self.idle_shadow_tails.bytes + self.held_textures.bytes + self.standby.bytes;
            let idle_nonterminal =
                self.idle_shadow_tails.nonterminal + self.held_textures.nonterminal;
            if (idle_bytes > 0 || reclaiming > 0)
                && selected.as_ref().is_none_or(|a| a.mip != desired)
            {
                let with_reclaims = GpuCapacity {
                    transient_free: transient_free + reclaiming,
                    ..capacity
                };
                let without_idle = GpuCapacity {
                    transient_free: with_reclaims.transient_free + idle_bytes,
                    steady_free: steady_free + idle_bytes,
                    other_can_downgrade: active_can_downgrade > idle_nonterminal
                        || pending_can_downgrade,
                };
                if let Some(better) =
                    admit(meta.layout, desired, without_idle, self.admission_limits()).filter(|a| {
                        (a.mip == desired || !speculative)
                            && selected.as_ref().is_none_or(|held| held.mip > a.mip)
                            && current.is_none_or(|old| old > a.mip)
                    })
                {
                    // Retired space is potential admission only. The physical
                    // grant remains charged until RenderAssets releases it.
                    self.release_idle_for_camera(
                        better.payload,
                        better.terminal,
                        with_reclaims,
                        active_can_downgrade,
                        pending_can_downgrade,
                        phase,
                    );
                    return;
                }
            }
            if speculative && selected.as_ref().is_none_or(|a| a.mip != desired) {
                if self
                    .admission_limits()
                    .tails(meta.layout, desired)
                    .next()
                    .is_some_and(|tail| tail.mip == desired)
                {
                    // In-flight allocations can temporarily block this lead.
                    // Do not consume its backing on a lower-priority request.
                    return;
                }
                main_pending |= demand.main.is_some();
                continue;
            }
            // Keep the current tier when an upgrade cannot fit beside it.
            if selected
                .as_ref()
                .is_none_or(|a| current.is_some_and(|old| old <= a.mip))
            {
                if self.blocked.insert(slot, desired) != Some(desired) {
                    self.note("budget_hold", slot, Some(desired), 0, None);
                }
                if !speculative
                    && current.is_none()
                    && demand.main.is_some()
                    && let Some(minimum) = self.minimum_coverage_admission(slot)
                {
                    // A GPU fitting in the ordinary allowance can still need
                    // unified memory reclaimed before its host staging fits.
                    if !self.request_minimum_coverage(slot, demand, minimum) {
                        self.schedule_pressure_replacement();
                    }
                    return;
                }
                continue;
            }
            let selected = selected.expect("admissible tier");
            if self.activate_standby(slot, selected.mip) {
                return;
            }
            if !phase.is_initial_loading()
                && selected.read_bound > self.budgets.read_bytes.saturating_sub(scheduled_bytes)
            {
                main_pending |= demand.main.is_some();
                continue;
            }
            let memory = if let Some(account) = &self.memory {
                let staged = selected
                    .staging
                    .as_ref()
                    .expect("managed admission stages bytes");
                let lease = if current.is_none() && demand.main.is_some() {
                    account.reserve_coverage_staged(
                        selected.payload,
                        staged.host_peak,
                        staged.upload,
                    )
                } else {
                    account.reserve_staged(selected.payload, staged.host_peak, staged.upload)
                };
                let Some(lease) = lease else {
                    return;
                };
                Some(lease)
            } else {
                None
            };
            scheduled_bytes += selected.read_bound;
            pending_growth += selected.payload.saturating_sub(old_bytes);
            pending_can_downgrade |= !selected.terminal;
            if demand.main.is_some() && selected.mip != desired {
                main_pending = true;
            }
            let payload = selected.payload;
            self.start_read(slot, desired, selected, memory, None);
            transient_free = self.memory.as_ref().map_or_else(
                || transient_free.saturating_sub(payload),
                crate::memory::Account::free,
            );
            speculative = true;
        }
    }

    fn schedule_minimum_coverage(&mut self) -> bool {
        let Some(account) = &self.memory else {
            return false;
        };
        if account.allows_growth() && account.coverage_free() >= 2 * MAX_TERMINAL_BYTES {
            return false;
        }
        let coverage = self
            .demands
            .iter()
            .filter(|(slot, demand)| {
                demand.main.is_some()
                    && !self.resident.contains_key(slot)
                    && self.pending_for_slot(**slot).is_none()
            })
            .filter_map(|(&slot, demand)| {
                Some((slot, *demand, self.minimum_coverage_admission(slot)?))
            })
            .min_by_key(|(slot, demand, _)| self.work_priority(*slot, *demand));
        let Some((slot, demand, minimum)) = coverage else {
            return false;
        };
        self.request_minimum_coverage(slot, demand, minimum)
    }

    fn minimum_coverage_admission(&self, slot: usize) -> Option<Admission> {
        self.memory.as_ref()?;
        let layout = self.metadata[slot].layout;
        let limits = self.admission_limits();
        let minimum = limits.tails(layout, layout.mip_count() - 1).next()?;
        if self.standby.contains(slot, minimum.mip) {
            Some(minimum)
        } else {
            limits.stage(layout, minimum, StagingPurpose::Coverage)
        }
    }

    fn request_minimum_coverage(
        &mut self,
        slot: usize,
        demand: Demand,
        minimum: Admission,
    ) -> bool {
        if self.activate_standby(slot, minimum.mip) {
            return true;
        }
        let account = self.memory.as_ref().expect("managed coverage");
        let staged = minimum
            .staging
            .as_ref()
            .expect("managed admission stages bytes");
        account.set_staged_coverage_need(Some((minimum.payload, staged.host_peak)));
        let Some(lease) =
            account.reserve_coverage_staged(minimum.payload, staged.host_peak, staged.upload)
        else {
            self.minimum_coverage_claim = Some(slot);
            return false;
        };
        // A successful coverage grant consumes this account's broker claim.
        self.minimum_coverage_claim = None;
        self.start_read(
            slot,
            demand.requested().expect("active primary demand"),
            minimum,
            Some(lease),
            None,
        );
        true
    }

    fn clear_minimum_coverage_claim(&mut self) {
        if self.minimum_coverage_claim.take().is_some() {
            self.memory
                .as_ref()
                .expect("managed coverage")
                .set_staged_coverage_need(None);
        }
    }

    fn start_read(
        &mut self,
        slot: usize,
        requested: u32,
        admission: Admission,
        memory: Option<crate::memory::Lease>,
        replacement: Option<PressureReplacement>,
    ) {
        let Admission {
            mip,
            tail,
            payload: bytes,
            read_bound,
            terminal,
            ..
        } = admission;
        let meta = &self.metadata[slot];
        let key = meta.asset.key.clone();
        let len = meta.layout.byte_len();
        let vfs = self.vfs.clone();
        let delay = self.delay;
        let trace = self.trace.is_some();
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.texture.read").entered();
            let read = crate::residency::read_range(&vfs, &key, tail.range, len, read_bound)?;
            let digest = blake3::hash(&read.bytes);
            Ok(TailRead {
                read,
                digest,
                completed_at: trace.then(Instant::now),
            })
        });
        if replacement.is_none() {
            self.blocked.remove(&slot);
        }
        debug_assert!(self.pending_for_slot(slot).is_none());
        self.reads.insert(
            slot,
            Job {
                memory,
                tier: Tier {
                    slot,
                    mip,
                    bytes,
                    terminal,
                },
                requested,
                replacement,
                stale: None,
                stage: task,
            },
        );
        let event = if replacement.is_some() {
            "request_pressure_downgrade"
        } else if requested == mip {
            "request"
        } else {
            "request_limited"
        };
        self.note(event, slot, Some(mip), 0, None);
    }

    fn bind(
        &mut self,
        stream: &mut Stream,
        main_room: &str,
        materials: &mut Assets<StandardMaterial>,
    ) {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.texture.bind").entered();
        self.bindings.refresh(stream, main_room);
        let reservation = (!self.bindings.dirty.is_empty())
            .then(|| self.trace_reservation())
            .flatten();
        while let Some(slot) = self.bindings.dirty.pop_first() {
            let bindings = self.bindings.by_slot.get(&slot).map_or(0, Vec::len);
            for i in 0..bindings {
                let binding = self.bindings.by_slot[&slot][i];
                if self.bind_slot(slot, binding.role, binding.material, materials) {
                    let allocation = self.resident.get(&slot);
                    let event = match (allocation.is_some(), binding.main) {
                        (true, true) => "material_main",
                        (true, false) => "material_portal",
                        (false, true) => "fallback_main",
                        (false, false) => "fallback_portal",
                    };
                    self.note_with_reservation(
                        event,
                        slot,
                        allocation.map(|a| a.tier.mip),
                        0,
                        allocation.map(|a| a.gpu),
                        reservation,
                        None,
                        None,
                    );
                }
            }
            for (role, material) in stream.forest_texture_bindings(slot) {
                self.bind_slot(slot, role, material, materials);
            }
        }
    }

    pub(crate) fn bind_forest_material(
        &self,
        textures: MaterialTextures,
        material: AssetId<StandardMaterial>,
        materials: &mut Assets<StandardMaterial>,
    ) {
        for (role, slot) in textures.iter() {
            self.bind_slot(slot, role, material, materials);
        }
    }

    fn bind_slot(
        &self,
        slot: usize,
        role: TextureFormat,
        material: AssetId<StandardMaterial>,
        materials: &mut Assets<StandardMaterial>,
    ) -> bool {
        debug_assert_eq!(self.metadata[slot].asset.format, role);
        let image = self.resident.get(&slot).map(|a| &a.image);
        let wanted = image
            .map(Handle::id)
            .or_else(|| (role == TextureFormat::BaseColorSrgb).then(AssetId::default));
        if materials
            .get(material)
            .and_then(|m| material_image(m, role))
            .map(Handle::id)
            != wanted
            && let Some(mut mat) = materials.get_mut(material)
        {
            bind_material_image(&mut mat, role, image.cloned());
            #[cfg(feature = "tracy")]
            if let Some(image) = image {
                let _milestone = info_span!(
                    target: "mundus_texture_publication",
                    "texture.material.bind",
                    material = ?material,
                    image = ?image.id()
                )
                .entered();
            }
            return true;
        }
        false
    }
}

pub fn update(
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    projected: Res<PlacementDemand>,
    forest: Option<Res<ForestProjectionCache>>,
    retention: Res<TextureRetention>,
    time: Res<Time<Real>>,
    mut textures: ResMut<TextureStream>,
    mut publication: Option<ResMut<PublicationBudget>>,
    phase: Option<Res<StreamingPhase>>,
    room_transforms: Query<&GlobalTransform>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.texture").entered();
    let phase = phase.as_deref().copied().unwrap_or_default();
    textures.frame += 1;
    let ordinary = retention.enabled().then_some(RetentionFrame {
        settings: *retention,
        now: time.elapsed(),
        materials: &materials,
    });
    let source = stream.texture_retention_owner(&pilot.space);
    let stream_state = &mut *textures;
    stream_state.demand_room = source.map(|(root, revision, _)| (root, revision));
    stream_state.room_textures.select(
        ordinary.as_ref().and(source),
        stream
            .texture_bindings()
            .map(|(space, slot, _, material)| (slot, space == pilot.space, material)),
        &mut stream_state.resident,
    );
    textures.apply_placement_demand(&projected, forest.as_deref());
    textures.bindings.refresh(&stream, &pilot.space);
    let mask_slots = textures.shadow_tail_retention.as_ref().and_then(|request| {
        let (room, placements) = stream.placement_page_source(&pilot.space)?;
        (room == request.room
            && Arc::ptr_eq(placements, &request.placements)
            && stream.exterior_sun(&pilot.space) == Some(request.sun)
            && room_transforms
                .get(room)
                .is_ok_and(|root| root.to_matrix() == Mat4::IDENTITY))
        .then(|| (request.slots.clone(), request.bytes))
    });
    textures.evict_unrequested(
        mask_slots
            .as_ref()
            .map(|(slots, cap)| (slots.as_ref(), *cap)),
        ordinary,
        Some(&stream),
    );
    if let Err(error) = textures.poll_jobs_in(&mut images, publication.as_deref_mut(), phase) {
        error!("texture streaming: {error}");
        exit.write(AppExit::error());
        return;
    }
    textures.promote_reusable();
    if retention.enabled() {
        textures.mark_current_textures(time.elapsed());
    }
    textures.reclaim_memory();
    if textures.has_memory_standby() {
        // Under pressure the camera may release held tails. Clear their
        // material handles in this update so the normal GPU fences can drain.
        textures.schedule_in(phase);
        textures.bind(&mut stream, &pilot.space, &mut materials);
    } else {
        textures.bind(&mut stream, &pilot.space, &mut materials);
        textures.schedule_in(phase);
    }
    if let Some(error) = textures.trace_error.take() {
        error!("texture trace: {error}");
        exit.write(AppExit::error());
    }
}

/// Let reads that finished during the rest of Update use its unspent
/// handoff allowance before image asset events are released for extraction.
pub(crate) fn stage_completed_reads(
    mut textures: ResMut<TextureStream>,
    mut publication: Option<ResMut<PublicationBudget>>,
    phase: Option<Res<StreamingPhase>>,
    mut images: ResMut<Assets<Image>>,
    mut exit: MessageWriter<AppExit>,
) {
    let phase = phase.as_deref().copied().unwrap_or_default();
    if !textures.read_ahead
        || textures.reads.is_empty()
        || (!phase.is_initial_loading()
            && (textures.staging.bytes >= textures.budgets.read_bytes
                || textures.staging.elapsed >= TEXTURE_STAGE_BUDGET))
    {
        return;
    }
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.texture.late_stage").entered();
    let under_pressure = textures.memory.as_ref().is_some_and(|a| a.pressure() > 0);
    if let Err(error) = textures.poll_reads(
        &mut images,
        publication.as_deref_mut(),
        phase,
        under_pressure,
    ) {
        error!("texture streaming: {error}");
        exit.write(AppExit::error());
    }
}

/// Revokes tail or placeholder trust before render extraction can consume it.
pub(crate) fn track_authored_image_changes(
    mut events: MessageReader<AssetEvent<Image>>,
    mut textures: ResMut<TextureStream>,
) {
    for event in events.read() {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = *event {
            textures.taint_authored_image(id);
        }
    }
}

pub fn observe_gpu(
    mut world: ResMut<MainWorld>,
    extracted: Res<ExtractedAssets<GpuImage>>,
    images: Res<RenderAssets<GpuImage>>,
    device: Res<RenderDevice>,
    adapter: Option<Res<RenderAdapter>>,
    queue: Res<bevy::render::renderer::RenderQueue>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.texture").entered();
    let mut textures = world.resource_mut::<TextureStream>();
    textures.device_dimension = device.limits().max_texture_dimension_2d;
    let row_pitch = match adapter {
        Some(adapter) if adapter.is_changed() => TextureRowPitch::for_adapter(&adapter),
        Some(_) => textures.row_pitch,
        None => TextureRowPitch::FALLBACK,
    };
    if row_pitch != textures.row_pitch {
        textures.row_pitch = row_pitch;
        textures.pressure_scan = PressureScan::default();
    }
    let confirmed: Vec<_> = textures
        .uploads
        .values()
        .filter(|job| job.stage.confirmed.is_none())
        .filter_map(|job| {
            let gpu = images.get(job.stage.image.id())?;
            let tail = textures.metadata[job.tier.slot].layout.tail(job.tier.mip)?;
            Some((
                job.tier.slot,
                job.tier.mip,
                gpu.texture.id(),
                tail::matches_tail(gpu, &tail),
            ))
        })
        .collect();
    let mut completed_uploads = Vec::new();
    let mut invalid_descriptor = false;
    let reservation = (!confirmed.is_empty())
        .then(|| textures.trace_reservation())
        .flatten();
    for (slot, mip, id, valid) in confirmed {
        let upload = textures.uploads.get_mut(&slot).expect("observed upload");
        if !valid && upload.replacement.is_none() {
            invalid_descriptor = true;
        } else if !valid {
            warn!(slot, mip, "discarding an invalid GPU texture replacement");
        }
        // A stale or invalid upload still needs its upload staging and GPU
        // allocation accounted through the respective completion fences.
        if !valid {
            upload
                .stale
                .get_or_insert(StaleReason::GpuDescriptorInvalid);
            upload.stage.discard_backing = true;
        }
        upload.stage.confirmed = Some(id);
        if let Some(lease) = &mut upload.memory {
            // Render-only images have no retained CPU sidecar.
            completed_uploads.extend(lease.confirm_upload(0, 0));
        }
        let event = if valid { "gpu_ready" } else { "gpu_invalid" };
        textures.note_with_reservation(
            event,
            slot,
            Some(mip),
            0,
            Some(id),
            reservation,
            None,
            None,
        );
    }
    // Retired IDs have all been observed as live GpuImages before entering this list.
    textures.release_fences.retain(ReleaseFence::pending);
    let mut released = Vec::new();
    for i in (0..textures.retired.len()).rev() {
        let old = &mut textures.retired[i];
        // Modified assets may temporarily be absent while the renderer retries
        // preparation. Unused is decisive after PrepareAssets has processed it.
        let may_release = old.memory.is_none() || old.unused_extracted;
        old.unused_extracted |= extracted.removed.contains(&old.image);
        if may_release && images.get(old.image).is_none() {
            released.push(textures.retired.swap_remove(i));
        }
    }
    let acknowledged = (!released.is_empty()).then(|| {
        let done = Arc::new(AtomicBool::new(false));
        textures.release_fences.push(ReleaseFence {
            slots: released.iter().map(|tail| tail.tier.slot).collect(),
            bytes: released.iter().map(|tail| tail.tier.bytes).sum(),
            done: done.clone(),
        });
        let reservation = textures.trace_reservation();
        for tail in &released {
            textures.note_with_reservation(
                "gpu_release",
                tail.tier.slot,
                Some(tail.tier.mip),
                0,
                Some(tail.gpu),
                reservation,
                None,
                None,
            );
        }
        done
    });
    if !completed_uploads.is_empty() || acknowledged.is_some() {
        queue.on_submitted_work_done(move || {
            drop((completed_uploads, released));
            if let Some(done) = acknowledged {
                done.store(true, Ordering::Release);
            }
        });
    }
    if invalid_descriptor {
        error!("GPU texture descriptor differs from requested mip tail");
        world.write_message(AppExit::error());
    }
}
