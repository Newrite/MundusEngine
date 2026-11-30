//! Replays the current directional shadow phase into a caller-owned depth array.
//! An incomplete private pass is never a replacement for the stock attachment.
use crate::render::mesh::supported_shadow_raster;
use crate::{
    CORE_3D_SHADOW_MAP_FORMAT, DrawDepthOnlyPrepass, DrawPrepass, DrawShadowMesh,
    ExtractedDirectionalLight, LightEntity, PairedShadowCards,
    PreparedMaterial, PrepassPipeline, PrepassViewBindGroup, RenderMaterialInstances,
    RenderMeshInstances, Shadow, ShadowDrawGeometry, ShadowView, StandardMaterial,
    StaticInstanceDraw, StaticMeshInstanceBuffers, StaticMeshShadowLods,
};
use alloc::sync::Weak;
use bevy_asset::AssetId;
use bevy_core_pipeline::prepass::MotionVectorPrepass;
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_material::{AlphaMode, descriptor::CachedRenderPipelineId};
use bevy_math::Affine3A;
use bevy_mesh::{Mesh, MeshVertexBufferLayout};
use bevy_render::{
    camera::TemporalJitter,
    diagnostic::RawGpuPassSpans,
    erased_render_asset::ErasedRenderAssets,
    material_bind_groups::{MaterialBindGroupAllocator, MaterialBindGroupAllocators},
    mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
    occlusion_culling::OcclusionCulling,
    render_asset::RenderAssets,
    render_phase::{
        BinnedRenderPhase, DrawCommandCensus, DrawError, DrawFunctionId, DrawFunctions, PhaseItem,
        PhaseItemExtraIndex, PreparedBinnedItemKind, PreparedDirectCapture, TrackedRenderPass,
        ViewBinnedRenderPhases,
    },
    render_resource::{
        BindGroup, BindGroupId, BufferId, CommandEncoder, Face, FrontFace, IndexFormat, LoadOp,
        Operations, PipelineCache, PrimitiveTopology, RenderPassDepthStencilAttachment,
        RenderPassDescriptor, RenderPassTimestampWrites, RenderPipelineDescriptor,
        RenderPipelineId, StoreOp, Texture, TextureAspect, TextureDimension, TextureId,
        TextureUsages, TextureView, TextureViewDescriptor, TextureViewDimension, TextureViewId,
        VertexStepMode,
    },
    renderer::{RenderContext, RenderDevice},
    sync_world::{MainEntity, MainEntityHashMap},
    view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity, ViewUniformOffset},
};
use bevy_shader::{Shader, ShaderDefVal};
use core::{
    any::TypeId,
    ops::{ControlFlow, Range},
    time::Duration,
};
use std::time::Instant;

#[path = "warm_opaque_shadow.rs"]
mod warm_opaque_shadow;
pub use warm_opaque_shadow::WarmOpaqueShadowDraw;
#[path = "forest_shadow_packet.rs"]
mod forest_shadow_packet;
pub use forest_shadow_packet::{ForestShadowHeld, ForestShadowMember, ForestShadowPacket, ForestShadowRestore, ForestShadowRoster, ForestShadowStandby, ForestShadowWork};
#[path = "forest_directional.rs"]
mod forest_directional;
pub use forest_directional::{
    ForestCanopyAlpha, ForestCanopyGeometry, ForestCanopyMaskBinding, ForestCanopyRoster, ForestCanopySource,
    ForestDirectionalAlpha, ForestDirectionalCanopy, ForestDirectionalCanopyOffer,
    ForestDirectionalCuts, ForestDirectionalGroup, ForestDirectionalModel, ForestDirectionalOffer,
    ForestDirectionalOrder, ForestDirectionalReceipt, ForestDirectionalSelection,
    LateDirectionalShadowRefinement, QueuedDirectionalForest, RegionalCanopyMesh,
    RegionalCanopyHandoff, RegionalCanopyOffer, RegionalCanopyReceipt,
    install_regional_canopy_handoff,
};
pub(crate) use forest_directional::DrawQueuedDirectionalForest;
#[path = "directional_stock_runs.rs"]
mod directional_stock_runs;
pub(crate) use directional_stock_runs::{DirectionalScene, prepare_directional_scene};
pub use directional_stock_runs::{
    DirectionalPackedDrawProbe, DirectionalPackedDrawReceipt, DirectionalPackedRunReceipt,
    DirectionalPackedSubmission,
};
pub(crate) use directional_stock_runs::render_directional_stock_runs;

/// The layer actually addressed by Bevy's directional shadow binding.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectionalShadowLayer {
    pub stock_texture: TextureId,
    /// The exact one-layer view constructed from the stock array for this frame.
    pub attachment: TextureViewId,
    pub layer: u32,
    pub light_index: u32,
    pub frame: u32,
    pub direct: bool,
    pub occlusion_culling: bool,
}

/// Identity of one current direct C2/C3 producer. The stock camera and
/// directional light in `retained` are main-world entity generations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShadowOverlayView {
    pub view: Entity,
    pub retained: RetainedViewEntity,
    pub frame: u32,
    pub stock_texture: TextureId,
    pub layer: u32,
    /// Index in this eye's current GPU directional-light array.
    pub light_index: u32,
    pub size: [u32; 2],
    pub clip_from_world: [u32; 16],
    pub depth_bias: u32,
    pub normal_bias: u32,
}

impl ShadowOverlayView {
    /// Same physical cascade, attachment, light, clip and biases, across frame numbers.
    pub fn same_layout(&self, other: &Self) -> bool {
        Self { frame: other.frame, ..self.clone() } == *other
    }

    /// Snapshot the stock layout after `prepare_lights` in `CreateViews`.
    /// A snapshot alone does not establish that the phase can be replayed.
    pub fn current(world: &World, view: Entity) -> Option<Self> {
        let shadow = world.get::<ShadowView>(view)?;
        let bevy_render::texture::DepthStencilViews::DepthOnly { depth_view } =
            &shadow.depth_attachment.depth_stencil_views
        else {
            return None;
        };
        let LightEntity::Directional {
            light_entity,
            cascade_index,
        } = world.get::<LightEntity>(view)?
        else {
            return None;
        };
        let light = world.get::<ExtractedDirectionalLight>(*light_entity)?;
        let layer = world.get::<DirectionalShadowLayer>(view)?;
        let view_data = world.get::<ExtractedView>(view)?;
        let [x, y, width, height] = view_data.viewport.to_array();
        let clip = view_data.clip_from_world?;
        let retained = view_data.retained_view_entity;
        if depth_view.id() != layer.attachment
            || layer.frame != world.get_resource::<FrameCount>()?.0
            || !layer.direct
            || layer.occlusion_culling
            || !matches!(*cascade_index, 2 | 3)
            || retained.subview_index as usize != *cascade_index
            || retained.auxiliary_entity.is_none()
            || view_data.target_format != CORE_3D_SHADOW_MAP_FORMAT
            || [x, y] != [0, 0]
            || width == 0
            || height == 0
            || !clip.is_finite()
            || view_data.clip_from_view.w_axis.w != 1.
            || !light.shadow_depth_bias.is_finite()
            || !light.shadow_normal_bias.is_finite()
        {
            return None;
        }
        Some(Self {
            view,
            retained,
            frame: layer.frame,
            stock_texture: layer.stock_texture,
            layer: layer.layer,
            light_index: layer.light_index,
            size: [width, height],
            clip_from_world: clip.to_cols_array().map(f32::to_bits),
            depth_bias: light.shadow_depth_bias.to_bits(),
            normal_bias: light.shadow_normal_bias.to_bits(),
        })
    }

    fn prepared(world: &World, view: Entity) -> Option<Self> {
        world.get::<ViewUniformOffset>(view)?;
        world.get::<NoIndirectDrawing>(view)?;
        if world.get::<OcclusionCulling>(view).is_some() {
            return None;
        }
        Self::current(world, view)
    }

    fn matches_target(&self, target: &Texture) -> bool {
        let size = target.size();
        target.id() != self.stock_texture
            && target.dimension() == TextureDimension::D2
            && target.format() == CORE_3D_SHADOW_MAP_FORMAT
            && target.sample_count() == 1
            && target.mip_level_count() == 1
            && target
                .usage()
                .contains(TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING)
            && [size.width, size.height] == self.size
            && size.depth_or_array_layers > self.layer
    }
}

/// A current cooked/atlas source claim supplied by the owning renderer policy.
/// The owner must attest every member of this group, including its ordered
/// poses, and keep that atlas generation current when replaying this plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpaqueShadowSource {
    pub mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
    pub members: u32,
}

/// Identity of a physical opaque stock draw eligible for the atlas partition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpaqueShadowDraw {
    pub entity: MainEntity,
    pub render_entity: Entity,
    pub mesh: AssetId<Mesh>,
    /// Mesh whose physical index range is actually drawn in this view.
    pub effective_mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
    pub command: DrawFunctionId,
    pub cached_pipeline: CachedRenderPipelineId,
    pub pipeline: RenderPipelineId,
    pub material_binding: Option<BindGroupId>,
    pub model_binding: BindGroupId,
    pub phase_range: Range<u32>,
    pub instances: Range<u32>,
    pub vertex_buffer: BufferId,
    pub vertex_offset: u64,
    pub index_buffer: BufferId,
    pub index_format: IndexFormat,
    pub indices: Range<u32>,
}

impl OpaqueShadowDraw {
    /// Inspect the actual geometry of a prepared opaque unbatchable direct item.
    /// This read-only witness can include a stock LOD substitution. It does not
    /// assert that any atlas contains the effective range or allow its omission.
    pub fn resolved(
        world: &World,
        view: &ShadowOverlayView,
        item: &Shadow,
        kind: PreparedBinnedItemKind,
        source: OpaqueShadowSource,
    ) -> Option<Self> {
        if kind != PreparedBinnedItemKind::Unbatchable
            || ShadowOverlayView::prepared(world, view.view).as_ref() != Some(view)
        {
            return None;
        }
        OpaqueDraws::new(world, view.view)?
            .resolve(item, source, true)
            .ok()
    }

}

/// Current direct shadow receipts for one view, borrowed once before physical
/// traversal acquires the draw-function registry write lock.
pub struct ShadowDepthSeedDraws<'w> {
    opaque: OpaqueDraws<'w>,
    prepass: AssetId<Shader>,
    models: &'w StaticMeshInstanceBuffers,
}

impl<'w> ShadowDepthSeedDraws<'w> {
    pub fn new(world: &'w World, view: &ShadowOverlayView) -> Option<Self> {
        if ShadowOverlayView::prepared(world, view.view).as_ref() != Some(view)
            || world.get::<TemporalJitter>(view.view).is_some()
        {
            return None;
        }
        let opaque = OpaqueDraws::new(world, view.view)?;
        let prepass = world
            .get_resource::<PrepassPipeline>()?
            .default_prepass_shader
            .id();
        Some(Self {
            models: opaque.models?,
            opaque,
            prepass,
        })
    }

    /// The currently prepared source still owns these exact cooked world poses.
    pub fn source(
        &self,
        entity: MainEntity,
        poses: &Weak<[Affine3A]>,
    ) -> Option<OpaqueShadowSource> {
        self.models.depth_source_with_poses(entity, poses)
    }

    /// Resolve an unbatchable item with the exact rigid depth-only program.
    pub fn opaque(&self, item: &Shadow, source: OpaqueShadowSource) -> Option<OpaqueShadowDraw> {
        self.opaque
            .resolve_with_depth_pipeline(item, source, true, Some(self.prepass), true)
            .ok()
    }

    fn opaque_for_cost(&self, item: &Shadow, source: OpaqueShadowSource) -> Option<OpaqueShadowDraw> {
        self.opaque
            .resolve_with_depth_pipeline(item, source, true, Some(self.prepass), false)
            .ok()
    }

}

pub(crate) fn stock_rigid_depth_pipeline(
    descriptor: &RenderPipelineDescriptor,
    prepass: AssetId<Shader>,
) -> bool {
    let vertex = &descriptor.vertex;
    descriptor.fragment.is_none()
        && vertex.shader.id() == prepass
        // The embedded prepass has one vertex entry, named `vertex`.
        && vertex.entry_point.as_deref().is_none_or(|entry| entry == "vertex")
        && vertex.shader_defs.contains(&"VERTEX_POSITIONS".into())
        && !vertex.shader_defs.iter().any(|def| {
            let name = match def {
                ShaderDefVal::Bool(name, _) | ShaderDefVal::Int(name, _) | ShaderDefVal::UInt(name, _) => name.as_ref(),
            };
            matches!(
                name,
                "MORPH_TARGETS" | "SKINNED" | "VERTEX_POSITIONS_COMPRESSED"
                    | "UNCLIPPED_DEPTH_ORTHO_EMULATION"
            )
        })
        && supported_shadow_raster(descriptor)
}

pub(crate) fn uses_cooked_positions(
    descriptor: &RenderPipelineDescriptor,
    mesh: &MeshVertexBufferLayout,
) -> bool {
    let [buffer] = descriptor.vertex.buffers.as_slice() else {
        return false;
    };
    buffer.array_stride == mesh.layout().array_stride
        && buffer.step_mode == VertexStepMode::Vertex
        && mesh
            .get_layout(&[Mesh::ATTRIBUTE_POSITION.at_shader_location(0)])
            .is_ok_and(|layout| {
                layout.attributes.first().is_some_and(|position| {
                    position.format == Mesh::ATTRIBUTE_POSITION.format
                        && buffer.attributes.contains(position)
                })
            })
}

#[cfg(test)]
mod rigid_depth_tests {
    use super::*;
    use bevy_asset::{Handle, uuid_handle};
    use bevy_render::render_resource::{
        CompareFunction, DepthBiasState, DepthStencilState, StencilState, TextureFormat,
        VertexState,
    };

    #[test]
    fn opaque_depth_proof_requires_the_exact_stock_program_and_raster() {
        let shader = Handle::<Shader>::default();
        let prepass = shader.id();
        let stock = RenderPipelineDescriptor {
            vertex: VertexState {
                shader,
                shader_defs: vec!["VERTEX_POSITIONS".into()],
                ..Default::default()
            },
            depth_stencil: Some(DepthStencilState {
                format: CORE_3D_SHADOW_MAP_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(CompareFunction::GreaterEqual),
                stencil: StencilState::default(),
                bias: DepthBiasState::default(),
            }),
            ..Default::default()
        };
        assert!(stock_rigid_depth_pipeline(&stock, prepass));

        let mut custom = stock.clone();
        custom.vertex.shader = uuid_handle!("71401e0f-50fe-46f0-b0db-3d6a3cd1b955");
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));
        let mut custom = stock.clone();
        custom.vertex.entry_point = Some("custom_vertex".into());
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));
        let mut custom = stock.clone();
        custom.fragment = Some(Default::default());
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));
        let mut custom = stock.clone();
        custom
            .vertex
            .shader_defs
            .push("UNCLIPPED_DEPTH_ORTHO_EMULATION".into());
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));

        let mut custom = stock.clone();
        custom.depth_stencil.as_mut().unwrap().depth_compare = Some(CompareFunction::LessEqual);
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));
        let mut custom = stock.clone();
        custom.depth_stencil.as_mut().unwrap().depth_write_enabled = Some(false);
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));
        let mut custom = stock.clone();
        custom.depth_stencil.as_mut().unwrap().format = TextureFormat::Depth24Plus;
        assert!(!stock_rigid_depth_pipeline(&custom, prepass));
    }
}

/// One prepared phase item in exactly the order used by the stock pass.
pub struct ShadowOverlaySpan<'a> {
    pub ordinal: u32,
    pub item: &'a Shadow,
    pub kind: PreparedBinnedItemKind,
    /// The physical span omitted from the private overlay. All other items use
    /// the ordinary stock tuple, which can still skip an unavailable draw.
    pub excluded: Option<&'a OpaqueShadowDraw>,
}

/// The pass finished encoding. Resource lifetime and GPU submission completion
/// still belong to the caller. No sampler or stock attachment was changed.
#[derive(Debug)]
pub struct EncodedShadowOverlay {
    pub view: ShadowOverlayView,
    pub atlas_generation: u64,
    pub overlay_texture: TextureId,
    pub excluded: u32,
    pub commands: DrawCommandCensus,
    pub resolved_rigid_draws: u64,
    pub encode_time: Duration,
}

#[derive(Debug)]
pub enum ShadowOverlayError {
    StaleViewOrAtlas,
    IncompatibleTarget,
    CpuBudgetExhausted,
    StockDraw(DrawError),
}

/// Physical target and current admission for one private replay.
pub struct ShadowOverlayTarget<'a> {
    pub texture: &'a Texture,
    pub atlas_generation: u64,
    pub cpu_budget: Duration,
    pub timestamps: Option<RenderPassTimestampWrites<'a>>,
    /// Resolve ready rigid indexed stock tuples using the borrowed view context.
    pub resolve_rigid: bool,
}

struct OverlayInputs<'w> {
    phase: &'w BinnedRenderPhase<Shadow>,
    opaque_draws: OpaqueDraws<'w>,
    layer: TextureView,
    capture: Option<PreparedDirectCapture<'w, Shadow>>,
}

/// Same-frame partition for one exact stock view and atlas generation.
pub struct PreparedShadowOverlay {
    view: ShadowOverlayView,
    atlas_generation: u64,
    draws: MainEntityHashMap<(OpaqueShadowSource, OpaqueShadowDraw)>,
    census: ShadowOverlayCensus,
    retained: Option<RetainedShadowItems>,
}

struct RetainedShadowItems {
    capture_generation: u64,
    omitted: Vec<u32>,
}

/// Counts from the same prepared phase traversal used to certify exclusions.
#[derive(Clone, Copy, Debug, Default)]
pub struct ShadowOverlayCensus {
    pub phase_items: usize,
    pub matched_claims: usize,
    pub batch_kind: usize,
    pub queue_item: usize,
    pub shadow_lod: usize,
    pub preprocessing: usize,
    pub model_range: usize,
    pub material: usize,
    pub mesh_buffers: usize,
    pub pipeline: usize,
    pub excluded_instances: u64,
    pub excluded_index_work: u128,
    pub bin_candidates: usize,
    pub capture_bytes: usize,
    pub capture_us: u64,
}

enum OpaqueShadowMismatch {
    QueueItem,
    ShadowLod,
    Preprocessing,
    ModelRange,
    Material,
    MeshBuffers,
    Pipeline,
}

impl ShadowOverlayCensus {
    fn reject(&mut self, reason: OpaqueShadowMismatch) {
        let rejected = match reason {
            OpaqueShadowMismatch::QueueItem => &mut self.queue_item,
            OpaqueShadowMismatch::ShadowLod => &mut self.shadow_lod,
            OpaqueShadowMismatch::Preprocessing => &mut self.preprocessing,
            OpaqueShadowMismatch::ModelRange => &mut self.model_range,
            OpaqueShadowMismatch::Material => &mut self.material,
            OpaqueShadowMismatch::MeshBuffers => &mut self.mesh_buffers,
            OpaqueShadowMismatch::Pipeline => &mut self.pipeline,
        };
        *rejected += 1;
    }
}

impl PreparedShadowOverlay {
    pub fn view(&self) -> &ShadowOverlayView {
        &self.view
    }

    pub fn eligible_draw_count(&self) -> usize {
        self.draws.len()
    }

    pub fn source_claims(&self) -> impl Iterator<Item = (MainEntity, OpaqueShadowSource)> + '_ {
        self.draws
            .iter()
            .map(|(&entity, (claim, _))| (entity, *claim))
    }

    pub fn census(&self) -> ShadowOverlayCensus {
        self.census
    }

    /// Collect only attested opaque direct groups. A source map with no claims
    /// provides a clean full replay control. A time-limited scan has no output.
    pub fn prepare(
        world: &World,
        view: Entity,
        atlas_generation: u64,
        cpu_budget: Duration,
        mut source: impl FnMut(MainEntity) -> Option<OpaqueShadowSource>,
    ) -> Option<Self> {
        let start = Instant::now();
        let view = ShadowOverlayView::prepared(world, view)?;
        let phase = world
            .get_resource::<ViewBinnedRenderPhases<Shadow>>()?
            .get(&view.retained)?;
        let opaque_draws = OpaqueDraws::new(world, view.view)?;
        let mut draws = MainEntityHashMap::default();
        let mut census = ShadowOverlayCensus::default();
        let ok = phase
            .visit_prepared::<core::convert::Infallible>(world, |item, kind| {
                if start.elapsed() >= cpu_budget {
                    return Ok(false);
                }
                census.phase_items += 1;
                let Some(claim) = source(item.main_entity()) else {
                    return Ok(true);
                };
                census.matched_claims += 1;
                if kind != PreparedBinnedItemKind::Unbatchable {
                    census.batch_kind += 1;
                    return Ok(true);
                }
                match opaque_draws.resolve(&item, claim, false) {
                    // Multiple physical occurrences cannot use one entity claim.
                    Ok(draw) => {
                        census.excluded_instances += draw.instances.len() as u64;
                        census.excluded_index_work +=
                            draw.instances.len() as u128 * draw.indices.len() as u128;
                        Ok(draws.insert(item.main_entity(), (claim, draw)).is_none())
                    }
                    Err(reason) => {
                        census.reject(reason);
                        Ok(true)
                    }
                }
            })
            .ok()?;
        (ok && start.elapsed() < cpu_budget).then_some(Self {
            view,
            atlas_generation,
            draws,
            census,
            retained: None,
        })
    }

    /// Certify only provisional candidates captured during ordinary direct
    /// preprocessing. This produces a same-frame retained traversal. The
    /// caller must keep stock coverage for any consumer outside its atlas proof.
    pub fn prepare_retained(
        world: &World,
        view: Entity,
        atlas_generation: u64,
        cpu_budget: Duration,
        mut source: impl FnMut(MainEntity) -> Option<OpaqueShadowSource>,
    ) -> Option<Self> {
        let start = Instant::now();
        let view = ShadowOverlayView::prepared(world, view)?;
        let phases = world.get_resource::<ViewBinnedRenderPhases<Shadow>>()?;
        let capture = phases
            .get(&view.retained)?
            .prepared_direct_capture(view.frame)?;
        let opaque_draws = OpaqueDraws::new(world, view.view)?;
        let mut draws = MainEntityHashMap::default();
        let mut omitted = Vec::new();
        let mut census = ShadowOverlayCensus {
            phase_items: capture.phase_items(),
            capture_bytes: capture.allocation_bytes(),
            capture_us: capture.elapsed().as_micros() as u64,
            ..Default::default()
        };
        for (ordinal, candidate) in capture.candidates() {
            // Sample the elapsed deadline periodically and check again before sealing.
            if census.bin_candidates % 64 == 0 && start.elapsed() >= cpu_budget {
                return None;
            }
            census.bin_candidates += 1;
            let Some(claim) = source(candidate.main_entity()) else {
                continue;
            };
            let item = candidate.into_phase_item();
            census.matched_claims += 1;
            match opaque_draws.resolve(&item, claim, false) {
                Ok(draw) => {
                    census.excluded_instances += draw.instances.len() as u64;
                    census.excluded_index_work +=
                        draw.instances.len() as u128 * draw.indices.len() as u128;
                    if draws.insert(item.main_entity(), (claim, draw)).is_some() {
                        return None;
                    }
                    omitted.push(ordinal);
                }
                Err(reason) => census.reject(reason),
            }
        }
        (start.elapsed() < cpu_budget).then_some(Self {
            view,
            atlas_generation,
            draws,
            census,
            retained: Some(RetainedShadowItems {
                capture_generation: capture.generation(),
                omitted,
            }),
        })
    }

    /// Replays after stock light preparation and preprocessing. The receiver
    /// must only use a completed replay of the current view/atlas generation.
    /// `observe` executes under the stock draw-function lock.
    pub fn encode(
        &self,
        world: &World,
        ctx: &mut RenderContext,
        target: ShadowOverlayTarget<'_>,
        observe: impl FnMut(ShadowOverlaySpan<'_>),
    ) -> Result<EncodedShadowOverlay, ShadowOverlayError> {
        let started = Instant::now();
        let inputs = self.encode_inputs(world, &target, started)?;
        // Both timestamps belong to the same pending encoder as this private pass.
        // A clear or partial replay still costs GPU time when selection later fails.
        let recorder = world
            .contains_resource::<RawGpuPassSpans>()
            .then(|| ctx.diagnostic_recorder())
            .flatten();
        let span = recorder.as_ref().and_then(|recorder| {
            let owner = match self.view.retained.subview_index {
                2 => "shadow_overlay_c2",
                3 => "shadow_overlay_c3",
                _ => return None,
            };
            Some(recorder.job_time_span(ctx.command_encoder(), owner, target.atlas_generation))
        });
        let device = ctx.render_device().clone();
        let (_, result) = self.record(
            world,
            &device,
            ctx.command_encoder(),
            target,
            inputs,
            started,
            observe,
        );
        if let Some(span) = span {
            span.end(ctx.command_encoder());
        }
        result
    }

    /// Record into an encoder owned by the caller. No raw diagnostics or
    /// submission is registered here. The command count includes partial
    /// attempts. On error, discard the encoder and any earlier work in it.
    pub fn stage(
        &self,
        world: &World,
        device: &RenderDevice,
        encoder: &mut CommandEncoder,
        target: ShadowOverlayTarget<'_>,
        observe: impl FnMut(ShadowOverlaySpan<'_>),
    ) -> (u64, Result<EncodedShadowOverlay, ShadowOverlayError>) {
        let started = Instant::now();
        let inputs = match self.encode_inputs(world, &target, started) {
            Ok(inputs) => inputs,
            Err(error) => return (0, Err(error)),
        };
        self.record(world, device, encoder, target, inputs, started, observe)
    }

    fn encode_inputs<'w>(
        &self,
        world: &'w World,
        target: &ShadowOverlayTarget<'_>,
        started: Instant,
    ) -> Result<OverlayInputs<'w>, ShadowOverlayError> {
        const STALE: ShadowOverlayError = ShadowOverlayError::StaleViewOrAtlas;
        if target.atlas_generation != self.atlas_generation
            || ShadowOverlayView::prepared(world, self.view.view).as_ref() != Some(&self.view)
        {
            return Err(STALE);
        }
        if !self.view.matches_target(target.texture) {
            return Err(ShadowOverlayError::IncompatibleTarget);
        }
        let phase = world
            .get_resource::<ViewBinnedRenderPhases<Shadow>>()
            .and_then(|phases| phases.get(&self.view.retained))
            .ok_or(STALE)?;
        let opaque_draws = OpaqueDraws::new(world, self.view.view).ok_or(STALE)?;
        let capture = if let Some(retained) = &self.retained {
            let capture = phase
                .prepared_direct_capture(self.view.frame)
                .ok_or(STALE)?;
            if capture.generation() != retained.capture_generation {
                return Err(STALE);
            }
            #[cfg(feature = "trace")]
            let _span = tracing::info_span!("shadow_overlay.validate_opaque_draws").entered();
            let current = capture.visit_selected(&retained.omitted, |item| {
                if started.elapsed() >= target.cpu_budget {
                    return Err(ShadowOverlayError::CpuBudgetExhausted);
                }
                let (claim, stamp) = self.draws.get(&item.main_entity()).ok_or(STALE)?;
                Ok(opaque_draws.resolve(&item, *claim, false).ok().as_ref() == Some(stamp))
            })?;
            if !current {
                return Err(STALE);
            }
            Some(capture)
        } else {
            None
        };
        if started.elapsed() >= target.cpu_budget {
            return Err(ShadowOverlayError::CpuBudgetExhausted);
        }
        let layer = target.texture.create_view(&TextureViewDescriptor {
            label: Some("private stock shadow overlay layer"),
            dimension: Some(TextureViewDimension::D2),
            aspect: TextureAspect::DepthOnly,
            base_array_layer: self.view.layer,
            array_layer_count: Some(1),
            ..Default::default()
        });
        Ok(OverlayInputs {
            phase,
            opaque_draws,
            layer,
            capture,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        world: &World,
        device: &RenderDevice,
        encoder: &mut CommandEncoder,
        target: ShadowOverlayTarget<'_>,
        inputs: OverlayInputs<'_>,
        started: Instant,
        mut observe: impl FnMut(ShadowOverlaySpan<'_>),
    ) -> (u64, Result<EncodedShadowOverlay, ShadowOverlayError>) {
        let ShadowOverlayTarget {
            texture,
            atlas_generation,
            cpu_budget,
            timestamps,
            resolve_rigid,
        } = target;
        let mut pass = TrackedRenderPass::new(
            device,
            encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("private directional shadow overlay"),
                color_attachments: &[],
                depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                    view: &inputs.layer,
                    depth_ops: Some(Operations {
                        load: LoadOp::Clear(0.),
                        store: StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: timestamps,
                occlusion_query_set: None,
                multiview_mask: None,
            }),
        );
        pass.start_draw_census();
        let mut ordinal = 0;
        let mut excluded = 0;
        let mut resolved_rigid_draws = 0;
        let completed =
            if let (Some(capture), Some(retained)) = (&inputs.capture, &self.retained) {
                let omitted = &retained.omitted;
                excluded = omitted.len() as u32;
                let rigid = resolve_rigid
                    .then(|| RigidShadowReplay::new(world, self.view.view))
                    .flatten();
                capture.render_retained(
                    world,
                    &mut pass,
                    self.view.view,
                    omitted,
                    |ordinal, item, kind| {
                        if started.elapsed() >= cpu_budget {
                            return false;
                        }
                        observe(ShadowOverlaySpan {
                            ordinal: ordinal as u32,
                            item,
                            kind,
                            excluded: None,
                        });
                        true
                    },
                    |item, pass| {
                        let resolved = rigid.as_ref().is_some_and(|rigid| {
                            rigid.draw(&inputs.opaque_draws, item, pass).is_some()
                        });
                        resolved_rigid_draws += u64::from(resolved);
                        resolved
                    },
                )
            } else {
                inputs
                    .phase
                    .render_filtered(&mut pass, world, self.view.view, |item, kind| {
                        if started.elapsed() >= cpu_budget {
                            return ControlFlow::Break(());
                        }
                        let omitted = (kind == PreparedBinnedItemKind::Unbatchable)
                            .then(|| self.draws.get(&item.main_entity()))
                            .flatten()
                            .filter(|(claim, stamp)| {
                                inputs
                                    .opaque_draws
                                    .resolve(item, *claim, false)
                                    .ok()
                                    .as_ref()
                                    == Some(stamp)
                            })
                            .map(|(_, stamp)| stamp);
                        observe(ShadowOverlaySpan {
                            ordinal,
                            item,
                            kind,
                            excluded: omitted,
                        });
                        ordinal += 1;
                        excluded += u32::from(omitted.is_some());
                        ControlFlow::Continue(omitted.is_none())
                    })
            }
            .map_err(ShadowOverlayError::StockDraw);
        let commands = pass.end_draw_census().unwrap_or_default();
        let attempted_draws = commands.draws;
        drop(pass);
        let encode_time = started.elapsed();
        let receipt = completed.and_then(|completed| {
            if !completed || encode_time >= cpu_budget {
                return Err(ShadowOverlayError::CpuBudgetExhausted);
            }
            if excluded as usize != self.draws.len() {
                return Err(ShadowOverlayError::StaleViewOrAtlas);
            }
            Ok(EncodedShadowOverlay {
                view: self.view.clone(),
                atlas_generation,
                overlay_texture: texture.id(),
                excluded,
                commands,
                resolved_rigid_draws,
                encode_time,
            })
        });
        (attempted_draws, receipt)
    }
}

struct StockCommands {
    depth_only: DrawFunctionId,
    material: DrawFunctionId,
}

impl StockCommands {
    fn get(world: &World) -> Option<Self> {
        let draws = world.get_resource::<DrawFunctions<Shadow>>()?.read();
        Some(Self {
            depth_only: draws.get_id::<DrawDepthOnlyPrepass<DrawShadowMesh>>()?,
            material: draws.get_id::<DrawPrepass<DrawShadowMesh>>()?,
        })
    }
}

/// The invariant prepass bindings for the registered stock shadow tuples.
/// Ready rigid indexed draws take their mesh and material bindings from the
/// same owners as the tuple. All other draws still dispatch through it.
struct RigidShadowReplay<'w> {
    view_group: &'w BindGroup,
    empty_group: &'w BindGroup,
    view_offsets: [u32; 1],
    material_allocators: &'w MaterialBindGroupAllocators,
}

impl<'w> RigidShadowReplay<'w> {
    fn new(world: &'w World, view: Entity) -> Option<Self> {
        if world.get::<MotionVectorPrepass>(view).is_some() {
            return None;
        }
        let prepass = world.get_resource::<PrepassViewBindGroup>()?;
        Some(Self {
            view_group: prepass.no_motion_vectors.as_ref()?,
            empty_group: &prepass.empty_bind_group,
            view_offsets: [world.get::<ViewUniformOffset>(view)?.offset],
            material_allocators: world.get_resource()?,
        })
    }

    fn draw(
        &self,
        draws: &OpaqueDraws<'w>,
        item: &Shadow,
        pass: &mut TrackedRenderPass<'w>,
    ) -> Option<()> {
        let key = &item.batch_set_key;
        let reads_material = key.draw_function == draws.stock.material;
        if (!reads_material && key.draw_function != draws.stock.depth_only)
            || !draws.preprocessing_ready
        {
            return None;
        }
        let pipelines = draws.pipelines?;
        let pipeline = pipelines.get_render_pipeline(key.pipeline)?;
        let entity = item.main_entity();
        let mesh = draws.instances?.mesh_asset_id(entity)?;
        let models = draws.models?;
        let StaticInstanceDraw::Ready(model, instances) = models.draw(item, Some(mesh))
        else {
            return None;
        };
        let materials = draws.materials?;
        let prepared = draws.prepared_materials?;
        let material = if reads_material {
            materials.bind_group(entity, prepared, self.material_allocators)?
        } else {
            self.empty_group
        };
        let meshes = draws.meshes?;
        let allocator = draws.allocator?;
        let geometry = DrawShadowMesh::geometry_override(
            item,
            draws.view,
            mesh,
            draws.lods,
            draws.cards,
            Some(models),
            materials,
            prepared,
            meshes,
            allocator,
            pipelines,
        )
        .or_else(|| ShadowDrawGeometry::get(mesh, meshes, allocator))?;
        if let Some(owner) = draws.compact
            && let Some(material) = materials.mesh_material(entity).and_then(|id| prepared.get(id))
            && owner.draws_generated_directional(draws.view, &geometry, item, models, material, pipelines, draws.lods)
        {
            return None;
        }
        let members = instances.end - instances.start;
        geometry
            .draw_ready_indexed(pass, instances, |pass| {
                self.bind(pass, key.pipeline, pipeline, model, material);
            })
            .then(|| {
                if let Some(count) = geometry.rigid_index_count() {
                    geometry.record_independent_caster(pass, entity, mesh, count, members);
                }
            })
    }

    fn bind(
        &self, pass: &mut TrackedRenderPass<'w>, cached: CachedRenderPipelineId,
        pipeline: &'w bevy_render::render_resource::RenderPipeline,
        model: &'w BindGroup, material: &'w BindGroup,
    ) {
        pass.set_item_pipeline(cached, pipeline);
        pass.set_bind_group(0, self.view_group, &self.view_offsets);
        pass.set_bind_group(1, self.empty_group, &[]);
        pass.set_bind_group(2, model, &[]);
        pass.set_bind_group(3, material, &[]);
    }
}

/// Invariant inputs for one read-only scan. Prepare and stage both borrow fresh
/// render state. The per-item physical receipt is resolved anew on each scan.
struct OpaqueDraws<'w> {
    view: Entity,
    stock: StockCommands,
    pipelines: Option<&'w PipelineCache>,
    preprocessing_ready: bool,
    instances: Option<&'w RenderMeshInstances>,
    models: Option<&'w StaticMeshInstanceBuffers>,
    materials: Option<&'w RenderMaterialInstances>,
    prepared_materials: Option<&'w ErasedRenderAssets<PreparedMaterial>>,
    standard_materials: Option<&'w MaterialBindGroupAllocator>,
    meshes: Option<&'w RenderAssets<RenderMesh>>,
    allocator: Option<&'w MeshAllocator>,
    lods: Option<&'w StaticMeshShadowLods>,
    cards: Option<&'w PairedShadowCards>,
    compact: Option<&'w crate::CompactShadowGeometry>,
}

impl<'w> OpaqueDraws<'w> {
    fn new(world: &'w World, view: Entity) -> Option<Self> {
        // A packet carrier has different model rows and indexed geometry from its
        // original stock item. Never issue an exact stock/atlas witness for this pass.
        if world.get_resource::<QueuedDirectionalForest>().is_some_and(|plans|
            world.get_resource::<FrameCount>().is_some_and(|frame| plans.committed(view, frame.0).is_some())) {
            return None;
        }
        Self::for_stock_phase(world, view)
    }

    fn for_stock_phase(world: &'w World, view: Entity) -> Option<Self> {
        if world.get_resource::<ForestShadowPacket>().is_some_and(|packet|
            world.get_resource::<FrameCount>().is_some_and(|frame| packet.replaces_stock(view, frame.0))) {
            return None;
        }
        let stock = StockCommands::get(world)?;
        let pipelines = world.get_resource::<PipelineCache>();
        let support = world
            .get_resource::<bevy_render::batching::gpu_preprocessing::GpuPreprocessingSupport>();
        let preprocessing_ready = pipelines.zip(support).is_some_and(|(pipelines, support)| {
            world
                .get_resource::<crate::PreprocessPipelines>()
                .is_none_or(|preprocess| {
                    world.get::<crate::PreprocessBindGroups>(view).is_some()
                        && preprocess.pipelines_are_loaded(pipelines, support)
                })
        });
        let exact_seed = world.get_resource::<FrameCount>().is_some_and(|frame| {
            super::directional_shadow_source::queued_seed(world.get_resource(), view, frame.0).is_some()
        });
        Some(Self {
            view,
            stock,
            pipelines,
            preprocessing_ready,
            instances: world.get_resource(),
            models: world.get_resource(),
            materials: world.get_resource(),
            prepared_materials: world.get_resource(),
            standard_materials: world
                .get_resource::<MaterialBindGroupAllocators>()
                .and_then(|allocators| allocators.get(&TypeId::of::<StandardMaterial>())),
            meshes: world.get_resource(),
            allocator: world.get_resource(),
            lods: world.get_resource(),
            cards: world.get_resource(),
            compact: if exact_seed { None } else { world.get_resource() },
        })
    }

    fn resolve(
        &self,
        item: &Shadow,
        source: OpaqueShadowSource,
        allow_shadow_lod: bool,
    ) -> Result<OpaqueShadowDraw, OpaqueShadowMismatch> {
        self.resolve_with_depth_pipeline(item, source, allow_shadow_lod, None, true)
    }

    fn resolve_with_depth_pipeline(
        &self,
        item: &Shadow,
        source: OpaqueShadowSource,
        allow_shadow_lod: bool,
        rigid_depth_prepass: Option<AssetId<Shader>>,
        require_exact_indices: bool,
    ) -> Result<OpaqueShadowDraw, OpaqueShadowMismatch> {
        use OpaqueShadowMismatch::*;
        let entity = item.main_entity();
        let mesh = source.mesh;
        let key = &item.batch_set_key;
        let reads_material = key.draw_function == self.stock.material;
        if (!reads_material && key.draw_function != self.stock.depth_only)
            || !matches!(item.extra_index(), PhaseItemExtraIndex::None)
            || item.batch_range().len() != 1
            || item.bin_key.asset_id != mesh.untyped()
            || self
                .instances
                .and_then(|instances| instances.mesh_asset_id(entity))
                != Some(mesh)
        {
            return Err(QueueItem);
        }
        let lods = self.lods;
        if !allow_shadow_lod
            && lods.is_some_and(|lods| {
                lods.prepared_view() == Some(self.view) && lods.effective_candidate(mesh) != mesh
            })
        {
            return Err(ShadowLod);
        }
        let pipelines = self.pipelines.ok_or(Pipeline)?;
        let pipeline = pipelines
            .get_render_pipeline(key.pipeline)
            .ok_or(Pipeline)?;
        let descriptor = pipelines.get_render_pipeline_descriptor(key.pipeline);
        if descriptor.primitive.cull_mode != Some(Face::Back)
            || descriptor.primitive.front_face != FrontFace::Ccw
            || descriptor.primitive.topology != PrimitiveTopology::TriangleList
            || !descriptor.depth_stencil.as_ref().is_some_and(|depth| {
                depth.bias.constant == 0 && depth.bias.slope_scale == 0. && depth.bias.clamp == 0.
            })
        {
            return Err(Pipeline);
        }
        if rigid_depth_prepass
            .is_some_and(|prepass| !stock_rigid_depth_pipeline(descriptor, prepass))
        {
            return Err(Pipeline);
        }
        if !self.preprocessing_ready {
            return Err(Preprocessing);
        }
        let models = self.models.ok_or(ModelRange)?;
        let StaticInstanceDraw::Ready(model, instances) = models.draw(item, Some(mesh)) else {
            return Err(ModelRange);
        };
        if instances.is_empty() || instances.len() != source.members as usize {
            return Err(ModelRange);
        }
        let material_instances = self.materials.ok_or(Material)?;
        let material = material_instances.mesh_material(entity).ok_or(Material)?;
        if material != source.material.untyped() {
            return Err(Material);
        }
        let prepared = self.prepared_materials.ok_or(Material)?;
        let material = prepared.get(material).ok_or(Material)?;
        // A masked group also needs the exact bound alpha view and sampler stamp.
        if !matches!(material.properties.alpha_mode, AlphaMode::Opaque)
            || key.material_bind_group_index != reads_material.then_some(material.binding.group.0)
        {
            return Err(Material);
        }
        let material_binding = if reads_material {
            Some(
                self.standard_materials
                    .and_then(|allocated| allocated.get(material.binding.group))
                    .and_then(|group| group.bind_group())
                    .ok_or(Material)?
                    .id(),
            )
        } else {
            None
        };
        let meshes = self.meshes.ok_or(MeshBuffers)?;
        let allocator = self.allocator.ok_or(MeshBuffers)?;
        let geometry = DrawShadowMesh::geometry_override(
            item,
            self.view,
            mesh,
            lods,
            self.cards,
            Some(models),
            material_instances,
            prepared,
            meshes,
            allocator,
            pipelines,
        )
        .or_else(|| ShadowDrawGeometry::get(mesh, meshes, allocator))
        .ok_or(MeshBuffers)?;
        if !allow_shadow_lod && geometry.id != mesh {
            return Err(ShadowLod);
        }
        if require_exact_indices && self.compact.is_some_and(|owner| owner.draws_generated_directional(
            self.view, &geometry, item, models, material, pipelines, lods,
        )) {
            return Err(ShadowLod);
        }
        let (render_mesh, vertex, index) = geometry.stock_indexed().ok_or(MeshBuffers)?;
        if render_mesh.has_morph_targets()
            || render_mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            || render_mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
        {
            return Err(MeshBuffers);
        }
        if rigid_depth_prepass.is_some()
            && !uses_cooked_positions(descriptor, &render_mesh.layout.0)
        {
            return Err(Pipeline);
        }
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = render_mesh.buffer_info
        else {
            return Err(MeshBuffers);
        };
        let end = index.range.start.checked_add(count).ok_or(MeshBuffers)?;
        if count == 0 || end > index.range.end {
            return Err(MeshBuffers);
        }
        Ok(OpaqueShadowDraw {
            entity,
            render_entity: item.entity(),
            mesh,
            effective_mesh: geometry.id,
            material: source.material,
            command: key.draw_function,
            cached_pipeline: key.pipeline,
            pipeline: pipeline.id(),
            material_binding,
            model_binding: model.id(),
            phase_range: item.batch_range().clone(),
            instances,
            vertex_buffer: vertex.buffer.id(),
            vertex_offset: u64::from(vertex.range.start)
                * render_mesh.layout.0.layout().array_stride,
            index_buffer: index.buffer.id(),
            index_format,
            indices: index.range.start..end,
        })
    }
}
