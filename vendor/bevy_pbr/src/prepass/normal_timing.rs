//! Frozen early-prepass receipt using the ordinary material specializations.

use crate::ScreenSpaceAmbientOcclusion;
use bevy_app::SubApp;
use bevy_camera::{MainPassResolutionOverride, Viewport};
use bevy_core_pipeline::{
    deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
    prepass::{
        background_motion_vectors::BackgroundMotionWithoutNormals, AlphaMask3dPrepass,
        BackgroundMotionVectorsBindGroup, BackgroundMotionVectorsPipelineId, EarlyPrepassKind,
        EarlyPrepassTimingHook, Opaque3dPrepass, OpaqueNoLightmap3dBatchSetKey,
        OpaqueNoLightmap3dBinKey, PreviousViewUniformOffset, ViewPrepassTextures,
    },
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_render::{
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    render_phase::{
        BinnedPhaseItem, CachedRenderPipelinePhaseItem, DrawCommandCensus, DrawError,
        DrawFunctionId, DrawFunctions, TrackedRenderPass, ViewBinnedRenderPhases,
    },
    render_resource::*,
    renderer::{RenderAdapter, RenderContext, RenderDevice},
    texture::{CachedTexture, ColorAttachment, TextureCache},
    view::{ExtractedView, NoIndirectDrawing, ViewDepthStencilTexture, ViewUniformOffset},
    Render, RenderSystems,
};
use std::{collections::BTreeMap, convert::Infallible};
use tracing::error;
use wgpu_types::Backend;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Alternate {
    stock_draw: DrawFunctionId,
    pipeline: CachedRenderPipelineId,
    draw: DrawFunctionId,
    depth_only: bool,
}

/// Opt-in map prepared by stock prepass material and custom draw owners.
#[doc(hidden)]
#[derive(Default, Resource)]
pub struct NormalPrepassTimingVariants(BTreeMap<CachedRenderPipelineId, Option<Alternate>>);

impl NormalPrepassTimingVariants {
    pub fn record(
        &mut self,
        stock: CachedRenderPipelineId,
        stock_draw: DrawFunctionId,
        pipeline: CachedRenderPipelineId,
        draw: DrawFunctionId,
        depth_only: bool,
    ) {
        let alternate = Some(Alternate {
            stock_draw,
            pipeline,
            draw,
            depth_only,
        });
        self.0
            .entry(stock)
            .and_modify(|entry| {
                if *entry != alternate {
                    *entry = None;
                }
            })
            .or_insert(alternate);
    }
}

/// Install only on a diagnostic render app, before normal material preparation.
#[doc(hidden)]
pub fn install_normal_prepass_timing(render_app: &mut SubApp) {
    render_app
        .init_resource::<NormalPrepassTimingVariants>()
        .insert_resource(EarlyPrepassTimingHook(record))
        .add_systems(
            Render,
            prepare_scratch.in_set(RenderSystems::PrepareBindGroups),
        );
}

#[derive(Component)]
struct Scratch {
    depth: CachedTexture,
    color: [Option<CachedTexture>; 5],
}

fn color_sources(textures: &ViewPrepassTextures) -> [Option<&ColorAttachment>; 5] {
    [
        textures.normal.as_ref(),
        textures.motion_vectors.as_ref(),
        textures.deferred.as_ref(),
        textures.deferred_lighting_pass_id.as_ref(),
        textures.placement_id.as_ref(),
    ]
}

fn prepare_scratch(
    mut commands: Commands,
    views: Query<
        (Entity, &ViewPrepassTextures, &ViewDepthStencilTexture),
        (With<ScreenSpaceAmbientOcclusion>, With<NoIndirectDrawing>),
    >,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    mut cache: ResMut<TextureCache>,
) {
    if adapter.get_info().backend != Backend::Vulkan {
        return;
    }
    let mut scratch = |texture: &Texture, label| {
        let mut usage = texture.usage();
        if usage.contains(TextureUsages::COPY_SRC) {
            usage |= TextureUsages::COPY_DST;
        }
        cache.get(
            &device,
            TextureDescriptor {
                label: Some(label),
                size: texture.size(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: texture.format(),
                view_formats: &[],
                usage,
            },
        )
    };
    for (entity, textures, depth) in &views {
        let depth = depth.texture();
        if depth.sample_count() != 1
            || depth.format() != TextureFormat::Depth32Float
            || textures.normal.is_none()
        {
            continue;
        }
        let source = color_sources(textures);
        let labels = [
            "normal witness normals",
            "normal witness motion",
            "normal witness gbuffer",
            "normal witness lighting id",
            "normal witness placement id",
        ];
        commands.entity(entity).insert(Scratch {
            depth: scratch(depth, "normal witness depth"),
            color: std::array::from_fn(|i| {
                source[i].map(|s| scratch(&s.texture.texture, labels[i]))
            }),
        });
    }
}

trait ReplayItem: CachedRenderPipelinePhaseItem
    + BinnedPhaseItem<BatchSetKey = OpaqueNoLightmap3dBatchSetKey, BinKey = OpaqueNoLightmap3dBinKey>
{
    fn keys(&self) -> (&Self::BatchSetKey, &Self::BinKey);
}

macro_rules! prepass_items {
    ($($item:ty),+) => { $(
        impl ReplayItem for $item {
            fn keys(&self) -> (&Self::BatchSetKey, &Self::BinKey) {
                (&self.batch_set_key, &self.bin_key)
            }
        }
    )+ };
}
prepass_items!(
    Opaque3dPrepass,
    AlphaMask3dPrepass,
    Opaque3dDeferred,
    AlphaMask3dDeferred
);

fn target(pipeline: &RenderPipelineDescriptor, slot: usize) -> Option<&ColorTargetState> {
    pipeline.fragment.as_ref()?.targets.get(slot)?.as_ref()
}

fn prepare_draws<P: ReplayItem>(
    world: &World,
    view: &ExtractedView,
    cache: &PipelineCache,
    variants: &NormalPrepassTimingVariants,
) -> Option<Vec<[P; 2]>> {
    let phase = world
        .get_resource::<ViewBinnedRenderPhases<P>>()?
        .get(&view.retained_view_entity)?;
    let mut draws = Vec::new();
    let mut off_bins = BTreeMap::new();
    let covered = phase
        .visit_prepared::<Infallible>(world, |item, _| {
            let stock = item.cached_pipeline();
            let Some(variant) = variants.0.get(&stock).copied().flatten() else {
                return Ok(false);
            };
            if variant.stock_draw != item.draw_function()
                || cache.get_render_pipeline(stock).is_none()
                || cache.get_render_pipeline(variant.pipeline).is_none()
            {
                return Ok(false);
            }
            let on = cache.get_render_pipeline_descriptor(stock);
            let off = cache.get_render_pipeline_descriptor(variant.pipeline);
            if on.primitive != off.primitive
                || on.depth_stencil != off.depth_stencil
                || on.multisample != off.multisample
                || target(on, 0).is_none()
                || target(off, 0).is_some()
                || (1..5).any(|slot| target(on, slot) != target(off, slot))
            {
                return Ok(false);
            }
            let (stock_key, bin) = item.keys();
            let mut off_key = stock_key.clone();
            off_key.pipeline = variant.pipeline;
            off_key.draw_function = variant.draw;
            if variant.depth_only {
                off_key.material_bind_group_index = None;
            }
            // Any merge of distinct stock bins would change the real preparation.
            // Until that case can be replayed faithfully, leave the cost open.
            let original = off_bins
                .entry((off_key.clone(), bin.clone()))
                .or_insert(stock_key.clone());
            if &*original != stock_key {
                return Ok(false);
            }
            let alternate = P::new(
                off_key,
                bin.clone(),
                (item.entity(), item.main_entity()),
                item.batch_range().clone(),
                item.extra_index(),
            );
            draws.push([item, alternate]);
            Ok(true)
        })
        .unwrap_or_else(|never| match never {});
    covered.then_some(draws)
}

fn draw_phase<'w, P: ReplayItem>(
    world: &'w World,
    pass: &mut TrackedRenderPass<'w>,
    view: Entity,
    draws: &[[P; 2]],
    arm: usize,
) -> Result<(), DrawError> {
    let mut functions = world.resource::<DrawFunctions<P>>().write();
    functions.prepare(world);
    for items in draws {
        let item = &items[arm];
        functions
            .get_mut(item.draw_function())
            .ok_or(DrawError::RenderCommandFailure(
                "normal witness draw missing",
            ))?
            .draw(world, pass, view, item)?;
    }
    Ok(())
}

struct Background<'a> {
    pipelines: [&'a RenderPipeline; 2],
    bind_group: &'a BindGroup,
    offsets: [u32; 2],
}

impl<'a> Background<'a> {
    fn for_stock(world: &'a World, cache: &'a PipelineCache, view: Entity) -> Option<Option<Self>> {
        let (Some(pipeline), Some(bind_group), Some(previous)) = (
            world.get::<BackgroundMotionVectorsPipelineId>(view),
            world.get::<BackgroundMotionVectorsBindGroup>(view),
            world.get::<PreviousViewUniformOffset>(view),
        ) else {
            return Some(None);
        };
        let Some(stock) = cache.get_render_pipeline(pipeline.0) else {
            return Some(None);
        };
        let alternate =
            cache.get_render_pipeline(world.get::<BackgroundMotionWithoutNormals>(view)?.0)?;
        let offset = world.get::<ViewUniformOffset>(view)?.offset;
        Some(Some(Self {
            pipelines: [stock, alternate],
            bind_group: &bind_group.0,
            offsets: [offset, previous.offset],
        }))
    }
}

fn record(
    world: &World,
    view: Entity,
    kind: EarlyPrepassKind,
    descriptor: &RenderPassDescriptor<'_>,
    ctx: &mut RenderContext<'_, '_>,
) {
    match kind {
        EarlyPrepassKind::Forward => {
            record_pair::<Opaque3dPrepass, AlphaMask3dPrepass>(world, view, descriptor, ctx, true)
        }
        EarlyPrepassKind::Deferred => record_pair::<Opaque3dDeferred, AlphaMask3dDeferred>(
            world, view, descriptor, ctx, false,
        ),
    }
}

fn copy_before_load<T: Copy>(
    load: LoadOp<T>,
    original: &Texture,
    scratch: &Texture,
    encoder: &mut CommandEncoder,
) {
    if matches!(load, LoadOp::Load) {
        encoder.copy_texture_to_texture(
            original.as_image_copy(),
            scratch.as_image_copy(),
            original.size(),
        );
    }
}

fn record_pair<P: ReplayItem, A: ReplayItem>(
    world: &World,
    entity: Entity,
    stock: &RenderPassDescriptor<'_>,
    ctx: &mut RenderContext<'_, '_>,
    forward: bool,
) {
    let (
        Some(scratch),
        Some(textures),
        Some(depth),
        Some(view),
        Some(camera),
        Some(frame),
        Some(diagnostics),
    ) = (
        world.get::<Scratch>(entity),
        world.get::<ViewPrepassTextures>(entity),
        world.get::<ViewDepthStencilTexture>(entity),
        world.get::<ExtractedView>(entity),
        world.get::<ExtractedCamera>(entity),
        world.get_resource::<FrameCount>(),
        ctx.diagnostic_recorder(),
    )
    else {
        return;
    };
    if !ctx
        .render_device()
        .features()
        .contains(WgpuFeatures::TIMESTAMP_QUERY_INSIDE_ENCODERS)
        || stock.color_attachments.len() > 5
        || stock
            .color_attachments
            .first()
            .and_then(Option::as_ref)
            .is_none()
    {
        return;
    }
    let Some(depth_desc) = stock.depth_stencil_attachment.as_ref() else {
        return;
    };
    let Some(depth_ops) = depth_desc.depth_ops.as_ref() else {
        return;
    };
    let can_seed =
        |texture: &Texture, loads: bool| !loads || texture.usage().contains(TextureUsages::COPY_SRC);
    if depth_desc.stencil_ops.is_some()
        || !can_seed(depth.texture(), depth_ops.load == LoadOp::Load)
    {
        return;
    }
    let sources = color_sources(textures);
    for (slot, attachment) in stock.color_attachments.iter().enumerate() {
        if let Some(attachment) = attachment
            && (attachment.resolve_target.is_some()
                || scratch.color[slot].is_none()
                || sources[slot].is_none_or(|source| {
                    !can_seed(&source.texture.texture, attachment.ops.load == LoadOp::Load)
                }))
        {
            return;
        }
    }
    let cache = world.resource::<PipelineCache>();
    let variants = world.resource::<NormalPrepassTimingVariants>();
    let (Some(opaque), Some(alpha)) = (
        prepare_draws::<P>(world, view, cache, variants),
        prepare_draws::<A>(world, view, cache, variants),
    ) else {
        return;
    };
    if opaque.is_empty() && alpha.is_empty() {
        return;
    }
    let background = if forward {
        let Some(background) = Background::for_stock(world, cache, entity) else {
            return;
        };
        background
    } else {
        None
    };
    let viewport = Viewport::from_viewport_and_override(
        camera.viewport.as_ref(),
        world.get::<MainPassResolutionOverride>(entity),
    );
    let order = if frame.0.is_multiple_of(2) {
        [0, 1, 1, 0]
    } else {
        [1, 0, 0, 1]
    };
    let stage = if forward { "forward" } else { "deferred" };
    let mut counts = [0; 2];
    let mut receipt: Option<DrawCommandCensus> = None;
    for arm in order {
        let encoder = ctx.command_encoder();
        copy_before_load(
            depth_ops.load,
            depth.texture(),
            &scratch.depth.texture,
            encoder,
        );
        let color: [Option<RenderPassColorAttachment<'_>>; 5] = std::array::from_fn(|slot| {
            let source = stock.color_attachments.get(slot)?.as_ref()?;
            if slot == 0 && arm == 1 {
                return None;
            }
            let scratch = scratch.color[slot].as_ref()?;
            copy_before_load(
                source.ops.load,
                &sources[slot]?.texture.texture,
                &scratch.texture,
                encoder,
            );
            Some(RenderPassColorAttachment {
                view: &scratch.default_view,
                resolve_target: None,
                depth_slice: source.depth_slice,
                ops: source.ops.clone(),
            })
        });
        let colors = if color.iter().all(Option::is_none) {
            &[][..]
        } else {
            &color[..stock.color_attachments.len()]
        };
        let mode = if arm == 0 { "enabled" } else { "compiled_off" };
        let span = diagnostics.time_span(
            encoder,
            format!("normal_replay_{stage}_{mode}_{}", counts[arm]),
        );
        counts[arm] += 1;
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("frozen normal prepass"),
            color_attachments: colors,
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &scratch.depth.default_view,
                depth_ops: Some(depth_ops.clone()),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some(viewport) = viewport.as_ref() {
            pass.set_camera_viewport(viewport);
        }
        pass.start_draw_census();
        let result = draw_phase(world, &mut pass, entity, &opaque, arm)
            .and_then(|()| draw_phase(world, &mut pass, entity, &alpha, arm));
        let geometry = pass
            .end_draw_census()
            .expect("normal witness started census");
        if let Some(background) = &background {
            pass.set_render_pipeline(background.pipelines[arm]);
            pass.set_bind_group(0, background.bind_group, &background.offsets);
            pass.draw(0..3, 0..1);
        }
        drop(pass);
        span.end(ctx.command_encoder());
        if receipt.is_none() && result.is_ok() && geometry.draws == 0 {
            return;
        }
        if result.is_err()
            || geometry.raw_accesses != 0
            || geometry.draws == 0
            || geometry.draws != geometry.direct_draws + geometry.indexed_indirect_draws
            || receipt.as_ref().is_some_and(|previous| {
                previous.draws != geometry.draws
                    || previous.direct_draws != geometry.direct_draws
                    || previous.replay_order != geometry.replay_order
            })
        {
            error!(
                stage,
                ?result,
                ?geometry,
                "frozen normal prepass draw sequence diverged"
            );
            return;
        }
        receipt = Some(geometry);
    }
}
