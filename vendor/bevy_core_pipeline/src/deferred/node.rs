use bevy_camera::{MainPassResolutionOverride, Viewport};
use bevy_ecs::prelude::*;
use bevy_render::occlusion_culling::OcclusionCulling;

use bevy_log::error;
#[cfg(feature = "trace")]
use bevy_log::info_span;
use bevy_render::view::{ExtractedView, NoIndirectDrawing};
use bevy_render::{
    camera::ExtractedCamera,
    diagnostic::{RecordDiagnostics, WritePipelineStatistics},
    render_phase::ViewBinnedRenderPhases,
    render_resource::{LoadOp, RenderPassDescriptor, StoreOp},
    renderer::{RenderContext, ViewQuery},
    view::ViewDepthStencilTexture,
};

use crate::prepass::{EarlyPrepassKind, EarlyPrepassTimingHook, ViewPrepassTextures};

use super::{AlphaMask3dDeferred, EarlyDeferredDraw, EarlyDeferredMaskProbe, Opaque3dDeferred};

/// Type alias for the deferred prepass view query.
type DeferredPrepassViewQueryData = (
    &'static ExtractedCamera,
    &'static ExtractedView,
    &'static ViewDepthStencilTexture,
    &'static ViewPrepassTextures,
    Option<&'static MainPassResolutionOverride>,
    Has<OcclusionCulling>,
    Has<NoIndirectDrawing>,
);

pub(crate) fn early_deferred_prepass(
    world: &World,
    view: ViewQuery<DeferredPrepassViewQueryData>,
    opaque_deferred_phases: Res<ViewBinnedRenderPhases<Opaque3dDeferred>>,
    alpha_mask_deferred_phases: Res<ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    mut ctx: RenderContext,
) {
    let view_entity = view.entity();
    let (
        camera,
        extracted_view,
        view_depth_texture,
        view_prepass_textures,
        resolution_override,
        _,
        _,
    ) = view.into_inner();

    run_deferred_prepass_system(
        world,
        view_entity,
        camera,
        extracted_view,
        view_depth_texture,
        view_prepass_textures,
        resolution_override,
        false,
        &opaque_deferred_phases,
        &alpha_mask_deferred_phases,
        &mut ctx,
        "early deferred prepass",
    );
}

pub fn late_deferred_prepass(
    world: &World,
    view: ViewQuery<DeferredPrepassViewQueryData>,
    opaque_deferred_phases: Res<ViewBinnedRenderPhases<Opaque3dDeferred>>,
    alpha_mask_deferred_phases: Res<ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    mut ctx: RenderContext,
) {
    let view_entity = view.entity();
    let (
        camera,
        extracted_view,
        view_depth_texture,
        view_prepass_textures,
        resolution_override,
        occlusion_culling,
        no_indirect_drawing,
    ) = view.into_inner();

    if !occlusion_culling || no_indirect_drawing {
        return;
    }

    run_deferred_prepass_system(
        world,
        view_entity,
        camera,
        extracted_view,
        view_depth_texture,
        view_prepass_textures,
        resolution_override,
        true,
        &opaque_deferred_phases,
        &alpha_mask_deferred_phases,
        &mut ctx,
        "late deferred prepass",
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "render system with many view components"
)]
fn run_deferred_prepass_system(
    world: &World,
    view_entity: Entity,
    camera: &ExtractedCamera,
    extracted_view: &ExtractedView,
    view_depth_texture: &ViewDepthStencilTexture,
    view_prepass_textures: &ViewPrepassTextures,
    resolution_override: Option<&MainPassResolutionOverride>,
    is_late: bool,
    opaque_deferred_phases: &ViewBinnedRenderPhases<Opaque3dDeferred>,
    alpha_mask_deferred_phases: &ViewBinnedRenderPhases<AlphaMask3dDeferred>,
    ctx: &mut RenderContext,
    label: &'static str,
) {
    let (Some(opaque_deferred_phase), Some(alpha_mask_deferred_phase)) = (
        opaque_deferred_phases.get(&extracted_view.retained_view_entity),
        alpha_mask_deferred_phases.get(&extracted_view.retained_view_entity),
    ) else {
        return;
    };

    #[cfg(feature = "trace")]
    let _deferred_span = info_span!("deferred_prepass").entered();

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();

    let mut color_attachments = vec![];
    color_attachments.push(
        view_prepass_textures
            .normal
            .as_ref()
            .map(|normals_texture| normals_texture.get_attachment()),
    );
    color_attachments.push(
        view_prepass_textures
            .motion_vectors
            .as_ref()
            .map(|motion_vectors_texture| motion_vectors_texture.get_attachment()),
    );

    // If we clear the deferred texture with LoadOp::Clear(Default::default()) we get these errors:
    // Chrome: GL_INVALID_OPERATION: No defined conversion between clear value and attachment format.
    // Firefox: WebGL warning: clearBufferu?[fi]v: This attachment is of type FLOAT, but this function is of type UINT.
    // Appears to be unsupported: https://registry.khronos.org/webgl/specs/latest/2.0/#3.7.9
    // For webgl2 we fallback to manually clearing
    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
    if !is_late {
        if let Some(deferred_texture) = &view_prepass_textures.deferred {
            ctx.command_encoder().clear_texture(
                &deferred_texture.texture.texture,
                &bevy_render::render_resource::ImageSubresourceRange::default(),
            );
        }
    }

    color_attachments.push(
        view_prepass_textures
            .deferred
            .as_ref()
            .map(|deferred_texture| {
                if is_late {
                    deferred_texture.get_attachment()
                } else {
                    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
                    {
                        bevy_render::render_resource::RenderPassColorAttachment {
                            view: &deferred_texture.texture.default_view,
                            resolve_target: None,
                            ops: bevy_render::render_resource::Operations {
                                load: bevy_render::render_resource::LoadOp::Load,
                                store: StoreOp::Store,
                            },
                            depth_slice: None,
                        }
                    }
                    #[cfg(any(
                        not(feature = "webgl"),
                        not(target_arch = "wasm32"),
                        feature = "webgpu"
                    ))]
                    deferred_texture.get_attachment()
                }
            }),
    );

    color_attachments.push(
        view_prepass_textures
            .deferred_lighting_pass_id
            .as_ref()
            .map(|deferred_lighting_pass_id| deferred_lighting_pass_id.get_attachment()),
    );
    if let Some(placement_id) = &view_prepass_textures.placement_id {
        color_attachments.push(Some(placement_id.get_attachment()));
    }

    // If all color attachments are none: clear the color attachment list so that no fragment shader is required
    if color_attachments.iter().all(Option::is_none) {
        color_attachments.clear();
    }

    let probe = (!is_late)
        .then(|| world.get_resource::<EarlyDeferredMaskProbe>())
        .flatten()
        .and_then(|probe| Some((probe, (probe.begin)(world, view_entity, extracted_view)?)));
    let coverage = probe.map(|_| {
        let cleared = color_attachments
            .get(2)
            .and_then(Option::as_ref)
            .is_some_and(|a| {
                matches!(a.ops.load, LoadOp::Clear(color) if color.a == 0.0 || color.a == 1.0)
                    && a.ops.store == StoreOp::Store
                    && a.resolve_target.is_none()
            });
        if !cleared {
            Err("gbuffer_not_cleared_and_stored")
        } else if resolution_override.is_some_and(|size| {
            size.0.to_array()
                != [
                    view_prepass_textures.size.width,
                    view_prepass_textures.size.height,
                ]
        }) {
            Err("viewport_resolution_override")
        } else {
            Ok(())
        }
    });

    let depth_stencil_attachment = Some(view_depth_texture.get_attachment(StoreOp::Store));

    let descriptor = RenderPassDescriptor {
        label: Some(label),
        color_attachments: &color_attachments,
        depth_stencil_attachment,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    };
    if !is_late && let Some(hook) = world.get_resource::<EarlyPrepassTimingHook>() {
        (hook.0)(
            world,
            view_entity,
            EarlyPrepassKind::Deferred,
            &descriptor,
            ctx,
        );
    }
    let direct_draw = (!is_late)
        .then(|| world.get_resource::<EarlyDeferredDraw>())
        .flatten();
    if let Some(draw) = direct_draw {
        (draw.prepare)(world, view_entity, ctx);
    }
    let mut render_pass = ctx.begin_tracked_render_pass(descriptor);
    let census = bevy_log::tracing::enabled!(target: "bevy_core_pipeline::gbuffer_work", bevy_log::tracing::Level::DEBUG);
    if census {
        render_pass.start_draw_census();
    }
    #[cfg(feature = "render-debug")]
    let geometry = world.get_resource::<bevy_render::render_phase::SubmittedGeometry>();
    #[cfg(feature = "render-debug")]
    if let Some(geometry) = geometry {
        geometry.start_camera(&mut render_pass, view_entity, extracted_view.retained_view_entity, label);
    }
    let record_started = census.then(bevy_platform::time::Instant::now);
    // Statistics queries cannot nest. The proof run is separate from pass timing.
    let mut pass_span = probe
        .is_none()
        .then(|| diagnostics.pass_span(&mut render_pass, label));

    if let Some(viewport) =
        Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution_override)
    {
        render_pass.set_camera_viewport(&viewport);
    }

    let mut opaque_succeeded = true;
    if !opaque_deferred_phase.is_empty() || direct_draw.is_some() {
        #[cfg(feature = "trace")]
        let _opaque_prepass_span = info_span!("opaque_deferred_prepass").entered();
        let result = direct_draw
            .and_then(|draw| {
                (draw.opaque)(world, view_entity, opaque_deferred_phase, &mut render_pass)
            })
            .unwrap_or_else(|| opaque_deferred_phase.render(&mut render_pass, world, view_entity));
        if let Err(err) = result {
            opaque_succeeded = false;
            error!("Error encountered while rendering the opaque deferred phase {err:?}");
        }
    }

    if let Some((_, query)) = probe {
        render_pass.begin_pipeline_statistics_query(query, 0);
    }
    let mut mask_succeeded = true;
    if !alpha_mask_deferred_phase.is_empty() || direct_draw.is_some() {
        #[cfg(feature = "trace")]
        let _alpha_mask_deferred_span = info_span!("alpha_mask_deferred_prepass").entered();
        let result = direct_draw
            .and_then(|draw| {
                (draw.alpha_mask)(
                    world,
                    view_entity,
                    alpha_mask_deferred_phase,
                    &mut render_pass,
                )
            })
            .unwrap_or_else(|| {
                alpha_mask_deferred_phase.render(&mut render_pass, world, view_entity)
            });
        if let Err(err) = result {
            mask_succeeded = false;
            error!("Error encountered while rendering the alpha mask deferred phase {err:?}");
        }
    }

    if probe.is_some() {
        render_pass.end_pipeline_statistics_query();
    }
    if let Some(span) = pass_span.take() {
        span.end(&mut render_pass);
    }
    drop(pass_span);
    #[cfg(feature = "render-debug")]
    if let Some(geometry) = geometry {
        geometry.finish_pass(&mut render_pass);
    }
    if census && let Some(counts) = render_pass.end_draw_census() {
        let record_us = record_started.expect("census record timer").elapsed().as_micros() as u64;
        let frame = world
            .get_resource::<bevy_diagnostic::FrameCount>()
            .map(|frame| frame.0);
        bevy_log::debug!(target: "bevy_core_pipeline::gbuffer_work", ?frame, ?view_entity, is_late,
            record_us, draws = counts.draws, pipelines = counts.pipeline_sets, raw = counts.raw_accesses,
            index_references = counts.direct_index_references,
            bind_groups = ?counts.bind_group_sets, vertices = counts.vertex_buffer_sets,
            indices = counts.index_buffer_sets,
            opaque_bins = opaque_deferred_phase.unbatchable_meshes.len(),
            masked_bins = alpha_mask_deferred_phase.unbatchable_meshes.len(), "G-buffer commands");
    }
    drop(render_pass);

    // After rendering to the view depth texture, copy it to the prepass depth texture
    if let Some(prepass_depth_texture) = &view_prepass_textures.depth {
        ctx.command_encoder().copy_texture_to_texture(
            view_depth_texture.texture().as_image_copy(),
            prepass_depth_texture.texture.texture.as_image_copy(),
            view_prepass_textures.size,
        );
    }
    if let Some((probe, _)) = probe {
        (probe.finish)(
            world,
            view_entity,
            extracted_view,
            view_prepass_textures,
            mask_succeeded,
            if opaque_succeeded {
                coverage.expect("mask probe coverage receipt")
            } else {
                Err("partial_opaque_deferred_phase")
            },
            ctx,
        );
    }
}
