//! Volumetric fog and volumetric lighting, also known as light shafts or god
//! rays.
//!
//! This module implements a more physically-accurate, but slower, form of fog
//! than the [`crate::fog`] module does. Notably, this *volumetric fog* allows
//! for light beams from directional lights to shine through, creating what is
//! known as *light shafts* or *god rays*.
//!
//! To add volumetric fog to a scene, add [`bevy_light::VolumetricFog`] to the
//! camera, and add [`bevy_light::VolumetricLight`] to directional lights that you wish to
//! be volumetric. [`bevy_light::VolumetricFog`] feature numerous settings that
//! allow you to define the accuracy of the simulation, as well as the look of
//! the fog. The homogeneous view medium uses a shadowed directional light,
//! an explicitly selected shadowed spotlight, or both. Apply
//! [`bevy_light::VolumetricLight`] sparingly to bound shadow sampling work.
//!
//! The overall algorithm, which is implemented as a postprocessing effect, is a
//! combination of the techniques described in [Scratchapixel] and [this blog
//! post]. It uses raymarching in screen space, transformed into shadow map
//! space for sampling and combined with physically-based modeling of absorption
//! and scattering. Bevy employs the widely-used [Henyey-Greenstein phase
//! function] to model asymmetry; this essentially allows light shafts to fade
//! into and out of existence as the user views them.
//!
//! [Scratchapixel]: https://www.scratchapixel.com/lessons/3d-basic-rendering/volume-rendering-for-developers/intro-volume-rendering.html
//!
//! [this blog post]: https://www.alexandre-pestana.com/volumetric-lights/
//!
//! [Henyey-Greenstein phase function]: https://www.pbr-book.org/4ed/Volume_Scattering/Phase_Functions#TheHenyeyndashGreensteinPhaseFunction

use bevy_app::{App, Plugin};
use bevy_asset::{embedded_asset, Assets, Handle};
use bevy_core_pipeline::{
    core_3d::{main_opaque_pass_3d, main_transparent_pass_3d, prepare_core_3d_depth_textures},
    schedule::{Core3d, Core3dSystems},
};
use bevy_ecs::{
    component::Component, entity::Entity, resource::Resource, schedule::{IntoScheduleConfigs as _, SystemSet},
};
use bevy_light::{FogVolume, VolumetricFog};
use bevy_math::{Vec2, Vec3};
use bevy_mesh::{Mesh, Meshable};
use bevy_render::{
    render_resource::SpecializedRenderPipelines,
    sync_component::{SyncComponent, SyncComponentPlugin},
    ExtractSchedule, GpuResourceAppExt, Render, RenderApp, RenderStartup, RenderSystems,
};
use bevy_shader::load_shader_library;
use bevy_shape::{Cuboid, Plane3d};
use render::{volumetric_fog, VolumetricFogPipeline, VolumetricFogUniformBuffer};

use crate::{volumetric_fog::render::init_volumetric_fog_pipeline, MeshPipelineSystems};

mod reduced_resolution;
pub(crate) use reduced_resolution::SunFogTargets;
pub mod render;

/// A plugin that implements volumetric fog.
pub struct VolumetricFogPlugin;

/// Replaces local fog volumes for a perspective [`VolumetricFog`] view with
/// one homogeneous medium with optional directional and spot illumination.
/// At least one emitter needs an allocated shadow map. The medium is bounded
/// by camera depth and ray distance, with a further cap at the last valid
/// cascade when a directional emitter is available.
#[derive(Clone, Copy, Component)]
pub struct SunVolumetricFog {
    /// Resolution of the scattering march relative to the main pass.
    pub resolution: SunVolumetricFogResolution,
    /// Height of the authored horizontal transparent water receiving fog.
    /// A reduced-resolution mode integrates fog before water blending.
    pub water_plane_height: Option<f32>,
    /// Include the view's volumetric directional shadow light.
    pub sun_shadows: bool,
    /// Main-world entity for the selected shadowed volumetric spotlight.
    pub local_spot: Option<Entity>,
    /// Maximum world-space integration length along a view ray.
    pub distance_meters: f32,
    /// Sum of absorption and scattering coefficients per meter.
    pub extinction_per_meter: f32,
    /// Fraction of extinction due to scattering, in the range 0 to 1.
    pub scattering_albedo: f32,
    /// HenyeyвЂ“Greenstein asymmetry parameter, strictly between -1 and 1.
    pub anisotropy: f32,
}

/// Sampling resolution of a homogeneous sun medium.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum SunVolumetricFogResolution {
    /// March and composite directly into the main view at its pixel grid.
    #[default]
    Full,
    /// March a ceil-half-sized grid and resolve against opaque depth.
    Half,
    /// March a ceil-quarter-sized grid and resolve against opaque depth.
    Quarter,
}

impl SunVolumetricFogResolution {
    const fn tile_width(self) -> u32 {
        match self {
            Self::Full => 1,
            Self::Half => 2,
            Self::Quarter => 4,
        }
    }
}

#[derive(Resource)]
pub struct FogAssets {
    plane_mesh: Handle<Mesh>,
    cube_mesh: Handle<Mesh>,
}

/// Post-main volumetric fog composition before temporal reconstruction.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub struct VolumetricFogPostPass;

impl Plugin for VolumetricFogPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "volumetric_fog.wesl");
        embedded_asset!(app, "sun_fog_resolve.wesl");
        load_shader_library!(app, "spot_scattering.wesl");

        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        let plane_mesh = meshes.add(Plane3d::new(Vec3::Z, Vec2::ONE).mesh());
        let cube_mesh = meshes.add(Cuboid::new(1.0, 1.0, 1.0).mesh());

        app.add_plugins((
            SyncComponentPlugin::<FogVolume, Self>::default(),
            SyncComponentPlugin::<VolumetricFog, Self>::default(),
            SyncComponentPlugin::<SunVolumetricFog, Self>::default(),
        ));

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .insert_resource(FogAssets {
                plane_mesh,
                cube_mesh,
            })
            .init_gpu_resource::<SpecializedRenderPipelines<VolumetricFogPipeline>>()
            .init_gpu_resource::<VolumetricFogUniformBuffer>()
            .add_systems(
                RenderStartup,
                init_volumetric_fog_pipeline.after(MeshPipelineSystems),
            )
            .add_systems(ExtractSchedule, render::extract_volumetric_fog)
            .add_systems(
                Render,
                (
                    render::prepare_volumetric_fog_pipelines.in_set(RenderSystems::Prepare),
                    render::prepare_volumetric_fog_uniforms.in_set(RenderSystems::Prepare),
                    reduced_resolution::prepare_targets.in_set(RenderSystems::PrepareResources),
                    render::prepare_view_depth_textures_for_volumetric_fog
                        .in_set(RenderSystems::Prepare)
                        .before(prepare_core_3d_depth_textures),
                ),
            )
            .add_systems(
                Core3d,
                (
                    volumetric_fog::<false>
                        .in_set(VolumetricFogPostPass)
                        .after(Core3dSystems::MainPass)
                        .before(Core3dSystems::EarlyPostProcess),
                    volumetric_fog::<true>
                        .after(main_opaque_pass_3d)
                        .after(crate::atmosphere::AtmosphericSkyPass)
                        .after(crate::opaque_snapshot::OpaqueSnapshotPass)
                        .after(crate::main_transmissive_pass_3d)
                        .before(main_transparent_pass_3d)
                        .in_set(Core3dSystems::MainPass),
                ),
            );
    }
}

impl SyncComponent<RenderApp, VolumetricFogPlugin> for FogVolume {
    type Target = Self;
}

impl SyncComponent<RenderApp, VolumetricFogPlugin> for VolumetricFog {
    type Target = (
        Self,
        render::ViewVolumetricFogPipelines,
        render::ViewVolumetricFog,
        reduced_resolution::SunFogTargets,
    );
}

impl SyncComponent<RenderApp, VolumetricFogPlugin> for SunVolumetricFog {
    type Target = (
        Self,
        reduced_resolution::SunFogTargets,
        render::RenderFogSpot,
    );
}
