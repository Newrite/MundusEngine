//! Main-view visibility and indirect commands over the existing static model pages.
use super::*;
use bevy_app::App;
use bevy_ecs::entity::EntityHashMap;
use bevy_render::{
    Render, RenderStartup, RenderSystems,
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    diagnostic::RecordDiagnostics,
    render_phase::ViewBinnedRenderPhases,
    renderer::RenderContext,
    view::ViewUniform,
};
use bytemuck::{Pod, Zeroable};

/// Transient view backing participates in the same physical budget as the model pages.
#[derive(Resource)]
pub struct StaticGpuSceneBudget(pub Arc<DedicatedGpuBudget>);

const ROW_LOCATION: u32 = 8;
const WORKGROUP_SIZE: u32 = 64;
const ARG_BYTES: u64 = size_of::<DrawIndexedIndirectArgs>() as u64;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct CullJob {
    center: [f32; 3],
    first_row: u32,
    half_extents: [f32; 3],
    row_count: u32,
    first_visible: u32,
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    run: u32,
    first_arg: u32,
    test_frustum: u32,
    pad: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RunKey {
    page: BufferId,
    phase: usize,
    pipeline: CachedRenderPipelineId,
    material: BindGroupId,
    model: BindGroupId,
    vertex: BufferId,
    index: BufferId,
    index_width: u8,
}

#[derive(Clone, Copy, PartialEq)]
struct DrawSource {
    key: RunKey,
    entity: MainEntity,
    job: CullJob,
}

struct Candidate<'w> {
    source: DrawSource,
    page: &'w Buffer,
    model: &'w BindGroup,
    material: &'w BindGroup,
    vertex: &'w Buffer,
    index: &'w Buffer,
    format: IndexFormat,
}

struct Run {
    phase: usize,
    pipeline: CachedRenderPipelineId,
    material: BindGroup,
    model: BindGroup,
    vertex: Buffer,
    index: Buffer,
    format: IndexFormat,
    first_arg: u32,
    capacity: u32,
}

struct Dispatch {
    page: BufferId,
    jobs: core::ops::Range<u32>,
}

#[derive(Default)]
struct ViewScene {
    active: bool,
    sources: Vec<DrawSource>,
    scratch: Option<Scratch>,
    jobs: Vec<CullJob>,
    uploaded_jobs: Vec<CullJob>,
    dispatches: Vec<Dispatch>,
    page_bindings: HashMap<BufferId, (BindGroup, bool)>,
    runs: Vec<Run>,
    members: [MainEntityHashSet; 2],
    view_buffer: Option<BufferId>,
    view_offset: u32,
    revision: Option<ViewRevision>,
    exclusions: MainEntityHashSet,
    dependencies: DrawDependencies,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewRevision {
    bins: [Option<(u64, u64)>; 2],
    meshes: u64,
    mesh_assets: bevy_ecs::change_detection::Tick,
    models: u64,
    lods: u64,
}

#[derive(Default)]
struct DrawDependencies {
    materials: HashMap<
        AssetId<StandardMaterial>,
        Option<(MaterialBindGroupIndex, MaterialBindGroupSlot, BindGroupId)>,
    >,
    variants: HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
}

fn prepared_material<'w>(
    sources: &DrawSources<'w>,
    asset: AssetId<StandardMaterial>,
) -> Option<(MaterialBindingId, &'w BindGroup)> {
    let binding = sources.materials.get(asset.untyped())?.binding;
    Some((binding, sources.material(asset)?))
}

impl DrawDependencies {
    fn current(
        &self,
        sources: &DrawSources<'_>,
        cache: &PipelineCache,
        variants: &mut HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
        shader: &Handle<Shader>,
    ) -> bool {
        self.materials.iter().all(|(&asset, &old)| {
            prepared_material(sources, asset)
                .map(|(binding, group)| (binding.group, binding.slot, group.id()))
                == old
        }) && self
            .variants
            .iter()
            .all(|(&stock, &old)| variant(cache, variants, shader, stock) == old)
    }
}

struct IndexedGeometry<'w> {
    vertex: &'w Buffer,
    index: &'w Buffer,
    format: IndexFormat,
    job: CullJob,
}

impl<'w> IndexedGeometry<'w> {
    fn new(geometry: &ShadowDrawGeometry<'w>) -> Option<Self> {
        let (mesh, vertex, index) = geometry.stock_indexed()?;
        if mesh.has_morph_targets()
            || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            || mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
        {
            return None;
        }
        let indexed = geometry.prepared_indexed()?;
        let mut job = CullJob {
            index_count: indexed.indices.end - indexed.indices.start,
            first_index: indexed.indices.start,
            base_vertex: i32::try_from(vertex.range.start).ok()?,
            ..CullJob::zeroed()
        };
        if let Some(bounds) = mesh.aabb
            && bounds.center.is_finite()
            && bounds.half_extents.is_finite()
            && bounds.half_extents.min_element() >= 0.0
        {
            job.center = bounds.center.to_array();
            job.half_extents = bounds.half_extents.to_array();
            job.test_frustum = 1;
        }
        Some(Self {
            vertex: vertex.buffer,
            index: index.buffer,
            format: indexed.index_format,
            job,
        })
    }
}

struct Scratch {
    jobs: Buffer,
    visible: Buffer,
    args: Buffer,
    counts: Buffer,
    job_capacity: u32,
    row_capacity: u32,
    bytes: u64,
    _reservation: DedicatedGpuReservation,
}

#[derive(Resource)]
struct StaticGpuScene {
    layout: BindGroupLayoutDescriptor,
    compute: CachedComputePipelineId,
    variants: HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
    views: EntityHashMap<ViewScene>,
    statistics: bool,
}

pub(crate) fn install(app: &mut App) {
    embedded_asset!(app, "static_gpu_scene.wesl");
    app.sub_app_mut(RenderApp)
        .add_systems(RenderStartup, initialize)
        .add_systems(
            Render,
            prepare
                .after(RenderSystems::PrepareBindGroups)
                .before(RenderSystems::Render),
        );
}

fn initialize(
    mut commands: Commands,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    cache: Res<PipelineCache>,
    server: Res<AssetServer>,
) {
    let limits = device.limits();
    if !device.features().contains(
        WgpuFeatures::INDIRECT_FIRST_INSTANCE
            | WgpuFeatures::MULTI_DRAW_INDIRECT_COUNT
            | WgpuFeatures::IMMEDIATES,
    ) || !adapter
        .get_downlevel_capabilities()
        .flags
        .contains(DownlevelFlags::COMPUTE_SHADERS | DownlevelFlags::INDIRECT_EXECUTION)
        || limits.max_storage_buffers_per_shader_stage < 5
        || limits.max_compute_workgroup_size_x < WORKGROUP_SIZE
        || limits.max_compute_invocations_per_workgroup < WORKGROUP_SIZE
        || limits.max_compute_workgroups_per_dimension == 0
        || limits.max_immediate_size < 4
        || limits.max_vertex_attributes <= ROW_LOCATION
        || limits.max_vertex_buffers < 2
    {
        commands.remove_resource::<StaticGpuScene>();
        return;
    }
    use bevy_render::render_resource::binding_types::{
        storage_buffer, storage_buffer_read_only, storage_buffer_read_only_sized,
        storage_buffer_sized, uniform_buffer,
    };
    let layout = BindGroupLayoutDescriptor::new(
        "static GPU scene culling",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                storage_buffer_read_only::<MeshUniform>(false),
                storage_buffer_read_only_sized(
                    false,
                    core::num::NonZeroU64::new(size_of::<CullJob>() as u64),
                ),
                storage_buffer_sized(false, core::num::NonZeroU64::new(ARG_BYTES)),
                storage_buffer::<u32>(false),
                storage_buffer::<u32>(false),
                uniform_buffer::<ViewUniform>(true),
            ),
        ),
    );
    let statistics =
        tracing::enabled!(target: "bevy_core_pipeline::gbuffer_work", tracing::Level::DEBUG);
    let compute = cache.queue_compute_pipeline(ComputePipelineDescriptor {
        label: Some("static GPU scene culling".into()),
        layout: vec![layout.clone()],
        immediate_size: 4,
        shader: load_embedded_asset!(server.as_ref(), "static_gpu_scene.wesl"),
        shader_defs: statistics
            .then(|| "STATIC_SCENE_STATISTICS".into())
            .into_iter()
            .collect(),
        entry_point: Some("cull".into()),
        zero_initialize_workgroup_memory: true,
        ..default()
    });
    commands.insert_resource(StaticGpuScene {
        layout,
        compute,
        variants: HashMap::default(),
        views: default(),
        statistics,
    });
}

fn variant(
    cache: &PipelineCache,
    variants: &mut HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
    shader: &Handle<Shader>,
    stock: CachedRenderPipelineId,
) -> Option<CachedRenderPipelineId> {
    // Wait for the stock descriptor to leave the pending queue before inspecting it.
    cache.get_render_pipeline(stock)?;
    let variant = (*variants.entry(stock).or_insert_with(|| {
        let desc = cache.get_render_pipeline_descriptor(stock);
        if desc.vertex.shader != *shader
            || desc.vertex.buffers.len() != 1
            || desc
                .vertex
                .entry_point
                .as_deref()
                .is_some_and(|entry| entry != "vertex")
            || desc.immediate_size != 0
        {
            return None;
        }
        let mut desc = desc.clone();
        desc.label = Some("static scene G-buffer".into());
        desc.vertex.shader_defs.push("STATIC_SCENE_ROWS".into());
        desc.vertex.buffers.push(bevy_mesh::VertexBufferLayout {
            array_stride: 4,
            step_mode: VertexStepMode::Instance,
            attributes: vec![VertexAttribute {
                format: VertexFormat::Uint32,
                offset: 0,
                shader_location: ROW_LOCATION,
            }],
        });
        Some(cache.queue_render_pipeline(desc))
    }))?;
    cache.get_render_pipeline(variant)?;
    Some(variant)
}

fn collect<'w, P: StaticDeferredPhase>(
    world: &'w World,
    sources: &DrawSources<'w>,
    exclusions: &MainEntityHashSet,
    phase: &BinnedRenderPhase<P>,
    variants: &mut HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
    dependencies: &mut DrawDependencies,
    candidates: &mut Vec<Candidate<'w>>,
) {
    let cache = world.resource::<PipelineCache>();
    let prepass = world.resource::<PrepassPipeline>();
    let Some(known) = world
        .resource::<DrawFunctions<P>>()
        .read()
        .get_id::<DrawPrepass>()
    else {
        return;
    };
    let mut geometries = HashMap::<_, _>::default();
    let mut materials = HashMap::<_, _>::default();
    // The source rows and draw arguments are independent of the stock singleton
    // preprocessing ordinals. The queued bins still own view visibility.
    for ((batch, bin), members) in &phase.unbatchable_meshes {
        if batch.draw_function != known {
            continue;
        }
        let Ok(source) = bin.asset_id.try_typed() else {
            continue;
        };
        let stock = batch.pipeline;
        let Some(pipeline) = *dependencies
            .variants
            .entry(stock)
            .or_insert_with(|| variant(cache, variants, &prepass.default_prepass_shader, stock))
        else {
            continue;
        };
        for (&entity, &render_entity) in &members.entities {
            if exclusions.contains(&entity) {
                continue;
            }
            let Some(model) = sources.models.stock_rigid_model(entity, source) else {
                continue;
            };
            let material = *materials.entry(model.material).or_insert_with(|| {
                let material = prepared_material(sources, model.material);
                dependencies.materials.insert(
                    model.material,
                    material.map(|(binding, group)| (binding.group, binding.slot, group.id())),
                );
                material
            });
            let Some((binding, material)) = material else {
                continue;
            };
            if Some(binding.group.0) != batch.material_bind_group_index
                || binding.slot != model.material_slot
            {
                continue;
            }
            let main_lod = world
                .get::<MainViewMeshLod>(render_entity)
                .filter(|lod| lod.0.current(entity, source, sources.models));
            let Some(geometry) = geometries
                .entry((source, main_lod.map(|lod| lod.0.target)))
                .or_insert_with(|| IndexedGeometry::new(&sources.geometry(source, main_lod)?))
                .as_ref()
            else {
                continue;
            };
            candidates.push(Candidate {
                source: DrawSource {
                    key: RunKey {
                        page: model.buffer.id(),
                        phase: P::INDEX,
                        pipeline,
                        material: material.id(),
                        model: model.binding.id(),
                        vertex: geometry.vertex.id(),
                        index: geometry.index.id(),
                        index_width: if geometry.format == IndexFormat::Uint16 {
                            2
                        } else {
                            4
                        },
                    },
                    entity,
                    job: CullJob {
                        first_row: model.range.start,
                        row_count: model.range.end - model.range.start,
                        ..geometry.job
                    },
                },
                page: model.buffer,
                model: model.binding,
                material,
                vertex: geometry.vertex,
                index: geometry.index,
                format: geometry.format,
            });
        }
    }
}

impl Scratch {
    fn allocate(
        device: &RenderDevice,
        budget: &DedicatedGpuBudget,
        jobs: u32,
        rows: u32,
    ) -> Option<Self> {
        let limits = device.limits();
        let binding_bytes =
            u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size);
        let max_jobs = (binding_bytes / size_of::<CullJob>() as u64) as u32;
        let max_rows = (binding_bytes / 4).min(u64::from(u32::MAX)) as u32;
        if jobs > max_jobs || rows > max_rows {
            return None;
        }
        let job_capacity = jobs.next_power_of_two().min(max_jobs);
        let row_capacity = rows.next_power_of_two().min(max_rows);
        let count_bytes = (u64::from(job_capacity) + 4) * 4;
        let bytes = u64::from(job_capacity) * (size_of::<CullJob>() as u64 + ARG_BYTES)
            + u64::from(row_capacity) * 4
            + count_bytes;
        let mut reservation = budget.reserve(bytes)?;
        reservation.begin_allocation();
        let make = |label, size, usage| {
            device.create_buffer(&BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let jobs = make(
            "static scene jobs",
            u64::from(job_capacity) * size_of::<CullJob>() as u64,
            BufferUsages::STORAGE | BufferUsages::COPY_DST,
        );
        let visible = make(
            "static scene visible rows",
            u64::from(row_capacity) * 4,
            BufferUsages::STORAGE | BufferUsages::VERTEX,
        );
        let args = make(
            "static scene draws",
            u64::from(job_capacity) * ARG_BYTES,
            BufferUsages::STORAGE | BufferUsages::INDIRECT,
        );
        let counts = make(
            "static scene draw counts",
            count_bytes,
            BufferUsages::STORAGE
                | BufferUsages::INDIRECT
                | BufferUsages::COPY_DST
                | BufferUsages::COPY_SRC,
        );
        reservation.confirm();
        Some(Self {
            jobs,
            visible,
            args,
            counts,
            job_capacity,
            row_capacity,
            bytes,
            _reservation: reservation,
        })
    }
}

type SceneCameras = QueryState<(Entity, &'static ExtractedView), With<MainViewMeshLodCamera>>;

fn prepare(world: &mut World, mut cameras: Local<Option<SceneCameras>>) {
    if !world.contains_resource::<StaticGpuScene>() {
        return;
    }
    let cameras = cameras.get_or_insert_with(|| world.query_filtered());
    world.resource_scope(|world, mut scene: Mut<StaticGpuScene>| {
        prepare_views(world, cameras, &mut scene);
    });
}

fn prepare_views(world: &World, cameras: &mut SceneCameras, scene: &mut StaticGpuScene) {
    #[cfg(feature = "trace")]
    let _span = info_span!("prepare static GPU scene").entered();
    let cache = world.resource::<PipelineCache>();
    let Some(budget) = world.get_resource::<StaticGpuSceneBudget>() else {
        return;
    };
    scene
        .views
        .retain(|entity, _| world.get::<MainViewMeshLodCamera>(*entity).is_some());
    let StaticGpuScene {
        views,
        variants,
        layout,
        compute,
        ..
    } = scene;
    let ready = cache.get_compute_pipeline(*compute).is_some();
    let pressure = budget.0.pressure() > 0;
    for view in views.values_mut() {
        view.active = false;
        if !ready || pressure {
            view.clear_plan();
            view.page_bindings.clear();
        }
        if pressure {
            view.uploaded_jobs.clear();
            view.scratch = None;
        }
    }
    if !ready || pressure {
        return;
    }
    let Some(sources) = DrawSources::new(world) else {
        return;
    };
    let device = world.resource::<RenderDevice>();
    let queue = world.resource::<RenderQueue>();
    let layout = cache.get_bind_group_layout(layout);
    let uniforms = &world.resource::<view::ViewUniforms>().uniforms;
    let Some(uniform_buffer) = uniforms.buffer() else {
        return;
    };
    let Some(uniform_binding) = uniforms.binding() else {
        return;
    };
    let opaque = world.resource::<ViewBinnedRenderPhases<Opaque3dDeferred>>();
    let mask = world.resource::<ViewBinnedRenderPhases<AlphaMask3dDeferred>>();
    let mesh_assets = world
        .get_resource_ref::<RenderAssets<RenderMesh>>()
        .expect("prepared mesh assets");
    let prepass = world.resource::<PrepassPipeline>();
    let lods = world
        .get_resource::<planar_lods::MainViewLodRevision>()
        .map_or(0, |revision| revision.0);
    for (view, extracted) in cameras.iter(world) {
        let measured =
            tracing::enabled!(target: "bevy_core_pipeline::gbuffer_work", tracing::Level::DEBUG)
                .then(bevy_platform::time::Instant::now);
        let Some(view_bindings) = view_bindings(world, view) else {
            continue;
        };
        if world.get_resource::<StockPlanarLods>().is_some_and(|lods| {
            lods.phase::<Opaque3dDeferred>(view).is_some()
                || lods.phase::<AlphaMask3dDeferred>(view).is_some()
        }) {
            continue;
        }
        let retained = &extracted.retained_view_entity;
        let opaque = opaque.get(retained);
        let mask = mask.get(retained);
        let exclusions = sources.models.primary_members(view);
        let revision = sources
            .allocator
            .content_generation()
            .map(|meshes| ViewRevision {
                bins: [
                    opaque.map(BinnedRenderPhase::unbatchable_revision),
                    mask.map(BinnedRenderPhase::unbatchable_revision),
                ],
                meshes,
                mesh_assets: mesh_assets.last_changed(),
                models: sources.models.stock_revision,
                lods,
            });
        let prepared = views.entry(view).or_default();
        if prepared.view_buffer != Some(uniform_buffer.id()) {
            prepared.view_buffer = Some(uniform_buffer.id());
            prepared.page_bindings.clear();
            prepared.clear_plan();
        }
        prepared.view_offset = view_bindings.offsets[0];
        let reused = revision.is_some()
            && prepared.revision == revision
            && prepared.exclusions == exclusions
            && prepared.dependencies.current(
                &sources,
                cache,
                variants,
                &prepass.default_prepass_shader,
            );
        if reused {
            prepared.active = true;
            prepared.observe_plan(0);
        } else {
            let mut candidates = Vec::new();
            let mut dependencies = DrawDependencies::default();
            if let Some(phase) = opaque {
                collect(
                    world,
                    &sources,
                    &exclusions,
                    phase,
                    variants,
                    &mut dependencies,
                    &mut candidates,
                );
            }
            if let Some(phase) = mask {
                collect(
                    world,
                    &sources,
                    &exclusions,
                    phase,
                    variants,
                    &mut dependencies,
                    &mut candidates,
                );
            }
            if !candidates.is_empty() {
                prepared.prepare(
                    device,
                    queue,
                    &budget.0,
                    &layout,
                    uniform_binding.clone(),
                    &mut candidates,
                );
                if prepared.active {
                    prepared.revision = revision;
                    prepared.exclusions = exclusions;
                    prepared.dependencies = dependencies;
                }
            }
        }
        if let Some(started) = measured {
            tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
                frame = world.resource::<FrameCount>().0, ?view,
                prepare_us = started.elapsed().as_micros() as u64, reused, "static GPU scene preparation");
        }
    }
    for prepared in views.values_mut().filter(|view| !view.active) {
        prepared.clear_plan();
        prepared.page_bindings.clear();
    }
}

impl ViewScene {
    fn clear_plan(&mut self) {
        self.revision = None;
        self.sources.clear();
        self.jobs.clear();
        self.runs.clear();
        self.dispatches.clear();
        self.members.iter_mut().for_each(|members| members.clear());
    }

    fn prepare(
        &mut self,
        device: &RenderDevice,
        queue: &RenderQueue,
        budget: &DedicatedGpuBudget,
        layout: &BindGroupLayout,
        view_binding: BindingResource<'_>,
        candidates: &mut [Candidate<'_>],
    ) {
        if self.sources.len() == candidates.len()
            && self
                .sources
                .iter()
                .zip(&*candidates)
                .all(|(previous, current)| *previous == current.source)
        {
            self.active = true;
            self.observe_plan(0);
            return;
        }
        self.clear_plan();
        let Some(row_count) = candidates
            .iter()
            .try_fold(0_u32, |n, row| n.checked_add(row.source.job.row_count))
        else {
            return;
        };
        let Ok(job_count) = u32::try_from(candidates.len()) else {
            return;
        };
        if self.scratch.as_ref().is_none_or(|scratch| {
            scratch.job_capacity < job_count || scratch.row_capacity < row_count
        }) {
            if let Some(scratch) = Scratch::allocate(device, budget, job_count, row_count) {
                self.page_bindings.clear();
                self.uploaded_jobs.clear();
                self.scratch = Some(scratch);
            } else {
                self.page_bindings.clear();
                self.uploaded_jobs.clear();
                self.scratch = None;
                return;
            }
        }
        let scratch = self
            .scratch
            .as_ref()
            .expect("allocated static scene scratch");
        self.sources
            .extend(candidates.iter().map(|candidate| candidate.source));
        candidates.sort_unstable_by_key(|a| a.source.key);
        let mut first_visible = 0;
        for page in candidates.chunk_by(|a, b| a.source.key.page == b.source.key.page) {
            let first_job = self.jobs.len() as u32;
            let page_id = page[0].source.key.page;
            let (_, used) = self.page_bindings.entry(page_id).or_insert_with(|| {
                let bindings = device.create_bind_group(
                    "static GPU scene page",
                    layout,
                    &BindGroupEntries::sequential((
                        page[0].page.as_entire_binding(),
                        scratch.jobs.as_entire_binding(),
                        scratch.args.as_entire_binding(),
                        scratch.visible.as_entire_binding(),
                        scratch.counts.as_entire_binding(),
                        view_binding.clone(),
                    )),
                );
                (bindings, true)
            });
            *used = true;
            for run in page.chunk_by(|a, b| a.source.key == b.source.key) {
                let first = &run[0];
                let key = first.source.key;
                let first_arg = self.jobs.len() as u32;
                let run_index = self.runs.len() as u32;
                self.runs.push(Run {
                    phase: key.phase,
                    pipeline: key.pipeline,
                    model: first.model.clone(),
                    material: first.material.clone(),
                    vertex: first.vertex.clone(),
                    index: first.index.clone(),
                    format: first.format,
                    first_arg,
                    capacity: run.len() as u32,
                });
                for candidate in run {
                    let job = CullJob {
                        first_visible,
                        first_arg,
                        run: run_index,
                        ..candidate.source.job
                    };
                    first_visible += job.row_count;
                    self.jobs.push(job);
                    self.members[key.phase].insert(candidate.source.entity);
                }
            }
            self.dispatches.push(Dispatch {
                page: page_id,
                jobs: first_job..self.jobs.len() as u32,
            });
        }
        let first_changed = self
            .jobs
            .iter()
            .zip(&self.uploaded_jobs)
            .position(|(current, previous)| current != previous)
            .unwrap_or(self.jobs.len().min(self.uploaded_jobs.len()));
        if first_changed < self.jobs.len() {
            queue.write_buffer(
                &scratch.jobs,
                (first_changed * size_of::<CullJob>()) as u64,
                bytemuck::cast_slice(&self.jobs[first_changed..]),
            );
            self.uploaded_jobs.truncate(first_changed);
            self.uploaded_jobs
                .extend_from_slice(&self.jobs[first_changed..]);
        } else {
            self.uploaded_jobs.truncate(self.jobs.len());
        }
        self.page_bindings
            .retain(|_, (_, used)| core::mem::take(used));
        self.active = true;
        self.observe_plan(self.jobs.len() - first_changed);
    }

    fn observe_plan(&self, jobs_written: usize) {
        tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
            jobs = self.jobs.len(),
            candidates = self.jobs.last().map_or(0, |job| job.first_visible + job.row_count),
            calls = self.runs.len(), slabs = self.dispatches.len(),
            bytes = self.scratch.as_ref().map_or(0, |scratch| scratch.bytes),
            jobs_written, "static GPU scene commands");
    }
}

pub(super) fn encode(world: &World, view: Entity, ctx: &mut RenderContext<'_, '_>) {
    let Some(scene) = world.get_resource::<StaticGpuScene>() else {
        return;
    };
    let Some(view) = scene.views.get(&view).filter(|view| view.active) else {
        return;
    };
    let scratch = view
        .scratch
        .as_ref()
        .expect("prepared static scene scratch");
    let cache = world.resource::<PipelineCache>();
    let pipeline = cache
        .get_compute_pipeline(scene.compute)
        .expect("prepared static scene compute");
    let device = world.resource::<RenderDevice>();
    let max_dispatch = device.limits().max_compute_workgroups_per_dimension as usize;
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let encoder = ctx.command_encoder();
    encoder.clear_buffer(&scratch.counts, 0, Some(view.runs.len() as u64 * 4));
    let stats_offset = u64::from(scratch.job_capacity) * 4;
    if scene.statistics {
        encoder.clear_buffer(&scratch.counts, stats_offset, Some(16));
    }
    let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
        label: Some("static GPU scene culling"),
        timestamp_writes: None,
    });
    let span = diagnostics.pass_span(&mut pass, "static GPU scene culling");
    pass.set_pipeline(pipeline);
    for Dispatch { page, jobs } in &view.dispatches {
        pass.set_bind_group(0, &view.page_bindings[page].0, &[view.view_offset]);
        for start in (jobs.start..jobs.end).step_by(max_dispatch) {
            pass.set_immediates(0, bytemuck::bytes_of(&start));
            pass.dispatch_workgroups((jobs.end - start).min(max_dispatch as u32), 1, 1);
        }
    }
    span.end(&mut pass);
    drop(pass);
    let frame = world.resource::<FrameCount>().0;
    if scene.statistics && frame % 16 == 0 {
        let readback = device.create_buffer(&BufferDescriptor {
            label: Some("static scene counts readback"),
            size: 16,
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_buffer_to_buffer(&scratch.counts, stats_offset, &readback, 0, Some(16));
        let mapped = readback.clone();
        encoder.map_buffer_on_submit(&readback, MapMode::Read, .., move |result| {
            if result.is_ok() {
                if let Ok(data) = mapped.slice(..).get_mapped_range() {
                    let words: &[u32] = bytemuck::cast_slice(&data);
                    let index_references = u64::from(words[2]) | (u64::from(words[3]) << 32);
                    tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
                        frame, draws = words[0], instances = words[1], index_references,
                        "static GPU scene emitted");
                }
                mapped.unmap();
            }
        });
    }
}

pub(super) fn draw<'w, P: StaticDeferredPhase>(
    world: &'w World,
    view: Entity,
    pass: &mut TrackedRenderPass<'w>,
    bindings: &ViewBindings<'w>,
) -> Option<&'w MainEntityHashSet> {
    let scene = world
        .get_resource::<StaticGpuScene>()?
        .views
        .get(&view)
        .filter(|view| view.active)?;
    let members = &scene.members[P::INDEX];
    if members.is_empty() {
        return None;
    }
    let cache = world.resource::<PipelineCache>();
    let scratch = scene.scratch.as_ref()?;
    for (index, run) in scene
        .runs
        .iter()
        .enumerate()
        .filter(|(_, run)| run.phase == P::INDEX)
    {
        let pipeline = cache
            .get_render_pipeline(run.pipeline)
            .expect("prepared static scene pipeline");
        pass.set_item_pipeline(run.pipeline, pipeline);
        pass.set_bind_group(0, bindings.group, &bindings.offsets[..bindings.count]);
        pass.set_bind_group(1, bindings.empty, &[]);
        pass.set_bind_group(2, &run.model, &[]);
        pass.set_bind_group(3, &run.material, &[]);
        pass.set_vertex_buffer(0, run.vertex.slice(..));
        pass.set_vertex_buffer(1, scratch.visible.slice(..));
        pass.set_index_buffer(run.index.slice(..), run.format);
        pass.multi_draw_indexed_indirect_count(
            &scratch.args,
            u64::from(run.first_arg) * ARG_BYTES,
            &scratch.counts,
            index as u64 * 4,
            run.capacity,
        );
    }
    Some(members)
}
