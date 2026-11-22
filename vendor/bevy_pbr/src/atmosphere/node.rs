use bevy_camera::{MainPassResolutionOverride, Viewport};
use bevy_ecs::system::{Res, ResMut};
use bevy_math::Vec3Swizzles;
use bevy_render::{
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    extract_component::DynamicUniformIndex,
    render_resource::{ComputePassDescriptor, PipelineCache, RenderPassDescriptor},
    renderer::{RenderContext, ViewQuery},
    view::{ViewTarget, ViewUniformOffset},
};

use crate::{resources::GpuAtmosphere, ViewLightsUniformOffset};

use super::{
    resources::{
        AtmosphereBindGroups, AtmosphereLutPipelines, AtmosphereTransformsOffset,
        RenderSkyPipelineId,
    },
    GpuAtmosphereSettings,
};

pub fn atmosphere_luts(
    view: ViewQuery<(
        &GpuAtmosphereSettings,
        &GpuAtmosphere,
        &bevy_render::view::ExtractedView,
        &AtmosphereBindGroups,
        &DynamicUniformIndex<GpuAtmosphere>,
        &DynamicUniformIndex<GpuAtmosphereSettings>,
        &AtmosphereTransformsOffset,
        &ViewUniformOffset,
        &ViewLightsUniformOffset,
    )>,
    mut reuse: Option<ResMut<super::AtmosphereEnvironmentReuse>>,
    mut lut_reuse: Option<ResMut<super::AtmosphereLutReuse>>,
    ray_uniforms: Option<Res<bevy_render::view::PreparedViewRays>>,
    mut counts: Option<ResMut<super::AtmosphereLutCounts>>,
    pipelines: Res<AtmosphereLutPipelines>,
    pipeline_cache: Res<PipelineCache>,
    mut ctx: RenderContext,
) {
    let entity = view.entity();
    if let Some(counts) = counts.as_deref_mut() {
        counts.views += 1;
    }
    let (
        settings,
        atmosphere,
        extracted_view,
        bind_groups,
        atmosphere_uniforms_offset,
        settings_uniforms_offset,
        atmosphere_transforms_offset,
        view_uniforms_offset,
        lights_uniforms_offset,
    ) = view.into_inner();

    let (
        Some(transmittance_lut_pipeline),
        Some(multiscattering_lut_pipeline),
        Some(sky_view_lut_pipeline),
        Some(aerial_view_lut_pipeline),
    ) = (
        pipeline_cache.get_compute_pipeline(pipelines.transmittance_lut),
        pipeline_cache.get_compute_pipeline(pipelines.multiscattering_lut),
        pipeline_cache.get_compute_pipeline(pipelines.sky_view_lut),
        pipeline_cache.get_compute_pipeline(pipelines.aerial_view_lut),
    )
    else {
        return;
    };

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();

    let stages = [
        transmittance_lut_pipeline,
        multiscattering_lut_pipeline,
        sky_view_lut_pipeline,
        aerial_view_lut_pipeline,
    ];
    let dirty = lut_reuse.as_deref_mut().map_or([true; 4], |cache| {
        let inputs = bind_groups
            .lut_inputs
            .filter(|(epoch, _)| *epoch == cache.epoch)
            .map(|(_, bound)| {
                let rays = ray_uniforms
                    .as_ref()
                    .and_then(|r| r.get(entity, view_uniforms_offset.offset));
                let lights = rays.and_then(|_| {
                    lights_uniforms_offset
                        .sky_lights
                        .as_ref()
                        .filter(|(epoch, _)| *epoch == cache.epoch)
                        .map(|(_, lights)| lights.clone())
                });
                super::lut_reuse::Inputs {
                    bound,
                    pipes: stages.map(|p| p.id()),
                    size: [
                        settings.transmittance_lut_size.extend(1).to_array(),
                        settings.multiscattering_lut_size.extend(1).to_array(),
                        settings.sky_view_lut_size.extend(1).to_array(),
                        settings.aerial_view_lut_size.to_array(),
                    ],
                    samples: [
                        settings.transmittance_lut_samples,
                        settings.multiscattering_lut_samples,
                        settings.sky_view_lut_samples,
                        settings.aerial_view_lut_samples,
                    ],
                    radii: [
                        atmosphere.inner_radius.to_bits(),
                        atmosphere.outer_radius.to_bits(),
                    ],
                    ground: atmosphere.ground_albedo.to_array().map(f32::to_bits),
                    world_to_atmosphere: atmosphere
                        .world_to_atmosphere
                        .to_cols_array()
                        .map(f32::to_bits),
                    eye: extracted_view
                        .world_from_view
                        .translation()
                        .to_array()
                        .map(f32::to_bits),
                    lights,
                    rays: rays.map(|rays| {
                        [
                            rays.world_from_view,
                            atmosphere_transforms_offset
                                .stable_aerial_view_from_clip
                                .unwrap_or(rays.view_from_clip),
                        ]
                        .map(|m| m.to_cols_array().map(f32::to_bits))
                    }),
                    stable_aerial_rays: atmosphere_transforms_offset
                        .stable_aerial_view_from_clip
                        .is_some(),
                    aerial_distance: settings.aerial_view_lut_max_distance.to_bits(),
                }
            });
        cache.plan(entity, inputs)
    });

    if let Some(counts) = counts.as_deref_mut() {
        counts.ready += 1;
        for (total, dispatch) in counts.dispatched.iter_mut().zip(dirty) {
            *total += u32::from(dispatch);
        }
    }
    if dirty.into_iter().any(|d| d) {
        let encoder = ctx.command_encoder();
        // In raw capture the outer encoder span still measures the whole pass.
        // Consecutive stage spans avoid nested pipeline-statistics queries.
        let detailed = counts.is_some();
        let outer = detailed.then(|| diagnostics.time_span(encoder, "atmosphere_luts"));
        {
            let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
                label: Some("atmosphere_luts"),
                timestamp_writes: None,
            });
            let ordinary = (!detailed).then(|| diagnostics.pass_span(&mut pass, "atmosphere_luts"));
            let atmosphere_offset = atmosphere_uniforms_offset.index();
            let settings_offset = settings_uniforms_offset.index();
            let view_offset = view_uniforms_offset.offset;
            let lights_offset = lights_uniforms_offset.offset;
            let static_offsets = [atmosphere_offset, settings_offset];
            let sky_offsets = [
                atmosphere_offset,
                settings_offset,
                atmosphere_transforms_offset.index(),
                view_offset,
                lights_offset,
            ];
            let blocks = |size: bevy_math::UVec2| {
                bevy_math::UVec2::new(size.x.div_ceil(16), size.y.div_ceil(16))
            };
            let passes = [
                (
                    &bind_groups.transmittance_lut,
                    &static_offsets[..],
                    blocks(settings.transmittance_lut_size),
                ),
                (
                    &bind_groups.multiscattering_lut,
                    &static_offsets[..],
                    settings.multiscattering_lut_size,
                ),
                (
                    &bind_groups.sky_view_lut,
                    &sky_offsets[..],
                    blocks(settings.sky_view_lut_size),
                ),
                (
                    &bind_groups.aerial_view_lut,
                    &sky_offsets[..],
                    blocks(settings.aerial_view_lut_size.xy()),
                ),
            ];
            for (i, (group, offsets, groups)) in passes.into_iter().enumerate() {
                if !dirty[i] {
                    continue;
                }
                let stage = detailed.then(|| {
                    diagnostics.pass_span_with_pending_owner(
                        &mut pass,
                        super::AtmosphereLutCounts::STAGES[i],
                        Some(super::AtmosphereLutCounts::OWNER),
                    )
                });
                pass.set_pipeline(stages[i]);
                pass.set_bind_group(0, group, offsets);
                pass.dispatch_workgroups(groups.x, groups.y, 1);
                if let Some(stage) = stage {
                    stage.end(&mut pass);
                }
            }
            if let Some(ordinary) = ordinary {
                ordinary.end(&mut pass);
            }
        }
        if let Some(outer) = outer {
            outer.end(encoder);
        }
    }
    if let Some(cache) = reuse.as_deref_mut()
        && let Some((bound_epoch, bindings)) = &bind_groups.sky_inputs
        && let Some((light_epoch, lights)) = &lights_uniforms_offset.sky_lights
        && *bound_epoch == cache.epoch
        && *light_epoch == cache.epoch
    {
        // Serialize the same values as the dynamic uniform writer. The transform basis
        // is a deterministic function of world_to_atmosphere and this world position.
        let mut uniforms = bevy_render::render_resource::encase::StorageBuffer::new(Vec::new());
        if uniforms
            .write(&super::resources::AtmosphereData {
                atmosphere: atmosphere.clone(),
                settings: settings.clone(),
            })
            .is_ok()
        {
            cache.lut = Some((
                entity,
                super::reuse::SkyInputs {
                    uniforms: uniforms.into_inner(),
                    world_position: extracted_view
                        .world_from_view
                        .translation()
                        .to_array()
                        .map(f32::to_bits),
                    lights: lights.clone(),
                    resources: bindings.clone(),
                    pipelines: [
                        transmittance_lut_pipeline.id(),
                        multiscattering_lut_pipeline.id(),
                        sky_view_lut_pipeline.id(),
                    ],
                },
            ));
        }
    }
}

pub fn render_sky(
    view: ViewQuery<(
        &ExtractedCamera,
        &AtmosphereBindGroups,
        &ViewTarget,
        &DynamicUniformIndex<GpuAtmosphere>,
        &DynamicUniformIndex<GpuAtmosphereSettings>,
        &AtmosphereTransformsOffset,
        &ViewUniformOffset,
        &ViewLightsUniformOffset,
        &RenderSkyPipelineId,
        Option<&MainPassResolutionOverride>,
    )>,
    pipeline_cache: Res<PipelineCache>,
    mut ctx: RenderContext,
) {
    let (
        camera,
        atmosphere_bind_groups,
        view_target,
        atmosphere_uniforms_offset,
        settings_uniforms_offset,
        atmosphere_transforms_offset,
        view_uniforms_offset,
        lights_uniforms_offset,
        render_sky_pipeline_id,
        resolution_override,
    ) = view.into_inner();

    let Some(render_sky_pipeline) = pipeline_cache.get_render_pipeline(render_sky_pipeline_id.0)
    else {
        return;
    }; //TODO: warning

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();

    let command_encoder = ctx.command_encoder();

    let mut render_sky_pass = command_encoder.begin_render_pass(&RenderPassDescriptor {
        label: Some("render_sky"),
        color_attachments: &[Some(view_target.get_color_attachment())],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let pass_span = diagnostics.pass_span(&mut render_sky_pass, "render_sky");

    if let Some(viewport) =
        Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution_override)
    {
        render_sky_pass.set_viewport(
            viewport.physical_position.x as f32,
            viewport.physical_position.y as f32,
            viewport.physical_size.x as f32,
            viewport.physical_size.y as f32,
            viewport.depth.start,
            viewport.depth.end,
        );
    }

    render_sky_pass.set_pipeline(render_sky_pipeline);
    render_sky_pass.set_bind_group(
        0,
        &atmosphere_bind_groups.render_sky,
        &[
            atmosphere_uniforms_offset.index(),
            settings_uniforms_offset.index(),
            atmosphere_transforms_offset.index(),
            view_uniforms_offset.offset,
            lights_uniforms_offset.offset,
        ],
    );
    render_sky_pass.draw(0..3, 0..1);
    pass_span.end(&mut render_sky_pass);
}
