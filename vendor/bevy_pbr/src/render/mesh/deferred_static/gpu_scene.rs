//! Main-view visibility and indirect commands over the existing static model pages.
use super::color_lods::{self, ColorLodPipeline, ExtractedColorLods};
use super::*;
use bevy_app::App;
use bevy_camera::{primitives::Frustum, visibility::GpuFrustumView};
use bevy_ecs::entity::EntityHashMap;
use bevy_render::{
    Render, RenderStartup, RenderSystems,
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    diagnostic::RecordDiagnostics,
    material_bind_groups::MaterialBindGroupIndex,
    render_asset::ExtractedAssets,
    render_phase::ViewBinnedRenderPhases,
    renderer::RenderContext,
    view::ViewUniform,
};
use bytemuck::{Pod, Zeroable};

mod active_jobs;
mod startup;
use active_jobs::ActiveJobs;
pub use startup::{
    PrepareStaticColorGpuScene, StaticColorCoverage, StaticColorRequirement, static_color_lods_confirmed,
};

/// Transient view backing participates in the same physical budget as the model pages.
#[derive(Resource)]
pub struct StaticGpuSceneBudget(pub Arc<DedicatedGpuBudget>);

const ROW_LOCATION: u32 = 8;
const VISIBLE_ROW_BYTES: u64 = 3 * size_of::<u32>() as u64;
const WORKGROUP_SIZE: u32 = 64;
const ARG_BYTES: u64 = size_of::<DrawIndexedIndirectArgs>() as u64;
const ACTIVE_JOB_BYTES: u64 = size_of::<u32>() as u64;
const COUNT_BYTES: u64 = 5 * ACTIVE_JOB_BYTES;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct CullJob {
    center: [f32; 3],
    first_row: u32,
    half_extents: [f32; 3],
    row_count: u32,
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    test_frustum: u32,
    bindings: [u32; 2],
    _pad: [u32; 2],
    group_center: [f32; 3],
    test_group: u32,
    group_half_extents: [f32; 3],
    _group_pad: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct RunKey {
    page: BufferId,
    pipeline: Option<CachedRenderPipelineId>,
    direct: Option<CachedRenderPipelineId>,
    material: u32,
    model: BindGroupId,
    metadata: Option<MeshSlabId>,
    phase: usize,
    // Growing a slab replaces its buffer while preserving its ID and offsets.
    vertex: MeshSlabId,
    index: MeshSlabId,
    index_width: u8,
}

struct Candidate<'w> {
    key: RunKey,
    job: CullJob,
    #[cfg(feature = "render-debug")]
    emitted: AssetId<Mesh>,
    page: &'w Buffer,
    model: &'w BindGroup,
}

#[derive(Clone, Copy)]
struct JobSlot {
    run: RunKey,
    index: u32,
    #[cfg(feature = "render-debug")]
    emitted: AssetId<Mesh>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct QueuedPlacement {
    render: Entity,
    source: AssetId<Mesh>,
    pipeline: CachedRenderPipelineId,
}

struct Member {
    queued: QueuedPlacement,
    target: Option<AssetId<Mesh>>,
    target_material: Option<AssetId<StandardMaterial>>,
    slot: Option<JobSlot>,
    waiting: Option<CachedRenderPipelineId>,
}

struct Run {
    model_page: Buffer,
    model: BindGroup,
    color_model: Option<(BufferId, Arc<BindGroup>)>,
    members: MainEntityHashSet,
    owners: usize,
    jobs: Vec<CullJob>,
    holes: Vec<u32>,
    changed: Vec<u32>,
    active_jobs: Option<ActiveJobs>,
    gpu: Option<RunGpu>,
    active: bool,
    direct_ready: bool,
}

struct RunGpu {
    jobs: Buffer,
    args: Buffer,
    counts: Buffer,
    bind_group: Option<BindGroup>,
    capacity: u32,
    bytes: u64,
    _reservation: DedicatedGpuReservation,
}

struct VisibleRows {
    buffer: Buffer,
    _reservation: DedicatedGpuReservation,
}

#[derive(Default)]
struct PhaseScene {
    phase_id: Option<u64>,
    members: MainEntityHashMap<Member>,
    meshes: HashMap<AssetId<Mesh>, MainEntityHashSet>,
    materials: HashMap<AssetId<StandardMaterial>, MainEntityHashSet>,
    waiting: HashMap<CachedRenderPipelineId, MainEntityHashSet>,
    runs: alloc::collections::BTreeMap<RunKey, Run>,
    fallback: MainEntityHashSet,
    dirty: MainEntityHashSet,
    dependency_changes: MainEntityHashSet,
    pending_lods: MainEntityHashSet,
}

#[derive(Default)]
struct ViewScene {
    active: bool,
    indirect_runs: usize,
    phases: [PhaseScene; 2],
    rows: HashMap<BufferId, VisibleRows>,
    view_buffer: Option<BufferId>,
    view_offset: u32,
}

#[derive(Resource)]
pub(crate) struct StaticGpuSceneEnabled {
    pub(crate) split_shadow_encoders: bool,
}

#[derive(Resource)]
pub(crate) struct StaticColorSceneEnabled;

#[derive(Resource)]
struct StaticGpuScene {
    compute: Option<(BindGroupLayoutDescriptor, CachedComputePipelineId)>,
    direct: bool,
    variants: HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
    direct_variants: HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
    views: EntityHashMap<ViewScene>,
    statistics: bool,
}

enum Variant {
    Ready(CachedRenderPipelineId),
    Pending,
    Unsupported,
}

impl<'w> Candidate<'w> {
    fn resolve(
        sources: &DrawSources<'w>,
        entity: MainEntity,
        source: AssetId<Mesh>,
        pipeline: Option<CachedRenderPipelineId>,
        direct: Option<CachedRenderPipelineId>,
        phase: usize,
        geometry: &IndexedGeometry,
        selected: Option<ColorLodPipeline>,
        resident_frustum: bool,
    ) -> Option<Self> {
        let model = sources.models.stock_rigid_model(entity, source)?;
        let metadata = if selected.is_some() {
            geometry.decode(sources.allocator)?
        } else {
            None
        };
        let mut job = geometry.job;
        if resident_frustum
            && let Some((aabb, pose)) = sources.models.gpu_frustum_bounds(entity)
        {
            // The representative bounds cover all instance poses and authored tiers.
            // Transform to a conservative world-space box for a cheap group reject.
            let center = pose.transform_point3a(aabb.center);
            let half = pose.matrix3.x_axis.abs() * aabb.half_extents.x
                + pose.matrix3.y_axis.abs() * aabb.half_extents.y
                + pose.matrix3.z_axis.abs() * aabb.half_extents.z;
            if center.is_finite() && half.is_finite() && half.min_element() >= 0.0 {
                job.group_center = center.to_array();
                job.group_half_extents = half.to_array();
                job.test_group = 1;
            }
        }
        Some(Self {
            key: RunKey {
                page: model.buffer.id(),
                pipeline,
                direct,
                material: selected.map_or(model.material_group.0, |chosen| chosen.material.group.0),
                model: model.binding.id(),
                metadata: metadata.map(|(slab, _)| slab),
                phase,
                vertex: geometry.vertex,
                index: geometry.index,
                index_width: if geometry.format == IndexFormat::Uint16 {
                    2
                } else {
                    4
                },
            },
            job: CullJob {
                first_row: model.range.start,
                row_count: model.range.end - model.range.start,
                bindings: [
                    selected.map_or(u32::MAX, |chosen| u32::from(chosen.material.slot.0)),
                    metadata.map_or(u32::MAX, |(_, index)| index),
                ],
                ..job
            },
            #[cfg(feature = "render-debug")]
            emitted: geometry.mesh,
            page: model.buffer,
            model: model.binding,
        })
    }
}
struct IndexedGeometry {
    mesh: AssetId<Mesh>,
    decode: bool,
    vertex: MeshSlabId,
    index: MeshSlabId,
    format: IndexFormat,
    job: CullJob,
}

impl IndexedGeometry {
    fn new(geometry: &ShadowDrawGeometry<'_>, allocator: &MeshAllocator) -> Option<Self> {
        let (mesh, vertex, _) = geometry.stock_indexed()?;
        let slabs = allocator.mesh_slabs(&geometry.id)?;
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
            mesh: geometry.id,
            decode: static_instances::needs_vertex_decode_metadata(
                mesh.layout.0.get_attribute_compression(),
            ),
            vertex: slabs.vertex_slab_id,
            index: slabs.index_slab_id?,
            format: indexed.index_format,
            job,
        })
    }

    fn decode(&self, allocator: &MeshAllocator) -> Option<Option<(MeshSlabId, u32)>> {
        if !self.decode {
            return Some(None);
        }
        let slab = allocator.mesh_slabs(&self.mesh)?.metadata_slab_id?;
        let slice = allocator.mesh_metadata_slice(&self.mesh)?;
        Some(Some((slab, slice.range.start)))
    }
}

pub(crate) fn install(app: &mut App) {
    embedded_asset!(app, "static_gpu_scene.wesl");
    app.sub_app_mut(RenderApp)
        .init_resource::<crate::render::shadow_tile_overlay::DirectionalScene>()
        .add_systems(RenderStartup, initialize)
        .add_systems(
            Render,
            crate::render::shadow_tile_overlay::prepare_directional_scene
                .in_set(crate::PrepareDirectionalGpuScene),
        )
        .configure_sets(
            Render,
            crate::PrepareDirectionalGpuScene
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Render,
            prepare
                .in_set(PrepareStaticColorGpuScene)
                .after(RenderSystems::PrepareBindGroups)
                .before(RenderSystems::Render),
        );
}

fn supports_indirect(device: &RenderDevice, adapter: &RenderAdapter) -> bool {
    let limits = device.limits();
    device.features().contains(
        WgpuFeatures::INDIRECT_FIRST_INSTANCE
            | WgpuFeatures::MULTI_DRAW_INDIRECT_COUNT
            | WgpuFeatures::IMMEDIATES,
    )
        && adapter
            .get_downlevel_capabilities()
            .flags
            .contains(DownlevelFlags::COMPUTE_SHADERS | DownlevelFlags::INDIRECT_EXECUTION)
        && limits.max_storage_buffers_per_shader_stage >= 5
        && limits.max_compute_workgroup_size_x >= WORKGROUP_SIZE
        && limits.max_compute_invocations_per_workgroup >= WORKGROUP_SIZE
        && limits.max_compute_workgroups_per_dimension != 0
        && limits.max_immediate_size >= 4
        && limits.max_vertex_attributes > ROW_LOCATION
        && limits.max_vertex_buffers >= 2
}

#[cfg(feature = "render-debug")]
pub(in crate::render::mesh) fn diagnostic_route(world: &World, eye: Entity) -> &'static str {
    let device = world.resource::<RenderDevice>();
    let adapter = world.resource::<RenderAdapter>();
    if !supports_indirect(device, adapter) {
        return "device has no supported counted static scene path";
    }
    let Some(scene) = world.get_resource::<StaticGpuScene>() else {
        return "static scene producer is not installed";
    };
    if scene.compute.is_none() {
        return "pooled direct static scene requested";
    }
    let Some(view) = scene.views.get(&eye) else {
        return "no static scene prepared for this eye";
    };
    if view.indirect_runs != 0 {
        "counted static runs prepared for this eye"
    } else {
        "no counted static runs prepared for this eye"
    }
}

/// A deferred camera may keep marked rigid candidates admitted for GPU culling.
/// The direct and CPU-visibility controls retain the stock camera frustum.
pub fn resident_static_culling_supported(device: &RenderDevice, adapter: &RenderAdapter) -> bool {
    !matches!(
        std::env::var("MUNDUS_STATIC_GPU_SCENE").as_deref().ok(),
        Some("direct" | "cpu-visibility")
    ) && supports_indirect(device, adapter)
}

fn initialize(
    mut commands: Commands,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    cache: Res<PipelineCache>,
    server: Res<AssetServer>,
    mut meshes: ResMut<RenderAssets<RenderMesh>>,
) {
    let limits = device.limits();
    let mode = std::env::var_os("MUNDUS_STATIC_GPU_SCENE");
    let force_direct = mode.as_deref() == Some(std::ffi::OsStr::new("direct"));
    let indirect = !force_direct && supports_indirect(&device, &adapter);
    let direct = device.features().contains(WgpuFeatures::IMMEDIATES)
        && limits.max_immediate_size >= 8
        && !bevy_render::storage_buffers_are_unsupported(&limits);
    if !indirect {
        commands.remove_resource::<StaticGpuSceneEnabled>();
    }
    if !indirect && !direct {
        commands.remove_resource::<StaticColorSceneEnabled>();
        commands.remove_resource::<StaticGpuScene>();
        return;
    }
    use bevy_render::render_resource::binding_types::{
        storage_buffer_read_only, storage_buffer_read_only_sized,
        storage_buffer_sized, uniform_buffer,
    };
    let statistics =
        tracing::enabled!(target: "bevy_core_pipeline::gbuffer_work", tracing::Level::DEBUG);
    let compute = indirect.then(|| {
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
                    storage_buffer_sized(false, core::num::NonZeroU64::new(VISIBLE_ROW_BYTES)),
                    storage_buffer_sized(
                        false,
                        core::num::NonZeroU64::new(COUNT_BYTES + ACTIVE_JOB_BYTES),
                    ),
                    uniform_buffer::<ViewUniform>(true),
                ),
            ),
        );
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
        (layout, compute)
    });
    meshes.track_changes();
    if indirect {
        commands.insert_resource(StaticGpuSceneEnabled {
            split_shadow_encoders: mode.as_deref() == Some(std::ffi::OsStr::new("split-encoders")),
        });
    }
    commands.insert_resource(StaticColorSceneEnabled);
    commands.insert_resource(StaticGpuScene {
        compute,
        direct,
        variants: HashMap::default(),
        direct_variants: HashMap::default(),
        views: default(),
        statistics,
    });
}

fn variant(
    cache: &PipelineCache,
    variants: &mut HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>,
    shader: &Handle<Shader>,
    stock: CachedRenderPipelineId,
    direct: bool,
) -> Variant {
    // Wait for the stock descriptor to leave the pending queue before inspecting it.
    if cache.get_render_pipeline(stock).is_none() {
        return Variant::Pending;
    }
    let variant = *variants.entry(stock).or_insert_with(|| {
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
        let capability = if direct {
            "STATIC_COLOR_LOD"
        } else {
            "STATIC_SCENE_ROWS"
        };
        desc.label = Some(
            if direct {
                "direct static LOD"
            } else {
                "static scene G-buffer"
            }
            .into(),
        );
        desc.vertex.shader_defs.push(capability.into());
        if let Some(fragment) = &mut desc.fragment {
            fragment.shader_defs.push(capability.into());
        }
        if direct {
            desc.immediate_size = 8;
        } else {
            desc.vertex.buffers.push(bevy_mesh::VertexBufferLayout {
                array_stride: VISIBLE_ROW_BYTES,
                step_mode: VertexStepMode::Instance,
                attributes: vec![VertexAttribute {
                    format: VertexFormat::Uint32x3,
                    offset: 0,
                    shader_location: ROW_LOCATION,
                }],
            });
        }
        Some(cache.queue_render_pipeline(desc))
    });
    match variant {
        None => Variant::Unsupported,
        Some(variant) if cache.get_render_pipeline(variant).is_some() => Variant::Ready(variant),
        Some(_) => Variant::Pending,
    }
}

#[derive(Default)]
struct PhaseChanges {
    affected: usize,
    queue: usize,
    model: usize,
    primary: usize,
    lod: usize,
    mesh: usize,
    pipeline: usize,
    prepared_lods: usize,
    material_lods: usize,
    shared_lod_runs: usize,
    lod_census: LodRunCensus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LodRunExclusion {
    StaleSource,
    PrimaryClaim,
    MissingModelRows,
    MissingSelectedMesh,
    MissingSelectedMaterial,
    MissingSelectedSpecialization,
    IndirectDisabled,
    IndirectPipelinePending,
    IndirectPipelineUnsupported,
    MissingSourceGeometry,
    MissingSelectedGeometry,
    MissingSourceDecode,
    MissingSelectedDecode,
    MissingSourceMaterial,
    StaleSourceMaterial,
    MissingRunBacking,
    Phase,
    Pipeline,
    MaterialGroup,
    ModelBacking,
    VertexSlab,
    IndexSlab,
    IndexWidth,
    DecodeSlab,
}

#[derive(Default)]
struct LodRunCensus {
    events: usize,
    rows: u64,
    compatible: usize,
    compatible_rows: u64,
    compatible_geometry_only: usize,
    compatible_geometry_only_rows: u64,
    literal_stock_matches: usize,
    exclusions: alloc::collections::BTreeMap<LodRunExclusion, (usize, u64)>,
}

impl LodRunCensus {
    fn merge(&mut self, other: Self) {
        self.events += other.events;
        self.rows += other.rows;
        self.compatible += other.compatible;
        self.compatible_rows += other.compatible_rows;
        self.compatible_geometry_only += other.compatible_geometry_only;
        self.compatible_geometry_only_rows += other.compatible_geometry_only_rows;
        self.literal_stock_matches += other.literal_stock_matches;
        for (reason, (events, rows)) in other.exclusions {
            let total = self.exclusions.entry(reason).or_default();
            total.0 += events;
            total.1 += rows;
        }
    }

    fn observe(
        &mut self,
        rows: u64,
        result: Result<LodRunCompatibility, LodRunExclusion>,
    ) {
        self.events += 1;
        self.rows += rows;
        match result {
            Ok(compatible) => {
                self.compatible += 1;
                self.compatible_rows += rows;
                if compatible.geometry_only {
                    self.compatible_geometry_only += 1;
                    self.compatible_geometry_only_rows += rows;
                }
                self.literal_stock_matches += usize::from(compatible.literal_stock);
            }
            Err(reason) => {
                let total = self.exclusions.entry(reason).or_default();
                total.0 += 1;
                total.1 += rows;
            }
        }
    }
}

struct LodRunCompatibility {
    geometry_only: bool,
    literal_stock: bool,
}

#[expect(clippy::too_many_arguments, reason = "one prepared source and its offered color LOD")]
fn lod_run_compatibility(
    sources: &DrawSources<'_>,
    model: Option<&static_instances::StockModelRows<'_>>,
    entity: MainEntity,
    queued: QueuedPlacement,
    phase: usize,
    lod: StaticColorLod,
    primary_claimed: bool,
    color: Option<ColorLodPipeline>,
    indirect: Result<CachedRenderPipelineId, LodRunExclusion>,
    candidate: Option<&Candidate<'_>>,
    selected_geometry: Option<&Option<IndexedGeometry>>,
    source_geometry: &mut HashMap<AssetId<Mesh>, Option<IndexedGeometry>>,
    stock_override: bool,
) -> Result<LodRunCompatibility, LodRunExclusion> {
    use LodRunExclusion::*;
    if lod.source != queued.source {
        return Err(StaleSource);
    }
    if primary_claimed {
        return Err(PrimaryClaim);
    }
    let model = model.ok_or(MissingModelRows)?;
    let color = color.ok_or_else(|| {
        if sources.meshes.get(lod.mesh).is_none() {
            MissingSelectedMesh
        } else if sources.materials.get(lod.material.untyped()).is_none() {
            MissingSelectedMaterial
        } else {
            MissingSelectedSpecialization
        }
    })?;
    if color.phase != phase {
        return Err(Phase);
    }
    if color.stock != queued.pipeline {
        return Err(Pipeline);
    }
    let indirect = indirect?;
    let candidate = candidate.ok_or_else(|| match selected_geometry {
        Some(Some(_)) => MissingSelectedDecode,
        _ => MissingSelectedGeometry,
    })?;
    let geometry = source_geometry
        .entry(queued.source)
        .or_insert_with(|| {
            IndexedGeometry::new(&sources.geometry(queued.source, None)?, sources.allocator)
        })
        .as_ref()
        .ok_or(MissingSourceGeometry)?;
    let material = sources
        .materials
        .get(model.material.untyped())
        .ok_or(MissingSourceMaterial)?;
    if sources.material_instances.mesh_material(entity) != Some(model.material.untyped())
        || material.binding.group != model.material_group
    {
        return Err(StaleSourceMaterial);
    }
    // Evaluate the source with the same explicit row bindings as the selected
    // color variant. Equal prepared stock pipelines reuse the same variants.
    let explicit_stock = Candidate::resolve(
        sources,
        entity,
        queued.source,
        Some(indirect),
        candidate.key.direct,
        phase,
        geometry,
        Some(ColorLodPipeline {
            stock: queued.pipeline,
            phase,
            material: material.binding,
        }),
        false,
    )
    .ok_or(MissingSourceDecode)?;
    explicit_stock.key.lod_mismatch(candidate.key)?;
    let key = candidate.key;
    if material_group(sources.allocators, key.material).is_none()
        || sources.allocator.buffer_for_slab(key.vertex).is_none()
        || sources.allocator.buffer_for_slab(key.index).is_none()
        || key.metadata.is_some_and(|slab| sources.allocator.buffer_for_slab(slab).is_none())
    {
        return Err(MissingRunBacking);
    }
    let literal_stock = RunKey {
        direct: None,
        material: model.material_group.0,
        metadata: None,
        ..explicit_stock.key
    };
    Ok(LodRunCompatibility {
        geometry_only: lod.material == model.material,
        literal_stock: !stock_override && candidate.key == literal_stock,
    })
}

impl RunKey {
    fn lod_mismatch(self, other: Self) -> Result<(), LodRunExclusion> {
        use LodRunExclusion::*;
        if self.phase != other.phase {
            Err(Phase)
        } else if self.pipeline != other.pipeline || self.direct != other.direct {
            Err(Pipeline)
        } else if self.material != other.material {
            Err(MaterialGroup)
        } else if self.page != other.page || self.model != other.model {
            Err(ModelBacking)
        } else if self.vertex != other.vertex {
            Err(VertexSlab)
        } else if self.index != other.index {
            Err(IndexSlab)
        } else if self.index_width != other.index_width {
            Err(IndexWidth)
        } else if self.metadata != other.metadata {
            Err(DecodeSlab)
        } else {
            debug_assert!(self == other);
            Ok(())
        }
    }
}

fn ready_indirect_variant(
    pipelines: &ScenePipelines<'_>,
    cache: &PipelineCache,
    stock: CachedRenderPipelineId,
) -> Result<CachedRenderPipelineId, LodRunExclusion> {
    use LodRunExclusion::*;
    let variants = pipelines.indirect.as_ref().ok_or(IndirectDisabled)?;
    match variants.get(&stock) {
        Some(Some(id)) if cache.get_render_pipeline(*id).is_some() => Ok(*id),
        Some(None) => Err(IndirectPipelineUnsupported),
        _ => Err(IndirectPipelinePending),
    }
}

type SceneCameras = QueryState<(Entity, &'static ExtractedView), With<MainViewMeshLodCamera>>;

fn prepare(world: &mut World, mut cameras: Local<Option<SceneCameras>>) {
    if !world.contains_resource::<StaticGpuScene>() {
        return;
    }
    #[cfg(feature = "trace")]
    let _span = info_span!("prepare static GPU scene").entered();
    let cameras = cameras.get_or_insert_with(|| world.query_filtered());
    // World scopes let us drain the authoritative queue deltas and consult the
    // resources published by the final bind-group and HLOD transactions.
    let cameras: Vec<_> = cameras
        .iter(world)
        .map(|(entity, view)| (entity, view.retained_view_entity))
        .collect();
    world.resource_scope(|world, mut scene: Mut<StaticGpuScene>| {
        scene.views.retain(|entity, _| cameras.iter().any(|(eye, _)| eye == entity));
        let scene = &mut *scene;
        let retain_hidden = world.get_resource::<StaticGpuSceneBudget>()
            .is_some_and(|budget| budget.0.pressure() == 0);
        for (eye, retained) in cameras {
            let start = scene.statistics.then(bevy_platform::time::Instant::now);
            let view = scene.views.entry(eye).or_default();
            let mut color_pipelines = HashMap::default();
            let mut pipelines = ScenePipelines {
                indirect: scene.compute.is_some().then_some(&mut scene.variants),
                direct: scene.direct.then_some(&mut scene.direct_variants),
            };
            let opaque = update_phase::<Opaque3dDeferred>(
                world, eye, retained, &mut view.phases[0], &mut pipelines,
                &mut color_pipelines, retain_hidden, scene.statistics,
            );
            let mask = update_phase::<AlphaMask3dDeferred>(
                world, eye, retained, &mut view.phases[1], &mut pipelines,
                &mut color_pipelines, retain_hidden, scene.statistics,
            );
            let affected = opaque.affected + mask.affected;
            let updated = start.map(|start| start.elapsed().as_micros() as u64);
            world.resource_scope(|world, mut models: Mut<StaticMeshInstanceBuffers>| {
                let cache = world.resource::<PipelineCache>();
                view.prepare(
                    world,
                    &mut models,
                    eye,
                    scene.compute.as_ref().and_then(|(layout, compute)| {
                        cache.get_compute_pipeline(*compute)?;
                        Some(cache.get_bind_group_layout(layout))
                    }).as_ref(),
                    scene.statistics,
                );
            });
            if let Some(start) = start {
                tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
                    frame = world.resource::<FrameCount>().0, view = ?eye,
                    prepare_us = start.elapsed().as_micros() as u64, update_us = updated.unwrap_or_default(),
                    reused = affected == 0, affected,
                    queued = opaque.queue + mask.queue,
                    model = opaque.model + mask.model,
                    primary = opaque.primary + mask.primary,
                    lod = opaque.lod + mask.lod,
                    mesh = opaque.mesh + mask.mesh,
                    pipeline = opaque.pipeline + mask.pipeline,
                    prepared_lods = opaque.prepared_lods + mask.prepared_lods,
                    material_lods = opaque.material_lods + mask.material_lods,
                    shared_lod_runs = opaque.shared_lod_runs + mask.shared_lod_runs,
                    "static GPU scene preparation");
                let mut census = opaque.lod_census;
                census.merge(mask.lod_census);
                if census.events != 0 {
                    tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
                        frame = world.resource::<FrameCount>().0, view = ?eye,
                        lod_events = census.events, known_rows = census.rows,
                        compatible_events = census.compatible, compatible_rows = census.compatible_rows,
                        compatible_geometry_only_events = census.compatible_geometry_only,
                        compatible_geometry_only_rows = census.compatible_geometry_only_rows,
                        literal_stock_matches = census.literal_stock_matches,
                        exclusions = ?census.exclusions, "static GPU LOD run compatibility");
                }
            }
        }
    });
}

type ColorPipelines = HashMap<(AssetId<Mesh>, AssetId<StandardMaterial>), Option<ColorLodPipeline>>;

type PipelineVariants = HashMap<CachedRenderPipelineId, Option<CachedRenderPipelineId>>;

struct ScenePipelines<'a> {
    indirect: Option<&'a mut PipelineVariants>,
    direct: Option<&'a mut PipelineVariants>,
}

impl Variant {
    fn id(&self) -> Option<CachedRenderPipelineId> {
        match *self {
            Variant::Ready(id) => Some(id),
            _ => None,
        }
    }
}

fn update_phase<P: StaticDeferredPhase>(
    world: &mut World,
    eye: Entity,
    retained: RetainedViewEntity,
    scene: &mut PhaseScene,
    pipelines: &mut ScenePipelines<'_>,
    color_pipelines: &mut ColorPipelines,
    retain_hidden: bool,
    statistics: bool,
) -> PhaseChanges {
    world.resource_scope(|world, mut phases: Mut<ViewBinnedRenderPhases<P>>| {
        let mut stats = PhaseChanges::default();
        let Some(phase) = phases.get_mut(&retained) else {
            *scene = PhaseScene::default();
            return stats;
        };
        let Some(sources) = DrawSources::new(world) else {
            return stats;
        };
        let resident_frustum = world.get::<GpuFrustumView>(eye).is_some();
        if scene.phase_id != Some(phase.identity()) {
            *scene = PhaseScene::default();
            scene.dirty.extend(phase.external_entities());
            scene.phase_id = Some(phase.identity());
        }
        if !retain_hidden {
            scene.release_hidden();
        }
        scene.dirty.extend(phase.drain_external_changes());
        stats.queue = scene.dirty.len();
        let mut dependencies = core::mem::take(&mut scene.dependency_changes);
        dependencies.extend(
            sources
                .models
                .stock_changes
                .iter()
                .copied()
                .filter(|id| scene.members.contains_key(id))
                .inspect(|_| stats.model += 1),
        );
        dependencies.extend(
            sources
                .models
                .primary_rebin(retained)
                .copied()
                .filter(|id| scene.members.contains_key(id))
                .inspect(|_| stats.primary += 1),
        );
        if let Some(lods) = world.get_resource::<planar_lods::MainViewLodChanges>() {
            dependencies.extend(
                lods.0
                    .iter()
                    .copied()
                    .filter(|id| scene.members.contains_key(id))
                    .inspect(|_| stats.lod += 1),
            );
        }
        let color_lods = world.resource::<ExtractedColorLods>();
        dependencies.extend(
            color_lods
                .changed
                .iter()
                .copied()
                .filter(|id| scene.members.contains_key(id))
                .inspect(|_| stats.lod += 1),
        );
        for material in &color_lods.materials {
            if let Some(users) = scene.materials.get(material) {
                dependencies.extend(users.iter().copied());
            }
        }
        dependencies.extend(scene.pending_lods.drain());
        // The allocator also withdraws modified meshes that failed extraction.
        // Such a withdrawal has no RenderAssets publication event.
        let extracted = world.resource::<ExtractedAssets<RenderMesh>>();
        for mesh in sources
            .meshes
            .changed_ids()
            .chain(extracted.modified.iter().copied())
        {
            if let Some(users) = scene.meshes.get(&mesh) {
                stats.mesh += users.len();
                dependencies.extend(users.iter().copied());
            }
        }
        let cache = world.resource::<PipelineCache>();
        let shader = &world.resource::<PrepassPipeline>().default_prepass_shader;
        scene.waiting.retain(|&pipeline, users| {
            if pipelines.indirect.as_deref_mut().is_some_and(|variants| {
                matches!(
                    variant(cache, variants, shader, pipeline, false),
                    Variant::Pending
                )
            }) {
                true
            } else {
                stats.pipeline += users.len();
                dependencies.extend(users.iter().copied());
                false
            }
        });
        scene.dirty.extend(dependencies.iter().copied());
        let mut changed = core::mem::take(&mut scene.dirty);
        stats.affected = changed.len();
        let mut geometry = HashMap::<_, _>::default();
        let mut census_geometry = HashMap::default();
        for entity in changed.drain() {
            let invalidated = dependencies.contains(&entity);
            let Some(item) = phase.external_item(entity) else {
                if retain_hidden && !invalidated && scene.hide(entity) {
                    continue;
                }
                scene.remove(entity);
                continue;
            };
            let bin = item.queued_mesh();
            let Ok(source) = bin.asset_id.try_typed() else {
                continue;
            };
            let queued = QueuedPlacement {
                render: item.entity(),
                source,
                pipeline: item.cached_pipeline(),
            };
            if !invalidated && scene.reveal(entity, queued) {
                continue;
            }
            let offered = world
                .resource::<ExtractedColorLods>()
                .selections
                .get(&entity)
                .copied();
            let selected = offered.filter(|lod| lod.source == source);
            let color_pipeline = selected.and_then(|lod| {
                *color_pipelines
                    .entry((lod.mesh, lod.material))
                    .or_insert_with(|| color_lods::specialize(world, eye, retained, lod))
            });
            let sources = DrawSources::new(world).expect("readable static scene sources");
            let cache = world.resource::<PipelineCache>();
            let shader = &world.resource::<PrepassPipeline>().default_prepass_shader;
            let main_lod = world
                .get::<MainViewMeshLod>(queued.render)
                .filter(|lod| lod.0.current(entity, source, sources.models));
            let target = selected
                .map(|lod| lod.mesh)
                .or_else(|| main_lod.map(|lod| lod.0.target))
                .filter(|&target| target != source);
            let target_material = selected.map(|lod| lod.material);
            if let Some(lod) = selected
                && color_pipeline.is_none()
                && (sources.materials.get(lod.material.untyped()).is_none()
                    || sources.meshes.get(lod.mesh).is_none())
            {
                scene.pending_lods.insert(entity);
            }
            let mut waiting = None;
            let primary_claimed = sources.models.primary_claims(eye, entity);
            let candidate = if primary_claimed {
                None
            } else {
                let stock = color_pipeline.map_or(queued.pipeline, |chosen| chosen.stock);
                let indirect = pipelines
                    .indirect
                    .as_deref_mut()
                    .map_or(Variant::Unsupported, |variants| {
                        variant(cache, variants, shader, stock, false)
                    });
                let direct = color_pipeline
                    .and_then(|_| pipelines.direct.as_deref_mut())
                    .map_or(Variant::Unsupported, |variants| {
                        variant(cache, variants, shader, stock, true)
                    });
                if matches!(direct, Variant::Pending)
                    || color_pipeline.is_some() && matches!(indirect, Variant::Pending)
                {
                    scene.pending_lods.insert(entity);
                } else if matches!(indirect, Variant::Pending) {
                    waiting = Some(stock);
                }
                if indirect.id().is_some() || direct.id().is_some() {
                    let color_mesh = color_pipeline.and(selected).map(|lod| lod.mesh);
                    let geometry_key = color_mesh
                        .map_or((source, main_lod.map(|lod| lod.0.target)), |mesh| {
                            (mesh, None)
                        });
                    geometry
                        .entry(geometry_key)
                        .or_insert_with(|| {
                            let geometry = if let Some(mesh) = color_mesh {
                                ShadowDrawGeometry::get(mesh, sources.meshes, sources.allocator)
                            } else {
                                sources.geometry(source, main_lod)
                            }?;
                            IndexedGeometry::new(&geometry, sources.allocator)
                        })
                        .as_ref()
                        .and_then(|geometry| {
                            Candidate::resolve(
                                &sources,
                                entity,
                                source,
                                indirect.id(),
                                direct.id(),
                                color_pipeline.map_or(P::INDEX, |lod| lod.phase),
                                geometry,
                                color_pipeline,
                                resident_frustum,
                            )
                        })
                } else {
                    None
                }
            };
            if statistics && let (Some(candidate), Some(color)) = (&candidate, color_pipeline) {
                stats.prepared_lods += 1;
                let different_material = target_material.is_some_and(|target| {
                    sources.material_instances.mesh_material(entity) != Some(target.untyped())
                });
                stats.material_lods += usize::from(different_material);
                let shared_slabs = sources.allocator.mesh_slabs(&source).is_some_and(|slabs| {
                    slabs.vertex_slab_id == candidate.key.vertex
                        && slabs.index_slab_id == Some(candidate.key.index)
                });
                stats.shared_lod_runs += usize::from(!different_material && shared_slabs
                    && color.phase == P::INDEX && color.stock == queued.pipeline);
            }
            if statistics && let Some(lod) = offered {
                let model = sources.models.stock_rigid_model(entity, source);
                let rows = model
                    .as_ref()
                    .map_or(0, |model| u64::from(model.range.end - model.range.start));
                let indirect = ready_indirect_variant(
                    pipelines,
                    cache,
                    color_pipeline.map_or(queued.pipeline, |color| color.stock),
                );
                stats.lod_census.observe(
                    rows,
                    lod_run_compatibility(
                        &sources,
                        model.as_ref(),
                        entity,
                        queued,
                        P::INDEX,
                        lod,
                        primary_claimed,
                        color_pipeline,
                        indirect,
                        candidate.as_ref(),
                        geometry.get(&(lod.mesh, None)),
                        &mut census_geometry,
                        main_lod.is_some(),
                    ),
                );
            }
            scene.update(entity, queued, target, target_material, waiting, candidate);
        }
        scene.dirty = changed;
        dependencies.clear();
        scene.dependency_changes = dependencies;
        stats
    })
}

fn forget<K: Eq + core::hash::Hash>(
    map: &mut HashMap<K, MainEntityHashSet>,
    key: K,
    entity: MainEntity,
) {
    if let bevy_platform::collections::hash_map::Entry::Occupied(mut entry) = map.entry(key) {
        entry.get_mut().remove(&entity);
        if entry.get().is_empty() {
            entry.remove();
        }
    }
}

impl PhaseScene {
    // Queue membership is visibility. Only an unchanged dependency set can
    // keep a hidden slot. View visibility is independent of the job payload.
    fn hide(&mut self, entity: MainEntity) -> bool {
        let Some(slot) = self.members.get(&entity).and_then(|member| member.slot) else {
            return false;
        };
        let run = self.runs.get_mut(&slot.run).expect("member owns a run job");
        if run.members.remove(&entity) {
            run.set_visibility(slot.index, false);
        }
        true
    }

    fn reveal(&mut self, entity: MainEntity, queued: QueuedPlacement) -> bool {
        let Some(slot) = self
            .members
            .get(&entity)
            .filter(|member| member.queued == queued)
            .and_then(|member| member.slot)
        else {
            return false;
        };
        let run = self.runs.get_mut(&slot.run).expect("member owns a run job");
        if run.members.insert(entity) {
            run.set_visibility(slot.index, true);
        }
        true
    }

    fn release_hidden(&mut self) {
        if self
            .runs
            .values()
            .all(|run| run.owners == run.members.len())
        {
            return;
        }
        let hidden: Vec<_> = self
            .members
            .iter()
            .filter_map(|(&id, member)| {
                let slot = member.slot?;
                (!self.runs[&slot.run].members.contains(&id)).then_some(id)
            })
            .collect();
        for id in hidden {
            self.remove(id);
        }
    }

    fn remove(&mut self, entity: MainEntity) {
        let Some(old) = self.members.remove(&entity) else {
            return;
        };
        forget(&mut self.meshes, old.queued.source, entity);
        if let Some(target) = old.target {
            forget(&mut self.meshes, target, entity);
        }
        if let Some(material) = old.target_material {
            forget(&mut self.materials, material, entity);
        }
        if let Some(waiting) = old.waiting {
            forget(&mut self.waiting, waiting, entity);
        }
        if let Some(slot) = old.slot {
            self.remove_job(entity, slot);
        }
        self.fallback.remove(&entity);
    }

    fn remove_job(&mut self, entity: MainEntity, slot: JobSlot) {
        let run = self.runs.get_mut(&slot.run).expect("member owns a run job");
        run.members.remove(&entity);
        run.owners -= 1;
        if run.owners == 0 {
            self.runs.remove(&slot.run);
        } else {
            run.set_visibility(slot.index, false);
            run.holes.push(slot.index);
        }
    }

    fn update(
        &mut self,
        entity: MainEntity,
        queued: QueuedPlacement,
        target: Option<AssetId<Mesh>>,
        target_material: Option<AssetId<StandardMaterial>>,
        waiting: Option<CachedRenderPipelineId>,
        candidate: Option<Candidate<'_>>,
    ) {
        // Dependency keys only change on publication, source edits or LOD selection.
        let source = queued.source;
        let old = self.members.get(&entity);
        if !old.is_some_and(|old| old.queued.source == source && old.target == target) {
            if let Some(old) = old {
                forget(&mut self.meshes, old.queued.source, entity);
                if let Some(target) = old.target {
                    forget(&mut self.meshes, target, entity);
                }
            }
            self.meshes.entry(source).or_default().insert(entity);
            if let Some(target) = target {
                self.meshes.entry(target).or_default().insert(entity);
            }
        }
        let old_material = old.and_then(|old| old.target_material);
        if old_material != target_material {
            if let Some(material) = old_material {
                forget(&mut self.materials, material, entity);
            }
            if let Some(material) = target_material {
                self.materials.entry(material).or_default().insert(entity);
            }
        }
        let old_waiting = old.and_then(|old| old.waiting);
        if old_waiting != waiting {
            if let Some(old) = old_waiting {
                forget(&mut self.waiting, old, entity);
            }
            if let Some(waiting) = waiting {
                self.waiting.entry(waiting).or_default().insert(entity);
            }
        }
        let mut slot = old.and_then(|old| old.slot);
        if let Some(old) = slot
            && !candidate.as_ref().is_some_and(|new| new.key == old.run)
        {
            self.remove_job(entity, old);
            slot = None;
        }
        if let Some(candidate) = candidate {
            let run = self
                .runs
                .entry(candidate.key)
                .or_insert_with(|| Run::new(&candidate));
            run.members.insert(entity);
            let index = if let Some(old) = slot {
                run.write(old.index, candidate.job);
                old.index
            } else {
                run.owners += 1;
                run.insert(candidate.job)
            };
            run.set_visibility(index, true);
            slot = Some(JobSlot {
                run: candidate.key,
                index,
                #[cfg(feature = "render-debug")]
                emitted: candidate.emitted,
            });
            self.fallback.remove(&entity);
        } else {
            self.fallback.insert(entity);
        }
        self.members.insert(
            entity,
            Member {
                queued,
                target,
                target_material,
                slot,
                waiting,
            },
        );
    }
}

impl Run {
    fn new(candidate: &Candidate<'_>) -> Self {
        Self {
            model_page: candidate.page.clone(),
            model: candidate.model.clone(),
            color_model: None,
            members: default(),
            owners: 0,
            jobs: Vec::new(),
            holes: Vec::new(),
            changed: Vec::new(),
            active_jobs: candidate.key.pipeline.map(|_| ActiveJobs::default()),
            gpu: None,
            active: false,
            direct_ready: false,
        }
    }

    fn write(&mut self, index: u32, job: CullJob) {
        let slot = &mut self.jobs[index as usize];
        if *slot != job {
            *slot = job;
            self.changed.push(index);
        }
    }

    fn set_visibility(&mut self, index: u32, visible: bool) {
        if let Some(jobs) = &mut self.active_jobs {
            jobs.set(index, visible);
        }
    }

    fn insert(&mut self, job: CullJob) -> u32 {
        if let Some(index) = self.holes.pop() {
            self.write(index, job);
            return index;
        }
        let index = self.jobs.len() as u32;
        self.jobs.push(job);
        self.changed.push(index);
        index
    }
}

fn storage_limit(device: &RenderDevice) -> u64 {
    let limits = device.limits();
    u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size)
}

pub(crate) fn buffer(device: &RenderDevice, label: &str, size: u64, usage: BufferUsages) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    })
}

impl RunGpu {
    fn allocate(device: &RenderDevice, budget: &DedicatedGpuBudget, jobs: u32) -> Option<Self> {
        let job_bytes = size_of::<CullJob>() as u64;
        let limit = (storage_limit(device) / job_bytes) as u32;
        if jobs > limit {
            return None;
        }
        let capacity = jobs.next_power_of_two().min(limit);
        let count_bytes = COUNT_BYTES + u64::from(capacity) * ACTIVE_JOB_BYTES;
        let bytes = u64::from(capacity) * (job_bytes + ARG_BYTES) + count_bytes;
        let mut reservation = budget.reserve(bytes)?;
        reservation.begin_allocation();
        let jobs = buffer(
            device,
            "static scene jobs",
            u64::from(capacity) * job_bytes,
            BufferUsages::STORAGE | BufferUsages::COPY_DST,
        );
        let args = buffer(
            device,
            "static scene draws",
            u64::from(capacity) * ARG_BYTES,
            BufferUsages::STORAGE | BufferUsages::INDIRECT
                | if cfg!(feature = "render-debug") { BufferUsages::COPY_SRC } else { BufferUsages::empty() },
        );
        let counts = buffer(
            device,
            "static scene draw counts and active jobs",
            count_bytes,
            BufferUsages::STORAGE
                | BufferUsages::INDIRECT
                | BufferUsages::COPY_DST
                | BufferUsages::COPY_SRC,
        );
        reservation.confirm();
        Some(Self {
            jobs,
            args,
            counts,
            bind_group: None,
            capacity,
            bytes,
            _reservation: reservation,
        })
    }
}

impl VisibleRows {
    fn allocate(device: &RenderDevice, budget: &DedicatedGpuBudget, page: &Buffer) -> Option<Self> {
        // The existing page allocator owns disjoint model intervals. Their
        // physical offsets are also disjoint destinations in the view output.
        let size = page.size() / StaticMeshInstances::instance_stride() * VISIBLE_ROW_BYTES;
        if size == 0 || size > storage_limit(device) {
            return None;
        }
        let mut reservation = budget.reserve(size)?;
        reservation.begin_allocation();
        let buffer = buffer(
            device,
            "static scene visible rows",
            size,
            BufferUsages::STORAGE | BufferUsages::VERTEX,
        );
        reservation.confirm();
        Some(Self {
            buffer,
            _reservation: reservation,
        })
    }
}

fn material_group(allocators: &MaterialBindGroupAllocators, group: u32) -> Option<&BindGroup> {
    allocators
        .get(&core::any::TypeId::of::<StandardMaterial>())?
        .get(MaterialBindGroupIndex(group))?
        .bind_group()
}

impl ViewScene {
    fn prepare(
        &mut self,
        world: &World,
        models: &mut StaticMeshInstanceBuffers,
        eye: Entity,
        layout: Option<&BindGroupLayout>,
        statistics: bool,
    ) {
        self.active = false;
        self.indirect_runs = 0;
        let budget = world.get_resource::<StaticGpuSceneBudget>();
        let pressure = budget.is_some_and(|budget| budget.0.pressure() > 0);
        if pressure {
            self.rows.clear();
            for phase in &mut self.phases {
                for run in phase.runs.values_mut() {
                    run.gpu = None;
                }
            }
        }
        if world.get_resource::<StockPlanarLods>().is_some_and(|lods| {
            lods.phase::<Opaque3dDeferred>(eye).is_some()
                || lods.phase::<AlphaMask3dDeferred>(eye).is_some()
        }) {
            return;
        }
        let Some(offset) = world.get::<ViewUniformOffset>(eye) else {
            return;
        };
        let uniforms = &world.resource::<view::ViewUniforms>().uniforms;
        let view_buffer = uniforms.buffer().map(Buffer::id);
        let changed_view_buffer = self.view_buffer != view_buffer;
        self.view_buffer = view_buffer;
        self.view_offset = offset.offset;
        let compute = layout
            .zip(budget)
            .zip(uniforms.binding())
            .filter(|_| !pressure);
        let device = world.resource::<RenderDevice>();
        let queue = world.resource::<RenderQueue>();
        let cache = world.resource::<PipelineCache>();
        let pipeline = world.resource::<MeshPipeline>();
        let allocators = world.resource::<MaterialBindGroupAllocators>();
        let mut pages_in_use = HashSet::<BufferId>::default();
        let allocator = world.resource::<MeshAllocator>();
        let (mut jobs, mut uploaded, mut runs, mut bytes) = (0, 0, 0, 0);
        let (mut dispatched_jobs, mut job_slots) = (0, 0);
        let (mut uploaded_active_jobs, mut changed_jobs) = (0, 0);
        for phase in &mut self.phases {
            for (key, run) in &mut phase.runs {
                pages_in_use.insert(key.page);
                run.active = false;
                run.direct_ready = false;
                if changed_view_buffer && let Some(gpu) = &mut run.gpu {
                    gpu.bind_group = None;
                }
                if run.members.is_empty()
                    || material_group(allocators, key.material).is_none()
                    || allocator.buffer_for_slab(key.vertex).is_none()
                    || allocator.buffer_for_slab(key.index).is_none()
                {
                    continue;
                }
                if let Some(metadata_slab) = key.metadata {
                    let Some(metadata) = allocator.buffer_for_slab(metadata_slab) else {
                        continue;
                    };
                    if run
                        .color_model
                        .as_ref()
                        .is_none_or(|(id, _)| *id != metadata.id())
                    {
                        let binding = models.bind_model_metadata(
                            pipeline,
                            device,
                            cache,
                            &run.model_page,
                            metadata,
                        );
                        run.color_model = Some((metadata.id(), binding));
                    }
                }
                run.direct_ready = key
                    .direct
                    .is_some_and(|id| cache.get_render_pipeline(id).is_some());
                self.active |= run.direct_ready;
                let Some(((layout, budget), binding)) = &compute else {
                    continue;
                };
                if key
                    .pipeline
                    .is_none_or(|id| cache.get_render_pipeline(id).is_none())
                {
                    continue;
                }
                let rows = match self.rows.entry(key.page) {
                    bevy_platform::collections::hash_map::Entry::Occupied(entry) => {
                        entry.into_mut()
                    }
                    bevy_platform::collections::hash_map::Entry::Vacant(entry) => {
                        let Some(rows) = VisibleRows::allocate(device, &budget.0, &run.model_page)
                        else {
                            continue;
                        };
                        entry.insert(rows)
                    }
                };
                let length = run.jobs.len() as u32;
                let grow = run.gpu.as_ref().is_none_or(|gpu| gpu.capacity < length);
                if grow {
                    let Some(gpu) = RunGpu::allocate(device, &budget.0, length) else {
                        continue;
                    };
                    run.gpu = Some(gpu);
                }
                let gpu = run.gpu.as_mut().expect("run has backing");
                gpu.bind_group.get_or_insert_with(|| {
                    device.create_bind_group(
                        "static scene submission group",
                        layout,
                        &BindGroupEntries::sequential((
                            run.model_page.as_entire_binding(),
                            gpu.jobs.as_entire_binding(),
                            gpu.args.as_entire_binding(),
                            rows.buffer.as_entire_binding(),
                            gpu.counts.as_entire_binding(),
                            binding.clone(),
                        )),
                    )
                });
                let full_upload = grow || run.changed.len() > run.jobs.len() / 2;
                if !full_upload || statistics {
                    run.changed.sort_unstable();
                    run.changed.dedup();
                }
                changed_jobs += run.changed.len();
                if full_upload {
                    queue.write_buffer(&gpu.jobs, 0, bytemuck::cast_slice(&run.jobs));
                    uploaded += run.jobs.len();
                } else if !run.changed.is_empty() {
                    for span in run.changed.chunk_by(|left, right| *right - *left <= 4) {
                        let first = span[0] as usize;
                        let end = *span.last().expect("span has one or more jobs") as usize + 1;
                        queue.write_buffer(
                            &gpu.jobs,
                            first as u64 * size_of::<CullJob>() as u64,
                            bytemuck::cast_slice(&run.jobs[first..end]),
                        );
                        uploaded += end - first;
                    }
                }
                run.changed.clear();
                let active_jobs = run.active_jobs.as_mut().expect("indirect run has a dispatch list");
                debug_assert_eq!(active_jobs.slots().len(), run.members.len());
                uploaded_active_jobs += active_jobs.write_ranges(grow, |start, slots| {
                    queue.write_buffer(
                        &gpu.counts,
                        COUNT_BYTES + start as u64 * ACTIVE_JOB_BYTES,
                        bytemuck::cast_slice(slots),
                    );
                });
                run.active = true;
                runs += 1;
                jobs += run.members.len();
                dispatched_jobs += active_jobs.slots().len();
                job_slots += run.jobs.len();
                bytes += gpu.bytes;
            }
        }
        self.rows.retain(|id, _| pages_in_use.contains(id));
        self.indirect_runs = runs;
        if runs != 0 {
            if statistics {
                bytes += self.rows.values().map(|row| row.buffer.size()).sum::<u64>();
                let (allocated_job_slots, resident_run_bytes) = self.phases.iter()
                    .flat_map(|phase| phase.runs.values())
                    .filter_map(|run| run.gpu.as_ref())
                    .fold((0u64, 0u64), |(slots, bytes), gpu| {
                        (slots + u64::from(gpu.capacity), bytes + gpu.bytes)
                    });
                let frame = world.resource::<FrameCount>().0;
                tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
                    frame, ?eye, jobs, dispatched_jobs, job_slots, allocated_job_slots,
                    changed_jobs, uploaded_jobs = uploaded, uploaded_active_jobs, runs, bytes, resident_run_bytes,
                    "static GPU scene commands");
            }
            self.active = true;
        }
    }

    fn active_runs(&self) -> impl Iterator<Item = &Run> {
        self.phases
            .iter()
            .flat_map(|phase| phase.runs.values())
            .filter(|run| run.active)
    }
}

pub(super) fn encode(world: &World, eye: Entity, context: &mut RenderContext) {
    let Some(scene) = world.get_resource::<StaticGpuScene>() else {
        return;
    };
    let Some(view) = scene.views.get(&eye).filter(|view| view.indirect_runs != 0) else {
        return;
    };
    let Some((_, compute)) = &scene.compute else {
        return;
    };
    let Some(pipeline) = world
        .resource::<PipelineCache>()
        .get_compute_pipeline(*compute)
    else {
        return;
    };
    let device = world.resource::<RenderDevice>();
    let max_dispatch = device.limits().max_compute_workgroups_per_dimension as usize;
    let frame = world.resource::<FrameCount>().0;
    let started = scene.statistics.then(bevy_platform::time::Instant::now);
    let statistics_readback = scene.statistics && frame % 16 == 0;
    let diagnostics = context.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let encoder = context.command_encoder();
    for run in view.active_runs() {
        let gpu = run.gpu.as_ref().expect("active run");
        encoder.clear_buffer(
            &gpu.counts,
            0,
            Some(if scene.statistics { COUNT_BYTES } else { 4 }),
        );
    }
    let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
        label: Some("static GPU scene culling"),
        timestamp_writes: None,
    });
    let span = diagnostics.pass_span(&mut pass, "static GPU scene culling");
    pass.set_pipeline(pipeline);
    for run in view.active_runs() {
        let gpu = run.gpu.as_ref().expect("active run");
        pass.set_bind_group(
            0,
            gpu.bind_group.as_ref().expect("active run binding"),
            &[view.view_offset],
        );
        let length = run.active_jobs.as_ref().expect("active run has a dispatch list").slots().len();
        for start in (0..length).step_by(max_dispatch) {
            pass.set_immediates(0, bytemuck::bytes_of(&(start as u32)));
            pass.dispatch_workgroups((length - start).min(max_dispatch) as u32, 1, 1);
        }
    }
    span.end(&mut pass);
    drop(pass);
    if statistics_readback {
        let readback = buffer(
            device,
            "static scene counts readback",
            view.indirect_runs as u64 * 16,
            BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        );
        for (index, run) in view.active_runs().enumerate() {
            let gpu = run.gpu.as_ref().expect("active run");
            encoder.copy_buffer_to_buffer(&gpu.counts, 4, &readback, index as u64 * 16, Some(16));
        }
        let mapped = readback.clone();
        encoder.map_buffer_on_submit(&readback, MapMode::Read, .., move |result| {
            if result.is_ok() {
                if let Ok(data) = mapped.slice(..).get_mapped_range() {
                    let words: &[u32] = bytemuck::cast_slice(&data);
                    let (mut draws, mut instances, mut index_references) = (0u64, 0u64, 0u64);
                    for words in words.chunks_exact(4) {
                        draws += u64::from(words[0]);
                        instances += u64::from(words[1]);
                        index_references += u64::from(words[2]) | (u64::from(words[3]) << 32);
                    }
                    tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
                        frame, draws, instances, index_references, "static GPU scene emitted");
                }
                mapped.unmap();
            }
        });
    }
    if let Some(started) = started {
        tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
            frame, encode_us = started.elapsed().as_micros() as u64, "static GPU scene cull recording");
    }
}

/// The current color representation of one selected row, including a
/// cross-phase material/mesh LOD and its decode binding.
pub(in crate::render::mesh) struct SelectedColorDraw<'w> {
    pipeline: CachedRenderPipelineId,
    bindings: ViewBindings<'w>,
    model: &'w BindGroup,
    material: &'w BindGroup,
    vertex: &'w Buffer,
    index: &'w Buffer,
    format: IndexFormat,
    job: CullJob,
    row: u32,
    direct: bool,
    #[cfg(feature = "render-debug")]
    pub(in crate::render::mesh) mesh_receipt: bevy_render::render_phase::MeshDrawReceipt,
}

impl<'w> SelectedColorDraw<'w> {
    pub(in crate::render::mesh) fn pipeline(&self) -> CachedRenderPipelineId {
        self.pipeline
    }

    pub(in crate::render::mesh) fn row_stream(&self) -> Option<[u32; 3]> {
        (!self.direct).then_some([self.row, self.job.bindings[0], self.job.bindings[1]])
    }

    pub(in crate::render::mesh) fn record(
        &self,
        pass: &mut TrackedRenderPass<'w>,
        pipeline: CachedRenderPipelineId,
        prepared: &'w RenderPipeline,
        row_stream: Option<&'w Buffer>,
    ) {
        pass.set_item_pipeline(pipeline, prepared);
        pass.set_bind_group(0, self.bindings.group, &self.bindings.offsets[..self.bindings.count]);
        pass.set_bind_group(1, self.bindings.empty, &[]);
        pass.set_bind_group(2, self.model, &[]);
        pass.set_bind_group(3, self.material, &[]);
        pass.set_vertex_buffer(0, self.vertex.slice(..));
        pass.set_index_buffer(self.index.slice(..), self.format);
        let rows = if let Some(stream) = row_stream {
            pass.set_vertex_buffer(1, stream.slice(..));
            0..1
        } else {
            pass.set_immediates(0, bytemuck::bytes_of(&self.job.bindings));
            self.row..self.row + 1
        };
        pass.draw_indexed(
            self.job.first_index..self.job.first_index + self.job.index_count,
            self.job.base_vertex,
            rows,
        );
    }
}

pub(in crate::render::mesh) fn selected_color_draw(
    world: &World,
    eye: Entity,
    entity: MainEntity,
    local_row: u32,
) -> Option<SelectedColorDraw<'_>> {
    let view = world.get_resource::<StaticGpuScene>()?.views.get(&eye)?;
    if !view.active {
        return None;
    }
    let (run, slot, _member) = view.phases.iter().find_map(|phase| {
        let member = phase.members.get(&entity)?;
        let slot = member.slot?;
        Some((phase.runs.get(&slot.run)?, slot, member))
    })?;
    let job = *run.jobs.get(slot.index as usize)?;
    if !(run.active || run.direct_ready) || job.bindings[0] == u32::MAX || local_row >= job.row_count {
        return None;
    }
    let key = slot.run;
    let (pipeline, direct) = match key.direct {
        Some(pipeline) => (pipeline, true),
        None => (key.pipeline?, false),
    };
    let allocator = world.resource::<MeshAllocator>();
    Some(SelectedColorDraw {
        pipeline,
        bindings: view_bindings(world, eye)?,
        model: run.color_model.as_ref().map_or(&run.model, |(_, binding)| binding),
        material: material_group(world.resource::<MaterialBindGroupAllocators>(), key.material)?,
        vertex: allocator.buffer_for_slab(key.vertex)?,
        index: allocator.buffer_for_slab(key.index)?,
        format: if key.index_width == 2 { IndexFormat::Uint16 } else { IndexFormat::Uint32 },
        job,
        row: job.first_row.checked_add(local_row)?,
        direct,
        #[cfg(feature = "render-debug")]
        mesh_receipt: bevy_render::render_phase::MeshDrawReceipt {
            entity,
            source: _member.queued.source,
            emitted: slot.emitted,
            index_references: u64::from(job.index_count),
        },
    })
}

pub(super) fn draw<'w, P: StaticDeferredPhase>(
    world: &'w World,
    eye: Entity,
    phase: &BinnedRenderPhase<P>,
    pass: &mut TrackedRenderPass<'w>,
    bindings: &ViewBindings<'w>,
) -> Result<(), DrawError> {
    let bounds = world.get::<GpuFrustumView>(eye).and_then(|_| {
        Some((
            world.get::<Frustum>(eye)?,
            world.get_resource::<StaticMeshInstanceBuffers>()?,
        ))
    });
    let visible = |&entity: &MainEntity| {
        bounds.is_none_or(|(frustum, models)| {
            models.gpu_frustum_bounds(entity).is_none_or(|(aabb, pose)| {
                frustum.intersects_obb(aabb, pose, true, false)
            })
        })
    };
    let scene = world
        .get_resource::<StaticGpuScene>()
        .and_then(|scene| scene.views.get(&eye))
        .filter(|view| view.active);
    let Some(view) = scene else {
        return phase.render_external(pass, world, eye, phase.external_entities().filter(visible));
    };
    let cache = world.resource::<PipelineCache>();
    let allocators = world.resource::<MaterialBindGroupAllocators>();
    let allocator = world.resource::<MeshAllocator>();
    let statistics = !pass.is_diagnostic_replay()
        && tracing::enabled!(target: "bevy_core_pipeline::gbuffer_work", tracing::Level::DEBUG);
    let mut cross_phase_members = 0;
    for (owner_phase, scene) in view.phases.iter().enumerate() {
        for (key, run) in &scene.runs {
            if key.phase != P::INDEX {
                continue;
            }
            let pipeline = if run.active {
                key.pipeline
            } else {
                key.direct.filter(|_| run.direct_ready)
            };
            let Some(pipeline) = pipeline else {
                continue;
            };
            if statistics && owner_phase != P::INDEX {
                cross_phase_members += run.members.len();
            }
            let material =
                material_group(allocators, key.material).expect("prepared static scene material");
            pass.set_item_pipeline(
                pipeline,
                cache
                    .get_render_pipeline(pipeline)
                    .expect("prepared static scene pipeline"),
            );
            pass.set_bind_group(0, bindings.group, &bindings.offsets[..bindings.count]);
            pass.set_bind_group(1, bindings.empty, &[]);
            let model = run
                .color_model
                .as_ref()
                .map_or(&run.model, |(_, binding)| binding);
            pass.set_bind_group(2, model, &[]);
            pass.set_bind_group(3, material, &[]);
            let vertex = allocator
                .buffer_for_slab(key.vertex)
                .expect("prepared vertex slab");
            let index = allocator
                .buffer_for_slab(key.index)
                .expect("prepared index slab");
            pass.set_vertex_buffer(0, vertex.slice(..));
            let format = if key.index_width == 2 {
                IndexFormat::Uint16
            } else {
                IndexFormat::Uint32
            };
            pass.set_index_buffer(index.slice(..), format);
            if run.active {
                let gpu = run.gpu.as_ref().expect("active static scene run");
                pass.set_vertex_buffer(1, view.rows[&key.page].buffer.slice(..));
                pass.multi_draw_indexed_indirect_count(
                    &gpu.args,
                    0,
                    &gpu.counts,
                    0,
                    run.members.len() as u32,
                );
                #[cfg(feature = "render-debug")]
                if let Some(receipt) = pass.submitted_geometry() {
                    use bevy_render::render_phase::{CountedGeometry, CountedGeometryJob, SubmittedMesh};

                    receipt.counted.push(CountedGeometry {
                        max_commands: run.members.len() as u32,
                        args: gpu.args.clone(),
                        count: gpu.counts.clone(),
                        jobs: run.members.iter().map(|entity| {
                            let member = &scene.members[entity];
                            let slot = member.slot.expect("member owns a run job");
                            let job = run.jobs[slot.index as usize];
                            CountedGeometryJob {
                                first_index: job.first_index,
                                base_vertex: job.base_vertex,
                                draw: SubmittedMesh {
                                    entity: *entity,
                                    ownership: bevy_render::render_phase::GeometryOwnership::StaticModel,
                                    source: member.queued.source,
                                    emitted: slot.emitted,
                                    owner: "static_scene_counted",
                                    rows: job.first_row..job.first_row + job.row_count,
                                    index_count: job.index_count,
                                    vertex_count: 0,
                                    generation: None,
                                    lod: None,
                                    group_bounds: (job.test_group != 0).then_some([job.group_center, job.group_half_extents]),
                                    rigid_bounds_issue: None,
                                },
                            }
                        }).collect(),
                    });
                }
            } else {
                for entity in run.members.iter().filter(|entity| visible(entity)) {
                    let slot = scene.members[entity].slot.expect("member owns a run job");
                    let job = run.jobs[slot.index as usize];
                    pass.set_immediates(0, bytemuck::bytes_of(&job.bindings));
                    pass.draw_indexed(
                        job.first_index..job.first_index + job.index_count,
                        job.base_vertex,
                        job.first_row..job.first_row + job.row_count,
                    );
                    #[cfg(feature = "render-debug")]
                    DrawMesh::record_geometry(pass, *entity, scene.members[entity].queued.source,
                        slot.emitted, "static_scene_direct",
                        bevy_render::render_phase::GeometryOwnership::StaticModel,
                        job.first_row..job.first_row + job.row_count, job.index_count, 0, None,
                        (job.test_group != 0).then_some(Ok([job.group_center, job.group_half_extents])));
                }
            }
        }
    }
    if cross_phase_members > 0 {
        tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
            frame = world.resource::<FrameCount>().0, view = ?eye,
            phase = core::any::type_name::<P>(), cross_phase_members,
            "static color LOD submissions",
        );
    }
    let scene = &view.phases[P::INDEX];
    phase.render_external(
        pass,
        world,
        eye,
        scene.fallback.iter().copied().chain(
            scene
                .runs
                .values()
                .filter(|run| !run.active && !run.direct_ready)
                .flat_map(|run| run.members.iter().copied()),
        ).filter(visible),
    )
}
