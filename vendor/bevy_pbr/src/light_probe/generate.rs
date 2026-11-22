//! Like [`EnvironmentMapLight`], but filtered in realtime from a cubemap.
//!
//! An environment map needs to be processed to be able to support uses beyond a simple skybox,
//! such as reflections, and ambient light contribution.
//! This process is called filtering, and can either be done ahead of time (prefiltering), or
//! in realtime, although at a reduced quality. Prefiltering is preferred, but not always possible:
//! sometimes you only gain access to an environment map at runtime, for whatever reason.
//! Typically this is from realtime reflection probes, but can also be from other sources.
//!
//! In any case, Bevy supports both modes of filtering.
//! This module provides realtime filtering via [`bevy_light::GeneratedEnvironmentMapLight`].
//! For prefiltered environment maps, see [`bevy_light::EnvironmentMapLight`].
//! These components are intended to be added to a camera.
use crate::atmosphere::{
    AtmosphereEnvironmentReuse,
    reuse::{FilterBindings, complete_on_queue},
};
use bevy_app::{App, Plugin, Update};
use bevy_asset::{AssetServer, Assets, RenderAssetUsages, embedded_asset, load_embedded_asset};
use bevy_core_pipeline::mip_generation::{
    self, DownsamplePass, DownsamplePipeline, DownsamplePipelineKey, DownsamplingConstants,
};
use bevy_ecs::{
    component::Component,
    entity::Entity,
    query::Without,
    resource::Resource,
    schedule::IntoScheduleConfigs,
    system::{Commands, Query, Res, ResMut},
};
use bevy_image::Image;
use bevy_math::{Quat, UVec2, Vec2};
use bevy_render::{
    Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
    diagnostic::RecordDiagnostics,
    init_gpu_resource,
    render_asset::RenderAssets,
    render_resource::{
        AddressMode, BindGroup, BindGroupEntries, BindGroupLayoutDescriptor,
        BindGroupLayoutEntries, CachedComputePipelineId, ComputePassDescriptor,
        ComputePipelineDescriptor, DownlevelFlags, Extent3d, FilterMode, MipmapFilterMode,
        PipelineCache, Sampler, SamplerBindingType, SamplerDescriptor, ShaderStages, ShaderType,
        SpecializedComputePipelines, StorageTextureAccess, Texture, TextureAspect,
        TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType, TextureUsages,
        TextureView, TextureViewDescriptor, TextureViewDimension, UniformBuffer, binding_types::*,
    },
    renderer::{RenderAdapter, RenderContext, RenderDevice, RenderQueue},
    sync_component::{SyncComponent, SyncComponentPlugin},
    sync_world::RenderEntity,
    texture::{CachedTexture, GpuImage, TextureCache},
};

// Implementation: generate diffuse and specular cubemaps required by PBR
// from a given high-res cubemap by
//
// 1. Copying the base mip (level 0) of the source cubemap into an intermediate
//    storage texture.
// 2. Generating mipmaps using [single-pass down-sampling] (SPD).
// 3. Convolving the mip chain twice:
//    * a [Lambertian convolution] for the 32 × 32 diffuse cubemap
//    * a [GGX convolution], once per mip level, for the specular cubemap.
//
// [single-pass down-sampling]: https://gpuopen.com/fidelityfx-spd/
// [Lambertian convolution]: https://bruop.github.io/ibl/#:~:text=Lambertian%20Diffuse%20Component
// [GGX convolution]: https://gpuopen.com/download/Bounded_VNDF_Sampling_for_Smith-GGX_Reflections.pdf

use bevy_light::{EnvironmentMapLight, GeneratedEnvironmentMapLight};
use bevy_shader::ShaderDefVal;
use core::cmp::min;
use tracing::info;

use super::SceneCubeGeneration;
use super::diffuse_sh::{self, DiffuseSh};
use crate::Bluenoise;

/// Optional evidence request. Install in the main world before generating images
/// to allow copying the private targets. Arm a render-world instance for the requested row.
#[derive(Resource, Default)]
pub struct AtmosphereFilterReadback {
    pub requested: bool,
    prepared: Option<(Entity, u64, FilterBindings, bool)>,
    observed: Option<(Entity, u64, FilterBindings, &'static str)>,
}

impl AtmosphereFilterReadback {
    pub fn actual_filter(
        &self,
        owner: Entity,
        epoch: u64,
        map: &RenderEnvironmentMap,
    ) -> Option<&'static str> {
        let (entity, frame, bindings, mode) = self.observed?;
        (entity == owner
            && frame == epoch
            && bindings.source == map.environment_map.texture.id()
            && bindings.outputs == [map.diffuse_map.texture.id(), map.specular_map.texture.id()])
        .then_some(mode)
    }
}

/// Stores the bind group layouts for the environment map generation pipelines
#[derive(Resource)]
pub struct GeneratorBindGroupLayouts {
    pub downsampling_first: BindGroupLayoutDescriptor,
    pub downsampling_second: BindGroupLayoutDescriptor,
    pub radiance: BindGroupLayoutDescriptor,
    pub irradiance: BindGroupLayoutDescriptor,
    pub copy: BindGroupLayoutDescriptor,
}

/// Samplers for the environment map generation pipelines
#[derive(Resource)]
pub struct GeneratorSamplers {
    pub linear: Sampler,
}

/// Pipelines for the environment map generation pipelines
#[derive(Resource)]
pub struct GeneratorPipelines {
    pub downsample_first: CachedComputePipelineId,
    pub downsample_second: CachedComputePipelineId,
    pub copy: CachedComputePipelineId,
    pub radiance: CachedComputePipelineId,
    pub irradiance: CachedComputePipelineId,
}

/// Configuration for downsampling strategy based on device limits
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownsamplingConfig {
    // can bind ≥12 storage textures and use read-write storage textures
    pub combine_bind_group: bool,
}

pub struct EnvironmentMapGenerationPlugin;

impl EnvironmentMapGenerationPlugin {
    pub(super) fn supported(device: &RenderDevice, adapter: &RenderAdapter) -> bool {
        device.limits().max_storage_textures_per_shader_stage >= 6
            && device.limits().max_compute_workgroup_storage_size != 0
            && device.limits().max_compute_workgroup_size_x != 0
            && adapter
                .get_downlevel_capabilities()
                .flags
                .contains(DownlevelFlags::COMPUTE_SHADERS)
    }
}

impl Plugin for EnvironmentMapGenerationPlugin {
    fn build(&self, _: &mut App) {}
    fn finish(&self, app: &mut App) {
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            let adapter = render_app.world().resource::<RenderAdapter>();
            let device = render_app.world().resource::<RenderDevice>();

            if !EnvironmentMapGenerationPlugin::supported(device, adapter) {
                info!(
                    "Disabling EnvironmentMapGenerationPlugin because compute is not supported on this platform. This is safe to ignore if you are not using EnvironmentMapGenerationPlugin."
                );
                return;
            }
        } else {
            return;
        }

        embedded_asset!(app, "environment_filter.wesl");
        embedded_asset!(app, "copy.wesl");

        app.add_plugins(SyncComponentPlugin::<GeneratedEnvironmentMapLight, Self>::default())
            .add_systems(Update, generate_environment_map_light);

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .init_resource::<DownsampledSceneCubes>()
            .add_systems(
                ExtractSchedule,
                extract_generated_environment_map_entities.after(generate_environment_map_light),
            )
            .add_systems(
                Render,
                (
                    prepare_generated_environment_map_bind_groups
                        .in_set(RenderSystems::PrepareBindGroups),
                    prepare_generated_environment_map_intermediate_textures
                        .in_set(RenderSystems::PrepareResources),
                    (downsampling_system, filtering_system)
                        .chain()
                        .after(RenderSystems::PrepareBindGroups)
                        .before(RenderSystems::Render),
                ),
            )
            .add_systems(
                RenderStartup,
                initialize_generated_environment_map_resources
                    .after(init_gpu_resource::<DownsamplePipeline>)
                    .after(init_gpu_resource::<SpecializedComputePipelines<DownsamplePipeline>>),
            );
    }
}

/// Initializes all render-world resources used by the environment-map generator once on
/// [`bevy_render::RenderStartup`].
pub fn initialize_generated_environment_map_resources(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    render_adapter: Res<RenderAdapter>,
    pipeline_cache: Res<PipelineCache>,
    asset_server: Res<AssetServer>,
    downsample_pipeline: Res<DownsamplePipeline>,
    mut specialized_downsample_pipelines: ResMut<SpecializedComputePipelines<DownsamplePipeline>>,
) {
    // Combine the bind group and use read-write storage if it is supported
    let combine_bind_group =
        mip_generation::can_combine_downsampling_bind_groups(&render_adapter, &render_device);

    let downsample_key_first = DownsamplePipelineKey {
        texture_format: TextureFormat::Rgba16Float,
        array_texture: true, // cubemap
        combine_bind_groups: combine_bind_group,
        pass: DownsamplePass::First,
    };
    let downsample_key_second = DownsamplePipelineKey {
        pass: DownsamplePass::Second,
        ..downsample_key_first
    };

    // Bind group layouts
    let radiance = BindGroupLayoutDescriptor::new(
        "radiance_bind_group_layout",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                // Source environment cubemap
                texture_2d_array(TextureSampleType::Float { filterable: true }),
                sampler(SamplerBindingType::Filtering), // Source sampler
                // Output specular map
                texture_storage_2d_array(
                    TextureFormat::Rgba16Float,
                    StorageTextureAccess::WriteOnly,
                ),
                uniform_buffer::<FilteringConstants>(false), // Uniforms
                texture_2d_array(TextureSampleType::Float { filterable: true }), // Blue noise texture
            ),
        ),
    );

    let irradiance = BindGroupLayoutDescriptor::new(
        "irradiance_bind_group_layout",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                // Source environment cubemap
                texture_2d_array(TextureSampleType::Float { filterable: true }),
                sampler(SamplerBindingType::Filtering), // Source sampler
                // Output irradiance map
                texture_storage_2d_array(
                    TextureFormat::Rgba16Float,
                    StorageTextureAccess::WriteOnly,
                ),
                uniform_buffer::<FilteringConstants>(false), // Uniforms
                texture_2d_array(TextureSampleType::Float { filterable: true }), // Blue noise texture
            ),
        ),
    );

    let copy = BindGroupLayoutDescriptor::new(
        "copy_bind_group_layout",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                // Source cubemap
                texture_2d_array(TextureSampleType::Float { filterable: true }),
                // Destination mip0
                texture_storage_2d_array(
                    TextureFormat::Rgba16Float,
                    StorageTextureAccess::WriteOnly,
                ),
            ),
        ),
    );

    let layouts = GeneratorBindGroupLayouts {
        downsampling_first: downsample_key_first.bind_group_layout(),
        downsampling_second: downsample_key_second.bind_group_layout(),
        radiance,
        irradiance,
        copy,
    };

    // Samplers
    let linear = render_device.create_sampler(&SamplerDescriptor {
        label: Some("generator_linear_sampler"),
        address_mode_u: AddressMode::ClampToEdge,
        address_mode_v: AddressMode::ClampToEdge,
        address_mode_w: AddressMode::ClampToEdge,
        mag_filter: FilterMode::Linear,
        min_filter: FilterMode::Linear,
        mipmap_filter: MipmapFilterMode::Linear,
        ..Default::default()
    });

    let samplers = GeneratorSamplers { linear };

    // Pipelines
    let shader_defs: Vec<ShaderDefVal> = if cfg!(feature = "bluenoise_texture") {
        vec![ShaderDefVal::Int("HAS_BLUE_NOISE".into(), 1)]
    } else {
        vec![]
    };

    let env_filter_shader = load_embedded_asset!(asset_server.as_ref(), "environment_filter.wesl");
    let copy_shader = load_embedded_asset!(asset_server.as_ref(), "copy.wesl");

    // Radiance map for specular environment maps
    let radiance = pipeline_cache.queue_compute_pipeline(ComputePipelineDescriptor {
        label: Some("radiance_pipeline".into()),
        layout: vec![layouts.radiance.clone()],
        immediate_size: 0,
        shader: env_filter_shader.clone(),
        shader_defs: shader_defs.clone(),
        entry_point: Some("generate_radiance_map".into()),
        zero_initialize_workgroup_memory: false,
        constants: vec![],
    });

    // Irradiance map for diffuse environment maps
    let irradiance = pipeline_cache.queue_compute_pipeline(ComputePipelineDescriptor {
        label: Some("irradiance_pipeline".into()),
        layout: vec![layouts.irradiance.clone()],
        immediate_size: 0,
        shader: env_filter_shader,
        shader_defs: shader_defs.clone(),
        entry_point: Some("generate_irradiance_map".into()),
        zero_initialize_workgroup_memory: false,
        constants: vec![],
    });

    // Copy pipeline handles format conversion and populates mip0 when formats differ
    let copy_pipeline = pipeline_cache.queue_compute_pipeline(ComputePipelineDescriptor {
        label: Some("copy_pipeline".into()),
        layout: vec![layouts.copy.clone()],
        immediate_size: 0,
        shader: copy_shader,
        shader_defs: vec![],
        entry_point: Some("copy".into()),
        zero_initialize_workgroup_memory: false,
        constants: vec![],
    });

    let pipelines = GeneratorPipelines {
        downsample_first: specialized_downsample_pipelines.specialize(
            &pipeline_cache,
            &downsample_pipeline,
            downsample_key_first,
        ),
        downsample_second: specialized_downsample_pipelines.specialize(
            &pipeline_cache,
            &downsample_pipeline,
            downsample_key_second,
        ),
        radiance,
        irradiance,
        copy: copy_pipeline,
    };

    // Insert all resources into the render world
    commands.insert_resource(layouts);
    commands.insert_resource(samplers);
    commands.insert_resource(pipelines);
    commands.insert_resource(DownsamplingConfig { combine_bind_group });
}

#[derive(Component)]
/// Source, diffuse and specular images allocated for this generator.
pub struct GeneratedTargets([bevy_asset::AssetId<Image>; 3]);

pub fn extract_generated_environment_map_entities(
    query: Extract<
        Query<(
            RenderEntity,
            &GeneratedEnvironmentMapLight,
            Option<&EnvironmentMapLight>,
            Option<&GeneratedTargets>,
            Option<&SceneCubeGeneration>,
        )>,
    >,
    mut commands: Commands,
    render_images: Res<RenderAssets<GpuImage>>,
) {
    for (entity, filtered_env_map, env_map_light, targets, scene_cube) in query.iter() {
        let Some(env_map_light) = env_map_light else {
            commands.entity(entity).remove::<RenderEnvironmentMap>();
            continue;
        };
        let Some(env_map) = render_images.get(&filtered_env_map.environment_map) else {
            commands.entity(entity).remove::<RenderEnvironmentMap>();
            continue;
        };

        let diffuse_map = render_images.get(&env_map_light.diffuse_map);
        let specular_map = render_images.get(&env_map_light.specular_map);

        // continue if the diffuse map is not found
        if diffuse_map.is_none() || specular_map.is_none() {
            commands.entity(entity).remove::<RenderEnvironmentMap>();
            continue;
        }

        let diffuse_map = diffuse_map.unwrap();
        let specular_map = specular_map.unwrap();

        let image_ids = [
            filtered_env_map.environment_map.id(),
            env_map_light.diffuse_map.id(),
            env_map_light.specular_map.id(),
        ];
        let render_filtered_env_map = RenderEnvironmentMap {
            scene_cube: scene_cube.cloned(),
            owned_outputs: targets.is_some_and(|owned| owned.0 == image_ids),
            image_ids,
            environment_map: env_map.clone(),
            diffuse_map: diffuse_map.clone(),
            specular_map: specular_map.clone(),
            intensity: filtered_env_map.intensity,
            rotation: filtered_env_map.rotation,
            affects_lightmapped_mesh_diffuse: filtered_env_map.affects_lightmapped_mesh_diffuse,
        };
        commands
            .get_entity(entity)
            .expect("Entity not synced to render world")
            .insert(render_filtered_env_map);
    }
}

// A render-world specific version of FilteredEnvironmentMapLight that uses CachedTexture
#[derive(Component, Clone)]
pub struct RenderEnvironmentMap {
    scene_cube: Option<SceneCubeGeneration>,
    owned_outputs: bool,
    image_ids: [bevy_asset::AssetId<Image>; 3],
    pub environment_map: GpuImage,
    pub diffuse_map: GpuImage,
    pub specular_map: GpuImage,
    pub intensity: f32,
    pub rotation: Quat,
    pub affects_lightmapped_mesh_diffuse: bool,
}

#[derive(Component)]
pub struct IntermediateTextures {
    pub environment_map: CachedTexture,
}

/// Returns the total number of mip levels for the provided square texture size.
/// `size` must be a power of two greater than zero. For example, `size = 512` → `9`.
#[inline]
fn compute_mip_count(size: u32) -> u32 {
    debug_assert!(size.is_power_of_two());
    32 - size.leading_zeros()
}

/// Prepares textures needed for single pass downsampling
pub fn prepare_generated_environment_map_intermediate_textures(
    light_probes: Query<(Entity, &RenderEnvironmentMap)>,
    render_device: Res<RenderDevice>,
    mut texture_cache: ResMut<TextureCache>,
    mut commands: Commands,
) {
    for (entity, env_map_light) in &light_probes {
        let base_size = env_map_light.environment_map.texture_descriptor.size.width;
        let mip_level_count = compute_mip_count(base_size);

        let environment_map = texture_cache.get(
            &render_device,
            TextureDescriptor {
                label: Some("mundus.lighting/environment/filter_scratch"),
                size: Extent3d {
                    width: base_size,
                    height: base_size,
                    depth_or_array_layers: 6, // Cubemap faces
                },
                mip_level_count,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Rgba16Float,
                usage: TextureUsages::TEXTURE_BINDING
                    | TextureUsages::STORAGE_BINDING
                    | TextureUsages::COPY_DST,
                view_formats: &[],
            },
        );

        commands
            .entity(entity)
            .insert(IntermediateTextures { environment_map });
    }
}

/// Constants for filtering
#[derive(Clone, Copy, ShaderType)]
#[repr(C)]
pub struct FilteringConstants {
    mip_level: f32,
    sample_count: u32,
    roughness: f32,
    noise_size_bits: UVec2,
}

/// Stores bind groups for the environment map generation pipelines
#[derive(Component)]
pub struct GeneratorBindGroups {
    scene_textures: [bevy_render::render_resource::TextureId; 3],
    reuse_inputs: Option<(u64, FilterBindings)>,
    sh: Option<([bevy_render::render_resource::TextureId; 2], BindGroup)>,
    pub downsampling_first: BindGroup,
    pub downsampling_second: BindGroup,
    pub radiance: Vec<BindGroup>, // One per mip level
    pub irradiance: BindGroup,
    pub copy: BindGroup,
}

impl GeneratorBindGroups {
    fn sh_job<'a>(
        &'a self,
        map: &RenderEnvironmentMap,
        resources: Option<&DiffuseSh>,
        cache: &'a PipelineCache,
    ) -> Option<(
        [&'a bevy_render::render_resource::ComputePipeline; 3],
        &'a BindGroup,
    )> {
        let (images, group) = self.sh.as_ref()?;
        if !map.owned_outputs
            || *images
                != [
                    map.environment_map.texture.id(),
                    map.diffuse_map.texture.id(),
                ]
        {
            return None;
        }
        Some((resources?.stages(cache)?, group))
    }

    fn reuse_for(
        &self,
        sh: Option<(
            [&bevy_render::render_resource::ComputePipeline; 3],
            &BindGroup,
        )>,
    ) -> Option<(u64, FilterBindings)> {
        let (epoch, mut bindings) = self.reuse_inputs?;
        bindings.sh_pipelines = sh.map(|(stages, _)| stages.map(|p| p.id()));
        Some((epoch, bindings))
    }
}

/// Prepares bind groups for environment map generation pipelines
pub fn prepare_generated_environment_map_bind_groups(
    light_probes: Query<(
        Entity,
        &IntermediateTextures,
        &RenderEnvironmentMap,
        Option<&crate::atmosphere::environment::AtmosphereEnvironmentMap>,
    )>,
    render_device: Res<RenderDevice>,
    pipeline_cache: Res<PipelineCache>,
    queue: Res<RenderQueue>,
    layouts: Res<GeneratorBindGroupLayouts>,
    samplers: Res<GeneratorSamplers>,
    render_images: Res<RenderAssets<GpuImage>>,
    bluenoise: Res<Bluenoise>,
    reuse: Option<Res<AtmosphereEnvironmentReuse>>,
    sh: Option<Res<DiffuseSh>>,
    config: Res<DownsamplingConfig>,
    mut commands: Commands,
) {
    // Skip until the blue-noise texture is available to avoid panicking.
    // The system will retry next frame once the asset has loaded.
    let Some(stbn_texture) = render_images.get(&bluenoise.texture) else {
        return;
    };

    assert!(stbn_texture.texture_descriptor.size.width.is_power_of_two());
    assert!(
        stbn_texture
            .texture_descriptor
            .size
            .height
            .is_power_of_two()
    );
    let noise_size_bits = UVec2::new(
        stbn_texture.texture_descriptor.size.width.trailing_zeros(),
        stbn_texture.texture_descriptor.size.height.trailing_zeros(),
    );

    for (entity, textures, env_map_light, atmosphere) in &light_probes {
        // Determine mip chain based on input size
        let base_size = env_map_light.environment_map.texture_descriptor.size.width;
        let mip_count = compute_mip_count(base_size);
        let last_mip = mip_count - 1;
        let env_map_texture = env_map_light.environment_map.texture.clone();

        // Create downsampling constants
        let downsampling_constants = DownsamplingConstants {
            mips: mip_count - 1, // Number of mips we are generating (excluding mip 0)
            inverse_input_size: Vec2::new(1.0 / base_size as f32, 1.0 / base_size as f32),
            _padding: 0,
        };

        let mut downsampling_constants_buffer = UniformBuffer::from(downsampling_constants);
        downsampling_constants_buffer.write_buffer(&render_device, &queue);

        let input_env_map_first = env_map_texture.clone().create_view(&TextureViewDescriptor {
            dimension: Some(TextureViewDimension::D2Array),
            ..Default::default()
        });

        // Utility closure to get a unique storage view for a given mip level.
        let mip_storage = |level: u32| {
            if level <= last_mip {
                create_storage_view(&textures.environment_map.texture, level, &render_device)
            } else {
                // Return a fresh 1×1 placeholder view so each binding has its own sub-resource and cannot alias.
                create_placeholder_storage_view(&render_device)
            }
        };

        // Depending on device limits, build either a combined or split bind group layout
        let (downsampling_first_bind_group, downsampling_second_bind_group) =
            if config.combine_bind_group {
                // Combined layout expects destinations 1–12 in both bind groups
                let bind_group = render_device.create_bind_group(
                    "downsampling_bind_group_combined_first",
                    &pipeline_cache.get_bind_group_layout(&layouts.downsampling_first),
                    &BindGroupEntries::sequential((
                        &samplers.linear,
                        &downsampling_constants_buffer,
                        &input_env_map_first,
                        &mip_storage(1),
                        &mip_storage(2),
                        &mip_storage(3),
                        &mip_storage(4),
                        &mip_storage(5),
                        &mip_storage(6),
                        &mip_storage(7),
                        &mip_storage(8),
                        &mip_storage(9),
                        &mip_storage(10),
                        &mip_storage(11),
                        &mip_storage(12),
                    )),
                );

                (bind_group.clone(), bind_group)
            } else {
                // Split path requires a separate view for mip6 input
                let input_env_map_second =
                    textures
                        .environment_map
                        .texture
                        .create_view(&TextureViewDescriptor {
                            dimension: Some(TextureViewDimension::D2Array),
                            base_mip_level: min(6, last_mip),
                            mip_level_count: Some(1),
                            ..Default::default()
                        });

                // Split layout (current behavior)
                let first = render_device.create_bind_group(
                    "downsampling_first_bind_group",
                    &pipeline_cache.get_bind_group_layout(&layouts.downsampling_first),
                    &BindGroupEntries::sequential((
                        &samplers.linear,
                        &downsampling_constants_buffer,
                        &input_env_map_first,
                        &mip_storage(1),
                        &mip_storage(2),
                        &mip_storage(3),
                        &mip_storage(4),
                        &mip_storage(5),
                        &mip_storage(6),
                    )),
                );

                let second = render_device.create_bind_group(
                    "downsampling_second_bind_group",
                    &pipeline_cache.get_bind_group_layout(&layouts.downsampling_second),
                    &BindGroupEntries::sequential((
                        &samplers.linear,
                        &downsampling_constants_buffer,
                        &input_env_map_second,
                        &mip_storage(7),
                        &mip_storage(8),
                        &mip_storage(9),
                        &mip_storage(10),
                        &mip_storage(11),
                        &mip_storage(12),
                    )),
                );

                (first, second)
            };

        // create a 2d array view of the bluenoise texture
        let stbn_texture_view = stbn_texture
            .texture
            .clone()
            .create_view(&TextureViewDescriptor {
                dimension: Some(TextureViewDimension::D2Array),
                ..Default::default()
            });

        // Create radiance map bind groups for each mip level
        let num_mips = mip_count as usize;
        let mut radiance_bind_groups = Vec::with_capacity(num_mips);

        for mip in 0..num_mips {
            // Calculate roughness from 0.0 (mip 0) to 0.889 (mip 8)
            // We don't need roughness=1.0 as a mip level because it's handled by the separate diffuse irradiance map
            let roughness = mip as f32 / (num_mips - 1) as f32;
            let sample_count = 32u32 * 2u32.pow((roughness * 4.0) as u32);

            let radiance_constants = FilteringConstants {
                mip_level: mip as f32,
                sample_count,
                roughness,
                noise_size_bits,
            };

            let mut radiance_constants_buffer = UniformBuffer::from(radiance_constants);
            radiance_constants_buffer.write_buffer(&render_device, &queue);

            let mip_storage_view = create_storage_view(
                &env_map_light.specular_map.texture,
                mip as u32,
                &render_device,
            );
            let bind_group = render_device.create_bind_group(
                Some(format!("radiance_bind_group_mip_{mip}").as_str()),
                &pipeline_cache.get_bind_group_layout(&layouts.radiance),
                &BindGroupEntries::sequential((
                    &textures.environment_map.default_view,
                    &samplers.linear,
                    &mip_storage_view,
                    &radiance_constants_buffer,
                    &stbn_texture_view,
                )),
            );

            radiance_bind_groups.push(bind_group);
        }

        // Create irradiance bind group
        let irradiance_constants = FilteringConstants {
            mip_level: 0.0,
            // 32 phi, 32 theta = 1024 samples total
            sample_count: 1024,
            roughness: 1.0,
            noise_size_bits,
        };

        let mut irradiance_constants_buffer = UniformBuffer::from(irradiance_constants);
        irradiance_constants_buffer.write_buffer(&render_device, &queue);

        // create a 2d array view
        let irradiance_map =
            env_map_light
                .diffuse_map
                .texture
                .create_view(&TextureViewDescriptor {
                    dimension: Some(TextureViewDimension::D2Array),
                    ..Default::default()
                });

        let irradiance_bind_group = render_device.create_bind_group(
            "irradiance_bind_group",
            &pipeline_cache.get_bind_group_layout(&layouts.irradiance),
            &BindGroupEntries::sequential((
                &textures.environment_map.default_view,
                &samplers.linear,
                &irradiance_map,
                &irradiance_constants_buffer,
                &stbn_texture_view,
            )),
        );

        // Create copy bind group (source env map → destination mip0)
        let src_view = env_map_light
            .environment_map
            .texture
            .create_view(&TextureViewDescriptor {
                dimension: Some(TextureViewDimension::D2Array),
                ..Default::default()
            });

        let dst_view = create_storage_view(&textures.environment_map.texture, 0, &render_device);

        let copy_bind_group = render_device.create_bind_group(
            "copy_bind_group",
            &pipeline_cache.get_bind_group_layout(&layouts.copy),
            &BindGroupEntries::with_indices(((0, &src_view), (1, &dst_view))),
        );

        let reuse_inputs = reuse.as_ref().and_then(|cache| {
            // The default shader seeds RNG solely from pixel coordinates. Custom blue-noise
            // textures can change in place, so their contents have no ownership proof here.
            if cfg!(feature = "bluenoise_texture") || !env_map_light.owned_outputs {
                return None;
            }
            let [src, diffuse, specular] = env_map_light.image_ids.map(|id| render_images.get(id));
            let (src, diffuse, specular) = (src?, diffuse?, specular?);
            let size = src.texture_descriptor.size;
            if size.width != size.height
                || size.depth_or_array_layers != 6
                || specular.texture_descriptor.size != size
                || specular.texture_descriptor.mip_level_count != mip_count
                || diffuse.texture_descriptor.size
                    != (Extent3d {
                        width: 32,
                        height: 32,
                        depth_or_array_layers: 6,
                    })
            {
                return None;
            }
            if [
                src.texture.id(),
                diffuse.texture.id(),
                specular.texture.id(),
            ] != [
                env_map_light.environment_map.texture.id(),
                env_map_light.diffuse_map.texture.id(),
                env_map_light.specular_map.texture.id(),
            ] {
                return None;
            }
            Some((
                cache.epoch,
                FilterBindings {
                    source: src.texture.id(),
                    outputs: [diffuse.texture.id(), specular.texture.id()],
                    output_views: [diffuse.texture_view.id(), specular.texture_view.id()],
                    sh_pipelines: None,
                    intermediate: textures.environment_map.texture.id(),
                    sampler: samplers.linear.id(),
                },
            ))
        });
        let sh = sh
            .as_ref()
            .filter(|_| {
                env_map_light.owned_outputs
                    && atmosphere.is_some_and(|owner| {
                        owner.environment_map.id() == env_map_light.image_ids[0]
                    })
            })
            .map(|sh| {
                (
                    [
                        env_map_light.environment_map.texture.id(),
                        env_map_light.diffuse_map.texture.id(),
                    ],
                    sh.bind(
                        &render_device,
                        &pipeline_cache,
                        &textures.environment_map.default_view,
                        &irradiance_map,
                    ),
                )
            });
        commands.entity(entity).insert(GeneratorBindGroups {
            scene_textures: [
                env_map_light.environment_map.texture.id(),
                env_map_light.diffuse_map.texture.id(),
                env_map_light.specular_map.texture.id(),
            ],
            reuse_inputs,
            sh,
            downsampling_first: downsampling_first_bind_group,
            downsampling_second: downsampling_second_bind_group,
            radiance: radiance_bind_groups,
            irradiance: irradiance_bind_group,
            copy: copy_bind_group,
        });
    }
}

/// Helper function to create a storage texture view for a specific mip level
fn create_storage_view(texture: &Texture, mip: u32, _render_device: &RenderDevice) -> TextureView {
    texture.create_view(&TextureViewDescriptor {
        label: Some(format!("storage_view_mip_{mip}").as_str()),
        format: Some(texture.format()),
        dimension: Some(TextureViewDimension::D2Array),
        aspect: TextureAspect::All,
        base_mip_level: mip,
        mip_level_count: Some(1),
        base_array_layer: 0,
        array_layer_count: Some(texture.depth_or_array_layers()),
        usage: Some(TextureUsages::STORAGE_BINDING),
    })
}

/// To ensure compatibility in web browsers, each call returns a unique resource so that multiple missing mip
/// bindings in the same bind-group never alias.
fn create_placeholder_storage_view(render_device: &RenderDevice) -> TextureView {
    let tex = render_device.create_texture(&TextureDescriptor {
        label: Some("lightprobe_placeholder"),
        size: Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 6,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba16Float,
        usage: TextureUsages::STORAGE_BINDING | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });

    tex.create_view(&TextureViewDescriptor::default())
}

#[derive(Resource, Default)]
pub struct DownsampledSceneCubes(bevy_platform::collections::HashSet<Entity>);

pub fn downsampling_system(
    mut downsampled: ResMut<DownsampledSceneCubes>,
    query: Query<(Entity, &GeneratorBindGroups, &RenderEnvironmentMap)>,
    owners: Query<
        Entity,
        bevy_ecs::query::With<crate::atmosphere::environment::AtmosphereEnvironmentMap>,
    >,
    mut reuse: Option<ResMut<AtmosphereEnvironmentReuse>>,
    sh: Option<Res<DiffuseSh>>,
    mut proof: Option<ResMut<AtmosphereFilterReadback>>,
    pipeline_cache: Res<PipelineCache>,
    pipelines: Option<Res<GeneratorPipelines>>,
    mut ctx: RenderContext,
) {
    downsampled.0.clear();
    let Some(pipelines) = pipelines else {
        return;
    };

    let Some(downsample_first_pipeline) =
        pipeline_cache.get_compute_pipeline(pipelines.downsample_first)
    else {
        return;
    };

    let Some(downsample_second_pipeline) =
        pipeline_cache.get_compute_pipeline(pipelines.downsample_second)
    else {
        return;
    };

    let Some(copy_pipeline) = pipeline_cache.get_compute_pipeline(pipelines.copy) else {
        return;
    };

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();

    let single = reuse.is_some()
        && owners.iter().len() == 1
        && query
            .iter()
            .filter(|(_, _, map)| map.scene_cube.is_none())
            .count()
            == 1;
    for (entity, bind_groups, env_map_light) in &query {
        if let Some(scene) = &env_map_light.scene_cube {
            if !env_map_light.owned_outputs
                || !scene.filter_ready(
                    env_map_light.image_ids[0],
                    env_map_light.environment_map.texture.id(),
                )
                || bind_groups.scene_textures
                    != [
                        env_map_light.environment_map.texture.id(),
                        env_map_light.diffuse_map.texture.id(),
                        env_map_light.specular_map.texture.id(),
                    ]
            {
                continue;
            }
            downsampled.0.insert(entity);
        }
        if let Some(cache) = reuse.as_deref_mut()
            && single
            && owners.contains(entity)
            && let Some((epoch, bindings)) = bind_groups.reuse_for(bind_groups.sh_job(
                env_map_light,
                sh.as_deref(),
                &pipeline_cache,
            ))
            && epoch == cache.epoch
            && let (Some(radiance), Some(irradiance)) = (
                pipeline_cache.get_compute_pipeline(pipelines.radiance),
                pipeline_cache.get_compute_pipeline(pipelines.irradiance),
            )
        {
            cache.plan_filter(
                entity,
                bindings,
                [
                    copy_pipeline.id(),
                    downsample_first_pipeline.id(),
                    downsample_second_pipeline.id(),
                    radiance.id(),
                    irradiance.id(),
                ],
            );
            if let Some(proof) = proof.as_deref_mut().filter(|p| p.requested) {
                proof.prepared = Some((entity, epoch, bindings, cache.filter_hit));
            }
            if cache.filter_hit {
                continue;
            }
        }
        // Copy base mip using compute shader with pre-built bind group
        {
            let mut compute_pass =
                ctx.command_encoder()
                    .begin_compute_pass(&ComputePassDescriptor {
                        label: Some("lightprobe_copy"),
                        timestamp_writes: None,
                    });

            let pass_span = diagnostics.pass_span_with_pending_owner(
                &mut compute_pass,
                "lightprobe_copy",
                Some("environment_map_filter"),
            );

            compute_pass.set_pipeline(copy_pipeline);
            compute_pass.set_bind_group(0, &bind_groups.copy, &[]);

            let tex_size = env_map_light.environment_map.texture_descriptor.size;
            let wg_x = tex_size.width.div_ceil(8);
            let wg_y = tex_size.height.div_ceil(8);
            compute_pass.dispatch_workgroups(wg_x, wg_y, 6);

            pass_span.end(&mut compute_pass);
        }

        // First pass - process mips 0-5
        {
            let mut compute_pass =
                ctx.command_encoder()
                    .begin_compute_pass(&ComputePassDescriptor {
                        label: Some("lightprobe_downsampling_first_pass"),
                        timestamp_writes: None,
                    });

            let pass_span = diagnostics.pass_span_with_pending_owner(
                &mut compute_pass,
                "lightprobe_downsampling_first_pass",
                Some("environment_map_filter"),
            );

            compute_pass.set_pipeline(downsample_first_pipeline);
            compute_pass.set_bind_group(0, &bind_groups.downsampling_first, &[]);

            let tex_size = env_map_light.environment_map.texture_descriptor.size;
            let wg_x = tex_size.width.div_ceil(64);
            let wg_y = tex_size.height.div_ceil(64);
            compute_pass.dispatch_workgroups(wg_x, wg_y, 6); // 6 faces

            pass_span.end(&mut compute_pass);
        }

        // Second pass - process mips 6-12
        {
            let mut compute_pass =
                ctx.command_encoder()
                    .begin_compute_pass(&ComputePassDescriptor {
                        label: Some("lightprobe_downsampling_second_pass"),
                        timestamp_writes: None,
                    });

            let pass_span = diagnostics.pass_span_with_pending_owner(
                &mut compute_pass,
                "lightprobe_downsampling_second_pass",
                Some("environment_map_filter"),
            );

            compute_pass.set_pipeline(downsample_second_pipeline);
            compute_pass.set_bind_group(0, &bind_groups.downsampling_second, &[]);

            let tex_size = env_map_light.environment_map.texture_descriptor.size;
            let wg_x = tex_size.width.div_ceil(256);
            let wg_y = tex_size.height.div_ceil(256);
            compute_pass.dispatch_workgroups(wg_x, wg_y, 6);

            pass_span.end(&mut compute_pass);
        }
    }
}

pub fn filtering_system(
    downsampled: Res<DownsampledSceneCubes>,
    query: Query<(Entity, &GeneratorBindGroups, &RenderEnvironmentMap)>,
    mut reuse: Option<ResMut<AtmosphereEnvironmentReuse>>,
    sh: Option<Res<DiffuseSh>>,
    mut proof: Option<ResMut<AtmosphereFilterReadback>>,
    pipeline_cache: Res<PipelineCache>,
    pipelines: Option<Res<GeneratorPipelines>>,
    mut ctx: RenderContext,
) {
    let Some(pipelines) = pipelines else {
        return;
    };

    let Some(radiance_pipeline) = pipeline_cache.get_compute_pipeline(pipelines.radiance) else {
        return;
    };
    let Some(irradiance_pipeline) = pipeline_cache.get_compute_pipeline(pipelines.irradiance)
    else {
        return;
    };

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();

    for (entity, bind_groups, env_map_light) in &query {
        if env_map_light.scene_cube.is_some() && !downsampled.0.contains(&entity) {
            continue;
        }
        let sh_job = bind_groups.sh_job(env_map_light, sh.as_deref(), &pipeline_cache);
        if let Some(cache) = reuse
            .as_deref_mut()
            .filter(|_| env_map_light.scene_cube.is_none())
        {
            if cache.filter_matches(
                entity,
                bind_groups.reuse_for(sh_job),
                radiance_pipeline.id(),
                irradiance_pipeline.id(),
            ) {
                if cache.filter_hit {
                    if let Some(proof) = proof.as_deref_mut().filter(|p| p.requested)
                        && let Some((owner, frame, bindings, true)) = proof.prepared
                        && owner == entity
                        && frame == cache.epoch
                    {
                        proof.observed = Some((
                            entity,
                            frame,
                            bindings,
                            if sh_job.is_some() { "sh2" } else { "cosine" },
                        ));
                    }
                    continue;
                }
            } else {
                cache.filter_hit = false;
                cache.filter_job = None;
            }
        }
        if let Some(proof) = proof.as_deref_mut().filter(|p| p.requested)
            && let Some((owner, epoch, bindings, false)) = proof.prepared
            && owner == entity
            && bind_groups.reuse_for(sh_job) == Some((epoch, bindings))
        {
            // All pipelines are ready and all remaining filter commands below are unconditional.
            proof.observed = Some((
                entity,
                epoch,
                bindings,
                if sh_job.is_some() { "sh2" } else { "cosine" },
            ));
        }
        // Radiance convolution pass
        {
            let mut compute_pass =
                ctx.command_encoder()
                    .begin_compute_pass(&ComputePassDescriptor {
                        label: Some("lightprobe_radiance_map"),
                        timestamp_writes: None,
                    });

            let pass_span = diagnostics.pass_span_with_pending_owner(
                &mut compute_pass,
                "lightprobe_radiance_map",
                Some("environment_map_filter"),
            );

            compute_pass.set_pipeline(radiance_pipeline);

            let base_size = env_map_light.specular_map.texture_descriptor.size.width;

            // Process each mip at different roughness levels
            for (mip, bind_group) in bind_groups.radiance.iter().enumerate() {
                compute_pass.set_bind_group(0, bind_group, &[]);

                // Calculate dispatch size based on mip level
                let mip_size = base_size >> mip;
                let workgroup_count = mip_size.div_ceil(8);

                // Dispatch for all 6 faces
                compute_pass.dispatch_workgroups(workgroup_count, workgroup_count, 6);
            }

            pass_span.end(&mut compute_pass);
        }

        // Both filters publish into the same diffuse array. The ordinary pipeline
        // stays active until every SH stage is ready for this atmosphere source.
        if let Some((stages, group)) = sh_job {
            diffuse_sh::encode(
                &mut ctx,
                stages,
                group,
                env_map_light.diffuse_map.texture_descriptor.size.width,
            );
        } else {
            let mut compute_pass =
                ctx.command_encoder()
                    .begin_compute_pass(&ComputePassDescriptor {
                        label: Some("lightprobe_irradiance_map"),
                        timestamp_writes: None,
                    });

            let irr_span = diagnostics.pass_span_with_pending_owner(
                &mut compute_pass,
                "lightprobe_irradiance_map",
                Some("environment_map_filter"),
            );

            compute_pass.set_pipeline(irradiance_pipeline);
            compute_pass.set_bind_group(0, &bind_groups.irradiance, &[]);

            // 32×32 texture processed with 8×8 workgroups for all 6 faces
            compute_pass.dispatch_workgroups(4, 4, 6);

            irr_span.end(&mut compute_pass);
        }
        if let Some(scene) = &env_map_light.scene_cube {
            scene.finish_filter(ctx.command_encoder());
            continue;
        }
        if let Some(cache) = reuse.as_deref_mut()
            && let Some(publication) = cache.finish_filter()
        {
            complete_on_queue(ctx.command_encoder(), publication);
        }
    }
}

/// System that generates an `EnvironmentMapLight` component based on the `GeneratedEnvironmentMapLight` component
pub fn generate_environment_map_light(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    query: Query<
        (
            Entity,
            &GeneratedEnvironmentMapLight,
            Option<&crate::atmosphere::environment::AtmosphereEnvironmentMap>,
        ),
        Without<EnvironmentMapLight>,
    >,
    proof: Option<Res<AtmosphereFilterReadback>>,
) {
    for (entity, filtered_env_map, atmosphere) in &query {
        let copy_outputs = proof.is_some()
            && atmosphere.is_some_and(|a| a.environment_map == filtered_env_map.environment_map);
        // Validate and fetch the source cubemap so we can size our targets correctly
        let Some(src_image) = images.get(&filtered_env_map.environment_map) else {
            // Texture not ready yet – try again next frame
            continue;
        };

        let base_size = src_image.texture_descriptor.size.width;

        // Sanity checks – square, power-of-two, ≤ 8192
        if src_image.texture_descriptor.size.height != base_size
            || !base_size.is_power_of_two()
            || base_size > 8192
        {
            panic!(
                "GeneratedEnvironmentMapLight source cubemap must be square power-of-two ≤ 8192, got {}×{}",
                base_size, src_image.texture_descriptor.size.height
            );
        }

        let mip_count = compute_mip_count(base_size);

        // Create a placeholder for the irradiance map
        let mut diffuse = Image::new_fill(
            Extent3d {
                width: 32,
                height: 32,
                depth_or_array_layers: 6,
            },
            TextureDimension::D2,
            &[0; 8],
            TextureFormat::Rgba16Float,
            RenderAssetUsages::all(),
        );

        diffuse.texture_descriptor.label = Some("mundus.lighting/environment/diffuse");
        diffuse.texture_descriptor.usage =
            TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING;

        if copy_outputs {
            diffuse.texture_descriptor.usage |= TextureUsages::COPY_SRC;
        }
        diffuse.texture_view_descriptor = Some(TextureViewDescriptor {
            dimension: Some(TextureViewDimension::Cube),
            ..Default::default()
        });

        let diffuse_handle = images.add(diffuse);

        // Create a placeholder for the specular map. It matches the input cubemap resolution.
        let mut specular = Image::new_fill(
            Extent3d {
                width: base_size,
                height: base_size,
                depth_or_array_layers: 6,
            },
            TextureDimension::D2,
            &[0; 8],
            TextureFormat::Rgba16Float,
            RenderAssetUsages::all(),
        );

        // Set up for mipmaps
        specular.texture_descriptor.label = Some("mundus.lighting/environment/specular");
        specular.texture_descriptor.usage =
            TextureUsages::TEXTURE_BINDING | TextureUsages::STORAGE_BINDING;
        if copy_outputs {
            specular.texture_descriptor.usage |= TextureUsages::COPY_SRC;
        }
        specular.texture_descriptor.mip_level_count = mip_count;

        // When setting mip_level_count, we need to allocate appropriate data size
        // For GPU-generated mipmaps, we can set data to None since the GPU will generate the data
        specular.data = None;

        specular.texture_view_descriptor = Some(TextureViewDescriptor {
            dimension: Some(TextureViewDimension::Cube),
            mip_level_count: Some(mip_count),
            ..Default::default()
        });

        let specular_handle = images.add(specular);

        // Add the EnvironmentMapLight component with the placeholder handles
        commands.entity(entity).insert((
            GeneratedTargets([
                filtered_env_map.environment_map.id(),
                diffuse_handle.id(),
                specular_handle.id(),
            ]),
            EnvironmentMapLight {
                diffuse_map: diffuse_handle,
                specular_map: specular_handle,
                intensity: filtered_env_map.intensity,
                rotation: filtered_env_map.rotation,
                affects_lightmapped_mesh_diffuse: filtered_env_map.affects_lightmapped_mesh_diffuse,
            },
        ));
    }
}

impl SyncComponent<RenderApp, EnvironmentMapGenerationPlugin> for GeneratedEnvironmentMapLight {
    type Target = RenderEnvironmentMap;
}
