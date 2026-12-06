mod readback;

pub use readback::{ScreenSpaceAmbientOcclusionImage, ScreenSpaceAmbientOcclusionReadback};

use bevy_app::{App, Plugin};
use bevy_asset::{embedded_asset, load_embedded_asset, Handle};
use bevy_camera::{Camera, Camera3d, Projection};
use bevy_core_pipeline::{
    prepass::{DepthPrepass, NormalPrepass, ViewPrepassTextures},
    schedule::{Core3d, Core3dSystems},
};
use bevy_derive::Deref;
use bevy_diagnostic::FrameCount;
use bevy_ecs::{
    prelude::{Component, Entity},
    query::{Has, Or, With},
    reflect::ReflectComponent,
    resource::Resource,
    schedule::IntoScheduleConfigs,
    system::{Commands, Local, Query, Res, ResMut},
    world::{FromWorld, World},
};
use bevy_image::ToExtents;
use bevy_math::UVec2;
use bevy_reflect::{std_traits::ReflectDefault, Reflect};
use bevy_render::{
    camera::{ExtractedCamera, TemporalJitter},
    diagnostic::RecordDiagnostics,
    extract_component::ExtractComponent,
    globals::{GlobalsBuffer, GlobalsUniform},
    render_resource::{
        binding_types::{
            sampler, texture_2d, texture_depth_2d, texture_storage_2d, uniform_buffer,
        },
        *,
    },
    renderer::{RenderAdapter, RenderContext, RenderDevice, RenderQueue, ViewQuery},
    sync_component::SyncComponentPlugin,
    sync_world::RenderEntity,
    texture::{CachedTexture, TextureCache},
    view::{ExtractedView, Msaa, ViewUniform, ViewUniformOffset, ViewUniforms},
    Extract, ExtractSchedule, GpuResourceAppExt, Render, RenderApp, RenderSystems,
};
use bevy_shader::{load_shader_library, Shader, ShaderDefVal};
use bevy_utils::prelude::default;
use core::mem;
use std::sync::OnceLock;
use tracing::{error, info, warn};

/// Plugin for screen space ambient occlusion.
pub struct ScreenSpaceAmbientOcclusionPlugin;

/// Opt in to cooperative guide loading in the depth-derived half-resolution AO resolve.
#[derive(Resource)]
pub struct TileDepthAoReconstructionGuides;

impl ScreenSpaceAmbientOcclusionPlugin {
    /// Returns whether the device meets the renderer's storage texture requirement.
    pub fn is_supported(device: &RenderDevice) -> bool {
        device.limits().max_storage_textures_per_shader_stage >= 5
    }
}

impl Plugin for ScreenSpaceAmbientOcclusionPlugin {
    fn build(&self, app: &mut App) {
        load_shader_library!(app, "utils.wesl");
        load_shader_library!(app, "geometry_normals.wesl");

        embedded_asset!(app, "preprocess_depth.wesl");
        embedded_asset!(app, "ssao.wesl");
        embedded_asset!(app, "spatial_denoise.wesl");
        embedded_asset!(app, "reconstruct_half.wesl");

        app.add_plugins((
            SyncComponentPlugin::<ScreenSpaceAmbientOcclusion>::default(),
            SyncComponentPlugin::<DepthDerivedAmbientOcclusion>::default(),
        ));
    }

    fn finish(&self, app: &mut App) {
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        if !Self::is_supported(render_app.world().resource::<RenderDevice>()) {
            warn!(
                "ScreenSpaceAmbientOcclusionPlugin not loaded. GPU lacks support: Limits::max_storage_textures_per_shader_stage is less than 5."
            );
            return;
        }

        render_app
            .init_gpu_resource::<SsaoPipelines>()
            .init_gpu_resource::<SpecializedComputePipelines<SsaoPipelines>>()
            .add_systems(ExtractSchedule, extract_ssao_settings)
            .add_systems(
                Render,
                (
                    prepare_ssao_pipelines.in_set(RenderSystems::Prepare),
                    prepare_ssao_textures.in_set(RenderSystems::PrepareResources),
                    prepare_ssao_bind_groups.in_set(RenderSystems::PrepareBindGroups),
                ),
            );

        render_app.add_systems(
            Core3d,
            ssao.after(Core3dSystems::Prepass)
                .before(Core3dSystems::MainPass),
        );
    }
}

/// Component to apply screen space ambient occlusion to a 3d camera.
///
/// Screen space ambient occlusion (SSAO) approximates small-scale,
/// local occlusion of _indirect_ diffuse light between objects, based on what's visible on-screen.
/// SSAO does not apply to direct lighting, such as point or directional lights.
///
/// This darkens creases, e.g. on staircases, and gives nice contact shadows
/// where objects meet, giving entities a more "grounded" feel.
///
/// # Usage Notes
///
/// Requires that you add [`ScreenSpaceAmbientOcclusionPlugin`] to your app.
///
/// It strongly recommended that you use SSAO in conjunction with
/// TAA (`TemporalAntiAliasing`).
/// Doing so greatly reduces SSAO noise.
///
/// SSAO is not supported on `WebGL2`, and is not currently supported on `WebGPU`.
#[derive(Component, ExtractComponent, Reflect, PartialEq, Clone, Debug)]
#[reflect(Component, Debug, Default, PartialEq, Clone)]
#[require(DepthPrepass, NormalPrepass)]
#[extract_component_sync_target((Self, ExtractedSsaoSettings, ScreenSpaceAmbientOcclusionResources, SsaoPipelineId, SsaoBindGroups))]
#[doc(alias = "Ssao")]
#[extract_app(RenderApp)]
pub struct ScreenSpaceAmbientOcclusion {
    /// Quality of the SSAO effect.
    pub quality_level: ScreenSpaceAmbientOcclusionQualityLevel,
    /// Resolution at which the visibility mask is evaluated.
    pub resolution: ScreenSpaceAmbientOcclusionResolution,
    /// Maximum sample distance, in view-space units.
    ///
    /// Use larger values for broader occlusion. This can increase haloing and noise.
    /// This value must be greater than `0.0`.
    /// Defaults to `0.7285`.
    ///
    /// To disable SSAO, remove [`ScreenSpaceAmbientOcclusion`] from the camera instead.
    pub radius: f32,
    /// A constant estimated thickness of objects.
    ///
    /// This value is used to decide how far behind an object a ray of light needs to be in order
    /// to pass behind it. Any ray closer than that will be occluded.
    pub constant_object_thickness: f32,
}

const DEFAULT_SSAO_RADIUS: f32 = 0.5 * 1.457;

impl Default for ScreenSpaceAmbientOcclusion {
    fn default() -> Self {
        Self {
            quality_level: ScreenSpaceAmbientOcclusionQualityLevel::default(),
            resolution: ScreenSpaceAmbientOcclusionResolution::Full,
            radius: DEFAULT_SSAO_RADIUS,
            constant_object_thickness: 0.25,
        }
    }
}

/// Half-resolution VBAO using geometric normals from perspective depth.
#[derive(Component, ExtractComponent, Clone)]
#[require(DepthPrepass)]
#[extract_component_sync_target((Self, ExtractedSsaoSettings, ScreenSpaceAmbientOcclusionResources, SsaoPipelineId, SsaoBindGroups))]
#[extract_app(RenderApp)]
pub struct DepthDerivedAmbientOcclusion(ScreenSpaceAmbientOcclusion);

impl DepthDerivedAmbientOcclusion {
    pub fn half(settings: ScreenSpaceAmbientOcclusion) -> Self {
        Self(ScreenSpaceAmbientOcclusion {
            resolution: ScreenSpaceAmbientOcclusionResolution::Half,
            ..settings
        })
    }
}

/// Render settings shared by both half-resolution normal sources.
#[doc(hidden)]
#[derive(Component, Deref)]
pub struct ExtractedSsaoSettings {
    #[deref]
    settings: ScreenSpaceAmbientOcclusion,
    depth_normals: bool,
}

/// Evaluation resolution for the VBAO pass. The receiver texture stays full size.
#[derive(Reflect, PartialEq, Eq, Hash, Clone, Copy, Default, Debug)]
#[reflect(PartialEq, Hash, Clone, Default)]
pub enum ScreenSpaceAmbientOcclusionResolution {
    /// Full viewport resolution and the existing spatial denoiser.
    #[default]
    Full,
    /// One sample per 2×2 viewport pixels, with depth and normal reconstruction.
    Half,
}

impl ScreenSpaceAmbientOcclusionResolution {
    fn evaluation_size(self, size: UVec2) -> UVec2 {
        match self {
            Self::Full => size,
            Self::Half => UVec2::new(size.x.div_ceil(2), size.y.div_ceil(2)),
        }
    }
}

#[derive(Clone, Copy, ShaderType)]
struct SsaoSettingsUniform {
    radius: f32,
    constant_object_thickness: f32,
}

#[derive(Reflect, PartialEq, Eq, Hash, Clone, Copy, Default, Debug)]
#[reflect(PartialEq, Hash, Clone, Default)]
pub enum ScreenSpaceAmbientOcclusionQualityLevel {
    Low,
    Medium,
    #[default]
    High,
    Ultra,
    Custom {
        /// Higher slice count means less noise, but worse performance.
        slice_count: u32,
        /// Samples per slice side is also tweakable, but recommended to be left at 2 or 3.
        samples_per_slice_side: u32,
    },
}

impl ScreenSpaceAmbientOcclusionQualityLevel {
    /// Slice count and samples per side used to specialize the AO pipeline.
    pub fn sample_counts(&self) -> (u32, u32) {
        match self {
            Self::Low => (1, 2),    // 4 spp (1 * (2 * 2)), plus optional temporal samples
            Self::Medium => (2, 2), // 8 spp (2 * (2 * 2)), plus optional temporal samples
            Self::High => (3, 3),   // 18 spp (3 * (3 * 2)), plus optional temporal samples
            Self::Ultra => (9, 3),  // 54 spp (9 * (3 * 2)), plus optional temporal samples
            Self::Custom {
                slice_count: slices,
                samples_per_slice_side,
            } => (*slices, *samples_per_slice_side),
        }
    }
}

/// Request-only receipt for diagnostics sampling the actual resolved AO texture.
#[cfg(feature = "render-debug")]
#[derive(Resource)]
pub struct AmbientOcclusionDiagnostic {
    /// The main view being sampled.
    pub view: bevy_render::view::RetainedViewEntity,
    /// Frame that encoded the resolve, if the producer ran.
    pub encoded_frame: Option<u32>,
}

fn ssao(
    view: ViewQuery<(
        &ExtractedCamera,
        &SsaoPipelineId,
        &SsaoBindGroups,
        &ViewUniformOffset,
        &ExtractedView,
        &ScreenSpaceAmbientOcclusionResources,
    )>,
    pipelines: Res<SsaoPipelines>,
    pipeline_cache: Res<PipelineCache>,
    readback: Option<Res<ScreenSpaceAmbientOcclusionReadback>>,
    render_frame: Res<FrameCount>,
    #[cfg(feature = "render-debug")] diagnostic: Option<ResMut<AmbientOcclusionDiagnostic>>,
    mut ctx: RenderContext,
) {
    let (camera, pipeline_id, bind_groups, view_uniform_offset, view, resources) =
        view.into_inner();

    let resolve_id = match bind_groups.resolution {
        ScreenSpaceAmbientOcclusionResolution::Full => Some(pipelines.spatial_denoise_pipeline),
        ScreenSpaceAmbientOcclusionResolution::Half => pipelines.reconstruct_half_pipeline
            [usize::from(bind_groups.depth_normals)]
        .get()
        .copied(),
    };
    let (
        Some(camera_size),
        Some(preprocess_depth_pipeline),
        Some(resolve_pipeline),
        Some(ssao_pipeline),
    ) = (
        camera.physical_viewport_size,
        pipeline_cache.get_compute_pipeline(pipelines.preprocess_depth_pipeline),
        resolve_id.and_then(|id| pipeline_cache.get_compute_pipeline(id)),
        pipeline_cache.get_compute_pipeline(pipeline_id.0),
    )
    else {
        return;
    };

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let time_span = diagnostics.time_span(ctx.command_encoder(), "ssao");

    let command_encoder = ctx.command_encoder();
    command_encoder.push_debug_group("ssao");

    let depth_span = diagnostics.time_span(command_encoder, "ssao_depth_preprocess");
    {
        let mut preprocess_depth_pass =
            command_encoder.begin_compute_pass(&ComputePassDescriptor {
                label: Some("ssao_preprocess_depth"),
                timestamp_writes: None,
            });
        preprocess_depth_pass.set_pipeline(preprocess_depth_pipeline);
        preprocess_depth_pass.set_bind_group(0, &bind_groups.preprocess_depth_bind_group, &[]);
        preprocess_depth_pass.set_bind_group(
            1,
            &bind_groups.common_bind_group,
            &[view_uniform_offset.offset],
        );
        preprocess_depth_pass.dispatch_workgroups(
            camera_size.x.div_ceil(16),
            camera_size.y.div_ceil(16),
            1,
        );
    }
    depth_span.end(command_encoder);

    let evaluation_size = bind_groups.resolution.evaluation_size(camera_size);
    let evaluation_span = diagnostics.time_span(command_encoder, "ssao_evaluate");
    {
        let mut ssao_pass = command_encoder.begin_compute_pass(&ComputePassDescriptor {
            label: Some("ssao"),
            timestamp_writes: None,
        });
        ssao_pass.set_pipeline(ssao_pipeline);
        ssao_pass.set_bind_group(0, &bind_groups.ssao_bind_group, &[]);
        ssao_pass.set_bind_group(
            1,
            &bind_groups.common_bind_group,
            &[view_uniform_offset.offset],
        );
        ssao_pass.dispatch_workgroups(
            evaluation_size.x.div_ceil(8),
            evaluation_size.y.div_ceil(8),
            1,
        );
    }
    evaluation_span.end(command_encoder);

    let resolve_label = match bind_groups.resolution {
        ScreenSpaceAmbientOcclusionResolution::Full => "ssao_spatial_denoise",
        ScreenSpaceAmbientOcclusionResolution::Half => "ssao_reconstruct_half",
    };
    let resolve_span = diagnostics.time_span(command_encoder, resolve_label);
    {
        let mut resolve_pass = command_encoder.begin_compute_pass(&ComputePassDescriptor {
            label: Some(resolve_label),
            timestamp_writes: None,
        });
        resolve_pass.set_pipeline(resolve_pipeline);
        resolve_pass.set_bind_group(0, &bind_groups.resolve_bind_group, &[]);
        resolve_pass.set_bind_group(
            1,
            &bind_groups.common_bind_group,
            &[view_uniform_offset.offset],
        );
        resolve_pass.dispatch_workgroups(camera_size.x.div_ceil(8), camera_size.y.div_ceil(8), 1);
    }
    resolve_span.end(command_encoder);

    command_encoder.pop_debug_group();
    time_span.end(ctx.command_encoder());
    #[cfg(feature = "render-debug")]
    if let Some(mut diagnostic) = diagnostic
        && diagnostic.view == view.retained_view_entity
    {
        diagnostic.encoded_frame = Some(render_frame.0);
    }
    if let Some(readback) = readback {
        let guides = match &resources.intermediate {
            SsaoIntermediate::Half {
                samples,
                normal_probe: Some(normals),
            } => Some(readback::GuideTextures {
                depth: &resources.preprocessed_depth_texture.texture,
                normals: &normals.texture,
                half_samples: &samples.texture,
            }),
            _ => None,
        };
        readback.capture(
            view,
            render_frame.0,
            &resources.screen_space_ambient_occlusion_texture.texture,
            guides,
            &mut ctx,
        );
    }
}

#[derive(Resource)]
struct SsaoPipelines {
    preprocess_depth_pipeline: CachedComputePipelineId,
    spatial_denoise_pipeline: CachedComputePipelineId,
    reconstruct_half_pipeline: [OnceLock<CachedComputePipelineId>; 2],

    common_bind_group_layout: BindGroupLayoutDescriptor,
    preprocess_depth_bind_group_layout: BindGroupLayoutDescriptor,
    ssao_bind_group_layout: BindGroupLayoutDescriptor,
    half_ssao_bind_group_layout: [BindGroupLayoutDescriptor; 2],
    spatial_denoise_bind_group_layout: BindGroupLayoutDescriptor,
    reconstruct_half_bind_group_layout: [BindGroupLayoutDescriptor; 2],

    hilbert_index_lut: TextureView,
    point_clamp_sampler: Sampler,
    linear_clamp_sampler: Sampler,

    shader: Handle<Shader>,
    reconstruct_half_shader: Handle<Shader>,
    depth_format: TextureFormat,
    capture_guides: bool,
    tile_depth_reconstruction_guides: bool,
}

impl FromWorld for SsaoPipelines {
    fn from_world(world: &mut World) -> Self {
        let render_device = world.resource::<RenderDevice>();
        let render_queue = world.resource::<RenderQueue>();
        let pipeline_cache = world.resource::<PipelineCache>();
        let capture_guides = world
            .get_resource::<ScreenSpaceAmbientOcclusionReadback>()
            .is_some_and(ScreenSpaceAmbientOcclusionReadback::guides_enabled);
        let tile_depth_reconstruction_guides =
            world.contains_resource::<TileDepthAoReconstructionGuides>();

        // Detect the depth format support
        let render_adapter = world.resource::<RenderAdapter>();
        let depth_format = if render_adapter
            .get_texture_format_features(TextureFormat::R16Float)
            .allowed_usages
            .contains(TextureUsages::STORAGE_BINDING)
        {
            TextureFormat::R16Float
        } else {
            TextureFormat::R32Float
        };

        let hilbert_index_lut = render_device
            .create_texture_with_data(
                render_queue,
                &(TextureDescriptor {
                    label: Some("mundus.lighting/ao/hilbert_lut"),
                    size: Extent3d {
                        width: HILBERT_WIDTH as u32,
                        height: HILBERT_WIDTH as u32,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format: TextureFormat::R16Uint,
                    usage: TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                }),
                TextureDataOrder::default(),
                bytemuck::cast_slice(&generate_hilbert_index_lut()),
            )
            .create_view(&TextureViewDescriptor::default());

        let point_clamp_sampler = render_device.create_sampler(&SamplerDescriptor {
            min_filter: FilterMode::Nearest,
            mag_filter: FilterMode::Nearest,
            mipmap_filter: MipmapFilterMode::Nearest,
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            ..Default::default()
        });
        let linear_clamp_sampler = render_device.create_sampler(&SamplerDescriptor {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::Nearest,
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            ..Default::default()
        });

        let common_bind_group_layout = BindGroupLayoutDescriptor::new(
            "ssao_common_bind_group_layout",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::COMPUTE,
                (
                    sampler(SamplerBindingType::NonFiltering),
                    sampler(SamplerBindingType::Filtering),
                    uniform_buffer::<ViewUniform>(true),
                ),
            ),
        );

        let preprocess_depth_bind_group_layout = BindGroupLayoutDescriptor::new(
            "ssao_preprocess_depth_bind_group_layout",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::COMPUTE,
                (
                    texture_depth_2d(),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                ),
            ),
        );

        let ssao_bind_group_layout = BindGroupLayoutDescriptor::new(
            "ssao_ssao_bind_group_layout",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::COMPUTE,
                (
                    texture_2d(TextureSampleType::Float { filterable: true }),
                    texture_2d(TextureSampleType::Float { filterable: false }),
                    texture_2d(TextureSampleType::Uint),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                    texture_storage_2d(TextureFormat::R32Uint, StorageTextureAccess::WriteOnly),
                    uniform_buffer::<GlobalsUniform>(false),
                    uniform_buffer::<SsaoSettingsUniform>(false),
                ),
            ),
        );
        let half_ssao_bind_group_layout = BindGroupLayoutDescriptor::new(
            "ssao_half_evaluation_bind_group_layout",
            &BindGroupLayoutEntries::with_indices(
                ShaderStages::COMPUTE,
                (
                    (0, texture_2d(TextureSampleType::Float { filterable: true })),
                    (
                        1,
                        texture_2d(TextureSampleType::Float { filterable: false }),
                    ),
                    (2, texture_2d(TextureSampleType::Uint)),
                    (
                        3,
                        texture_storage_2d(
                            TextureFormat::Rg32Uint,
                            StorageTextureAccess::WriteOnly,
                        ),
                    ),
                    (5, uniform_buffer::<GlobalsUniform>(false)),
                    (6, uniform_buffer::<SsaoSettingsUniform>(false)),
                ),
            ),
        );

        let spatial_denoise_bind_group_layout = BindGroupLayoutDescriptor::new(
            "ssao_spatial_denoise_bind_group_layout",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::COMPUTE,
                (
                    texture_2d(TextureSampleType::Float { filterable: false }),
                    texture_2d(TextureSampleType::Uint),
                    texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
                ),
            ),
        );
        let mut resolve_entries = BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                texture_2d(TextureSampleType::Uint),
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_storage_2d(depth_format, StorageTextureAccess::WriteOnly),
            ),
        )
        .to_vec();
        if capture_guides {
            resolve_entries.push(
                texture_storage_2d(TextureFormat::R32Uint, StorageTextureAccess::WriteOnly)
                    .into_bind_group_layout_entry_builder()
                    .build(4, ShaderStages::COMPUTE),
            );
        }
        let reconstruct_half_bind_group_layout = BindGroupLayoutDescriptor::new(
            "ssao_reconstruct_half_bind_group_layout",
            &resolve_entries,
        );
        let depth_variant = |layout: &BindGroupLayoutDescriptor, binding, label| {
            let mut entries = layout.entries.clone();
            *entries
                .iter_mut()
                .find(|entry| entry.binding == binding)
                .unwrap() = texture_depth_2d()
                .into_bind_group_layout_entry_builder()
                .build(binding, ShaderStages::COMPUTE);
            BindGroupLayoutDescriptor::new(label, &entries)
        };
        let half_depth_normals_layout = depth_variant(
            &half_ssao_bind_group_layout,
            1,
            "ssao_half_depth_normals_layout",
        );
        let resolve_depth_normals_layout = depth_variant(
            &reconstruct_half_bind_group_layout,
            2,
            "ssao_resolve_depth_normals_layout",
        );

        let mut shader_defs = Vec::new();
        if depth_format == TextureFormat::R16Float {
            shader_defs.push("USE_R16FLOAT".into());
        }

        let preprocess_depth_pipeline =
            pipeline_cache.queue_compute_pipeline(ComputePipelineDescriptor {
                label: Some("ssao_preprocess_depth_pipeline".into()),
                layout: vec![
                    preprocess_depth_bind_group_layout.clone(),
                    common_bind_group_layout.clone(),
                ],
                shader: load_embedded_asset!(world, "preprocess_depth.wesl"),
                shader_defs: shader_defs.clone(),
                ..default()
            });

        let spatial_denoise_pipeline =
            pipeline_cache.queue_compute_pipeline(ComputePipelineDescriptor {
                label: Some("ssao_spatial_denoise_pipeline".into()),
                layout: vec![
                    spatial_denoise_bind_group_layout.clone(),
                    common_bind_group_layout.clone(),
                ],
                shader: load_embedded_asset!(world, "spatial_denoise.wesl"),
                shader_defs,
                ..default()
            });

        Self {
            preprocess_depth_pipeline,
            spatial_denoise_pipeline,
            reconstruct_half_pipeline: Default::default(),

            common_bind_group_layout,
            preprocess_depth_bind_group_layout,
            ssao_bind_group_layout,
            half_ssao_bind_group_layout: [half_ssao_bind_group_layout, half_depth_normals_layout],
            spatial_denoise_bind_group_layout,
            reconstruct_half_bind_group_layout: [
                reconstruct_half_bind_group_layout,
                resolve_depth_normals_layout,
            ],

            hilbert_index_lut,
            point_clamp_sampler,
            linear_clamp_sampler,

            shader: load_embedded_asset!(world, "ssao.wesl"),
            reconstruct_half_shader: load_embedded_asset!(world, "reconstruct_half.wesl"),
            depth_format,
            capture_guides,
            tile_depth_reconstruction_guides,
        }
    }
}

#[derive(PartialEq, Eq, Hash, Clone)]
struct SsaoPipelineKey {
    quality_level: ScreenSpaceAmbientOcclusionQualityLevel,
    resolution: ScreenSpaceAmbientOcclusionResolution,
    temporal_jitter: bool,
    depth_normals: bool,
}

impl SpecializedComputePipeline for SsaoPipelines {
    type Key = SsaoPipelineKey;

    fn specialize(&self, key: Self::Key) -> ComputePipelineDescriptor {
        let (slice_count, samples_per_slice_side) = key.quality_level.sample_counts();

        let mut shader_defs = vec![
            ShaderDefVal::Int("SLICE_COUNT".into(), slice_count as i32),
            ShaderDefVal::Int(
                "SAMPLES_PER_SLICE_SIDE".into(),
                samples_per_slice_side as i32,
            ),
        ];

        if key.temporal_jitter {
            shader_defs.push("TEMPORAL_JITTER".into());
        }

        if self.depth_format == TextureFormat::R16Float {
            shader_defs.push("USE_R16FLOAT".into());
        }

        let evaluation_layout = match key.resolution {
            ScreenSpaceAmbientOcclusionResolution::Full => &self.ssao_bind_group_layout,
            ScreenSpaceAmbientOcclusionResolution::Half => {
                shader_defs.push("HALF_RESOLUTION".into());
                if key.depth_normals {
                    shader_defs.push("AO_DEPTH_NORMALS".into());
                }
                &self.half_ssao_bind_group_layout[usize::from(key.depth_normals)]
            }
        };
        ComputePipelineDescriptor {
            label: Some("ssao_ssao_pipeline".into()),
            layout: vec![
                evaluation_layout.clone(),
                self.common_bind_group_layout.clone(),
            ],
            shader: self.shader.clone(),
            shader_defs,
            ..default()
        }
    }
}

fn extract_ssao_settings(
    mut commands: Commands,
    cameras: Extract<
        Query<
            (
                RenderEntity,
                &Camera,
                &Msaa,
                Option<&ScreenSpaceAmbientOcclusion>,
                Option<&DepthDerivedAmbientOcclusion>,
                Option<&Projection>,
                Has<NormalPrepass>,
            ),
            (
                With<Camera3d>,
                With<DepthPrepass>,
                Or<(
                    With<ScreenSpaceAmbientOcclusion>,
                    With<DepthDerivedAmbientOcclusion>,
                )>,
            ),
        >,
    >,
) {
    for (entity, camera, msaa, prepass_ao, depth_ao, projection, has_normals) in &cameras {
        if *msaa != Msaa::Off {
            error!(
                "SSAO is being used which requires Msaa::Off, but Msaa is currently set to Msaa::{:?}",
                *msaa
            );
            continue;
        }
        let mut entity_commands = commands
            .get_entity(entity)
            .expect("SSAO entity wasn't synced.");
        let selected = if has_normals {
            prepass_ao.map(|settings| (settings, false))
        } else {
            None
        }
        .or_else(|| {
            depth_ao
                .filter(|_| matches!(projection, Some(Projection::Perspective(_))))
                .map(|ao| (&ao.0, true))
        });
        if let Some((settings, depth_normals)) = selected.filter(|_| camera.is_active) {
            if depth_normals {
                entity_commands.remove::<ScreenSpaceAmbientOcclusion>();
            } else {
                entity_commands.insert(settings.clone());
            }
            entity_commands.insert(ExtractedSsaoSettings {
                settings: settings.clone(),
                depth_normals,
            });
        } else {
            entity_commands.remove::<(
                ScreenSpaceAmbientOcclusion,
                ExtractedSsaoSettings,
                ScreenSpaceAmbientOcclusionResources,
                SsaoPipelineId,
                SsaoBindGroups,
            )>();
        }
    }
}

#[derive(Component)]
pub struct ScreenSpaceAmbientOcclusionResources {
    preprocessed_depth_texture: CachedTexture,
    intermediate: SsaoIntermediate,
    pub screen_space_ambient_occlusion_texture: CachedTexture,
    settings_buffer: Buffer,
}

enum SsaoIntermediate {
    Full {
        ssao_noisy: CachedTexture,
        depth_differences: CachedTexture,
    },
    Half {
        samples: CachedTexture,
        normal_probe: Option<CachedTexture>,
    },
}

fn prepare_ssao_textures(
    mut commands: Commands,
    mut texture_cache: ResMut<TextureCache>,
    render_device: Res<RenderDevice>,
    pipelines: Res<SsaoPipelines>,
    readback: Option<Res<ScreenSpaceAmbientOcclusionReadback>>,
    views: Query<(Entity, &ExtractedCamera, &ExtractedSsaoSettings)>,
) {
    for (entity, camera, ssao_settings) in &views {
        let Some(physical_viewport_size) = camera.physical_viewport_size else {
            continue;
        };
        let size = physical_viewport_size.to_extents();
        let capture_guides = pipelines.capture_guides
            && ssao_settings.resolution == ScreenSpaceAmbientOcclusionResolution::Half;
        let guide_usage = if capture_guides {
            TextureUsages::COPY_SRC
        } else {
            TextureUsages::empty()
        };

        let preprocessed_depth_texture = texture_cache.get(
            &render_device,
            TextureDescriptor {
                label: Some("mundus.lighting/ao/depth_pyramid"),
                size,
                mip_level_count: 5,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: pipelines.depth_format,
                usage: TextureUsages::STORAGE_BINDING
                    | TextureUsages::TEXTURE_BINDING
                    | guide_usage,
                view_formats: &[],
            },
        );

        let mut texture = |label: &'static str, size, format, extra_usage| {
            texture_cache.get(
                &render_device,
                TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format,
                    usage: TextureUsages::STORAGE_BINDING
                        | TextureUsages::TEXTURE_BINDING
                        | extra_usage,
                    view_formats: &[],
                },
            )
        };
        let intermediate = match ssao_settings.resolution {
            ScreenSpaceAmbientOcclusionResolution::Full => SsaoIntermediate::Full {
                ssao_noisy: texture(
                    "mundus.lighting/ao/full_noisy",
                    size,
                    pipelines.depth_format,
                    TextureUsages::empty(),
                ),
                depth_differences: texture(
                    "mundus.lighting/ao/full_depth_differences",
                    size,
                    TextureFormat::R32Uint,
                    TextureUsages::empty(),
                ),
            },
            ScreenSpaceAmbientOcclusionResolution::Half => SsaoIntermediate::Half {
                samples: texture(
                    "mundus.lighting/ao/half_samples",
                    ssao_settings
                        .resolution
                        .evaluation_size(physical_viewport_size)
                        .to_extents(),
                    TextureFormat::Rg32Uint,
                    guide_usage,
                ),
                normal_probe: capture_guides.then(|| {
                    texture(
                        "ssao_center_normals_probe",
                        size,
                        TextureFormat::R32Uint,
                        TextureUsages::COPY_SRC,
                    )
                }),
            },
        };
        // The steady-state texture keeps its original usage flags.
        let copy_usage = if readback.is_some() {
            TextureUsages::COPY_SRC
        } else {
            TextureUsages::empty()
        };
        let ssao_texture = texture(
            "mundus.lighting/ao/visibility",
            size,
            pipelines.depth_format,
            copy_usage,
        );

        let mut settings_uniform_buffer = encase::UniformBuffer::new(Vec::new());
        settings_uniform_buffer
            .write(&SsaoSettingsUniform {
                radius: ssao_settings.radius,
                constant_object_thickness: ssao_settings.constant_object_thickness,
            })
            .unwrap();

        let settings_buffer = render_device.create_buffer_with_data(&BufferInitDescriptor {
            label: Some("mundus.lighting/ao/settings"),
            contents: settings_uniform_buffer.as_ref(),
            usage: BufferUsages::UNIFORM,
        });

        commands
            .entity(entity)
            .insert(ScreenSpaceAmbientOcclusionResources {
                preprocessed_depth_texture,
                intermediate,
                screen_space_ambient_occlusion_texture: ssao_texture,
                settings_buffer,
            });
    }
}

/// A render world component that holds the cached pipeline id for Ssao.
#[derive(Component)]
pub struct SsaoPipelineId(pub CachedComputePipelineId);

fn prepare_ssao_pipelines(
    mut commands: Commands,
    pipeline_cache: Res<PipelineCache>,
    mut pipelines: ResMut<SpecializedComputePipelines<SsaoPipelines>>,
    pipeline: Res<SsaoPipelines>,
    views: Query<(Entity, &ExtractedSsaoSettings, Has<TemporalJitter>)>,
) {
    for (entity, ssao_settings, temporal_jitter) in &views {
        let geometry = usize::from(ssao_settings.depth_normals);
        if ssao_settings.resolution == ScreenSpaceAmbientOcclusionResolution::Half {
            pipeline.reconstruct_half_pipeline[geometry].get_or_init(|| {
                let mut shader_defs = Vec::new();
                if pipeline.depth_format == TextureFormat::R16Float {
                    shader_defs.push("USE_R16FLOAT".into());
                }
                if pipeline.capture_guides {
                    shader_defs.push("AO_GUIDES".into());
                }
                if ssao_settings.depth_normals {
                    shader_defs.push("AO_DEPTH_NORMALS".into());
                    if pipeline.tile_depth_reconstruction_guides {
                        shader_defs.push("AO_TILED_GUIDES".into());
                    }
                }
                pipeline_cache.queue_compute_pipeline(ComputePipelineDescriptor {
                    label: Some("ssao_reconstruct_half_pipeline".into()),
                    layout: vec![
                        pipeline.reconstruct_half_bind_group_layout[geometry].clone(),
                        pipeline.common_bind_group_layout.clone(),
                    ],
                    shader: pipeline.reconstruct_half_shader.clone(),
                    shader_defs,
                    ..default()
                })
            });
        }
        let pipeline_id = pipelines.specialize(
            &pipeline_cache,
            &pipeline,
            SsaoPipelineKey {
                quality_level: ssao_settings.quality_level,
                resolution: ssao_settings.resolution,
                temporal_jitter,
                depth_normals: ssao_settings.depth_normals,
            },
        );

        commands.entity(entity).insert(SsaoPipelineId(pipeline_id));
    }
}

/// A render world component that stores the bind groups necessary to perform
/// Screen Space Ambient Occlusion.
///
/// This is stored on each view.
#[derive(Component)]
pub struct SsaoBindGroups {
    pub common_bind_group: BindGroup,
    pub preprocess_depth_bind_group: BindGroup,
    pub ssao_bind_group: BindGroup,
    pub resolve_bind_group: BindGroup,
    resolution: ScreenSpaceAmbientOcclusionResolution,
    depth_normals: bool,
}

fn prepare_ssao_bind_groups(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    pipelines: Res<SsaoPipelines>,
    view_uniforms: Res<ViewUniforms>,
    global_uniforms: Res<GlobalsBuffer>,
    pipeline_cache: Res<PipelineCache>,
    mut reported_geometry: Local<Option<(Entity, bool)>>,
    views: Query<(
        Entity,
        &ScreenSpaceAmbientOcclusionResources,
        &ViewPrepassTextures,
        &ExtractedSsaoSettings,
    )>,
) {
    let (Some(view_uniforms), Some(globals_uniforms)) = (
        view_uniforms.uniforms.binding(),
        global_uniforms.buffer.binding(),
    ) else {
        return;
    };

    for (entity, ssao_resources, prepass_textures, settings) in &views {
        let Some(depth_view) = prepass_textures.depth_only_view() else {
            continue;
        };
        let geometry = usize::from(settings.depth_normals);
        let geometry_view = if settings.depth_normals {
            let normal_attachment = prepass_textures.normal.is_some();
            if *reported_geometry != Some((entity, normal_attachment)) {
                info!(
                    ?entity,
                    normal_attachment,
                    tiled_guides = pipelines.tile_depth_reconstruction_guides,
                    "VBAO geometry bound from native depth"
                );
                *reported_geometry = Some((entity, normal_attachment));
            }
            depth_view
        } else {
            let Some(normals) = prepass_textures.normal_view() else {
                continue;
            };
            normals
        };
        let common_bind_group = render_device.create_bind_group(
            "ssao_common_bind_group",
            &pipeline_cache.get_bind_group_layout(&pipelines.common_bind_group_layout),
            &BindGroupEntries::sequential((
                &pipelines.point_clamp_sampler,
                &pipelines.linear_clamp_sampler,
                view_uniforms.clone(),
            )),
        );

        let create_depth_view = |mip_level| {
            ssao_resources
                .preprocessed_depth_texture
                .texture
                .create_view(&TextureViewDescriptor {
                    label: Some("ssao_preprocessed_depth_texture_mip_view"),
                    base_mip_level: mip_level,
                    format: Some(pipelines.depth_format),
                    dimension: Some(TextureViewDimension::D2),
                    mip_level_count: Some(1),
                    ..default()
                })
        };

        let preprocess_depth_bind_group = render_device.create_bind_group(
            "ssao_preprocess_depth_bind_group",
            &pipeline_cache.get_bind_group_layout(&pipelines.preprocess_depth_bind_group_layout),
            &BindGroupEntries::sequential((
                depth_view,
                &create_depth_view(0),
                &create_depth_view(1),
                &create_depth_view(2),
                &create_depth_view(3),
                &create_depth_view(4),
            )),
        );

        let preprocessed_depth = &ssao_resources.preprocessed_depth_texture.default_view;
        let output = &ssao_resources
            .screen_space_ambient_occlusion_texture
            .default_view;
        let (resolution, ssao_bind_group, resolve_bind_group) = match &ssao_resources.intermediate {
            SsaoIntermediate::Full {
                ssao_noisy,
                depth_differences,
            } => (
                ScreenSpaceAmbientOcclusionResolution::Full,
                render_device.create_bind_group(
                    "ssao_ssao_bind_group",
                    &pipeline_cache.get_bind_group_layout(&pipelines.ssao_bind_group_layout),
                    &BindGroupEntries::sequential((
                        preprocessed_depth,
                        geometry_view,
                        &pipelines.hilbert_index_lut,
                        &ssao_noisy.default_view,
                        &depth_differences.default_view,
                        globals_uniforms.clone(),
                        ssao_resources.settings_buffer.as_entire_binding(),
                    )),
                ),
                render_device.create_bind_group(
                    "ssao_spatial_denoise_bind_group",
                    &pipeline_cache
                        .get_bind_group_layout(&pipelines.spatial_denoise_bind_group_layout),
                    &BindGroupEntries::sequential((
                        &ssao_noisy.default_view,
                        &depth_differences.default_view,
                        output,
                    )),
                ),
            ),
            SsaoIntermediate::Half {
                samples,
                normal_probe,
            } => (
                ScreenSpaceAmbientOcclusionResolution::Half,
                render_device.create_bind_group(
                    "ssao_half_evaluation_bind_group",
                    &pipeline_cache
                        .get_bind_group_layout(&pipelines.half_ssao_bind_group_layout[geometry]),
                    &BindGroupEntries::with_indices((
                        (0, preprocessed_depth),
                        (1, geometry_view),
                        (2, &pipelines.hilbert_index_lut),
                        (3, &samples.default_view),
                        (5, globals_uniforms.clone()),
                        (6, ssao_resources.settings_buffer.as_entire_binding()),
                    )),
                ),
                {
                    let entries = BindGroupEntries::sequential((
                        &samples.default_view,
                        preprocessed_depth,
                        geometry_view,
                        output,
                    ));
                    let diagnostic_entries = normal_probe.as_ref().map(|normals| {
                        let mut entries = entries.to_vec();
                        entries.push(BindGroupEntry {
                            binding: 4,
                            resource: BindingResource::TextureView(&normals.default_view),
                        });
                        entries
                    });
                    render_device.create_bind_group(
                        "ssao_reconstruct_half_bind_group",
                        &pipeline_cache.get_bind_group_layout(
                            &pipelines.reconstruct_half_bind_group_layout[geometry],
                        ),
                        diagnostic_entries.as_deref().unwrap_or(&entries),
                    )
                },
            ),
        };

        commands.entity(entity).insert(SsaoBindGroups {
            common_bind_group,
            preprocess_depth_bind_group,
            ssao_bind_group,
            resolve_bind_group,
            resolution,
            depth_normals: settings.depth_normals,
        });
    }
}

fn generate_hilbert_index_lut() -> [[u16; 64]; 64] {
    use core::array::from_fn;
    from_fn(|x| from_fn(|y| hilbert_index(x as u16, y as u16)))
}

// https://www.shadertoy.com/view/3tB3z3
const HILBERT_WIDTH: u16 = 64;
fn hilbert_index(mut x: u16, mut y: u16) -> u16 {
    let mut index = 0;

    let mut level: u16 = HILBERT_WIDTH / 2;
    while level > 0 {
        let region_x = (x & level > 0) as u16;
        let region_y = (y & level > 0) as u16;
        index += level * level * ((3 * region_x) ^ region_y);

        if region_y == 0 {
            if region_x == 1 {
                x = HILBERT_WIDTH - 1 - x;
                y = HILBERT_WIDTH - 1 - y;
            }

            mem::swap(&mut x, &mut y);
        }

        level /= 2;
    }

    index
}
