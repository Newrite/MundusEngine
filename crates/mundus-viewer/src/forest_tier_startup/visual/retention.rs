//! Pressure-driven acquisition of dormant 1024 m geometry and optional receipts.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use bevy::{
    camera::visibility::ListedVisibilityCandidate,
    light::NotShadowCaster,
    pbr::{PreparedMaterial, StaticMeshInstanceBuffers, StaticMeshInstances},
    render::{Extract, erased_render_asset::ErasedRenderAssets, render_resource::BufferId},
};
use mundus_cook::hlod::forest_visual::catalogue::VisualForestCatalogue;
use mundus_world::hlod::selection::{HlodDistance, HlodDistanceBands};

use super::*;
use crate::stream::CoverageIndex;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Resource, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CoarseRetentionMode {
    Local,
    #[default]
    Wider,
    Worldspace,
}

pub(super) struct Retention {
    pub(super) mode: CoarseRetentionMode,
    scope: Option<ForestTierScope>,
    center: Vec3,
    nodes: Vec<HlodNode>,
    cursor: usize,
    backing_revision: u64,
    retry_after: Instant,
    revisit: bool,
    pub(super) catalogue_nodes: usize,
    pub(super) catalogue_bytes: u64,
    pub(super) counters: Option<Arc<Counters>>,
}

impl Retention {
    pub(super) fn new(mode: CoarseRetentionMode, observe: bool) -> Self {
        Self {
            mode,
            scope: None,
            center: Vec3::ZERO,
            nodes: Vec::new(),
            cursor: 0,
            backing_revision: 0,
            retry_after: Instant::now(),
            revisit: false,
            catalogue_nodes: 0,
            catalogue_bytes: 0,
            counters: observe.then(Arc::default),
        }
    }

    pub(super) fn demand(
        &mut self,
        scope: ForestTierScope,
        catalogue: &VisualForestCatalogue,
        index: &CoverageIndex,
        eye: Vec3,
        bands: HlodDistanceBands,
    ) {
        let width = HlodLevel::Cell1024.width_meters() as f32;
        let new_scope = self.scope != Some(scope);
        if !new_scope
            && (self.mode != CoarseRetentionMode::Wider
                || self.center.distance_squared(eye) < (width * 0.25).powi(2))
        {
            return;
        }
        self.scope = Some(scope);
        self.center = eye;
        self.cursor = 0;
        self.revisit = false;
        self.nodes.clear();
        let regions = catalogue.regions();
        if new_scope && self.counters.is_some() {
            self.catalogue_nodes = regions
                .iter()
                .filter(|region| region.node().level() == HlodLevel::Cell1024)
                .count();
            self.catalogue_bytes = catalogue
                .retained_bytes()
                .saturating_add(index.retained_bytes());
        }
        if self.mode == CoarseRetentionMode::Local {
            return;
        }
        let wider = HlodDistance::from_meters(
            bands.band(HlodLevel::Cell1024).exit_meters() + 2.0 * f64::from(width),
        )
        .expect("validated coarse band and finite cell width");
        let distance = |bounds| HlodDistance::to_bounds(eye.to_array(), bounds).ok();
        let mut ranked = Vec::new();
        index.visit_matching(
            |bounds| {
                self.mode == CoarseRetentionMode::Worldspace
                    || distance(bounds).is_some_and(|d| d <= wider)
            },
            |index| regions[index].source_bounds(),
            |index| {
                let region = &regions[index];
                if region.node().level() == HlodLevel::Cell1024
                    && let Some(distance) = distance(region.source_bounds())
                {
                    ranked.push((distance, region.node()));
                }
                true
            },
        );
        ranked.sort_unstable_by(|left, right| {
            left.0
                .partial_cmp(&right.0)
                .expect("finite coarse distance")
                .then(left.1.cmp(&right.1))
        });
        self.nodes.extend(ranked.into_iter().map(|(_, node)| node));
    }

    pub(super) fn next(&mut self, backing_revision: u64, now: Instant) -> Option<HlodNode> {
        if self.cursor == self.nodes.len() {
            if now < self.retry_after
                || (!self.revisit && self.backing_revision == backing_revision)
            {
                return None;
            }
            self.cursor = 0;
            self.revisit = false;
            self.backing_revision = backing_revision;
        }
        let node = self.nodes.get(self.cursor).copied()?;
        self.cursor += 1;
        Some(node)
    }

    pub(super) fn revisit_after(&mut self, now: Instant) {
        self.revisit = true;
        self.retry_after = now + RETRY_DELAY;
    }
}

#[derive(Default)]
pub(super) struct Counters {
    pub(super) view_jobs: AtomicU64,
    pub(super) retention_jobs: AtomicU64,
    pub(super) reads: AtomicU64,
    pub(super) read_bytes: AtomicU64,
    pub(super) builds: AtomicU64,
    pub(super) reused: AtomicU64,
    pub(super) uploads: AtomicU64,
    pub(super) withdrawn: AtomicU64,
    pub(super) fenced_host: AtomicU64,
    live_staging_host: AtomicU64,
    peak_staging_host: AtomicU64,
}

pub(super) struct WorkReceipt {
    pub(super) counters: Arc<Counters>,
    pub(super) host_reserved: AtomicU64,
    pub(super) gpu_reserved: AtomicU64,
}

impl WorkReceipt {
    pub(super) fn stage(&self, host: u64, gpu: u64) {
        let previous = self.host_reserved.swap(host, Relaxed);
        if host >= previous {
            let increase = host - previous;
            let new = self.counters.live_staging_host.fetch_add(increase, Relaxed) + increase;
            self.counters.peak_staging_host.fetch_max(new, Relaxed);
        } else {
            self.counters
                .live_staging_host
                .fetch_sub(previous - host, Relaxed);
        }
        self.gpu_reserved.store(gpu, Relaxed);
    }

    pub(super) fn finish(&self, result: &Result<Preparation, WorldError>) {
        if !matches!(result, Ok(Preparation::Ready { .. })) {
            self.stage(0, 0);
        }
    }

    pub(super) fn read(&self, bytes: u64) {
        self.counters.reads.fetch_add(1, Relaxed);
        self.counters.read_bytes.fetch_add(bytes, Relaxed);
    }
}

impl Drop for WorkReceipt {
    fn drop(&mut self) {
        self.stage(0, 0);
    }
}

pub(super) fn track_worker(
    products: &VisualForestProducts,
    node: HlodNode,
    retained: bool,
) -> Option<Arc<WorkReceipt>> {
    let counters = products
        .retention
        .counters
        .as_ref()
        .filter(|_| node.level() == HlodLevel::Cell1024)?
        .clone();
    let admitted = if retained {
        &counters.retention_jobs
    } else {
        &counters.view_jobs
    };
    admitted.fetch_add(1, Relaxed);
    Some(Arc::new(WorkReceipt {
        counters,
        host_reserved: AtomicU64::new(0),
        gpu_reserved: AtomicU64::new(0),
    }))
}

pub(super) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp).add_systems(
        ExtractSchedule,
        observe.after(super::observe_uploads).run_if(|| {
            bevy::log::tracing::enabled!(
                target: "mundus_viewer::forest_coarse_retention",
                bevy::log::Level::INFO
            )
        }),
    );
}

#[derive(Default)]
struct Observer {
    after: Option<Instant>,
    sample: u64,
    peak_mesh_slots: u64,
}

fn observe(
    products: Extract<Res<VisualForestProducts>>,
    memory: Extract<Res<Memory>>,
    model_entities: Extract<
        Query<
            (
                Entity,
                &Mesh3d,
                Option<&StaticMeshInstances>,
                Has<ListedVisibilityCandidate>,
            ),
            With<NotShadowCaster>,
        >,
    >,
    allocator: Res<MeshAllocator>,
    model_buffers: Option<Res<StaticMeshInstanceBuffers>>,
    material_assets: Res<ErasedRenderAssets<PreparedMaterial>>,
    mut observer: Local<Observer>,
) {
    let retention = &products.retention;
    let (Some(counters), Some(scope)) = (&retention.counters, products.scope) else {
        return;
    };
    let now = Instant::now();
    if observer.after.is_some_and(|after| now < after) {
        return;
    }
    observer.after = Some(now + Duration::from_secs(1));
    observer.sample += 1;
    let mut references = HashSet::<BufferId>::new();
    let mut exclusive = HashSet::<BufferId>::new();
    let mut draw_spans = HashSet::<*const usize>::new();
    let mut assets = HashSet::new();
    let mut visible = 0;
    let mut resident = 0;
    let mut geometry_bytes = 0u64;
    let mut slot_bytes = 0u64;
    let mut referenced_backing_bytes = 0u64;
    let mut individual_exclusive_backing_bytes = 0u64;
    let mut cpu_record_bytes_estimate = 0usize;
    let mut ready = 0;
    let mut other_scope_meshes = 0;
    let mut other_scope_geometry_bytes = 0;
    let mut ready_prepared_metadata = 0;
    for (&(node, identity), item) in &products.residents {
        if node.level() != HlodLevel::Cell1024 {
            continue;
        }
        let offered = products
            .ready
            .get(&node)
            .is_some_and(|active| active.identity == identity && active.current());
        if !offered && products.early.catalogue_identity(node) != Some(identity) {
            other_scope_meshes += 1;
            other_scope_geometry_bytes += item.gpu.reservation_bytes().0;
            continue;
        }
        resident += 1;
        let id = item.mesh.id();
        assets.insert(id);
        geometry_bytes += item.gpu.reservation_bytes().0;
        if offered {
            ready += 1;
            visible += usize::from(products.selected.contains(&node));
        }
        cpu_record_bytes_estimate += size_of::<Resident>();
        if draw_spans.insert(item.data.draws.as_ptr()) {
            cpu_record_bytes_estimate += size_of_val(&*item.data.draws);
        }
        for (slice, stride) in [
            (allocator.mesh_vertex_slice(&id), VERTEX_BYTES),
            (allocator.mesh_index_slice(&id), 4),
        ] {
            if let Some(slice) = slice {
                slot_bytes += u64::from(slice.range.end - slice.range.start) * stride;
                if references.insert(slice.buffer.id()) {
                    referenced_backing_bytes += slice.buffer.size();
                }
            }
        }
        if let Some(slice) = allocator.mesh_metadata_slice(&id) {
            ready_prepared_metadata += 1;
            if references.insert(slice.buffer.id()) {
                referenced_backing_bytes += slice.buffer.size();
            }
        }
        for backing in allocator.exclusive_backing(&id) {
            if exclusive.insert(backing.buffer) {
                individual_exclusive_backing_bytes += backing.bytes;
            }
        }
    }
    let mut canonical_slabs = HashSet::new();
    let mut canonical_rows = 0u64;
    for (node, lead) in &products.stock_leads {
        if node.level() == HlodLevel::Cell1024 {
            for cell in lead.cells.values() {
                let slab = cell.slab();
                if canonical_slabs.insert(Arc::as_ptr(slab)) {
                    canonical_rows += u64::from(slab.receipt().rows);
                }
            }
        }
    }
    for (node, product) in &products.ready {
        if node.level() == HlodLevel::Cell1024 {
            cpu_record_bytes_estimate += size_of::<ReadyProduct>();
            if draw_spans.insert(product.draws.as_ptr()) {
                cpu_record_bytes_estimate += size_of_val(&*product.draws);
            }
        }
    }
    let mut aliases = 0;
    let mut model_owners = 0;
    let mut prepared_model_rows = 0;
    let mut model_cpu_pose_bytes = 0usize;
    for (entity, mesh, instances, alias) in &model_entities {
        if !assets.contains(&mesh.id()) {
            continue;
        }
        aliases += usize::from(alias);
        if let Some(instances) = instances {
            model_owners += 1;
            model_cpu_pose_bytes += size_of_val(instances.transforms());
            prepared_model_rows += model_buffers
                .as_deref()
                .and_then(|buffers| buffers.instance_count(entity.into(), mesh.id()))
                .unwrap_or(0);
        }
    }
    let mut workers = 0;
    let mut worker_host_bytes = 0u64;
    let mut worker_gpu_bytes = 0u64;
    for (node, worker) in &products.workers {
        if node.level() == HlodLevel::Cell1024 {
            workers += 1;
            if let Some(work) = &worker.receipt {
                worker_host_bytes += work.host_reserved.load(Relaxed);
                worker_gpu_bytes += work.gpu_reserved.load(Relaxed);
            }
        }
    }
    let mut uploads = 0;
    let mut upload_gpu_bytes = 0u64;
    let mut upload_host_bytes = 0u64;
    for (node, upload) in &products.uploads {
        if node.level() == HlodLevel::Cell1024 {
            uploads += 1;
            let (gpu, host) = upload.gpu.reservation_bytes();
            upload_gpu_bytes += gpu;
            upload_host_bytes += host + upload.cpu.reservation_bytes().1;
        }
    }
    let (retiring_geometry_bytes, retiring_host_bytes) = products
        .retiring
        .iter()
        .filter(|retiring| retiring.node.level() == HlodLevel::Cell1024)
        .map(|retiring| retiring.gpu.reservation_bytes())
        .fold((0u64, 0u64), |(geometry, host), (a, b)| {
            (geometry + a, host + b)
        });
    let (gpu, host) = memory.allocation_snapshots();
    observer.peak_mesh_slots = observer.peak_mesh_slots.max(slot_bytes);
    let mode = retention.mode;
    let sample = observer.sample;
    info!(target: "mundus_viewer::forest_coarse_retention",
        ?mode, sample, room = ?scope.room, catalogue_nodes = retention.catalogue_nodes,
        acquisition_nodes = retention.nodes.len(), resident, ready, selected = visible, workers, uploads,
        geometry_bytes, slot_bytes, peak_mesh_slots = observer.peak_mesh_slots,
        referenced_backing_bytes, individual_exclusive_backing_bytes,
        other_scope_meshes, other_scope_geometry_bytes,
        worker_host_bytes, worker_gpu_bytes, upload_gpu_bytes, upload_host_bytes,
        fenced_upload_host_bytes = counters.fenced_host.load(Relaxed), retiring_geometry_bytes, retiring_host_bytes,
        live_staging_host_bytes = counters.live_staging_host.load(Relaxed),
        peak_staging_host_bytes = counters.peak_staging_host.load(Relaxed),
        "coarse visual retention sample");
    info!(target: "mundus_viewer::forest_coarse_retention",
        ?mode, sample, room = ?scope.room, catalogue_host_bytes = retention.catalogue_bytes,
        queue_capacity_bytes = retention.nodes.capacity() * size_of::<HlodNode>(),
        cpu_record_bytes_estimate, canonical_slabs = canonical_slabs.len(), canonical_rows,
        aliases, model_owners, prepared_model_rows, model_cpu_pose_bytes, ready_prepared_metadata,
        material_bindings = usize::from(material_assets.get(products.material.id().untyped()).is_some()),
        material_cpu_struct_bytes_estimate = size_of::<StandardMaterial>(),
        shared_model_backing_bytes = model_buffers.as_deref().map_or(0, StaticMeshInstanceBuffers::resident_bytes),
        shared_mesh_reserved = gpu.mesh, shared_mesh_confirmed = gpu.mesh_confirmed,
        shared_gpu_reserved = gpu.reserved, shared_gpu_pending = gpu.pending, shared_gpu_retiring = gpu.retiring,
        shared_host_reserved = host.reserved, shared_host_pending = host.pending,
        shared_host_uploading = host.uploading, shared_host_retained = host.retained,
        "coarse visual retention dependencies");
    info!(target: "mundus_viewer::forest_coarse_retention",
        ?mode, sample, room = ?scope.room,
        view_jobs = counters.view_jobs.load(Relaxed), retention_jobs = counters.retention_jobs.load(Relaxed),
        reads = counters.reads.load(Relaxed), read_bytes = counters.read_bytes.load(Relaxed),
        builds = counters.builds.load(Relaxed), reused = counters.reused.load(Relaxed),
        completed_uploads = counters.uploads.load(Relaxed), withdrawn = counters.withdrawn.load(Relaxed),
        "coarse visual retention activity");
}
