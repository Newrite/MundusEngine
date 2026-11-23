//! Opt-in timings of prepared lighting draws with frozen attachments.

use std::collections::{BTreeMap, BTreeSet};

use bevy_app::SubApp;
use bevy_camera::{MainPassResolutionOverride, Viewport};
use bevy_core_pipeline::{
    core_3d::{
        main_opaque_pass_3d, main_transparent_pass_3d, AlphaMask3d, Opaque3d, Transparent3d,
    },
    oit::OrderIndependentTransparencySettings,
    schedule::{Core3d, Core3dSystems},
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_light::VolumetricFog;
use bevy_render::{
    camera::{ExtractedCamera, TemporalJitter},
    diagnostic::RecordDiagnostics,
    render_phase::{
        BinnedRenderPhase, CachedRenderPipelinePhaseItem, DrawCommandCensus, DrawError, DrawReplay,
        SortedRenderPhase, TrackedRenderPass, ViewBinnedRenderPhases, ViewSortedRenderPhases,
    },
    render_resource::*,
    renderer::{RenderContext, RenderDevice, ViewQuery},
    view::{ExtractedView, NoIndirectDrawing, ViewDepthStencilTexture, ViewTarget},
};
use bevy_shader::ShaderDefVal;
use tracing::{error, info};

use crate::{
    atmosphere::AtmosphericSkyPass,
    deferred::deferred_lighting,
    main_transmissive_pass_3d,
    opaque_snapshot::OpaqueSnapshotPass,
    render::{InactiveContactOffsets, MeshPipelineViewLayoutKey, ShadingOffViewBinding},
    MeshViewBindGroup,
};

/// Opt-in timing controls for screen-space lighting.
#[derive(Clone, Copy, PartialEq, Eq, Resource)]
pub enum ScreenSpaceTimingProbe {
    /// Deferred lighting with the stock contact pipeline and zero-step control.
    DeferredContactTrace,
    /// Deferred and forward contact lighting, including the compiled-off arm.
    ContactShadows,
    /// Actual AO shading with and without the AO lookup, using the same prepass.
    AmbientOcclusion,
    /// AO plus the shading work enabled by the now-available normal buffer.
    AmbientOcclusionAndNormalConsumers,
}

/// Interleave both AO replay orders and both same-shader placebo controls at native DLAA.
#[derive(Resource)]
pub struct AoReplayControl;

impl ScreenSpaceTimingProbe {
    pub(crate) fn paired(self) -> bool {
        self != Self::DeferredContactTrace
    }

    pub(crate) fn ao(self) -> bool {
        matches!(
            self,
            Self::AmbientOcclusion | Self::AmbientOcclusionAndNormalConsumers
        )
    }

    pub(crate) fn disabled_bindings(self) -> (MeshPipelineViewLayoutKey, &'static [u32]) {
        match self {
            Self::AmbientOcclusion => (
                MeshPipelineViewLayoutKey::SCREEN_SPACE_AMBIENT_OCCLUSION,
                &[17],
            ),
            Self::AmbientOcclusionAndNormalConsumers => (
                MeshPipelineViewLayoutKey::SCREEN_SPACE_AMBIENT_OCCLUSION
                    | MeshPipelineViewLayoutKey::NORMAL_PREPASS,
                &[17, 21],
            ),
            _ => (MeshPipelineViewLayoutKey::CONTACT_SHADOWS, &[16]),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::AmbientOcclusion => "ao",
            Self::AmbientOcclusionAndNormalConsumers => "ao_inclusive",
            _ => "contact",
        }
    }
}

pub(crate) fn register(app: &mut SubApp) {
    app.add_systems(
        Core3d,
        (
            replay::<false>
                .after(deferred_lighting)
                .before(main_opaque_pass_3d),
            replay::<true>
                .after(main_opaque_pass_3d)
                .after(main_transmissive_pass_3d)
                .after(OpaqueSnapshotPass)
                .after(AtmosphericSkyPass)
                .before(main_transparent_pass_3d),
        )
            .run_if(enabled)
            .in_set(Core3dSystems::MainPass),
    );
}

fn enabled(probe: Option<Res<ScreenSpaceTimingProbe>>) -> bool {
    probe.as_deref().is_some_and(|probe| probe.paired())
}

type ReplayView = (
    &'static ExtractedCamera,
    &'static ExtractedView,
    &'static ViewTarget,
    &'static ViewDepthStencilTexture,
    Option<&'static MainPassResolutionOverride>,
    &'static MeshViewBindGroup,
    Option<&'static InactiveContactOffsets>,
    Option<&'static ShadingOffViewBinding>,
    Has<NoIndirectDrawing>,
    Has<OrderIndependentTransparencySettings>,
    Has<VolumetricFog>,
    Option<&'static TemporalJitter>,
);

enum Phase<'a> {
    Opaque(
        &'a BinnedRenderPhase<Opaque3d>,
        &'a BinnedRenderPhase<AlphaMask3d>,
    ),
    Transparent(&'a SortedRenderPhase<Transparent3d>),
}

impl Phase<'_> {
    fn pipelines(&self) -> BTreeSet<CachedRenderPipelineId> {
        match self {
            Self::Opaque(opaque, alpha) => opaque
                .multidrawable_meshes
                .keys()
                .map(|key| key.pipeline)
                .chain(opaque.batchable_meshes.keys().map(|(key, _)| key.pipeline))
                .chain(
                    opaque
                        .unbatchable_meshes
                        .keys()
                        .map(|(key, _)| key.pipeline),
                )
                .chain(opaque.non_mesh_items.keys().map(|(key, _)| key.pipeline))
                .chain(alpha.multidrawable_meshes.keys().map(|key| key.pipeline))
                .chain(alpha.batchable_meshes.keys().map(|(key, _)| key.pipeline))
                .chain(alpha.unbatchable_meshes.keys().map(|(key, _)| key.pipeline))
                .chain(alpha.non_mesh_items.keys().map(|(key, _)| key.pipeline))
                .collect(),
            Self::Transparent(phase) => phase
                .items
                .values()
                .map(|item| item.cached_pipeline())
                .collect(),
        }
    }

    fn draw<'w>(
        &self,
        pass: &mut TrackedRenderPass<'w>,
        world: &'w World,
        view: Entity,
    ) -> Result<(), DrawError> {
        match self {
            Self::Opaque(opaque, alpha) => {
                opaque.render(pass, world, view)?;
                alpha.render(pass, world, view)
            }
            Self::Transparent(phase) => phase.render(pass, world, view),
        }
    }
}

#[derive(Default)]
struct Preparation {
    variants: BTreeMap<(&'static str, CachedRenderPipelineId), CachedRenderPipelineId>,
    scratch_color: Option<Scratch>,
    scratch_depth: Option<Scratch>,
    logged_receipt: bool,
}

struct Scratch {
    texture: Texture,
    view: TextureView,
}

fn scratch<'a>(
    slot: &'a mut Option<Scratch>,
    device: &RenderDevice,
    source: &Texture,
    label: &'static str,
) -> &'a Scratch {
    if slot.as_ref().is_some_and(|existing| {
        existing.texture.size() != source.size() || existing.texture.format() != source.format()
    }) {
        *slot = None;
    }
    slot.get_or_insert_with(|| {
        let texture = device.create_texture(&TextureDescriptor {
            label: Some(label),
            size: source.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: source.format(),
            view_formats: &[],
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_DST,
        });
        let view = texture.create_view(&TextureViewDescriptor::default());
        Scratch { texture, view }
    })
}

pub(crate) fn off_variant(
    source: &RenderPipelineDescriptor,
    binding: &ShadingOffViewBinding,
) -> Option<RenderPipelineDescriptor> {
    if source.layout.first()?.entries != binding.on_layout.entries {
        return None;
    }
    let mut disabled = source.clone();
    disabled.layout[0] = binding.off_layout.clone();
    let removed: &[_] = match binding.probe {
        ScreenSpaceTimingProbe::AmbientOcclusion => &["SCREEN_SPACE_AMBIENT_OCCLUSION"],
        ScreenSpaceTimingProbe::AmbientOcclusionAndNormalConsumers => &[
            "SCREEN_SPACE_AMBIENT_OCCLUSION",
            "NORMAL_PREPASS",
            "LOAD_PREPASS_NORMALS",
        ],
        _ => &["CONTACT_SHADOWS", "MATERIAL_CONTACT_RECEIVER_PLANE"],
    };
    let strip = |defs: &mut Vec<ShaderDefVal>| {
        defs.retain(|def| !removed.iter().any(|name| *def == ShaderDefVal::from(*name)));
    };
    strip(&mut disabled.vertex.shader_defs);
    strip(&mut disabled.fragment.as_mut()?.shader_defs);
    disabled.label = Some(format!("{} probe compiled off", binding.probe.label()).into());
    Some(disabled)
}

pub(crate) fn reads_prepared_ao(fragment: &FragmentState) -> bool {
    fragment
        .shader_defs
        .contains(&ShaderDefVal::from("SCREEN_SPACE_AMBIENT_OCCLUSION"))
        && fragment
            .shader_defs
            .contains(&ShaderDefVal::from("DEPTH_PREPASS"))
}

pub(crate) const MODES: [&str; 3] = ["enabled", "steps_zero", "compiled_off"];
const TERRAIN_RECEIVER: u8 = 1;
const WATER_RECEIVER: u8 = 2;

pub(crate) struct ReplaySequence {
    pub(crate) label: &'static str,
    pub(crate) arms: &'static [usize],
    placebo_shader: Option<usize>,
}

impl ReplaySequence {
    pub(crate) fn shader_mode(&self, arm: usize) -> usize {
        self.placebo_shader.unwrap_or(arm)
    }
}

pub(crate) fn sequence(
    probe: ScreenSpaceTimingProbe,
    compiled_off: bool,
    frame: u32,
    control: bool,
) -> ReplaySequence {
    let mut even = frame.is_multiple_of(2);
    let (label, placebo_shader) = if control && probe == ScreenSpaceTimingProbe::AmbientOcclusion {
        // Native DLAA has eight jitter phases. Each phase gets all six
        // combinations, staggered so the same treatment needn't run eight times in a row.
        let slot = (frame / 8 + frame % 8) % 6;
        even = slot.is_multiple_of(2);
        match slot / 2 {
            0 => ("ao_paired", None),
            1 => ("ao_enabled_placebo", Some(0)),
            _ => ("ao_compiled_off_placebo", Some(2)),
        }
    } else {
        (probe.label(), None)
    };
    ReplaySequence {
        label,
        arms: order(probe, compiled_off, even),
        placebo_shader,
    }
}

fn order(probe: ScreenSpaceTimingProbe, compiled_off: bool, even: bool) -> &'static [usize] {
    if probe.ao() {
        return if even { &[0, 2, 2, 0] } else { &[2, 0, 0, 2] };
    }
    match (compiled_off, even) {
        (true, true) => &[0, 1, 2, 2, 1, 0],
        (true, false) => &[2, 1, 0, 0, 1, 2],
        (false, true) => &[0, 1, 1, 0],
        (false, false) => &[1, 0, 0, 1],
    }
}

fn same_draws(left: &DrawCommandCensus, right: &DrawCommandCensus) -> bool {
    left.draws == right.draws
        && left.pipeline_sets == right.pipeline_sets
        && left.direct_draws == right.direct_draws
        && left.indexed_indirect_draws == right.indexed_indirect_draws
        && left.replay_order == right.replay_order
        && left.replay_draws == right.replay_draws
        && left.replay_draw_tags == right.replay_draw_tags
}

fn replay<const TRANSPARENT: bool>(
    world: &World,
    view: ViewQuery<ReplayView>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    alpha: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    transparent: Res<ViewSortedRenderPhases<Transparent3d>>,
    pipeline_cache: Res<PipelineCache>,
    mut preparation: Local<Preparation>,
    frame: Res<FrameCount>,
    probe: Option<Res<ScreenSpaceTimingProbe>>,
    control: Option<Res<AoReplayControl>>,
    mut ctx: RenderContext,
) {
    let Some(probe) = probe.as_deref().copied().filter(|probe| probe.paired()) else {
        return;
    };
    let ao = probe.ao();
    let label = probe.label();
    let view_entity = view.entity();
    let (
        camera,
        view,
        target,
        depth,
        override_resolution,
        active,
        inactive,
        off,
        direct,
        oit,
        fog,
        jitter,
    ) = view.into_inner();
    let control = control.is_some() && probe == ScreenSpaceTimingProbe::AmbientOcclusion;
    let jitter_receipt = if control {
        let Some(jitter) = jitter else {
            return;
        };
        format!(
            "_j{:08x}{:08x}",
            jitter.offset.x.to_bits(),
            jitter.offset.y.to_bits()
        )
    } else {
        String::new()
    };
    let kind = if TRANSPARENT { "transparent" } else { "opaque" };
    let Some(diagnostics) = ctx.diagnostic_recorder() else {
        return;
    };
    let color = target.main_texture();
    let depth = depth.texture();
    if (!ao && inactive.is_none())
        || !direct
        || oit
        || fog
        || color.sample_count() != 1
        || color.format() != target.main_texture_format()
        || depth.sample_count() != 1
        || depth.format() != TextureFormat::Depth32Float
        || !color.usage().contains(TextureUsages::COPY_SRC)
        || !depth.usage().contains(TextureUsages::COPY_SRC)
        || !ctx.render_device().features().contains(
            WgpuFeatures::TIMESTAMP_QUERY_INSIDE_ENCODERS
                | WgpuFeatures::TIMESTAMP_QUERY_INSIDE_PASSES,
        )
    {
        return;
    }
    let retained = &view.retained_view_entity;
    let phase = if TRANSPARENT {
        let Some(phase) = transparent.get(retained) else {
            return;
        };
        Phase::Transparent(phase)
    } else {
        let (Some(opaque), Some(alpha)) = (opaque.get(retained), alpha.get(retained)) else {
            return;
        };
        Phase::Opaque(opaque, alpha)
    };
    let ids = phase.pipelines();
    if ids.is_empty() {
        return;
    }
    let expected = ids.len();
    let mut variants = Vec::with_capacity(expected);
    let mut pipeline_tags = Vec::with_capacity(expected);
    let mut requested = 0;
    let off = off.filter(|binding| binding.probe == probe);
    let mut off_compatible = off.is_some();
    for id in ids {
        if pipeline_cache.get_render_pipeline(id).is_none() {
            return;
        }
        let original = pipeline_cache.get_render_pipeline_descriptor(id);
        let mut tags = 0;
        if let Some(fragment) = &original.fragment {
            let contains = |def| fragment.shader_defs.contains(&ShaderDefVal::from(def));
            let traces = if ao {
                reads_prepared_ao(fragment)
            } else {
                contains("CONTACT_SHADOWS") && contains("DEPTH_PREPASS")
            };
            let terrain = if ao {
                contains("MATERIAL_HANDLES_SSAO")
            } else {
                contains("MATERIAL_CONTACT_RECEIVER_PLANE")
            };
            requested += usize::from(traces);
            if traces && terrain {
                tags |= TERRAIN_RECEIVER;
            }
            if (ao || traces) && contains("AUTHORED_WATER_SURFACE") {
                tags |= WATER_RECEIVER;
            }
        }
        pipeline_tags.push((id, tags));
        if let Some(binding) = off.filter(|_| off_compatible) {
            let cache_key = (label, id);
            let id_off = if let Some(id_off) = preparation.variants.get(&cache_key) {
                *id_off
            } else {
                let Some(variant) = off_variant(original, binding) else {
                    off_compatible = false;
                    continue;
                };
                let id_off = pipeline_cache.queue_render_pipeline(variant);
                preparation.variants.insert(cache_key, id_off);
                id_off
            };
            if let Some(pipeline) = pipeline_cache.get_render_pipeline(id_off) {
                variants.push((id, pipeline));
            }
        }
    }
    // All phase pipelines must have a ready disabled variant before emitting receipts.
    if (ao && !off_compatible)
        || (off_compatible && variants.len() != expected)
        || (!(ao && TRANSPARENT) && requested == 0)
    {
        return;
    }

    let Preparation {
        scratch_color,
        scratch_depth,
        logged_receipt,
        ..
    } = &mut *preparation;
    let scratch_color = scratch(
        scratch_color,
        ctx.render_device(),
        color,
        "lighting replay color",
    );
    let scratch_depth = scratch(
        scratch_depth,
        ctx.render_device(),
        depth,
        "lighting replay depth",
    );
    let compiled_off = off.filter(|_| off_compatible);
    let sequence = sequence(probe, compiled_off.is_some(), frame.0, control);
    let timing_label = sequence.label;
    let mut numbers = [0; 3];
    let expected_receiver = if TRANSPARENT {
        WATER_RECEIVER
    } else {
        TERRAIN_RECEIVER
    };
    let mut receipt: Option<DrawCommandCensus> = None;
    for (arm, &mode) in sequence.arms.iter().enumerate() {
        let shader_mode = sequence.shader_mode(mode);
        let encoder = ctx.command_encoder();
        // Anchor the coverage receipt in work already needed by the final arm.
        // Adjacent empty timestamp queries can report the same GPU tick.
        let seed_receipt = (arm == sequence.arms.len() - 1).then(|| {
            let previous = receipt.as_ref().expect("earlier arm completed");
            let coverage = if previous.replay_draw_tags & expected_receiver != 0 {
                "receiver"
            } else {
                "no_receiver"
            };
            diagnostics.time_span(
                encoder,
                format!("{timing_label}_replay_{kind}_seed_{coverage}{jitter_receipt}"),
            )
        });
        encoder.copy_texture_to_texture(
            color.as_image_copy(),
            scratch_color.texture.as_image_copy(),
            color.size(),
        );
        encoder.copy_texture_to_texture(
            depth.as_image_copy(),
            scratch_depth.texture.as_image_copy(),
            depth.size(),
        );
        if let Some(seed_receipt) = seed_receipt {
            seed_receipt.end(encoder);
        }
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("frozen lighting replay"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &scratch_color.view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &scratch_depth.view,
                depth_ops: Some(Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let span = diagnostics.pass_span(
            &mut pass,
            format!(
                "{timing_label}_replay_{kind}_{}_{}",
                MODES[mode], numbers[mode]
            ),
        );
        numbers[mode] += 1;
        if let Some(viewport) =
            Viewport::from_viewport_and_override(camera.viewport.as_ref(), override_resolution)
        {
            pass.set_camera_viewport(&viewport);
        }
        let (view_group, view_offsets, pipelines) = match shader_mode {
            0 => (&active.main, active.main_offsets.as_slice(), &[][..]),
            1 => {
                let inactive = inactive.expect("zero-step arm requires contact uniforms");
                (&active.main, inactive.0.as_slice(), &[][..])
            }
            _ => {
                let off =
                    compiled_off.expect("compiled-off arm requires its prepared view binding");
                (&off.group, off.offsets.as_slice(), variants.as_slice())
            }
        };
        pass.set_draw_replay(DrawReplay {
            original_view_group: active.main.id(),
            view_group,
            view_offsets,
            pipelines,
            pipeline_tags: &pipeline_tags,
        });
        pass.start_draw_census();
        let result = phase.draw(&mut pass, world, view_entity);
        let census = pass
            .end_draw_census()
            .expect("lighting replay census begun");
        span.end(&mut pass);
        // Prepared phase items can precede successful GPU draw preparation.
        if receipt.is_none() && result.is_ok() && census.draws == 0 {
            return;
        }
        if result.is_err()
            || census.draws == 0
            || census.replay_draws != census.draws
            || census.draws != census.direct_draws + census.indexed_indirect_draws
            || census.raw_accesses != 0
            || (shader_mode != 0 && census.replay_view_binds == 0)
            || (shader_mode == 2 && census.replay_pipeline_sets != census.pipeline_sets)
            || receipt
                .as_ref()
                .is_some_and(|previous| !same_draws(previous, &census))
        {
            error!(
                ?result,
                ?census,
                kind,
                "frozen {label} replay draw sequence diverged"
            );
            return;
        }
        receipt = Some(census);
    }
    if !*logged_receipt
        && receipt
            .as_ref()
            .is_some_and(|result| result.replay_draw_tags & expected_receiver != 0)
    {
        info!(
            kind,
            requested,
            compiled_off = compiled_off.is_some(),
            ?receipt,
            "frozen {label} replay draw receipt"
        );
        *logged_receipt = true;
    }
}
