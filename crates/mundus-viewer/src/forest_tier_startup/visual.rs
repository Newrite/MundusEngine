//! Current regional visual products prepared by the ordinary mesh allocator.

use std::{
    collections::{BTreeMap, HashSet},
    num::NonZeroU32,
    ops::Bound::{Excluded, Unbounded},
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bevy::{
    asset::{AssetEventSystems, RenderAssetUsages},
    material::OpaqueRendererMethod,
    mesh::{Indices, Mesh},
    pbr::DeferredMeshPipelineWarmup,
    prelude::*,
    render::{
        Extract, ExtractSchedule, MainWorld, RenderApp,
        mesh::{
            RenderMesh, RenderMeshBufferInfo,
            allocator::{
                ManagedMeshPriority, ManagedMeshUpload, ManagedMeshUploadStatus, MeshAllocator,
            },
        },
        render_asset::{AssetExtractionSystems, ExtractedAssets, RenderAssets},
        render_resource::{IndexFormat, PrimitiveTopology},
        renderer::{RenderDevice, RenderQueue},
        sync_world::RenderEntity,
    },
    tasks::{AsyncComputeTaskPool, Task, block_on, poll_once},
};
use mundus_cook::hlod::forest_visual::{VisualForestInput, encode_product};
use mundus_vfs::Vfs;
use mundus_world::{
    Bounds, PlacementPages, WorldError,
    hlod::{
        HlodLevel, HlodNode, HlodRequest,
        forest_geometry::ForestGeometry,
        forest_visual::geometry::VisualForestMesh,
        node_packet::{
            NodeChildMembership,
            tier::{NodeTierPlan, NodeTierSlab},
        },
        selection::HlodDistance,
    },
};

mod catalogue;
mod retention;
pub(crate) use retention::CoarseRetentionMode;

use super::{CurrentForestTiers, PreparedForest};
use crate::frame_budget::StreamingPhase;
use crate::{
    config::forest_lod::RegionalLodBands,
    forest_spatial::ForestTierScope,
    forest_view::frontier::ForestPreparationIntent,
    frame_budget::FrameBudget,
    geometry::{
        MeshStream, NATIVE_RECLAIM_PROBES_PER_EXTRACT, NativeMeshBacking, native_mesh_backing,
        native_mesh_ready,
    },
    memory::{Account, BackingKind, Consumer, Lease, Memory},
    texture::TextureStream,
};

const VERTEX_BYTES: u64 = size_of::<[f32; 10]>() as u64;
const RETRY_DELAY: Duration = Duration::from_millis(250);
// Leave the existing hard fallback unchanged. Pending work must report
// forward progress within a shorter interval to continue deferring stock.
const MAX_COARSE_COLOR_LEAD: Duration = Duration::from_millis(250);
const COLOR_LEAD_PROGRESS_WINDOW: Duration = Duration::from_millis(100);
type ProductKey = (HlodNode, [u8; 32]);

/// Main-eye regional eligibility precedes any check of product readiness.
pub(crate) fn eligible_regional_color_distance(
    node: HlodNode,
    bounds: Bounds,
    eye_position: [f32; 3],
    bands: RegionalLodBands,
    was_regional: bool,
) -> Option<HlodDistance> {
    let band = bands.band(node.level())?;
    let distance = HlodDistance::to_bounds(eye_position, bounds).ok()?;
    band.wants_proxy(distance, was_regional).then_some(distance)
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Coverage {
    request: HlodRequest,
    membership: NodeChildMembership,
}

impl From<&NodeTierPlan> for Coverage {
    fn from(plan: &NodeTierPlan) -> Self {
        Self {
            request: plan.request(),
            membership: plan.membership(),
        }
    }
}

#[derive(Clone)]
struct Authority {
    live: Arc<AtomicBool>,
    editor: Option<(Arc<AtomicU64>, u64)>,
}

impl Authority {
    fn current(&self) -> bool {
        self.live.load(Ordering::Acquire)
            && self
                .editor
                .as_ref()
                .is_none_or(|(authority, captured)| authority.load(Ordering::Acquire) == *captured)
    }
}

pub(crate) struct ReadyProduct {
    pub(crate) mesh: Handle<Mesh>,
    pub(crate) material: Handle<StandardMaterial>,
    pub(crate) origin: [f32; 3],
    pub(crate) bounds: Bounds,
    pub(crate) identity: [u8; 32],
    pub(crate) draws: Arc<[usize]>,
    pub(crate) source_rows: u32,
    pub(crate) index_count: NonZeroU32,
    coverage: Coverage,
    authority: Authority,
    backing_live: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DiscoveryProduct {
    Unavailable,
    Working,
    Waiting,
    Retryable,
    Ready([u8; 32], AssetId<Mesh>),
}

impl ReadyProduct {
    pub(crate) fn current(&self) -> bool {
        self.authority.current() && self.backing_live.load(Ordering::Acquire)
    }
}

#[derive(Resource)]
pub(crate) struct VisualForestProducts {
    scope: Option<ForestTierScope>,
    authority: Authority,
    wanted: HashSet<HlodNode>,
    selected: HashSet<HlodNode>,
    workers: BTreeMap<HlodNode, Worker>,
    planned_source: Weak<PlacementPages>,
    early: catalogue::EarlyColors,
    predictive_acquisition: bool,
    retention: retention::Retention,
    stock_leads: BTreeMap<HlodNode, CoarseColorLead>,
    uploads: BTreeMap<HlodNode, Upload>,
    ready: BTreeMap<HlodNode, Arc<ReadyProduct>>,
    residents: BTreeMap<ProductKey, Resident>,
    unavailable: HashSet<HlodNode>,
    retry: BTreeMap<HlodNode, Retry>,
    retiring: Vec<Retiring>,
    material: Handle<StandardMaterial>,
    account: Account,
    observed_device: bool,
    backing_revision: u64,
    progress_revision: u64,
    native_reclaim: NativeReclaim,
}

#[derive(Clone)]
struct Metadata {
    node: HlodNode,
    origin: [f32; 3],
    bounds: Bounds,
    identity: [u8; 32],
    draws: Arc<[usize]>,
    source_rows: u32,
    index_count: NonZeroU32,
    vertices: u32,
}

enum Preparation {
    Ready {
        coverage: Coverage,
        data: Metadata,
        mesh: Mesh,
        cpu: Lease,
        gpu: Lease,
    },
    Resident {
        coverage: Coverage,
        identity: [u8; 32],
        draws: Arc<[usize]>,
        source_rows: u32,
    },
    Unavailable,
    Deferred(RetryCause),
}

enum RetryCause {
    Cooldown,
    Scratch(u64),
    Capacity(WorkCharge),
}

#[derive(Clone, Copy, Debug, Default)]
struct WorkCharge {
    gpu_bytes: u64,
    host_peak: u64,
}

impl WorkCharge {
    fn fits(self, gpu_free: impl FnOnce() -> u64, host_headroom: impl FnOnce(u64) -> u64) -> bool {
        (self.gpu_bytes == 0 || self.gpu_bytes <= gpu_free())
            && (self.host_peak == 0 || self.host_peak <= host_headroom(self.gpu_bytes))
    }
}

struct Retry {
    after: Instant,
    scratch_min: u64,
    charge: WorkCharge,
}

impl Retry {
    fn allows_work(&mut self, now: Instant, account: &Account) -> bool {
        if now < self.after {
            return false;
        }
        let fits = self
            .charge
            .fits(|| account.free(), |gpu| account.host_headroom(gpu, false));
        if !fits {
            self.after = now + RETRY_DELAY;
        }
        fits
    }
}

/// Authenticated donor membership available before ordinary render preparation.
/// This is a planning input. It cannot satisfy any rendering pass's readiness.
pub(crate) struct PlannedForestColor {
    slab: Arc<NodeTierSlab>,
}

impl PlannedForestColor {
    pub(crate) fn slab(&self) -> &Arc<NodeTierSlab> {
        &self.slab
    }
}

struct CoarseColorLead {
    cells: BTreeMap<[i128; 2], PlannedForestColor>,
    progress: ColorLeadProgress,
    current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ColorLeadStage {
    Preparing,
    Uploading,
    Ready,
    Canonical,
    Nominated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorLeadEnd {
    Rejected,
    LifetimeExpired,
    ProgressStalled,
}

struct ColorLeadProgress {
    started: Instant,
    advanced: Instant,
    stage: ColorLeadStage,
    rejected: bool,
}

impl ColorLeadProgress {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            advanced: now,
            stage: ColorLeadStage::Preparing,
            rejected: false,
        }
    }

    fn current(&self, now: Instant) -> bool {
        self.ended(now).is_none()
    }

    fn ended(&self, now: Instant) -> Option<ColorLeadEnd> {
        if self.rejected {
            Some(ColorLeadEnd::Rejected)
        } else if now.duration_since(self.started) >= MAX_COARSE_COLOR_LEAD {
            Some(ColorLeadEnd::LifetimeExpired)
        } else if now.duration_since(self.advanced) >= COLOR_LEAD_PROGRESS_WINDOW {
            Some(ColorLeadEnd::ProgressStalled)
        } else {
            None
        }
    }

    fn advance(&mut self, stage: ColorLeadStage, now: Instant) {
        if stage > self.stage && self.current(now) {
            self.stage = stage;
            self.advanced = now;
        }
    }
}

struct Worker {
    authority: Authority,
    retained: bool,
    receipt: Option<Arc<retention::WorkReceipt>>,
    task: Task<Result<Preparation, WorldError>>,
}

struct Upload {
    coverage: Coverage,
    retained: bool,
    receipt: Option<Arc<retention::WorkReceipt>>,
    authority: Authority,
    data: Metadata,
    mesh: Handle<Mesh>,
    cpu: Lease,
    gpu: Lease,
}

struct Resident {
    mesh: Handle<Mesh>,
    backing_live: Arc<AtomicBool>,
    data: Metadata,
    used: Instant,
    bytes: u64,
    gpu: Lease,
}

struct Retiring {
    node: HlodNode,
    id: AssetId<Mesh>,
    unused: bool,
    gpu: Lease,
    native_backing: NativeMeshBacking,
}

#[derive(Default)]
struct NativeReclaim {
    cursor: Option<ProductKey>,
    candidate: Option<NativeCandidate>,
    granted: Option<NativeCandidate>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NativeCandidate {
    key: ProductKey,
    mesh: AssetId<Mesh>,
    backing: NativeMeshBacking,
}

impl NativeCandidate {
    fn confirm(self, next: Option<Self>, project: impl FnOnce(u64) -> bool) -> bool {
        let bytes = self.backing.iter().flatten().map(|slab| slab.bytes).sum();
        next == Some(self) && bytes != 0 && project(bytes)
    }
}

pub(crate) fn install(app: &mut App) {
    app.init_resource::<crate::config::forest_lod::RegionalLodOverrides>();
    if app.world().contains_resource::<VisualForestProducts>() {
        return;
    }
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Mesh, BackingKind::AllocatorManaged);
    let material = app
        .world_mut()
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(1.0, 1.0, 1.0),
            perceptual_roughness: 1.0,
            opaque_render_method: OpaqueRendererMethod::Deferred,
            ..default()
        });
    if app.world().contains_resource::<super::ForestTierStartup>() {
        let layout = regional_mesh(Vec::new(), Vec::new(), Vec::new(), Vec::new());
        DeferredMeshPipelineWarmup::install(app, material.id(), layout);
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render.add_systems(ExtractSchedule, extract_pipeline_view);
        }
    }
    let retention_mode = app.world().get_resource::<CoarseRetentionMode>().copied();
    let retention =
        retention::Retention::new(retention_mode.unwrap_or_default(), retention_mode.is_some());
    app.insert_resource(VisualForestProducts {
        scope: None,
        authority: Authority {
            live: Arc::new(AtomicBool::new(false)),
            editor: None,
        },
        wanted: HashSet::new(),
        selected: HashSet::new(),
        workers: BTreeMap::new(),
        planned_source: Weak::new(),
        early: catalogue::EarlyColors::default(),
        predictive_acquisition: std::env::var_os("MUNDUS_VISUAL_PREDICTION")
            .is_some_and(|setting| setting == "1"),
        retention,
        stock_leads: BTreeMap::new(),
        uploads: BTreeMap::new(),
        ready: BTreeMap::new(),
        residents: BTreeMap::new(),
        unavailable: HashSet::new(),
        retry: BTreeMap::new(),
        retiring: Vec::new(),
        material,
        account,
        observed_device: false,
        backing_revision: 0,
        progress_revision: 0,
        native_reclaim: NativeReclaim::default(),
    })
    .add_systems(PostUpdate, poll.before(AssetEventSystems))
    .add_systems(
        PostUpdate,
        crate::stream::admit_packed_pages.after(bevy::pbr::RequestStaticMeshPrimary),
    );
    catalogue::install(app);
    if retention_mode.is_some() {
        retention::install(app);
    }
    app.sub_app_mut(RenderApp).add_systems(
        ExtractSchedule,
        observe_uploads
            .after(AssetExtractionSystems)
            .after(crate::geometry::observe_gpu),
    );
}

impl VisualForestProducts {
    pub(crate) fn retain_scope(&mut self, scope: Option<ForestTierScope>) {
        if self.scope != scope {
            self.clear_demand();
        }
    }

    fn clear_demand(&mut self) {
        if self.scope.take().is_some() {
            self.authority.live.store(false, Ordering::Release);
            self.ready.clear();
            self.unavailable.clear();
            self.retry.clear();
            self.wanted.clear();
            self.selected.clear();
            self.planned_source = Weak::new();
            self.stock_leads.clear();
        }
    }

    fn enter_scope(
        &mut self,
        scope: ForestTierScope,
        source: &Arc<PlacementPages>,
        editor_sequence: Option<&Arc<AtomicU64>>,
    ) {
        if self.scope == Some(scope) && self.planned_source.as_ptr() == Arc::as_ptr(source) {
            return;
        }
        self.clear_demand();
        self.scope = Some(scope);
        self.planned_source = Arc::downgrade(source);
        self.authority = Authority {
            live: Arc::new(AtomicBool::new(true)),
            editor: editor_sequence.map(|sequence| (sequence.clone(), scope.request.sequence)),
        };
    }

    pub(crate) fn early_canonical_request(
        &self,
        scope: &super::ForestTierRequestScope,
        now: Instant,
        needs: impl Fn(HlodNode, Bounds) -> bool,
    ) -> Option<super::ForestTierRequest> {
        if !self.authority.current() || self.authority.editor.is_some() {
            return None;
        }
        self.early.canonical_request(scope, now, needs, |node| {
            if self.ready(node).is_some() {
                Some(ColorLeadStage::Ready)
            } else if self.uploads.contains_key(&node) {
                Some(ColorLeadStage::Uploading)
            } else if self.workers.contains_key(&node) {
                Some(ColorLeadStage::Preparing)
            } else {
                None
            }
        })
    }

    /// A current stock-independent application cut has installed this model.
    /// Publication has its own physical receipt. Nomination only extends the
    /// existing planning lead while the extraction transaction progresses.
    pub(crate) fn nominate_early_color(&mut self, node: HlodNode) {
        if let Some(rows) = self.ready(node).map(|product| product.source_rows) {
            self.note_color_lead_progress(node, u64::from(rows), ColorLeadStage::Nominated);
        }
    }

    pub(crate) fn early_color_stock(
        &self,
        room: Entity,
        source: &PlacementPages,
        cell: [i128; 2],
        now: Instant,
    ) -> Option<&mundus_cook::hlod::forest_visual::catalogue::VisualForestCell> {
        if !self.authority.current() || self.authority.editor.is_some() {
            return None;
        }
        self.early.cell(room, source, cell, now, |node| {
            self.workers.contains_key(&node)
                || self.uploads.contains_key(&node)
                || self.ready(node).is_some()
        })
    }

    pub(crate) fn record_donor_color_progress(
        &self,
        ticket: u64,
        room: Entity,
        source: &PlacementPages,
        cell: [i128; 2],
        now: Instant,
    ) {
        self.early
            .record_donor_color_progress(ticket, room, source, cell, now, self);
    }

    pub(crate) fn ready(&self, node: HlodNode) -> Option<&Arc<ReadyProduct>> {
        self.ready.get(&node).filter(|product| product.current())
    }

    /// Observe useful progress or a recovered admission dependency without
    /// treating publication of a rolling tier window as progress.
    pub(crate) fn discovery_product(&self, node: HlodNode, now: Instant) -> DiscoveryProduct {
        if let Some(product) = self.ready(node) {
            return DiscoveryProduct::Ready(product.identity, product.mesh.id());
        }
        if self.unavailable.contains(&node) {
            return DiscoveryProduct::Unavailable;
        }
        if self.workers.contains_key(&node) || self.uploads.contains_key(&node) {
            return DiscoveryProduct::Working;
        }
        let admitted = AsyncComputeTaskPool::get().thread_num().div_ceil(2).max(1);
        let retry_ready = self.retry.get(&node).is_none_or(|retry| {
            now >= retry.after
                && retry.charge.fits(
                    || self.account.free(),
                    |gpu| self.account.host_headroom(gpu, false),
                )
        });
        if self.workers.len() + self.uploads.len() < admitted
            && retry_ready
            && (self.account.allows_growth()
                || self
                    .residents
                    .range((node, [0; 32])..=(node, [u8::MAX; 32]))
                    .next()
                    .is_some())
        {
            DiscoveryProduct::Retryable
        } else {
            DiscoveryProduct::Waiting
        }
    }

    /// Changes only when an offered mesh allocation loses physical authority.
    pub(crate) fn backing_revision(&self) -> u64 {
        self.backing_revision
    }

    /// Advances when a product becomes ready or its backing is revoked.
    pub(crate) fn progress_revision(&self) -> u64 {
        self.progress_revision
    }

    pub(crate) fn set_selected(&mut self, nodes: impl IntoIterator<Item = HlodNode>) {
        self.selected.clear();
        self.protect_selected(nodes);
    }

    /// Protect a renderer-committed successor before the next demand refresh.
    pub(crate) fn protect_selected(&mut self, nodes: impl IntoIterator<Item = HlodNode>) {
        self.selected.extend(nodes);
    }

    pub(crate) fn ready_for(&self, plan: &NodeTierPlan) -> Option<&Arc<ReadyProduct>> {
        self.ready(plan.node())
            .filter(|product| product.coverage == Coverage::from(plan))
    }

    pub(crate) fn startup_targets(&self, scope: ForestTierScope) -> Option<&HashSet<HlodNode>> {
        self.early.startup_targets(scope)
    }

    pub(crate) fn set_demand(
        &mut self,
        tiers: &CurrentForestTiers<'_>,
        nodes: impl IntoIterator<Item = (ForestPreparationIntent, HlodNode)>,
        can_lead_stock: impl Fn(HlodNode) -> bool,
        phase: StreamingPhase,
    ) {
        self.wanted.clear();
        let scope = ForestTierScope {
            room: tiers.room,
            authority: tiers.authority,
            request: tiers.request,
            geometry_manifest: tiers.geometry_manifest,
        };
        self.enter_scope(scope, tiers.source, tiers.editor_sequence);
        let now = Instant::now();
        let pool = AsyncComputeTaskPool::get();
        let workers = pool.thread_num();
        let admitted = if phase.is_initial_loading() {
            workers
        } else {
            workers.div_ceil(2)
        }
        .max(1);
        let mut growth = None;
        for (intent, node) in nodes {
            if node.level() == HlodLevel::Cell128 || !self.wanted.insert(node) {
                continue;
            }
            let current = intent == ForestPreparationIntent::Current && can_lead_stock(node);
            if let Some(lead) = self.stock_leads.get_mut(&node) {
                lead.current = current;
            }
            let Some(plan) = tiers.plans.get(&node) else {
                continue;
            };
            if tiers
                .prepared
                .is_some_and(|prepared| prepared.visual(node).is_none())
            {
                self.unavailable.insert(node);
                continue;
            }
            if current {
                self.early.observe_current_demand(scope, node, now);
            }
            if let Some(product) = self.ready_for(plan) {
                let identity = product.identity;
                if let Some(resident) = self.residents.get_mut(&(node, identity)) {
                    resident.used = now;
                }
                continue;
            }
            if self.workers.len() + self.uploads.len() >= admitted
                || self.workers.contains_key(&node)
                || self.uploads.contains_key(&node)
                || self.unavailable.contains(&node)
                || self
                    .retry
                    .get_mut(&node)
                    .is_some_and(|retry| !retry.allows_work(now, &self.account))
            {
                continue;
            }
            let resident_identities: Vec<_> = self
                .residents
                .range((node, [0; 32])..=(node, [u8::MAX; 32]))
                .map(|((_, identity), _)| *identity)
                .collect();
            if resident_identities.is_empty()
                && !*growth.get_or_insert_with(|| self.account.allows_growth())
            {
                continue;
            }
            let slabs: Option<BTreeMap<_, _>> = plan
                .slabs()
                .iter()
                .map(|slab| {
                    let node = HlodNode::new(HlodLevel::Cell256, slab.cell).ok()?;
                    Some((node, tiers.slabs.get(&node)?.clone()))
                })
                .collect();
            let Some(slabs) = slabs else { continue };
            // The tier closure was authenticated against this exact packed source.
            // Each slab retains the canonical donor population for a mixed cell.
            // The v1 page payload determines its own shard/ordinal split.
            self.stock_leads.entry(node).or_insert_with(|| {
                let cells = slabs
                    .values()
                    .filter(|slab| slab.receipt().rows != 0)
                    .map(|slab| {
                        (
                            slab.receipt().cell,
                            PlannedForestColor { slab: slab.clone() },
                        )
                    })
                    .collect();
                CoarseColorLead {
                    cells,
                    progress: ColorLeadProgress::new(now),
                    current,
                }
            });
            let receipt = retention::track_worker(self, node, false);
            let input = Work {
                receipt: receipt.clone(),
                plan: plan.clone(),
                prepared: tiers.prepared.cloned(),
                slabs,
                geometry: tiers.geometry.clone(),
                vfs: tiers.vfs.clone(),
                cache: tiers.cache.join("visual"),
                scratch_min: self.retry.get(&node).map_or(0, |retry| retry.scratch_min),
                resident_identities,
                authority: self.authority.clone(),
                account: self.account.clone(),
            };
            self.workers.insert(
                node,
                Worker {
                    authority: self.authority.clone(),
                    retained: false,
                    receipt,
                    task: pool.spawn(async move {
                        let receipt = input.receipt.clone();
                        let result = input.prepare();
                        if let Some(receipt) = receipt {
                            receipt.finish(&result);
                        }
                        result
                    }),
                },
            );
        }
        self.stock_leads
            .retain(|node, _| self.wanted.contains(node));
    }

    pub(crate) fn planned_color_stock(
        &self,
        room: Entity,
        source: &PlacementPages,
        cell: [i128; 2],
        now: Instant,
    ) -> Option<&PlannedForestColor> {
        if self.scope.is_none_or(|scope| scope.room != room)
            || !std::ptr::eq(source, self.planned_source.as_ptr())
            || self.authority.editor.is_some()
            || !self.authority.current()
        {
            return None;
        }
        self.color_lead_for_cell(cell, now)
    }

    fn color_lead_for_cell(&self, cell: [i128; 2], now: Instant) -> Option<&PlannedForestColor> {
        let leaf = HlodNode::new(HlodLevel::Cell256, cell).ok()?;
        let parent = leaf.parent();
        [parent.and_then(HlodNode::parent), parent, Some(leaf)]
            .into_iter()
            .flatten()
            .filter_map(|node| {
                let lead = self.stock_leads.get(&node)?;
                self.leads_stock(node, lead, now).then_some(())?;
                Some((lead.progress.stage, lead.cells.get(&cell)?))
            })
            .max_by_key(|(stage, _)| *stage)
            .map(|(_, plan)| plan)
    }

    pub(crate) fn color_preparing(&self, node: HlodNode, now: Instant) -> bool {
        let active = self.workers.contains_key(&node)
            || self.uploads.contains_key(&node)
            || self.ready(node).is_some();
        active
            && self.authority.current()
            && (self
                .stock_leads
                .get(&node)
                .is_some_and(|lead| self.leads_stock(node, lead, now))
                || self.early.color_preparing(node, now))
    }

    fn leads_stock(&self, node: HlodNode, lead: &CoarseColorLead, now: Instant) -> bool {
        lead.current
            && lead.progress.current(now)
            && !lead.cells.is_empty()
            && (self.workers.contains_key(&node)
                || self.uploads.contains_key(&node)
                || self.ready(node).is_some())
    }

    fn note_color_lead_progress(
        &mut self,
        node: HlodNode,
        actual_rows: u64,
        stage: ColorLeadStage,
    ) {
        self.early.advance(node, stage);
        let Some(lead) = self.stock_leads.get_mut(&node) else {
            return;
        };
        let planned_rows: u64 = lead
            .cells
            .values()
            .map(|plan| u64::from(plan.slab().receipt().rows))
            .sum();
        // A product can opt out of drawing an ineligible donor. Such a product
        // can continue preparing, but cannot delay this full-slab donor group.
        if actual_rows != planned_rows {
            lead.progress.rejected = true;
        } else {
            lead.progress.advance(stage, Instant::now());
        }
    }

    fn defer(&mut self, node: HlodNode, cause: RetryCause) {
        self.early.reject(node);
        if let Some(lead) = self.stock_leads.get_mut(&node) {
            lead.progress.rejected = true;
        }
        let now = Instant::now();
        let retry = self.retry.entry(node).or_insert(Retry {
            after: now,
            scratch_min: 0,
            charge: WorkCharge::default(),
        });
        retry.after = match cause {
            RetryCause::Scratch(bytes) => {
                retry.scratch_min = retry.scratch_min.max(bytes);
                retry.charge.host_peak = retry.charge.host_peak.max(bytes);
                now
            }
            RetryCause::Capacity(charge) => {
                retry.charge = charge;
                debug!(?node, ?charge, "regional visual mesh waiting for memory");
                now + RETRY_DELAY
            }
            RetryCause::Cooldown => now + RETRY_DELAY,
        };
    }

    fn apply_preparation(
        &mut self,
        node: HlodNode,
        authority: Authority,
        retained: bool,
        receipt: Option<Arc<retention::WorkReceipt>>,
        result: Result<Preparation, WorldError>,
        meshes: &mut Assets<Mesh>,
    ) {
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                debug!(?node, %error, "regional visual mesh unavailable");
                self.defer(node, RetryCause::Cooldown);
                return;
            }
        };
        match result {
            Preparation::Ready {
                coverage,
                data,
                mesh,
                cpu,
                gpu,
            } => {
                if self
                    .scope
                    .is_none_or(|scope| coverage.request != scope.request)
                {
                    return;
                }
                if let Some(resident) = self.residents.get(&(node, data.identity)) {
                    let (mesh, backing) = (resident.mesh.clone(), resident.backing_live.clone());
                    self.offer(node, coverage, authority, data, mesh, backing);
                } else {
                    self.note_color_lead_progress(
                        node,
                        u64::from(data.source_rows),
                        ColorLeadStage::Uploading,
                    );
                    let mesh = meshes.add(mesh);
                    self.uploads.insert(
                        node,
                        Upload {
                            coverage,
                            retained,
                            receipt,
                            authority,
                            data,
                            mesh,
                            cpu,
                            gpu,
                        },
                    );
                }
            }
            Preparation::Resident {
                coverage,
                identity,
                draws,
                source_rows,
            } => {
                let Some(resident) = self.residents.get_mut(&(node, identity)) else {
                    self.defer(node, RetryCause::Cooldown);
                    return;
                };
                resident.used = Instant::now();
                let mut data = resident.data.clone();
                data.draws = draws;
                data.source_rows = source_rows;
                let (mesh, backing) = (resident.mesh.clone(), resident.backing_live.clone());
                self.offer(node, coverage, authority, data, mesh, backing);
                if node.level() == HlodLevel::Cell1024
                    && let Some(counters) = &self.retention.counters
                {
                    counters.reused.fetch_add(1, Ordering::Relaxed);
                }
                debug!(?node, source_rows, "regional visual mesh backing reused");
            }
            Preparation::Unavailable => {
                self.early.discard_prediction(node, "unavailable");
                self.retry.remove(&node);
                self.unavailable.insert(node);
            }
            Preparation::Deferred(cause) => self.defer(node, cause),
        }
    }

    fn promote(&mut self, upload: Upload, queue: &RenderQueue) {
        let Upload {
            coverage,
            retained: _,
            receipt,
            authority,
            data,
            mesh,
            cpu,
            mut gpu,
        } = upload;
        self.early.observe_upload_ready(data.node, Instant::now());
        let counters = self
            .retention
            .counters
            .as_ref()
            .filter(|_| data.node.level() == HlodLevel::Cell1024)
            .cloned();
        let bytes = gpu.reservation_bytes().0;
        if let Some(counters) = &counters {
            counters.uploads.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(upload) = gpu.confirm_upload(0, 0) {
            if let Some(receipt) = &receipt {
                receipt.stage(bytes, 0);
            }
            if let Some(counters) = &counters {
                counters.fenced_host.fetch_add(bytes, Ordering::Relaxed);
            }
            queue.on_submitted_work_done(move || {
                drop(upload);
                drop(receipt);
                if let Some(counters) = counters {
                    counters.fenced_host.fetch_sub(bytes, Ordering::Relaxed);
                }
            });
        }
        drop(cpu);
        // Move the remaining GPU lease into ordinary resident state.
        self.publish(coverage, authority, data, mesh, gpu);
    }

    fn publish(
        &mut self,
        coverage: Coverage,
        authority: Authority,
        data: Metadata,
        mesh: Handle<Mesh>,
        gpu: Lease,
    ) {
        let node = data.node;
        let backing_live = Arc::new(AtomicBool::new(true));
        let previous = self.residents.insert(
            (node, data.identity),
            Resident {
                mesh: mesh.clone(),
                backing_live: backing_live.clone(),
                data: data.clone(),
                used: Instant::now(),
                bytes: mesh_bytes(data.vertices, data.index_count),
                gpu,
            },
        );
        debug_assert!(previous.is_none());
        if authority.current() {
            self.offer(node, coverage, authority, data, mesh, backing_live);
        }
    }

    fn offer(
        &mut self,
        node: HlodNode,
        coverage: Coverage,
        authority: Authority,
        data: Metadata,
        mesh: Handle<Mesh>,
        backing_live: Arc<AtomicBool>,
    ) {
        self.note_color_lead_progress(node, u64::from(data.source_rows), ColorLeadStage::Ready);
        self.ready.insert(
            node,
            Arc::new(ReadyProduct {
                mesh,
                material: self.material.clone(),
                origin: data.origin,
                bounds: data.bounds,
                identity: data.identity,
                draws: data.draws,
                source_rows: data.source_rows,
                index_count: data.index_count,
                coverage,
                authority,
                backing_live,
            }),
        );
        self.retry.remove(&node);
        self.progress_revision = self.progress_revision.wrapping_add(1);
    }

    fn retire(&mut self, node: HlodNode, id: AssetId<Mesh>, gpu: Lease) {
        self.retire_with_backing(node, id, gpu, [None; 4]);
    }

    fn retire_with_backing(
        &mut self,
        node: HlodNode,
        id: AssetId<Mesh>,
        mut gpu: Lease,
        native_backing: NativeMeshBacking,
    ) {
        gpu.retire();
        self.retiring.push(Retiring {
            node,
            id,
            unused: false,
            gpu,
            native_backing,
        });
    }

    fn backing_use(&self, (node, identity): ProductKey) -> BackingUse {
        if !self
            .ready
            .get(&node)
            .is_some_and(|current| current.identity == identity && current.current())
        {
            BackingUse::Dormant
        } else if self.selected.contains(&node) {
            BackingUse::Selected
        } else if self.wanted.contains(&node) || self.early.selected(node) {
            BackingUse::Wanted
        } else {
            BackingUse::Dormant
        }
    }

    fn withdraw_backing(&mut self, (node, identity): ProductKey) -> Option<Resident> {
        let item = self.residents.remove(&(node, identity))?;
        if node.level() == HlodLevel::Cell1024
            && let Some(counters) = &self.retention.counters
        {
            counters.withdrawn.fetch_add(1, Ordering::Relaxed);
        }
        item.backing_live.store(false, Ordering::Release);
        if self
            .ready
            .get(&node)
            .is_some_and(|product| product.identity == identity)
        {
            self.early.discard_prediction(node, "backing withdrawn");
            self.ready.remove(&node);
        }
        self.progress_revision = self.progress_revision.wrapping_add(1);
        Some(item)
    }

    fn reclaim_native_grant(&mut self) {
        let Some(victim) = self.native_reclaim.granted.take() else {
            return;
        };
        if self.backing_use(victim.key) != BackingUse::Dormant {
            return;
        }
        let Some(item) = self.withdraw_backing(victim.key) else {
            return;
        };
        // Revoke before visibility and primary handoff, which can restore
        // stock if today's camera needs a previously inactive region.
        self.backing_revision = self.backing_revision.wrapping_add(1);
        self.retire_with_backing(victim.key.0, item.mesh.id(), item.gpu, victim.backing);
        debug!(node = ?victim.key.0, asset = ?victim.mesh, ?victim.backing,
            "regional visual native mesh reclaim scheduled");
    }

    fn probe_native_reclaim(
        &mut self,
        stock_precedes: bool,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        extracted: &ExtractedAssets<RenderMesh>,
    ) {
        if stock_precedes
            || self.residents.is_empty()
            || !self.retiring.is_empty()
            || self.native_reclaim.granted.is_some()
            || self.account.native_mesh_reclaim_pressure() == 0
        {
            self.native_reclaim.candidate = None;
            return;
        }
        let inspect = |products: &Self, key| {
            let mesh = products.residents.get(&key)?.mesh.id();
            if products.backing_use(key) != BackingUse::Dormant
                || !native_mesh_ready(mesh, meshes, allocator, extracted)
            {
                return None;
            }
            let backing = native_mesh_backing(mesh, allocator);
            backing
                .iter()
                .any(Option::is_some)
                .then_some(NativeCandidate { key, mesh, backing })
        };
        if let Some(candidate) = self.native_reclaim.candidate.take()
            && candidate.confirm(inspect(self, candidate.key), |bytes| {
                self.account.try_project_mesh_reclaim(bytes)
            })
        {
            self.native_reclaim.granted = Some(candidate);
            return;
        }
        for _ in 0..self.residents.len().min(NATIVE_RECLAIM_PROBES_PER_EXTRACT) {
            let next = self
                .native_reclaim
                .cursor
                .and_then(|cursor| self.residents.range((Excluded(cursor), Unbounded)).next())
                .or_else(|| self.residents.first_key_value());
            let Some((&key, _)) = next else { return };
            self.native_reclaim.cursor = Some(key);
            if let Some(candidate) = inspect(self, key) {
                self.native_reclaim.candidate = Some(candidate);
                return;
            }
        }
    }

    fn reclaim(&mut self) {
        if self.residents.is_empty() {
            return;
        }
        let pressure = self.account.pressure();
        if pressure == 0 {
            return;
        }
        // Extraction can cancel pending optional uploads. Count their
        // temporary relief before choosing resident victims.
        let pending = self
            .uploads
            .values()
            .map(|upload| mesh_bytes(upload.data.vertices, upload.data.index_count))
            .fold(0u64, u64::saturating_add);
        let target = pressure.saturating_sub(pending);
        if target == 0 {
            return;
        }
        let mut candidates: Vec<_> = self
            .residents
            .iter()
            .map(|(&(node, identity), item)| {
                let coarse = node.level() == HlodLevel::Cell1024;
                (
                    self.backing_use((node, identity)),
                    coarse,
                    item.used,
                    std::cmp::Reverse(item.bytes),
                    node,
                    identity,
                )
            })
            .collect();
        candidates.sort_unstable();
        let mut released = 0u64;
        for (backing_use, _, _, _, node, identity) in candidates {
            let Some(item) = self.withdraw_backing((node, identity)) else {
                continue;
            };
            debug!(
                ?node,
                ?backing_use,
                bytes = item.bytes,
                "regional visual mesh withdrawn for managed pressure"
            );
            self.retire(node, item.mesh.id(), item.gpu);
            released = released.saturating_add(item.bytes);
            if released >= target {
                break;
            }
        }
        if released != 0 {
            self.backing_revision = self.backing_revision.wrapping_add(1);
            debug!(
                released,
                pressure, pending, "regional visual mesh reclaim scheduled"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum BackingUse {
    Dormant,
    Wanted,
    Selected,
}

struct Work {
    receipt: Option<Arc<retention::WorkReceipt>>,
    plan: NodeTierPlan,
    prepared: Option<Arc<PreparedForest>>,
    slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    geometry: Arc<ForestGeometry>,
    vfs: Arc<Vfs>,
    cache: PathBuf,
    scratch_min: u64,
    resident_identities: Vec<[u8; 32]>,
    authority: Authority,
    account: Account,
}

impl Work {
    fn reserve_host(&self, bytes: u64) -> Result<Lease, RetryCause> {
        let lease = self
            .account
            .reserve_staged(0, bytes, 0)
            .ok_or(RetryCause::Capacity(WorkCharge {
                gpu_bytes: 0,
                host_peak: bytes,
            }))?;
        if let Some(receipt) = &self.receipt {
            receipt.stage(bytes, 0);
        }
        Ok(lease)
    }

    fn prepare(self) -> Result<Preparation, WorldError> {
        let current = || self.authority.current();
        if !current() {
            return Ok(Preparation::Deferred(RetryCause::Cooldown));
        }
        if let Some(prepared) = &self.prepared {
            let node = self.plan.node();
            let Some(item) = prepared.visual(node) else {
                return Ok(Preparation::Unavailable);
            };
            return catalogue::read_product(
                catalogue::ProductRead {
                    node,
                    identity: item.product,
                    coverage: Coverage::from(&self.plan),
                    draws: item.draws.as_slice().into(),
                    source_rows: item.source_rows,
                    bytes: item.body.len,
                },
                || prepared.read_visual(node, item.body.len),
                &self.account,
                self.resident_identities.contains(&item.product),
                self.receipt.as_deref(),
                current,
            );
        }
        let Some(input) = VisualForestInput::new(&self.plan, &self.slabs, &self.geometry)? else {
            return Ok(Preparation::Unavailable);
        };
        let identity = input.fingerprint();
        let coverage = Coverage::from(&self.plan);
        let source_rows = u32::try_from(input.source_rows()).map_err(|_| {
            WorldError::Invalid("visual forest coverage row count exceeds u32".into())
        })?;
        if self.resident_identities.contains(&identity) {
            return Ok(Preparation::Resident {
                coverage,
                identity,
                draws: input.draws().collect(),
                source_rows,
            });
        }
        if !self.account.allows_growth() {
            return Ok(Preparation::Deferred(RetryCause::Cooldown));
        }
        let start = Instant::now();
        let cache_bytes = match input.packed_bytes(&self.vfs).unwrap_or_else(|error| {
            debug!(%error, "shipped visual forest product unavailable");
            None
        }) {
            Some(bytes) => Some(bytes),
            None => input.cached_bytes(&self.cache).unwrap_or_else(|error| {
                debug!(%error, "private visual forest cache unavailable");
                None
            }),
        };
        let mut packed_hit = false;
        let cached = if let Some(cache_bytes) = cache_bytes {
            // The serialized body, decoded geometry, render attributes and
            // optional range verification can overlap in the worker.
            let bytes = cache_bytes.saturating_mul(4);
            let lease = match self.reserve_host(bytes) {
                Ok(lease) => lease,
                Err(reason) => return Ok(Preparation::Deferred(reason)),
            };
            let packed = input.read(&self.vfs, cache_bytes);
            let product = match packed {
                Ok(Some(mesh)) => {
                    packed_hit = true;
                    Some(mesh)
                }
                Ok(None) => input
                    .read_cached(&self.cache, cache_bytes)
                    .unwrap_or_else(|error| {
                        debug!(%error, "private visual forest mesh could not be read");
                        None
                    }),
                Err(error) => {
                    debug!(%error, "shipped visual forest product failed validation");
                    None
                }
            };
            product.map(|product| {
                if let Some(receipt) = &self.receipt {
                    receipt.read(cache_bytes);
                }
                (product, lease, bytes)
            })
        } else {
            None
        };
        let cache_hit = cached.is_some();
        let (product, mut cpu, scratch_bytes) = match cached {
            Some(cached) => cached,
            None => {
                let bytes = input.working_bytes()?.max(self.scratch_min);
                let lease = match self.reserve_host(bytes) {
                    Ok(lease) => lease,
                    Err(reason) => return Ok(Preparation::Deferred(reason)),
                };
                let product = match input.build(&self.vfs, bytes, current) {
                    Ok(Some(product)) => {
                        if let Some(receipt) = &self.receipt {
                            receipt.counters.builds.fetch_add(1, Ordering::Relaxed);
                        }
                        product
                    }
                    Ok(None) => return Ok(Preparation::Unavailable),
                    Err(WorldError::ReadGrant { required_bytes, .. }) if required_bytes > bytes => {
                        return Ok(Preparation::Deferred(RetryCause::Scratch(
                            required_bytes.max(bytes.saturating_mul(2)),
                        )));
                    }
                    Err(error) => return Err(error),
                };
                let encoded = encode_product(input.fingerprint(), &product, bytes)?;
                if let Err(error) = input.write_cache(&self.cache, &encoded, current) {
                    debug!(%error, "regional visual mesh cache write deferred");
                }
                (product, lease, bytes)
            }
        };
        if !current() {
            return Ok(Preparation::Deferred(RetryCause::Cooldown));
        }
        let index_count = u32::try_from(product.geometry.indices.len())
            .ok()
            .and_then(NonZeroU32::new);
        let vertices = u32::try_from(product.geometry.vertices.len()).ok();
        let (Some(index_count), Some(vertices)) = (index_count, vertices) else {
            return Ok(Preparation::Unavailable);
        };
        let bytes = mesh_bytes(vertices, index_count);
        if bytes > scratch_bytes {
            return Err(WorldError::Invalid(
                "visual forest mesh exceeded its CPU lease".into(),
            ));
        }
        let upload_peak = bytes.saturating_mul(2);
        let Some(gpu) = self.account.reserve_staged(bytes, upload_peak, bytes) else {
            return Ok(Preparation::Deferred(RetryCause::Capacity(WorkCharge {
                gpu_bytes: bytes,
                host_peak: scratch_bytes.saturating_add(upload_peak),
            })));
        };
        if let Some(receipt) = &self.receipt {
            receipt.stage(scratch_bytes.saturating_add(upload_peak), bytes);
        }
        let node = self.plan.node();
        let data = Metadata {
            node,
            origin: product.origin,
            bounds: product.bounds,
            identity,
            draws: input.draws().collect(),
            source_rows,
            index_count,
            vertices,
        };
        let mesh = render_mesh(product);
        let _ = cpu.confirm_upload(bytes, 0);
        if let Some(receipt) = &self.receipt {
            receipt.stage(bytes.saturating_add(upload_peak), bytes);
        }
        debug!(?node, vertices, indices = %index_count, source_rows = data.source_rows,
            bytes, scratch_bytes, cache_hit, packed_hit, elapsed = ?start.elapsed(),
            "regional visual mesh prepared");
        Ok(Preparation::Ready {
            coverage,
            data,
            mesh,
            cpu,
            gpu,
        })
    }
}

fn mesh_bytes(vertices: u32, indices: NonZeroU32) -> u64 {
    // Positions, normals, and float4 linear vertex color.
    u64::from(vertices) * VERTEX_BYTES + u64::from(indices.get()) * 4
}

fn render_mesh(product: VisualForestMesh) -> Mesh {
    let vertices = product.geometry.vertices;
    let mut positions = Vec::with_capacity(vertices.len());
    let mut normals = Vec::with_capacity(vertices.len());
    let [r, g, b] = product.color;
    let color = vec![[r, g, b, 1.0]; vertices.len()];
    for vertex in vertices {
        positions.push(vertex.position);
        normals.push(vertex.normal);
    }
    regional_mesh(positions, normals, color, product.geometry.indices)
}

fn regional_mesh(
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    color: Vec<[f32; 4]>,
    indices: Vec<u32>,
) -> Mesh {
    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, color)
    .with_inserted_indices(Indices::U32(indices))
}

fn extract_pipeline_view(
    mut warmup: ResMut<DeferredMeshPipelineWarmup>,
    camera: Extract<Query<&RenderEntity, With<crate::render::MainEye>>>,
) {
    warmup.set_view(camera.single().ok().map(|view| view.id()));
}

fn poll(
    mut products: ResMut<VisualForestProducts>,
    mut meshes: ResMut<Assets<Mesh>>,
    phase: Option<Res<StreamingPhase>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = bevy::log::info_span!("streaming.forest.visual_workers").entered();
    let _span = bevy::log::info_span!("streaming.forest_visual.poll").entered();
    let products = &mut *products;
    products.reclaim_native_grant();
    products.reclaim();
    let phase = phase.as_deref().copied().unwrap_or_default();
    let mut budget = FrameBudget::new(phase.allowance(Duration::from_micros(150)), Instant::now);
    let nodes: Vec<_> = products.workers.keys().copied().collect();
    for node in nodes {
        if !budget.has_time() {
            break;
        }
        budget.run(|| {
            let result = block_on(poll_once(&mut products.workers.get_mut(&node)?.task))?;
            let worker = products.workers.remove(&node).unwrap();
            if worker.authority.current() {
                products.apply_preparation(
                    node,
                    worker.authority,
                    worker.retained,
                    worker.receipt,
                    result,
                    &mut meshes,
                );
            }
            Some(())
        });
    }
    if budget.spent > budget.limit {
        debug!(spent = ?budget.spent, completed = budget.completed,
            "regional visual publication exceeded the frame allowance");
    }
}

fn observe_uploads(
    mut world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    extracted: Res<ExtractedAssets<RenderMesh>>,
    mut gate: ResMut<ManagedMeshUpload>,
) {
    let stock_precedes = world
        .get_resource::<TextureStream>()
        .is_some_and(TextureStream::has_memory_standby)
        || world
            .get_resource::<MeshStream>()
            .is_some_and(MeshStream::native_reclaim_precedes_optional);
    let Some(mut products) = world.get_resource_mut::<VisualForestProducts>() else {
        return;
    };
    let device_changed = device.is_changed() && products.observed_device;
    if device_changed {
        products.native_reclaim = NativeReclaim::default();
        if !products.residents.is_empty() {
            products.ready.clear();
            products.progress_revision = products.progress_revision.wrapping_add(1);
            products.backing_revision = products.backing_revision.wrapping_add(1);
            for ((node, _), entry) in std::mem::take(&mut products.residents) {
                products.early.discard_prediction(node, "device changed");
                entry.backing_live.store(false, Ordering::Release);
                products.retire(node, entry.mesh.id(), entry.gpu);
            }
        }
    }
    products.observed_device = true;
    let nodes: Vec<_> = products.uploads.keys().copied().collect();
    let mut pressured = None;
    for node in nodes {
        let upload = &products.uploads[&node];
        let id = upload.mesh.id();
        gate.request(id, ManagedMeshPriority::Ordinary);
        match gate.status(id) {
            Some(ManagedMeshUploadStatus::Allocated) => {
                let (Some(render), Some(vertices), Some(indices)) = (
                    meshes.get(id),
                    allocator.mesh_vertex_slice(&id),
                    allocator.mesh_index_slice(&id),
                ) else {
                    continue;
                };
                let data = &upload.data;
                let ready = render.vertex_count == data.vertices
                    && render.layout.0.layout().array_stride == VERTEX_BYTES
                    && vertices.range.end - vertices.range.start >= data.vertices
                    && indices.range.end - indices.range.start >= data.index_count.get()
                    && matches!(render.buffer_info,
                        RenderMeshBufferInfo::Indexed { count, index_format: IndexFormat::Uint32 }
                        if count == data.index_count.get());
                gate.clear_request(id);
                let upload = products.uploads.remove(&node).unwrap();
                if ready {
                    debug!(?node, ?id, "regional visual mesh GPU ready");
                    products.promote(upload, &queue);
                } else {
                    debug!(?node, ?id, actual_vertices = render.vertex_count,
                        expected_vertices = upload.data.vertices, ?render.buffer_info,
                        "regional visual mesh GPU binding failed validation");
                    products.retire(node, id, upload.gpu);
                    products
                        .early
                        .discard_prediction(node, "invalid uploaded binding");
                    products.unavailable.insert(node);
                }
            }
            Some(
                status @ (ManagedMeshUploadStatus::Rejected
                | ManagedMeshUploadStatus::Canceled
                | ManagedMeshUploadStatus::DeviceLost),
            ) => {
                gate.clear_request(id);
                let upload = products.uploads.remove(&node).unwrap();
                debug!(?node, ?id, ?status, "regional visual mesh upload withdrawn");
                if upload.authority.current() {
                    if status == ManagedMeshUploadStatus::Rejected {
                        products.early.discard_prediction(node, "upload rejected");
                        products.unavailable.insert(node);
                    } else {
                        products.defer(node, RetryCause::Cooldown);
                    }
                }
            }
            None | Some(ManagedMeshUploadStatus::Deferred { .. }) => {
                let max_buffer = device.limits().max_buffer_size;
                if !upload.authority.current()
                    || *pressured.get_or_insert_with(|| products.account.pressure() != 0)
                    || (u64::from(upload.data.vertices) * VERTEX_BYTES)
                        .max(u64::from(upload.data.index_count.get()) * 4)
                        > max_buffer
                {
                    gate.cancel(id);
                }
            }
        }
    }
    let mut released = Vec::new();
    for index in (0..products.retiring.len()).rev() {
        let retiring = &mut products.retiring[index];
        if !retiring.unused && extracted.removed.contains(&retiring.id) {
            retiring.unused = true;
        }
        for descriptor in &mut retiring.native_backing {
            if device_changed
                || descriptor.is_some_and(|backing| {
                    allocator
                        .buffer_for_slab(backing.slab)
                        .is_some_and(|buffer| buffer.id() != backing.buffer)
                })
            {
                *descriptor = None;
            }
        }
        if retiring.unused
            && meshes.get(retiring.id).is_none()
            && allocator.mesh_vertex_slice(&retiring.id).is_none()
            && allocator.mesh_index_slice(&retiring.id).is_none()
        {
            for &backing in retiring.native_backing.iter().flatten() {
                if !allocator.has_backing(backing)
                    && allocator.buffer_for_slab(backing.slab).is_none()
                {
                    debug!(asset = ?retiring.id, slab = ?backing.slab, buffer = ?backing.buffer,
                        bytes = backing.bytes, "regional visual native mesh backing detached");
                }
            }
            released.push(products.retiring.swap_remove(index).gpu);
        }
    }
    if !released.is_empty() {
        queue.on_submitted_work_done(move || drop(released));
    }
    if !device_changed {
        products.probe_native_reclaim(stock_precedes, &meshes, &allocator, &extracted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::render::{mesh::allocator::MeshBacking, render_resource::BufferId};

    #[test]
    fn regional_plan_lead_expires_without_forward_progress() {
        let start = Instant::now();
        let mut lead = ColorLeadProgress::new(start);
        let halfway = COLOR_LEAD_PROGRESS_WINDOW / 2;
        assert!(lead.current(start + halfway));
        lead.advance(ColorLeadStage::Preparing, start + halfway);
        assert!(!lead.current(start + COLOR_LEAD_PROGRESS_WINDOW));
    }

    #[test]
    fn a_regional_plan_extends_only_on_forward_progress_and_has_a_hard_deadline() {
        let start = Instant::now();
        let mut lead = ColorLeadProgress::new(start);
        let step = COLOR_LEAD_PROGRESS_WINDOW / 2;
        lead.advance(ColorLeadStage::Uploading, start + step);
        assert!(lead.current(start + COLOR_LEAD_PROGRESS_WINDOW));
        lead.advance(ColorLeadStage::Ready, start + COLOR_LEAD_PROGRESS_WINDOW);
        assert!(lead.current(start + COLOR_LEAD_PROGRESS_WINDOW + step));
        lead.advance(
            ColorLeadStage::Preparing,
            start + COLOR_LEAD_PROGRESS_WINDOW + step,
        );
        assert!(!lead.current(start + COLOR_LEAD_PROGRESS_WINDOW * 2));

        let mut lead = ColorLeadProgress::new(start);
        let before_stall = COLOR_LEAD_PROGRESS_WINDOW - Duration::from_millis(5);
        lead.advance(ColorLeadStage::Uploading, start + before_stall);
        lead.advance(ColorLeadStage::Ready, start + before_stall * 2);
        assert!(lead.current(start + MAX_COARSE_COLOR_LEAD - Duration::from_millis(1)));
        assert!(!lead.current(start + MAX_COARSE_COLOR_LEAD));
    }

    #[test]
    fn an_authenticated_tier_and_cut_nomination_continue_the_existing_hold() {
        let start = Instant::now();
        let mut lead = ColorLeadProgress::new(start);
        let at = |ms| start + Duration::from_millis(ms);
        lead.advance(ColorLeadStage::Ready, at(14));
        lead.advance(ColorLeadStage::Canonical, at(82));
        lead.advance(ColorLeadStage::Nominated, at(105));
        assert!(lead.current(at(130)));
        lead.advance(ColorLeadStage::Nominated, at(180));
        assert!(!lead.current(at(205)));
        lead.advance(ColorLeadStage::Nominated, at(220));
        assert!(!lead.current(at(221)));
    }

    #[test]
    fn rejected_or_late_regional_work_cannot_restart_a_stock_hold() {
        let start = Instant::now();
        let mut lead = ColorLeadProgress::new(start);
        let late = start + COLOR_LEAD_PROGRESS_WINDOW;
        lead.advance(ColorLeadStage::Uploading, late);
        assert!(!lead.current(late));
        assert!(lead.stage == ColorLeadStage::Preparing);

        let mut lead = ColorLeadProgress::new(start);
        lead.rejected = true;
        let halfway = start + COLOR_LEAD_PROGRESS_WINDOW / 2;
        lead.advance(ColorLeadStage::Ready, halfway);
        assert!(!lead.current(halfway));
        assert!(lead.stage == ColorLeadStage::Preparing);
    }

    #[test]
    fn denied_visual_work_waits_for_both_geometry_and_peak_host_capacity() {
        let charge = WorkCharge {
            gpu_bytes: 40,
            host_peak: 105,
        };
        assert!(!charge.fits(|| 39, |_| panic!("GPU admission is still blocked")));
        assert!(!charge.fits(|| 40, |_| 104));
        assert!(charge.fits(
            || 40,
            |gpu| {
                assert_eq!(gpu, 40);
                105
            }
        ));
    }

    #[test]
    fn native_regional_reclaim_grants_only_stable_exclusive_backing() {
        let candidate = NativeCandidate {
            key: (HlodNode::new(HlodLevel::Cell256, [0, 0]).unwrap(), [0; 32]),
            mesh: Handle::<Mesh>::default().id(),
            backing: [
                Some(MeshBacking {
                    slab: Default::default(),
                    buffer: BufferId::new(),
                    bytes: 4096,
                }),
                None,
                None,
                None,
            ],
        };
        let shared = NativeCandidate {
            backing: [None; 4],
            ..candidate
        };
        let changed = NativeCandidate {
            backing: [
                Some(MeshBacking {
                    buffer: BufferId::new(),
                    ..candidate.backing[0].unwrap()
                }),
                None,
                None,
                None,
            ],
            ..candidate
        };
        let reject = |_| panic!("unconfirmed backing must not claim credit");
        assert!(!candidate.confirm(None, reject));
        assert!(!shared.confirm(Some(shared), reject));
        assert!(!candidate.confirm(Some(changed), reject));
        let mut credited = 0;
        assert!(candidate.confirm(Some(candidate), |bytes| {
            credited = bytes;
            true
        }));
        assert_eq!(credited, 4096);
    }

    #[test]
    fn restoring_content_does_not_restore_an_obsolete_edit_authority() {
        let sequence = Arc::new(AtomicU64::new(7));
        let authority = |sequence: &Arc<AtomicU64>| Authority {
            live: Arc::new(AtomicBool::new(true)),
            editor: Some((sequence.clone(), sequence.load(Ordering::Relaxed))),
        };
        let initial = authority(&sequence);
        assert!(initial.current());
        sequence.store(8, Ordering::Release);
        let moved = authority(&sequence);
        assert!(!initial.current());
        assert!(moved.current());
        sequence.store(9, Ordering::Release);
        let restored_content = authority(&sequence);
        assert!(!initial.current());
        assert!(!moved.current());
        assert!(restored_content.current());
        restored_content.live.store(false, Ordering::Release);
        assert!(!restored_content.current());
    }
}
