//! View-local attachments and encoding for downsampled participating fog.

use bevy_camera::MainPassResolutionOverride;
use bevy_ecs::{
    component::Component,
    entity::Entity,
    query::With,
    system::{Commands, Query, Res, ResMut},
};
use bevy_light::VolumetricFog;
use bevy_math::UVec2;
use bevy_render::{
    diagnostic::RecordDiagnostics,
    render_resource::{
        BindGroup, Extent3d, LoadOp, Operations, RenderPassColorAttachment, RenderPassDescriptor,
        RenderPipeline, StoreOp, Texture, TextureDescriptor, TextureDimension, TextureFormat,
        TextureUsages, TextureView,
    },
    renderer::{RenderContext, RenderDevice},
    texture::{CachedTexture, TextureCache},
    view::{ExtractedView, Msaa, ViewTarget},
};
use wgpu_types::Color;

use crate::MeshViewBindGroup;

use super::{SunVolumetricFog, SunVolumetricFogResolution};

pub(super) const MEDIUM_FORMAT: TextureFormat = TextureFormat::Rgba16Float;
pub(super) const NEAR_DEPTH_FORMAT: TextureFormat = TextureFormat::R32Float;

/// Current render view's transient fog targets. Nothing from a previous scene
/// or viewport is sampled. The shared texture cache retires unused allocations.
#[derive(Component)]
pub struct SunFogTargets {
    pub(super) medium: CachedTexture,
    pub(super) near_depth: CachedTexture,
    pub(crate) water_prefix: Option<CachedTexture>,
    origin: UVec2,
    full_extent: UVec2,
    resolution: SunVolumetricFogResolution,
}

fn reduced_extent(extent: UVec2, resolution: SunVolumetricFogResolution) -> UVec2 {
    let tile_width = resolution.tile_width();
    UVec2::new(extent.x.div_ceil(tile_width), extent.y.div_ceil(tile_width))
}

pub(super) fn prepare_targets(
    mut commands: Commands,
    mut textures: ResMut<TextureCache>,
    device: Res<RenderDevice>,
    views: Query<
        (
            Entity,
            &ExtractedView,
            Option<&MainPassResolutionOverride>,
            &Msaa,
            Option<&SunVolumetricFog>,
            Option<&SunFogTargets>,
        ),
        With<VolumetricFog>,
    >,
) {
    for (entity, view, resolution_override, msaa, sun_fog, previous_targets) in &views {
        let origin = UVec2::new(view.viewport.x, view.viewport.y);
        let viewport_extent = UVec2::new(view.viewport.z, view.viewport.w);
        let full_extent = resolution_override.map_or(viewport_extent, |resolution| resolution.0);
        let fog = sun_fog.filter(|fog| {
            *msaa == Msaa::Off
                && full_extent.min_element() > 0
                && fog.resolution != SunVolumetricFogResolution::Full
        });
        let Some(fog) = fog else {
            if previous_targets.is_some() {
                commands.entity(entity).remove::<SunFogTargets>();
            }
            continue;
        };

        let resolution = fog.resolution;
        let extent = reduced_extent(full_extent, resolution);
        let water = fog.water_plane_height.is_some();
        if previous_targets.is_none_or(|previous| {
            previous.full_extent != full_extent
                || previous.resolution != resolution
                || previous.water_prefix.is_some() != water
        }) {
            let bytes_per_tile = if water { 20 } else { 12 };
            let logical_bytes = u64::from(extent.x) * u64::from(extent.y) * bytes_per_tile;
            let mode = if resolution == SunVolumetricFogResolution::Quarter {
                "quarter"
            } else {
                "half"
            };
            bevy_log::info!(
                ?entity,
                ?full_extent,
                ?extent,
                logical_bytes,
                "sun volumetric fog {mode}-resolution targets"
            );
        }
        let mut texture = |label, format| {
            textures.get(
                &device,
                TextureDescriptor {
                    label: Some(label),
                    size: Extent3d {
                        width: extent.x,
                        height: extent.y,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format,
                    usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
            )
        };
        commands.entity(entity).insert(SunFogTargets {
            medium: texture("mundus.lighting/fog/medium", MEDIUM_FORMAT),
            near_depth: texture("mundus.lighting/fog/depth", NEAR_DEPTH_FORMAT),
            water_prefix: water.then(|| texture("mundus.lighting/fog/water_prefix", MEDIUM_FORMAT)),
            origin,
            full_extent,
            resolution,
        });
    }
}

impl SunFogTargets {
    pub(super) fn clear_water_prefix(&self, ctx: &mut RenderContext) {
        if let Some(prefix) = &self.water_prefix {
            ctx.command_encoder()
                .begin_render_pass(&RenderPassDescriptor {
                    label: Some("clear unready sun fog water prefix"),
                    color_attachments: &[Some(attachment(
                        &prefix.default_view,
                        LoadOp::Clear(Color::TRANSPARENT),
                    ))],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
        }
    }

    pub(super) fn fits(&self, depth: &Texture, target: &Texture) -> bool {
        let max = self.origin + self.full_extent;
        [depth, target]
            .into_iter()
            .all(|texture| max.x <= texture.width() && max.y <= texture.height())
    }

    pub(super) fn render(
        &self,
        ctx: &mut RenderContext,
        target: &ViewTarget,
        view: &MeshViewBindGroup,
        march: (&RenderPipeline, &BindGroup, u32),
        resolve: (&RenderPipeline, &BindGroup),
    ) {
        let diagnostics = ctx.diagnostic_recorder();
        let diagnostics = diagnostics.as_deref();
        let encoder = ctx.command_encoder();
        let total_span = diagnostics.time_span(encoder, "sun_volumetric_fog");
        let (march_label, resolve_label) = if self.resolution == SunVolumetricFogResolution::Quarter
        {
            ("sun_fog_march_quarter", "sun_fog_resolve_quarter")
        } else {
            ("sun_fog_march_half", "sun_fog_resolve_half")
        };
        {
            let colors = [
                Some(attachment(
                    &self.medium.default_view,
                    LoadOp::Clear(Color {
                        a: 1.0,
                        ..Color::TRANSPARENT
                    }),
                )),
                Some(attachment(
                    &self.near_depth.default_view,
                    LoadOp::Clear(Color::TRANSPARENT),
                )),
                self.water_prefix.as_ref().map(|texture| {
                    attachment(&texture.default_view, LoadOp::Clear(Color::TRANSPARENT))
                }),
            ];
            let color_count = 2 + usize::from(self.water_prefix.is_some());
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some(march_label),
                color_attachments: &colors[..color_count],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let span = diagnostics.pass_span(&mut pass, march_label);
            let (pipeline, inputs, uniform_offset) = march;
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &view.main, &view.main_offsets);
            pass.set_bind_group(1, inputs, &[uniform_offset]);
            pass.draw(0..3, 0..1);
            span.end(&mut pass);
        }
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some(resolve_label),
                color_attachments: &[Some(attachment(target.main_texture_view(), LoadOp::Load))],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let span = diagnostics.pass_span(&mut pass, resolve_label);
            let (pipeline, inputs) = resolve;
            pass.set_pipeline(pipeline);
            pass.set_viewport(
                self.origin.x as f32,
                self.origin.y as f32,
                self.full_extent.x as f32,
                self.full_extent.y as f32,
                0.0,
                1.0,
            );
            pass.set_bind_group(0, &view.main, &view.main_offsets);
            pass.set_bind_group(1, inputs, &[]);
            pass.draw(0..3, 0..1);
            span.end(&mut pass);
        }
        total_span.end(encoder);
    }
}

fn attachment(view: &TextureView, load: LoadOp<Color>) -> RenderPassColorAttachment<'_> {
    RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: Operations {
            load,
            store: StoreOp::Store,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduced_targets_cover_odd_and_single_pixel_viewports() {
        for (resolution, exact, odd) in [
            (
                SunVolumetricFogResolution::Half,
                UVec2::new(1720, 720),
                UVec2::new(1721, 721),
            ),
            (
                SunVolumetricFogResolution::Quarter,
                UVec2::new(860, 360),
                UVec2::new(861, 361),
            ),
        ] {
            assert_eq!(reduced_extent(UVec2::new(3440, 1440), resolution), exact);
            assert_eq!(reduced_extent(UVec2::new(3441, 1441), resolution), odd);
            assert_eq!(reduced_extent(UVec2::ONE, resolution), UVec2::ONE);
        }
    }
}
