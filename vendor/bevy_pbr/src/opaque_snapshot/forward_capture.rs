//! Transactional planar forward color: record the full candidate, then choose
//! between that exact command buffer and the complete prepared stock producer.
use super::{PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver, WaterEyeTarget, eye_target};
use crate::{
    DrawMaterial, MainPassAlphaMaskDrawFunction, MainPassOpaqueDrawFunction, Material,
    MeshInputUniform, MeshPipelineKey, MeshUniform, MeshViewBindGroup, PhasePreprocessBindGroups,
    PreparedMaterial, PreprocessBindGroups, PreprocessPipelines, RenderLightmaps,
    RenderMaterialInstances, RenderMeshInstances, SkipGpuPreprocess,
    SpecializedMaterialPipelineCache, StandardMaterial, StaticMeshDraw, StaticMeshInstanceBuffers,
    ViewKeyCache,
};
use bevy_app::App;
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_camera::{Camera3d, Camera3dDepthLoadOp, MainPassResolutionOverride, Viewport};
use bevy_core_pipeline::{
    Core3d, Core3dSystems,
    core_3d::{
        AlphaMask3d, CORE_3D_DEPTH_FORMAT, Opaque3d, ProvisionalOpaqueDraws,
        RecordedOpaqueReplacement, main_opaque_pass_3d,
    },
    prepass::{DeferredPrepass, ViewPrepassTextures},
    skybox::SkyboxPipelineId,
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::{prelude::*, system::SystemParam};
use bevy_material::{AlphaMode, OpaqueRendererMethod};
use bevy_mesh::{Mesh, Mesh3d};
use bevy_render::{
    Render, RenderApp, RenderSystems,
    batching::gpu_preprocessing::{
        BatchedInstanceBuffers, PreprocessWorkItem, PreprocessWorkItemBuffers,
    },
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    erased_render_asset::ErasedRenderAssets,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    material_bind_groups::MaterialBindGroupAllocators,
    mesh::{
        RenderMesh, RenderMeshBufferInfo,
        allocator::{MeshAllocator, MeshSlabs},
    },
    occlusion_culling::OcclusionCulling,
    render_asset::RenderAssets,
    render_phase::{
        AddRenderCommand, BinnedPhaseItem, BinnedRenderPhase, CachedRenderPipelinePhaseItem,
        DrawCommandCensus, DrawFunctionId, DrawFunctions, PhaseItemExtraIndex,
        PreparedBinnedItemKind, TrackedRenderPass, VerifiedIndexedDraw, ViewBinnedRenderPhases,
    },
    render_resource::{
        BindGroupId, BufferId, CachedRenderPipelineId, CommandEncoderDescriptor, IndexFormat, LoadOp,
        PipelineCache, RenderPassDescriptor, StoreOp, TextureId,
    },
    renderer::{PendingCommandBuffers, RenderContext, RenderDevice, ViewQuery},
    sync_world::MainEntityHashMap,
    view::{
        ExtractedView, NoIndirectDrawing, RenderVisibilityRanges, RenderVisibleEntities,
        RetainedViewEntity, ViewDepthStencilTexture, ViewTarget, ViewUniformOffset,
    },
};
use core::any::TypeId;
use std::sync::Mutex;

/// Request the experimental opaque producer for an otherwise stock planar camera.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct RequestPlanarForwardCapture;

// Same exact draw tuple, separate draw-function IDs to keep stock bins intact.
pub(super) type DrawConvertedMaterial = (DrawMaterial,);
type DrawAuthoredLod = crate::material::DrawMaterialWith<crate::render::DrawPlanarMesh>;
type LodCounts = std::collections::BTreeMap<(usize, usize), [u64; 4]>;

#[derive(Resource)]
struct TerrainMaterial(TypeId);

#[derive(Resource, Default)]
pub(super) struct ForwardCaptures(Mutex<CaptureState>);

#[derive(Default)]
struct CaptureState {
    pending: PendingCommandBuffers,
    recorded: Option<Receipt>,
    submitted: Option<Receipt>,
    last_status: Option<(u64, &'static str)>,
}

#[derive(Clone, Copy)]
struct Work {
    draws: u64,
    instances: u64,
    index_references: u64,
    ordered_commands: u64,
}

impl From<DrawCommandCensus> for Work {
    fn from(count: DrawCommandCensus) -> Self {
        Self {
            draws: count.draws,
            instances: count.indexed_instances,
            index_references: count.index_references,
            ordered_commands: count.direct_order,
        }
    }
}

#[derive(Clone)]
struct Receipt {
    view: RetainedViewEntity,
    link: PlanarWaterLink,
    frame: u32,
    hdr: TextureId,
    depth: TextureId,
    opaque: Work,
    alpha_mask: Work,
    // Per (stock, selected) tier: physical draws, instances, stock and selected index references.
    lods: Option<std::sync::Arc<[LodCounts; 2]>>,
}

impl ForwardCaptures {
    pub(super) fn exported(
        &self,
        view: RetainedViewEntity,
        link: PlanarWaterLink,
        frame: u32,
        [hdr, depth, export]: [TextureId; 3],
    ) -> Option<impl FnOnce() + Send + 'static + use<>> {
        let receipt = self
            .0
            .lock()
            .expect("forward capture state")
            .submitted
            .clone()?;
        (receipt.view == view
            && receipt.link == link
            && receipt.frame == frame
            && receipt.hdr == hdr
            && receipt.depth == depth)
            .then_some(move || {
                let Receipt {
                    opaque, alpha_mask, ..
                } = receipt;
                tracing::info!(
                    app_frame = frame,
                    camera = link.mirror.to_bits(),
                    eye = link.eye.to_bits(),
                    generation = link.revision,
                    opaque_draws = opaque.draws,
                    opaque_instances = opaque.instances,
                    opaque_index_references = opaque.index_references,
                    opaque_ordered_commands = opaque.ordered_commands,
                    alpha_mask_draws = alpha_mask.draws,
                    alpha_mask_instances = alpha_mask.instances,
                    alpha_mask_index_references = alpha_mask.index_references,
                    alpha_mask_ordered_commands = alpha_mask.ordered_commands,
                    authored_lod_opaque_mask = ?receipt.lods,
                    ?hdr,
                    ?depth,
                    ?export,
                    "planar forward HDR and depth export submitted"
                );
            })
    }
}

/// Enable the optional physically verified producer for explicitly linked captures.
pub fn install_planar_forward_capture<M: Material>(app: &mut App) {
    app.add_plugins(ExtractComponentPlugin::<RequestPlanarForwardCapture>::default());
    let render_app = app.sub_app_mut(RenderApp);
    render_app
        .add_render_command::<Opaque3d, DrawAuthoredLod>()
        .add_render_command::<AlphaMask3d, DrawAuthoredLod>()
        .add_render_command::<Opaque3d, DrawConvertedMaterial>()
        .add_render_command::<AlphaMask3d, DrawConvertedMaterial>();
    let world = render_app.world();
    let ids = ProvisionalOpaqueDraws {
        opaque: world
            .resource::<DrawFunctions<Opaque3d>>()
            .read()
            .id::<DrawConvertedMaterial>(),
        alpha_mask: world
            .resource::<DrawFunctions<AlphaMask3d>>()
            .read()
            .id::<DrawConvertedMaterial>(),
    };
    render_app
        .insert_resource(ids)
        .insert_resource(TerrainMaterial(TypeId::of::<M>()))
        .init_resource::<crate::PlanarMeshLods>()
        .init_resource::<ForwardCaptures>()
        .add_systems(Render, reset.in_set(RenderSystems::PrepareBindGroups))
        .add_systems(
            Core3d,
            (
                record.before(Core3dSystems::Prepass),
                submit
                    .before(main_opaque_pass_3d)
                    .in_set(Core3dSystems::MainPass),
            ),
        );
}

fn reset(
    mut commands: Commands,
    captures: Res<ForwardCaptures>,
    existing: Query<&RecordedOpaqueReplacement>,
    new: Query<
        Entity,
        (
            With<RequestPlanarForwardCapture>,
            Without<RecordedOpaqueReplacement>,
        ),
    >,
) {
    for view in &existing {
        view.reset();
    }
    for view in &new {
        commands
            .entity(view)
            .insert(RecordedOpaqueReplacement::default());
    }
    let mut state = captures.0.lock().expect("forward capture state");
    state.pending = PendingCommandBuffers::default();
    state.recorded = None;
    state.submitted = None;
}

#[derive(SystemParam)]
struct Inputs<'w, 's> {
    receivers: Query<
        'w,
        's,
        (
            &'static ExtractedCamera,
            &'static ExtractedView,
            &'static PlanarWaterReceiver,
        ),
    >,
    view_keys: Res<'w, ViewKeyCache>,
    terrain: Res<'w, TerrainMaterial>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    instances: Res<'w, RenderMeshInstances>,
    models: Res<'w, StaticMeshInstanceBuffers>,
    ordinary_rows: Option<Res<'w, BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>>,
    material_instances: Res<'w, RenderMaterialInstances>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    bindings: Res<'w, MaterialBindGroupAllocators>,
    allocator: Res<'w, MeshAllocator>,
    lightmaps: Res<'w, RenderLightmaps>,
    ranges: Res<'w, RenderVisibilityRanges>,
    pipelines: Res<'w, SpecializedMaterialPipelineCache>,
    cache: Res<'w, PipelineCache>,
    converted: Res<'w, ProvisionalOpaqueDraws>,
}

#[derive(Clone, Copy)]
struct Owner {
    mesh: AssetId<Mesh>,
    material: UntypedAssetId,
    group: u32,
    binding: BindGroupId,
    draw: DrawFunctionId,
    pipeline: CachedRenderPipelineId,
    mask: bool,
    static_model: bool,
    input: bevy_render::render_phase::InputUniformIndex,
}

/// Current view-local work items that actually write the ordinary output rows.
struct DirectModelRows<'a> {
    work: &'a [PreprocessWorkItem],
    output_len: usize,
}

impl DirectModelRows<'_> {
    fn contains(&self, output: u32, input: u32) -> bool {
        (output as usize) < self.output_len
            && self
                .work
                .binary_search_by_key(&output, |row| row.output_or_indirect_parameters_index)
                .is_ok_and(|index| self.work[index].input_index == input)
    }
}

#[derive(Clone, Copy)]
struct IndexedOperands {
    start: u32,
    end: u32,
    base: u32,
    vertex: (BufferId, u64),
    index: (BufferId, IndexFormat),
}

impl Inputs<'_, '_> {
    fn direct_model_rows<P: PlanarItem>(
        &self,
        world: &World,
        view_entity: Entity,
        retained: RetainedViewEntity,
    ) -> Result<DirectModelRows<'_>, &'static str> {
        let phase_id = TypeId::of::<P>();
        if world.get::<SkipGpuPreprocess>(view_entity).is_some()
            || world.get::<ViewUniformOffset>(view_entity).is_none()
            || !world
                .get::<PreprocessBindGroups>(view_entity)
                .and_then(|groups| groups.get(&phase_id))
                .is_some_and(|group| matches!(group, PhasePreprocessBindGroups::Direct(_)))
            || world
                .get_resource::<PreprocessPipelines>()
                .and_then(|pipelines| pipelines.direct_preprocess.pipeline_id)
                .and_then(|id| self.cache.get_compute_pipeline(id))
                .is_none()
        {
            return Err("current direct preprocessing binding");
        }
        let phase = self
            .ordinary_rows
            .as_ref()
            .and_then(|buffers| buffers.phase_instance_buffers.get(&phase_id))
            .ok_or("current model phase output")?;
        let Some(PreprocessWorkItemBuffers::Direct(work)) = phase.work_item_buffers.get(&retained)
        else {
            return Err("current direct model work");
        };
        if phase.data_buffer.buffer().is_none()
            || work.buffer().is_none()
            || work.is_empty()
            || !work.values().windows(2).all(|pair| {
                pair[0].output_or_indirect_parameters_index
                    < pair[1].output_or_indirect_parameters_index
            })
        {
            return Err("current direct model work buffer");
        }
        Ok(DirectModelRows {
            work: work.values(),
            output_len: phase.data_buffer.len(),
        })
    }

    fn roster(
        &self,
        camera: &ExtractedCamera,
        camera_3d: &Camera3d,
        view: &ExtractedView,
        link: PlanarWaterLink,
        visible: &RenderVisibleEntities,
    ) -> Result<MainEntityHashMap<Owner>, &'static str> {
        let (receiver, eye, requested) = self.receivers.single().map_err(|_| "receiver")?;
        let retained = view.retained_view_entity;
        if requested.0 != link
            || retained.main_entity.id() != link.mirror
            || eye.retained_view_entity.main_entity.id() != link.eye
            || eye_target(camera) != Some(WaterEyeTarget::Image(link.mirror_target))
            || eye_target(receiver) != Some(link.eye_target)
            || camera.order >= receiver.order
            || !camera.hdr
            || !matches!(camera_3d.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
            || !super::matches_mirror(eye, view, link.plane_height)
        {
            return Err("link or view");
        }
        let key = *self.view_keys.get(&retained).ok_or("view pipeline key")?;
        let unsupported = MeshPipelineKey::NORMAL_PREPASS
            | MeshPipelineKey::MOTION_VECTOR_PREPASS
            | MeshPipelineKey::SCREEN_SPACE_REFLECTIONS
            | MeshPipelineKey::CONTACT_SHADOWS
            | MeshPipelineKey::OIT_ENABLED
            | MeshPipelineKey::SCREEN_SPACE_AMBIENT_OCCLUSION
            | MeshPipelineKey::TEMPORAL_JITTER;
        if key.msaa_samples() != 1 || key.intersects(unsupported) {
            return Err("view effect needs stock prepass");
        }

        let mut owners = MainEntityHashMap::default();
        let visible = visible.get::<Mesh3d>().ok_or("visible mesh set")?;
        let pipelines = self
            .pipelines
            .get(&retained)
            .ok_or("view ordinary pipeline cache")?;
        for (_, &entity) in visible.iter_visible() {
            let instance = self
                .instances
                .render_mesh_queue_data(entity)
                .ok_or("mesh instance")?;
            let mesh = instance.mesh_asset_id();
            let material = self
                .material_instances
                .mesh_material(entity)
                .ok_or("material instance")?;
            if self.lightmaps.render_lightmaps.contains_key(&entity)
                || self.ranges.entity_has_crossfading_visibility_ranges(entity)
            {
                return Err("lightmap or visibility transition");
            }
            let prepared = self.materials.get(material).ok_or("material")?;
            let props = &prepared.properties;
            let standard = material.type_id() == TypeId::of::<StandardMaterial>();
            if !(standard
                || (material.type_id() == self.terrain.0
                    && props.render_method == OpaqueRendererMethod::Forward))
                || props.reads_view_transmission_texture
            {
                return Err("unsupported material family");
            }
            let (mask, stock, converted) = match props.alpha_mode {
                AlphaMode::Opaque | AlphaMode::AlphaToCoverage => (
                    false,
                    props.get_draw_function(MainPassOpaqueDrawFunction),
                    self.converted.opaque,
                ),
                AlphaMode::Mask(_) => (
                    true,
                    props.get_draw_function(MainPassAlphaMaskDrawFunction),
                    self.converted.alpha_mask,
                ),
                _ => return Err("non-opaque material"),
            };
            let stock = stock.ok_or("material draw tuple")?;
            let deferred = props.render_method == OpaqueRendererMethod::Deferred;
            let binding = self
                .material_instances
                .bind_group(entity, &self.materials, &self.bindings)
                .ok_or("current material binding")?;
            let static_model = self.models.contains_group(entity);
            if static_model {
                let model = self
                    .models
                    .depth_source(entity)
                    .ok_or("current static group")?;
                if model.mesh != mesh
                    || model.material.untyped() != material
                    || self.models.bound_material_slot(entity) != Some(prepared.binding.slot)
                {
                    return Err("static group binding changed");
                }
            } else {
                let instance_binding = instance.shared.material_bindings_index();
                if instance_binding.group != prepared.binding.group
                    || instance_binding.slot != prepared.binding.slot
                {
                    return Err("ordinary instance binding changed");
                }
                if matches!(&*self.instances, RenderMeshInstances::GpuBuilding(_)) {
                    let rows = self.ordinary_rows.as_ref().ok_or("ordinary input rows")?;
                    let row = rows
                        .current_input_buffer
                        .get(instance.current_uniform_index.0)
                        .ok_or("current ordinary input row")?;
                    if row.material_and_lightmap_bind_group_slot & 0xffff
                        != u32::from(prepared.binding.slot)
                    {
                        return Err("ordinary input material changed");
                    }
                }
            }
            let pipeline = *pipelines.get(&entity).ok_or("ordinary pipeline")?;
            if self.cache.get_render_pipeline(pipeline).is_none() {
                return Err("ordinary pipeline pending");
            }
            if owners
                .insert(
                    entity,
                    Owner {
                        mesh,
                        material,
                        group: prepared.binding.group.0,
                        binding: binding.id(),
                        draw: if deferred { converted } else { stock },
                        pipeline,
                        mask,
                        static_model,
                        input: instance.current_uniform_index,
                    },
                )
                .is_some()
            {
                return Err("duplicate visible source");
            }
        }
        if owners.is_empty() {
            return Err("empty color roster");
        }
        Ok(owners)
    }

    fn indexed_operands(
        &self,
        mesh: AssetId<Mesh>,
        static_model: bool,
    ) -> Result<IndexedOperands, &'static str> {
        let prepared = self.meshes.get(mesh).ok_or("render mesh")?;
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = prepared.buffer_info
        else {
            return Err("nonindexed color mesh");
        };
        let vertex = self
            .allocator
            .mesh_vertex_slice(&mesh)
            .ok_or("current vertex slice")?;
        let index = self
            .allocator
            .mesh_index_slice(&mesh)
            .ok_or("current index slice")?;
        let stride = prepared.layout.0.layout().array_stride;
        let index_width = match index_format {
            IndexFormat::Uint16 => 2,
            IndexFormat::Uint32 => 4,
        };
        let vertex_end = vertex
            .range
            .start
            .checked_add(prepared.vertex_count)
            .ok_or("vertex count")?;
        let index_end = index.range.start.checked_add(count).ok_or("index count")?;
        if count == 0
            || prepared.vertex_count == 0
            || stride == 0
            || vertex_end > vertex.range.end
            || index_end > index.range.end
            || u64::from(vertex_end)
                .checked_mul(stride)
                .is_none_or(|end| end > vertex.buffer.size())
            || u64::from(index_end) * index_width > index.buffer.size()
        {
            return Err("current mesh slice bounds");
        }
        let (base, vertex_offset) = if static_model {
            (0, u64::from(vertex.range.start) * stride)
        } else {
            (
                i32::try_from(vertex.range.start).map_err(|_| "base vertex")? as u32,
                0,
            )
        };
        Ok(IndexedOperands {
            start: index.range.start,
            end: index_end,
            base,
            vertex: (vertex.buffer.id(), vertex_offset),
            index: (index.buffer.id(), index_format),
        })
    }

    fn check_phase<P: PlanarItem>(
        &self,
        world: &World,
        view: (Entity, RetainedViewEntity, &MeshViewBindGroup),
        phase: &BinnedRenderPhase<P>,
        owners: &mut MainEntityHashMap<Owner>,
        choices: Option<&crate::PlanarMeshLods>,
        lods: &mut LodCounts,
    ) -> Result<Vec<(Option<DrawFunctionId>, VerifiedIndexedDraw)>, &'static str> {
        let (view_entity, retained, view_groups) = view;
        let view_groups = [view_groups.main.id(), view_groups.binding_array.id()];
        let rows = (matches!(&*self.instances, RenderMeshInstances::GpuBuilding(_))
            && owners
                .values()
                .any(|owner| owner.mask == P::MASK && !owner.static_model))
        .then(|| self.direct_model_rows::<P>(world, view_entity, retained))
        .transpose()?;
        let stock = world
            .resource::<DrawFunctions<P>>()
            .read()
            .id::<DrawMaterial>();
        let converted = world
            .resource::<DrawFunctions<P>>()
            .read()
            .id::<DrawConvertedMaterial>();
        let alternate_draw = choices.map(|_| {
            world
                .resource::<DrawFunctions<P>>()
                .read()
                .id::<DrawAuthoredLod>()
        });
        let mut commands = Vec::new();
        phase.visit_prepared(world, |item, kind| {
            let draw = item.draw_function();
            if (draw != stock && draw != converted)
                || matches!(
                    item.extra_index(),
                    PhaseItemExtraIndex::IndirectParametersIndex { .. }
                )
            {
                return Err("unsupported prepared draw");
            }
            let (batch, bin, mesh, group, slabs) = item.keys();
            let entity = item.main_entity();
            let owner = *owners.get(&entity).ok_or("unexpected prepared source")?;
            if self.allocator.mesh_slabs(&owner.mesh) != Some(slabs) {
                return Err("mesh slabs changed");
            }
            let matches = |candidate: Owner| {
                candidate.mesh.untyped() == mesh
                    && candidate.mesh == owner.mesh
                    && Some(candidate.group) == group
                    && candidate.binding == owner.binding
                    && candidate.draw == item.draw_function()
                    && candidate.mask == P::MASK
                    && candidate.pipeline == item.cached_pipeline()
            };
            let (instances, model_group) = match kind {
                PreparedBinnedItemKind::Batchable => {
                    let bin = phase
                        .batchable_meshes
                        .get(&(batch.clone(), bin.clone()))
                        .ok_or("prepared batch bin")?;
                    if item.batch_range().len() != bin.entities().len() || owner.static_model {
                        return Err("prepared batch membership");
                    }
                    for (output, (&member, &input)) in
                        item.batch_range().clone().zip(bin.entities())
                    {
                        let candidate = owners.remove(&member).ok_or("duplicate batch member")?;
                        if !matches(candidate)
                            || candidate.static_model
                            || candidate.input != input
                            || rows
                                .as_ref()
                                .is_some_and(|rows| !rows.contains(output, input.0))
                        {
                            return Err("batch member binding");
                        }
                    }
                    (item.batch_range().clone(), None)
                }
                PreparedBinnedItemKind::Unbatchable => {
                    let candidate = owners.remove(&entity).ok_or("duplicate prepared source")?;
                    if !matches(candidate) {
                        return Err("prepared source binding");
                    }
                    match self.models.draw(&item, Some(owner.mesh)) {
                        StaticMeshDraw::Ready(group, range) if owner.static_model => {
                            let model = self
                                .models
                                .depth_source(entity)
                                .ok_or("static draw source")?;
                            if model.members as usize != range.len()
                                || model.material.untyped() != owner.material
                            {
                                return Err("static draw range");
                            }
                            (range, Some(group.id()))
                        }
                        StaticMeshDraw::Ordinary
                            if !owner.static_model
                                && item.batch_range().len() == 1
                                && rows.as_ref().is_none_or(|rows| {
                                    rows.contains(item.batch_range().start, owner.input.0)
                                }) =>
                        {
                            (item.batch_range().clone(), None)
                        }
                        _ => return Err("model binding or direct input pending"),
                    }
                }
                PreparedBinnedItemKind::NonMesh => return Err("custom color command"),
            };
            if instances.is_empty() {
                return Err("empty instance range");
            }
            let stock = self.indexed_operands(owner.mesh, model_group.is_some())?;
            let selected = choices
                .filter(|_| model_group.is_some())
                .and_then(|choices| {
                    let choice = choices.choice(entity, owner.mesh, &self.models)?;
                    choice.geometry(&self.meshes, &self.allocator)?;
                    let replacement = self.indexed_operands(choice.target, true).ok()?;
                    Some((choice, replacement))
                });
            let physical = selected.map_or(stock, |(_, replacement)| replacement);
            let pipeline = self
                .cache
                .get_render_pipeline(owner.pipeline)
                .ok_or("current physical pipeline")?;
            if let Some((choice, _)) = selected {
                let members = instances.len() as u64;
                let row = lods.entry(choice.levels).or_default();
                row[0] += 1;
                row[1] += members;
                row[2] += u64::from(stock.end - stock.start) * members;
                row[3] += u64::from(physical.end - physical.start) * members;
            }
            commands.push((
                selected.and(alternate_draw),
                VerifiedIndexedDraw {
                    arguments: [
                        1,
                        physical.start,
                        physical.end,
                        physical.base,
                        instances.start,
                        instances.end,
                    ],
                    pipeline: pipeline.id(),
                    view_groups,
                    model_group,
                    material_group: owner.binding,
                    vertex: physical.vertex,
                    index: physical.index,
                },
            ));
            Ok(true)
        })?;
        Ok(commands)
    }
}

trait PlanarItem: BinnedPhaseItem + CachedRenderPipelinePhaseItem {
    const MASK: bool;

    fn keys(
        &self,
    ) -> (
        &Self::BatchSetKey,
        &Self::BinKey,
        UntypedAssetId,
        Option<u32>,
        MeshSlabs,
    );
}

impl PlanarItem for Opaque3d {
    const MASK: bool = false;

    fn keys(
        &self,
    ) -> (
        &Self::BatchSetKey,
        &Self::BinKey,
        UntypedAssetId,
        Option<u32>,
        MeshSlabs,
    ) {
        (
            &self.batch_set_key,
            &self.bin_key,
            self.bin_key.asset_id,
            self.batch_set_key.material_bind_group_index,
            self.batch_set_key.slabs,
        )
    }
}

impl PlanarItem for AlphaMask3d {
    const MASK: bool = true;

    fn keys(
        &self,
    ) -> (
        &Self::BatchSetKey,
        &Self::BinKey,
        UntypedAssetId,
        Option<u32>,
        MeshSlabs,
    ) {
        (
            &self.batch_set_key,
            &self.bin_key,
            self.bin_key.asset_id,
            self.batch_set_key.material_bind_group_index,
            self.batch_set_key.slabs,
        )
    }
}

fn record(
    world: &World,
    view: ViewQuery<
        (
            &ExtractedCamera,
            &Camera3d,
            &ExtractedView,
            &RenderVisibleEntities,
            &PlanarWaterCapture,
            &RecordedOpaqueReplacement,
            &ViewTarget,
            &ViewDepthStencilTexture,
            &MeshViewBindGroup,
            Has<NoIndirectDrawing>,
            Has<SkyboxPipelineId>,
            Option<&MainPassResolutionOverride>,
            &ViewPrepassTextures,
        ),
        (
            With<RequestPlanarForwardCapture>,
            With<DeferredPrepass>,
            Without<OcclusionCulling>,
            Without<crate::ScreenSpaceTransmission>,
        ),
    >,
    inputs: Inputs,
    opaque_phases: Res<ViewBinnedRenderPhases<Opaque3d>>,
    alpha_mask_phases: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    captures: Res<ForwardCaptures>,
    frame: Res<FrameCount>,
    device: Res<RenderDevice>,
) {
    let view_entity = view.entity();
    let (
        camera,
        camera_3d,
        view,
        visible,
        link,
        decision,
        target,
        depth,
        view_groups,
        direct,
        skybox,
        resolution,
        _,
    ) = view.into_inner();
    let link = link.0;
    let retained = view.retained_view_entity;
    let mut state = captures.0.lock().expect("forward capture state");
    let result = (|| {
        if !direct
            || skybox
            || target.sampled_main_texture().is_some()
            || depth.texture().format() != CORE_3D_DEPTH_FORMAT
            || state.recorded.is_some()
            || !state.pending.is_empty()
        {
            return Err("unsupported physical target");
        }
        let color = target.preview_color_attachment();
        let depth_attachment = depth.preview_attachment(StoreOp::Store);
        if !matches!(color.ops.load, LoadOp::Clear(_))
            || !depth_attachment
                .depth_ops
                .is_some_and(|ops| matches!(ops.load, LoadOp::Clear(0.0)))
        {
            return Err("physical target has another writer");
        }

        let mut owners = inputs.roster(camera, camera_3d, view, link, visible)?;
        let opaque = opaque_phases
            .get(&retained)
            .ok_or("ordinary opaque phase")?;
        let alpha_mask = alpha_mask_phases
            .get(&retained)
            .ok_or("ordinary alpha phase")?;
        let bindings = (view_entity, retained, view_groups);
        let choices = world
            .get_resource::<crate::PlanarMeshLods>()
            .filter(|s| resolution.is_none() && s.matches(view, link));
        let mut counts = [LodCounts::new(), LodCounts::new()];
        let opaque_commands = inputs.check_phase(
            world,
            bindings,
            opaque,
            &mut owners,
            choices,
            &mut counts[0],
        )?;
        let mask_commands = inputs.check_phase(
            world,
            bindings,
            alpha_mask,
            &mut owners,
            choices,
            &mut counts[1],
        )?;
        if !owners.is_empty() {
            return Err("visible sources missing from prepared phases");
        }

        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor {
            label: Some("verified planar forward color"),
        });
        let colors = [Some(color)];
        let mut pass = TrackedRenderPass::new(
            &device,
            encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("verified planar forward color"),
                color_attachments: &colors,
                depth_stencil_attachment: Some(depth_attachment),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            }),
        );
        if let Some(viewport) =
            Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution)
        {
            pass.set_camera_viewport(&viewport);
        }
        let opaque = opaque
            .render_verified_indexed(&mut pass, world, view_entity, opaque_commands)
            .ok()
            .flatten()
            .ok_or("physical opaque command declined")?;
        let alpha_mask = alpha_mask
            .render_verified_indexed(&mut pass, world, view_entity, mask_commands)
            .ok()
            .flatten()
            .ok_or("physical alpha command declined")?;
        drop(pass);
        state
            .pending
            .push_encoder(encoder, "verified planar forward color");
        state.recorded = Some(Receipt {
            view: retained,
            link,
            frame: frame.0,
            hdr: target.main_texture().id(),
            depth: depth.texture().id(),
            opaque: opaque.into(),
            alpha_mask: alpha_mask.into(),
            lods: choices.map(|_| std::sync::Arc::new(counts)),
        });
        decision.commit();
        Ok(())
    })();
    let status = result.err().unwrap_or("forward recorded");
    if state.last_status != Some((link.revision, status)) {
        tracing::info!(
            app_frame = frame.0,
            generation = link.revision,
            status,
            "planar forward capture readiness"
        );
        state.last_status = Some((link.revision, status));
    }
}

fn submit(
    view: ViewQuery<
        (
            &ExtractedView,
            &RecordedOpaqueReplacement,
            &ViewTarget,
            &ViewDepthStencilTexture,
        ),
        With<RequestPlanarForwardCapture>,
    >,
    captures: Res<ForwardCaptures>,
    mut ctx: RenderContext,
) {
    let (view, decision, target, depth) = view.into_inner();
    if !decision.is_committed() {
        return;
    }
    let mut state = captures.0.lock().expect("forward capture state");
    let receipt = state
        .recorded
        .take()
        .expect("record before replacing stock");
    assert_eq!(receipt.view, view.retained_view_entity);
    assert_eq!(receipt.hdr, target.main_texture().id());
    assert_eq!(receipt.depth, depth.texture().id());
    let _ = target.get_color_attachment();
    let _ = depth.get_attachment(StoreOp::Store);
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let span = diagnostics.time_span(ctx.command_encoder(), "verified_planar_forward_color");
    for buffer in state.pending.finish() {
        ctx.add_command_buffer(buffer);
    }
    span.end(ctx.command_encoder());
    state.submitted = Some(receipt);
}
