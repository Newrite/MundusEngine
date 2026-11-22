//! Rendering of fog volumes.

use core::array;

use bevy_asset::{load_embedded_asset, AssetId, AssetServer, Handle};
use bevy_camera::Camera3d;
use bevy_color::ColorToComponents as _;
use bevy_core_pipeline::FullscreenShader;
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::{
    component::Component,
    entity::Entity,
    query::With,
    resource::Resource,
    system::{Commands, Local, Query, Res, ResMut},
};
use bevy_image::Image;
use bevy_light::{FogVolume, SpotLight, VolumetricFog, VolumetricLight};
use bevy_math::{vec4, Affine3A, Mat4, Vec3, Vec3A, Vec4};
use bevy_mesh::{Mesh, MeshVertexBufferLayoutRef};
use bevy_render::{
    diagnostic::RecordDiagnostics,
    mesh::{allocator::MeshAllocator, RenderMesh, RenderMeshBufferInfo},
    render_asset::RenderAssets,
    render_resource::{
        binding_types::{
            sampler, texture_2d, texture_3d, texture_depth_2d, texture_depth_2d_multisampled,
            uniform_buffer,
        },
        BindGroupLayoutDescriptor, BindGroupLayoutEntries, BindingResource, BlendComponent,
        BlendFactor, BlendOperation, BlendState, CachedRenderPipelineId, ColorTargetState,
        ColorWrites, DynamicBindGroupEntries, DynamicUniformBuffer, Face, FragmentState, LoadOp,
        Operations, PipelineCache, PrimitiveState, RenderPassColorAttachment, RenderPassDescriptor,
        RenderPipelineDescriptor, SamplerBindingType, ShaderStages, ShaderType,
        SpecializedRenderPipeline, SpecializedRenderPipelines, StoreOp, TextureFormat,
        TextureSampleType, TextureUsages, VertexState,
    },
    renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
    sync_world::RenderEntity,
    texture::GpuImage,
    view::{ExtractedView, Msaa, ViewDepthStencilTexture, ViewTarget},
    Extract,
};
use bevy_shader::Shader;
use bevy_transform::components::GlobalTransform;
use bevy_utils::prelude::default;
use bitflags::bitflags;

use crate::{
    cluster::GlobalClusterableObjectMeta, ExtractedPointLight, MeshPipelineViewLayoutKey,
    MeshPipelineViewLayouts, MeshViewBindGroup, ViewKeyCache,
};

use super::{reduced_resolution, FogAssets, SunVolumetricFog, SunVolumetricFogResolution};

bitflags! {
    /// Flags that describe the bind group layout used to render volumetric fog.
    #[derive(Clone, Copy, PartialEq)]
    struct VolumetricFogBindGroupLayoutKey: u8 {
        /// The framebuffer is multisampled.
        const MULTISAMPLED = 0x1;
        /// The volumetric fog has a 3D voxel density texture.
        const DENSITY_TEXTURE = 0x2;
    }
}

/// The total number of bind group layouts.
///
/// This is the total number of combinations of all
/// [`VolumetricFogBindGroupLayoutKey`] flags.
const VOLUMETRIC_FOG_BIND_GROUP_LAYOUT_COUNT: usize =
    VolumetricFogBindGroupLayoutKey::all().bits() as usize + 1;

/// A matrix that converts from local 1×1×1 space to UVW 3D density texture
/// space.
static UVW_FROM_LOCAL: Mat4 = Mat4::from_cols(
    vec4(1.0, 0.0, 0.0, 0.0),
    vec4(0.0, 1.0, 0.0, 0.0),
    vec4(0.0, 0.0, 1.0, 0.0),
    vec4(0.5, 0.5, 0.5, 1.0),
);

/// The GPU pipeline for the volumetric fog postprocessing effect.
#[derive(Resource)]
pub struct VolumetricFogPipeline {
    /// A reference to the shared set of mesh pipeline view layouts.
    mesh_view_layouts: MeshPipelineViewLayouts,

    /// All bind group layouts.
    ///
    /// Since there aren't too many of these, we precompile them all.
    volumetric_view_bind_group_layouts:
        [BindGroupLayoutDescriptor; VOLUMETRIC_FOG_BIND_GROUP_LAYOUT_COUNT],

    // The shader asset handle.
    shader: Handle<Shader>,
    fullscreen_shader: FullscreenShader,
    resolve_shader: Handle<Shader>,
    resolve_layout: BindGroupLayoutDescriptor,
}

/// The two render pipelines that we use for fog volumes: one for when a 3D
/// density texture is present and one for when it isn't.
#[derive(Component)]
pub struct ViewVolumetricFogPipelines {
    /// The render pipeline that we use when no density texture is present, and
    /// the density distribution is uniform.
    pub textureless: CachedRenderPipelineId,
    /// The render pipeline that we use when a density texture is present.
    pub textured: Option<CachedRenderPipelineId>,
    pub resolve: Option<CachedRenderPipelineId>,
}

#[derive(PartialEq, Eq, Hash, Clone, Copy)]
enum FogPass {
    Volume,
    SunFull,
    SunReducedMarch(SunVolumetricFogResolution),
    SunReducedResolve(SunVolumetricFogResolution),
}

/// Identifies a single specialization of the volumetric fog shader.
#[derive(PartialEq, Eq, Hash, Clone)]
pub struct VolumetricFogPipelineKey {
    /// The layout of the view, which is needed for the raymarching.
    mesh_pipeline_view_key: MeshPipelineViewLayoutKey,

    /// The vertex buffer layout of the primitive.
    ///
    /// Both planes (used when the camera is inside the fog volume) and cubes
    /// (used when the camera is outside the fog volume) use identical vertex
    /// buffer layouts, so we only need one of them.
    vertex_buffer_layout: MeshVertexBufferLayoutRef,

    /// Texture format of the view target
    target_format: TextureFormat,

    /// The volumetric fog has a 3D voxel density texture.
    has_density_texture: bool,
    pass: FogPass,
    water_prefix: bool,
    local_spot: bool,
}

/// The same as [`VolumetricFog`] and [`FogVolume`], but formatted for
/// the GPU.
///
/// See the documentation of those structures for more information on these
/// fields.
#[derive(Default, ShaderType)]
pub struct VolumetricFogUniform {
    clip_from_local: Mat4,

    /// The transform from world space to 3D density texture UVW space.
    uvw_from_world: Mat4,

    /// View-space plane equations of the far faces of the fog volume cuboid.
    ///
    /// The vector takes the form V = (N, -N⋅Q), where N is the normal of the
    /// plane and Q is any point in it, in view space. The equation of the plane
    /// for homogeneous point P = (Px, Py, Pz, Pw) is V⋅P = 0.
    far_planes: [Vec4; 6],

    fog_color: Vec3,
    light_tint: Vec3,
    ambient_color: Vec3,
    ambient_intensity: f32,
    step_count: u32,

    /// The radius of a sphere that bounds the fog volume in view space.
    bounding_radius: f32,

    absorption: f32,
    scattering: f32,
    density: f32,
    density_texture_offset: Vec3,
    scattering_asymmetry: f32,
    light_intensity: f32,
    jitter_strength: f32,
    sun_distance: f32,
    sun_extinction: f32,
    sun_scattering_albedo: f32,
    water_plane_height: f32,
    local_spot_index: u32,
    sun_shadows: u32,
}

/// Specifies the offset within the [`VolumetricFogUniformBuffer`] of the
/// [`VolumetricFogUniform`] for a specific view.
#[derive(Component, Deref, DerefMut)]
pub struct ViewVolumetricFog(Vec<ViewFogVolume>);

/// Live render-world identity of the selected authored spotlight.
#[derive(Component)]
pub struct RenderFogSpot(RenderEntity);

/// Information that the render world needs to maintain about each fog volume.
pub struct ViewFogVolume {
    /// The 3D voxel density texture for this volume, if present.
    density_texture: Option<AssetId<Image>>,
    /// The offset of this view's [`VolumetricFogUniform`] structure within the
    /// [`VolumetricFogUniformBuffer`].
    uniform_buffer_offset: u32,
    /// True if the camera is outside the fog volume; false if it's inside the
    /// fog volume.
    exterior: bool,
}

/// The GPU buffer that stores the [`VolumetricFogUniform`] data.
#[derive(Resource, Default, Deref, DerefMut)]
pub struct VolumetricFogUniformBuffer(pub DynamicUniformBuffer<VolumetricFogUniform>);

pub fn init_volumetric_fog_pipeline(
    mut commands: Commands,
    mesh_view_layouts: Res<MeshPipelineViewLayouts>,
    asset_server: Res<AssetServer>,
    fullscreen_shader: Res<FullscreenShader>,
) {
    // Create the bind group layout entries common to all bind group
    // layouts.
    let base_bind_group_layout_entries = &BindGroupLayoutEntries::single(
        ShaderStages::VERTEX_FRAGMENT,
        // `volumetric_fog`
        uniform_buffer::<VolumetricFogUniform>(true),
    );

    // For every combination of `VolumetricFogBindGroupLayoutKey` bits,
    // create a bind group layout.
    let bind_group_layouts = array::from_fn(|bits| {
        let flags = VolumetricFogBindGroupLayoutKey::from_bits_retain(bits as u8);

        let mut bind_group_layout_entries = base_bind_group_layout_entries.to_vec();

        // `depth_texture`
        bind_group_layout_entries.extend_from_slice(&BindGroupLayoutEntries::with_indices(
            ShaderStages::FRAGMENT,
            ((
                1,
                if flags.contains(VolumetricFogBindGroupLayoutKey::MULTISAMPLED) {
                    texture_depth_2d_multisampled()
                } else {
                    texture_depth_2d()
                },
            ),),
        ));

        // `density_texture` and `density_sampler`
        if flags.contains(VolumetricFogBindGroupLayoutKey::DENSITY_TEXTURE) {
            bind_group_layout_entries.extend_from_slice(&BindGroupLayoutEntries::with_indices(
                ShaderStages::FRAGMENT,
                (
                    (2, texture_3d(TextureSampleType::Float { filterable: true })),
                    (3, sampler(SamplerBindingType::Filtering)),
                ),
            ));
        }

        // Create the bind group layout.
        let description = flags.bind_group_layout_description();
        BindGroupLayoutDescriptor::new(description, &bind_group_layout_entries)
    });

    commands.insert_resource(VolumetricFogPipeline {
        mesh_view_layouts: mesh_view_layouts.clone(),
        volumetric_view_bind_group_layouts: bind_group_layouts,
        shader: load_embedded_asset!(asset_server.as_ref(), "volumetric_fog.wesl"),
        fullscreen_shader: fullscreen_shader.clone(),
        resolve_shader: load_embedded_asset!(asset_server.as_ref(), "sun_fog_resolve.wesl"),
        resolve_layout: BindGroupLayoutDescriptor::new(
            "sun_fog_resolve_layout",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::FRAGMENT,
                (
                    texture_depth_2d(),
                    texture_2d(TextureSampleType::Float { filterable: false }),
                    texture_2d(TextureSampleType::Float { filterable: false }),
                ),
            ),
        ),
    });
}

/// Extracts [`VolumetricFog`], [`FogVolume`], and [`VolumetricLight`]s
/// from the main world to the render world.
pub fn extract_volumetric_fog(
    mut commands: Commands,
    view_targets: Extract<Query<(RenderEntity, &VolumetricFog, Option<&SunVolumetricFog>)>>,
    fog_volumes: Extract<Query<(RenderEntity, &FogVolume, &GlobalTransform)>>,
    volumetric_lights: Extract<Query<(), With<VolumetricLight>>>,
    local_spots: Extract<Query<RenderEntity, With<SpotLight>>>,
) {
    if volumetric_lights.is_empty() {
        // TODO: needs better way to handle clean up in render world
        for (entity, ..) in view_targets.iter() {
            commands.entity(entity).remove::<(
                VolumetricFog,
                ViewVolumetricFogPipelines,
                ViewVolumetricFog,
                reduced_resolution::SunFogTargets,
                RenderFogSpot,
            )>();
        }
        for (entity, ..) in fog_volumes.iter() {
            commands.entity(entity).remove::<FogVolume>();
        }
        return;
    }

    for (entity, volumetric_fog, sun_fog) in view_targets.iter() {
        let mut view = commands
            .get_entity(entity)
            .expect("Volumetric fog entity wasn't synced.");
        view.insert(*volumetric_fog);
        if let Some(sun_fog) = sun_fog {
            view.insert(*sun_fog);
            if let Some(spot) = sun_fog
                .local_spot
                .and_then(|spot| local_spots.get(spot).ok())
            {
                view.insert(RenderFogSpot(spot.into()));
            } else {
                view.remove::<RenderFogSpot>();
            }
        }
    }

    for (entity, fog_volume, fog_transform) in fog_volumes.iter() {
        commands
            .get_entity(entity)
            .expect("Fog volume entity wasn't synced.")
            .insert((*fog_volume).clone())
            .insert(*fog_transform);
    }
}

pub fn volumetric_fog<const BEFORE_TRANSPARENT: bool>(
    view: ViewQuery<(
        &ViewTarget,
        &ViewDepthStencilTexture,
        Option<&ViewVolumetricFogPipelines>,
        Option<&ViewVolumetricFog>,
        &MeshViewBindGroup,
        &Msaa,
        Option<&reduced_resolution::SunFogTargets>,
    )>,
    pipeline_cache: Res<PipelineCache>,
    volumetric_lighting_pipeline: Res<VolumetricFogPipeline>,
    volumetric_lighting_uniform_buffers: Res<VolumetricFogUniformBuffer>,
    image_assets: Res<RenderAssets<GpuImage>>,
    mesh_allocator: Res<MeshAllocator>,
    fog_assets: Res<FogAssets>,
    render_meshes: Res<RenderAssets<RenderMesh>>,
    mut ctx: RenderContext,
) {
    let (
        view_target,
        view_depth_texture,
        view_volumetric_lighting_pipelines,
        view_fog_volumes,
        view_bind_group,
        msaa,
        sun_fog_targets,
    ) = view.into_inner();

    if BEFORE_TRANSPARENT != sun_fog_targets.is_some_and(|targets| targets.water_prefix.is_some()) {
        return;
    }
    let clear_pending_water = |ctx: &mut RenderContext| {
        if BEFORE_TRANSPARENT && let Some(targets) = sun_fog_targets {
            targets.clear_water_prefix(ctx);
        }
    };
    let (Some(view_volumetric_lighting_pipelines), Some(view_fog_volumes)) =
        (view_volumetric_lighting_pipelines, view_fog_volumes)
    else {
        clear_pending_water(&mut ctx);
        return;
    };

    // Fetch the uniform buffer and binding.
    let (Some(textureless_pipeline), Some(volumetric_lighting_uniform_buffer_binding)) = (
        pipeline_cache.get_render_pipeline(view_volumetric_lighting_pipelines.textureless),
        volumetric_lighting_uniform_buffers.binding(),
    ) else {
        clear_pending_water(&mut ctx);
        return;
    };
    let Some(depth_view) = view_depth_texture
        .attachment
        .depth_stencil_views()
        .depth_only_view()
    else {
        clear_pending_water(&mut ctx);
        return;
    };

    if let Some(resolve) = view_volumetric_lighting_pipelines.resolve {
        let (Some(targets), Some(volume), Some(resolve_pipeline)) = (
            sun_fog_targets,
            view_fog_volumes.first(),
            pipeline_cache.get_render_pipeline(resolve),
        ) else {
            clear_pending_water(&mut ctx);
            return;
        };
        if !targets.fits(view_depth_texture.texture(), view_target.main_texture()) {
            clear_pending_water(&mut ctx);
            return;
        }
        let march_bind_group = ctx.render_device().create_bind_group(
            "sun_fog_march_reduced_bind_group",
            &pipeline_cache.get_bind_group_layout(
                &volumetric_lighting_pipeline.volumetric_view_bind_group_layouts[0],
            ),
            &DynamicBindGroupEntries::sequential((
                volumetric_lighting_uniform_buffer_binding,
                BindingResource::TextureView(depth_view),
            )),
        );
        let resolve_bind_group = ctx.render_device().create_bind_group(
            "sun_fog_resolve_reduced_bind_group",
            &pipeline_cache.get_bind_group_layout(&volumetric_lighting_pipeline.resolve_layout),
            &DynamicBindGroupEntries::sequential((
                BindingResource::TextureView(depth_view),
                BindingResource::TextureView(&targets.medium.default_view),
                BindingResource::TextureView(&targets.near_depth.default_view),
            )),
        );
        targets.render(
            &mut ctx,
            view_target,
            view_bind_group,
            (
                textureless_pipeline,
                &march_bind_group,
                volume.uniform_buffer_offset,
            ),
            (resolve_pipeline, &resolve_bind_group),
        );
        return;
    }

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let label = if view_volumetric_lighting_pipelines.textured.is_none() {
        "sun_volumetric_fog"
    } else {
        "volumetric_lighting"
    };
    let mut time_span = None;

    for view_fog_volume in view_fog_volumes.iter() {
        // If the camera is outside the fog volume, pick the cube mesh;
        // otherwise, pick the plane mesh. In the latter case we'll be
        // effectively rendering a full-screen quad.
        let mesh_handle = if view_fog_volume.exterior {
            fog_assets.cube_mesh.clone()
        } else {
            fog_assets.plane_mesh.clone()
        };

        let Some(vertex_buffer_slice) = mesh_allocator.mesh_vertex_slice(&mesh_handle.id()) else {
            continue;
        };

        let density_image = view_fog_volume
            .density_texture
            .and_then(|density_texture| image_assets.get(density_texture));

        // Pick the right pipeline, depending on whether a density texture
        // is present or not.
        let pipeline = if density_image.is_some() {
            let Some(textured_pipeline) = view_volumetric_lighting_pipelines
                .textured
                .and_then(|pipeline| pipeline_cache.get_render_pipeline(pipeline))
            else {
                continue;
            };
            textured_pipeline
        } else {
            textureless_pipeline
        };

        // This should always succeed, but if the asset was unloaded don't
        // panic.
        let Some(render_mesh) = render_meshes.get(&mesh_handle) else {
            continue;
        };
        let indexed = match &render_mesh.buffer_info {
            RenderMeshBufferInfo::Indexed {
                index_format,
                count,
            } => {
                let Some(slice) = mesh_allocator.mesh_index_slice(&mesh_handle.id()) else {
                    continue;
                };
                Some((slice, *index_format, *count))
            }
            RenderMeshBufferInfo::NonIndexed => None,
        };

        // Create the bind group for the view.
        //
        // TODO: Cache this.

        let mut bind_group_layout_key = VolumetricFogBindGroupLayoutKey::empty();
        bind_group_layout_key.set(
            VolumetricFogBindGroupLayoutKey::MULTISAMPLED,
            !matches!(*msaa, Msaa::Off),
        );

        // Create the bind group entries. The ones relating to the density
        // texture will only be filled in if that texture is present.
        let mut bind_group_entries = DynamicBindGroupEntries::sequential((
            volumetric_lighting_uniform_buffer_binding.clone(),
            BindingResource::TextureView(depth_view),
        ));
        if let Some(density_image) = density_image {
            bind_group_layout_key.insert(VolumetricFogBindGroupLayoutKey::DENSITY_TEXTURE);
            bind_group_entries = bind_group_entries.extend_sequential((
                BindingResource::TextureView(&density_image.texture_view),
                BindingResource::Sampler(&density_image.sampler),
            ));
        }

        let volumetric_view_bind_group_layout = &volumetric_lighting_pipeline
            .volumetric_view_bind_group_layouts[bind_group_layout_key.bits() as usize];

        let volumetric_view_bind_group = ctx.render_device().create_bind_group(
            None,
            &pipeline_cache.get_bind_group_layout(volumetric_view_bind_group_layout),
            &bind_group_entries,
        );

        let render_pass_descriptor = RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: view_target.main_texture_view(),
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        };

        let command_encoder = ctx.command_encoder();
        if time_span.is_none() {
            time_span = Some(diagnostics.time_span(command_encoder, label));
            command_encoder.push_debug_group(label);
        }
        let mut render_pass = command_encoder.begin_render_pass(&render_pass_descriptor);

        render_pass.set_vertex_buffer(0, *vertex_buffer_slice.buffer.slice(..));
        render_pass.set_pipeline(pipeline);

        render_pass.set_bind_group(0, &view_bind_group.main, &view_bind_group.main_offsets);
        render_pass.set_bind_group(
            1,
            &volumetric_view_bind_group,
            &[view_fog_volume.uniform_buffer_offset],
        );

        // Draw elements or arrays, as appropriate.
        if let Some((index_buffer_slice, index_format, count)) = indexed {
            render_pass.set_index_buffer(*index_buffer_slice.buffer.slice(..), index_format);
            render_pass.draw_indexed(
                index_buffer_slice.range.start..(index_buffer_slice.range.start + count),
                vertex_buffer_slice.range.start as i32,
                0..1,
            );
        } else {
            render_pass.draw(vertex_buffer_slice.range, 0..1);
        }
    }

    if let Some(time_span) = time_span {
        ctx.command_encoder().pop_debug_group();
        time_span.end(ctx.command_encoder());
    }
}

impl SpecializedRenderPipeline for VolumetricFogPipeline {
    type Key = VolumetricFogPipelineKey;

    fn specialize(&self, key: Self::Key) -> RenderPipelineDescriptor {
        let view_layout = self
            .mesh_view_layouts
            .get_view_layout(key.mesh_pipeline_view_key);
        if let FogPass::SunReducedResolve(resolution) = key.pass {
            let quarter = resolution == SunVolumetricFogResolution::Quarter;
            return RenderPipelineDescriptor {
                label: Some(
                    if quarter {
                        "sun_fog_resolve_quarter"
                    } else {
                        "sun_fog_resolve_half"
                    }
                    .into(),
                ),
                layout: vec![view_layout.main_layout, self.resolve_layout.clone()],
                vertex: self.fullscreen_shader.to_vertex_state(),
                fragment: Some(FragmentState {
                    shader: self.resolve_shader.clone(),
                    shader_defs: quarter
                        .then(|| "SUN_QUARTER_RESOLUTION".into())
                        .into_iter()
                        .collect(),
                    targets: vec![Some(composite_target(key.target_format))],
                    ..default()
                }),
                ..default()
            };
        }

        // We always use hardware 2x2 filtering for sampling the shadow map; the
        // more accurate versions with percentage-closer filtering aren't worth
        // the overhead.
        let mut shader_defs = vec!["SHADOW_FILTER_METHOD_HARDWARE_2X2".into()];

        // We need a separate layout for MSAA and non-MSAA, as well as one for
        // the presence or absence of the density texture.
        let mut bind_group_layout_key = VolumetricFogBindGroupLayoutKey::empty();
        bind_group_layout_key.set(
            VolumetricFogBindGroupLayoutKey::MULTISAMPLED,
            key.mesh_pipeline_view_key
                .contains(MeshPipelineViewLayoutKey::MULTISAMPLED),
        );
        bind_group_layout_key.set(
            VolumetricFogBindGroupLayoutKey::DENSITY_TEXTURE,
            key.has_density_texture,
        );

        let volumetric_view_bind_group_layout =
            self.volumetric_view_bind_group_layouts[bind_group_layout_key.bits() as usize].clone();

        if key
            .mesh_pipeline_view_key
            .contains(MeshPipelineViewLayoutKey::MULTISAMPLED)
        {
            shader_defs.push("MULTISAMPLED".into());
        }

        if key
            .mesh_pipeline_view_key
            .contains(MeshPipelineViewLayoutKey::ATMOSPHERE)
        {
            shader_defs.push("ATMOSPHERE".into());
        }

        if key.has_density_texture {
            shader_defs.push("DENSITY_TEXTURE".into());
        }
        if key.pass != FogPass::Volume {
            shader_defs.push("SUN_ONLY".into());
        }
        if key.local_spot {
            shader_defs.push("SUN_LOCAL_SPOT".into());
        }

        let reduced = matches!(key.pass, FogPass::SunReducedMarch(_));
        let (vertex, entry_point, targets) = if let FogPass::SunReducedMarch(resolution) = key.pass
        {
            shader_defs.push("SUN_REDUCED_RESOLUTION".into());
            if resolution == SunVolumetricFogResolution::Quarter {
                shader_defs.push("SUN_QUARTER_RESOLUTION".into());
            }
            if key.water_prefix {
                shader_defs.push("SUN_WATER_PREFIX".into());
            }
            (
                self.fullscreen_shader.to_vertex_state(),
                Some("sun_fog_reduced_fragment".into()),
                [
                    reduced_resolution::MEDIUM_FORMAT,
                    reduced_resolution::NEAR_DEPTH_FORMAT,
                    reduced_resolution::MEDIUM_FORMAT,
                ]
                .into_iter()
                .take(2 + usize::from(key.water_prefix))
                .map(|format| {
                    Some(ColorTargetState {
                        format,
                        blend: None,
                        write_mask: ColorWrites::ALL,
                    })
                })
                .collect(),
            )
        } else {
            // Both the cube and plane share the position vertex layout.
            let vertex_format = key
                .vertex_buffer_layout
                .0
                .get_layout(&[Mesh::ATTRIBUTE_POSITION.at_shader_location(0)])
                .expect("Failed to get vertex layout for volumetric fog hull");
            (
                VertexState {
                    shader: self.shader.clone(),
                    shader_defs: shader_defs.clone(),
                    buffers: vec![vertex_format],
                    ..default()
                },
                (key.pass == FogPass::SunFull).then(|| "sun_fog_fragment".into()),
                vec![Some(composite_target(key.target_format))],
            )
        };

        RenderPipelineDescriptor {
            label: Some("volumetric lighting pipeline".into()),
            layout: vec![view_layout.main_layout, volumetric_view_bind_group_layout],
            vertex,
            primitive: PrimitiveState {
                cull_mode: (!reduced).then_some(Face::Back),
                ..default()
            },
            fragment: Some(FragmentState {
                shader: self.shader.clone(),
                shader_defs,
                entry_point,
                targets,
                ..default()
            }),
            ..default()
        }
    }
}

fn composite_target(format: TextureFormat) -> ColorTargetState {
    ColorTargetState {
        format,
        // Premultiplied radiance + scene color times transmittance.
        blend: Some(BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::One,
                dst_factor: BlendFactor::OneMinusSrcAlpha,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent {
                src_factor: BlendFactor::Zero,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Add,
            },
        }),
        write_mask: ColorWrites::ALL,
    }
}

/// Specializes volumetric fog pipelines for all views with that effect enabled.
pub fn prepare_volumetric_fog_pipelines(
    mut commands: Commands,
    pipeline_cache: Res<PipelineCache>,
    mut pipelines: ResMut<SpecializedRenderPipelines<VolumetricFogPipeline>>,
    volumetric_lighting_pipeline: Res<VolumetricFogPipeline>,
    fog_assets: Res<FogAssets>,
    view_targets: Query<(Entity, &ExtractedView, Option<&SunVolumetricFog>), With<VolumetricFog>>,
    meshes: Res<RenderAssets<RenderMesh>>,
    view_key_cache: Res<ViewKeyCache>,
) {
    let Some(plane_mesh) = meshes.get(&fog_assets.plane_mesh) else {
        // There's an off chance that the mesh won't be prepared yet if `RenderAssetBytesPerFrame` limiting is in use.
        return;
    };

    for (entity, view, sun_fog) in view_targets.iter() {
        let Some(mesh_pipeline_key) = view_key_cache.get(&view.retained_view_entity) else {
            continue;
        };

        // Specialize the pipeline.
        let pass = match sun_fog.map(|fog| fog.resolution) {
            None => FogPass::Volume,
            Some(SunVolumetricFogResolution::Full) => FogPass::SunFull,
            Some(resolution) => FogPass::SunReducedMarch(resolution),
        };
        let textureless_pipeline_key = VolumetricFogPipelineKey {
            mesh_pipeline_view_key: (*mesh_pipeline_key).into(),
            vertex_buffer_layout: plane_mesh.layout.clone(),
            target_format: view.target_format,
            has_density_texture: false,
            pass,
            water_prefix: sun_fog.is_some_and(|fog| fog.water_plane_height.is_some()),
            local_spot: sun_fog.is_some_and(|fog| fog.local_spot.is_some()),
        };
        let textureless_pipeline_id = pipelines.specialize(
            &pipeline_cache,
            &volumetric_lighting_pipeline,
            textureless_pipeline_key.clone(),
        );
        let textured_pipeline_id = sun_fog.is_none().then(|| {
            pipelines.specialize(
                &pipeline_cache,
                &volumetric_lighting_pipeline,
                VolumetricFogPipelineKey {
                    has_density_texture: true,
                    ..textureless_pipeline_key.clone()
                },
            )
        });
        let resolve_pipeline_id = if let FogPass::SunReducedMarch(resolution) = pass {
            Some(pipelines.specialize(
                &pipeline_cache,
                &volumetric_lighting_pipeline,
                VolumetricFogPipelineKey {
                    pass: FogPass::SunReducedResolve(resolution),
                    ..textureless_pipeline_key
                },
            ))
        } else {
            None
        };

        commands.entity(entity).insert(ViewVolumetricFogPipelines {
            textureless: textureless_pipeline_id,
            textured: textured_pipeline_id,
            resolve: resolve_pipeline_id,
        });
    }
}

/// A system that converts [`VolumetricFog`] into [`VolumetricFogUniform`]s.
pub fn prepare_volumetric_fog_uniforms(
    mut commands: Commands,
    mut volumetric_lighting_uniform_buffer: ResMut<VolumetricFogUniformBuffer>,
    view_targets: Query<(
        Entity,
        &ExtractedView,
        &VolumetricFog,
        Option<&SunVolumetricFog>,
        Option<&RenderFogSpot>,
    )>,
    fog_volumes: Query<(Entity, &FogVolume, &GlobalTransform)>,
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    clustered: Res<GlobalClusterableObjectMeta>,
    local_spots: Query<&ExtractedPointLight>,
    mut local_from_world_matrices: Local<Vec<Affine3A>>,
) {
    // Do this up front to avoid O(n^2) matrix inversion.
    local_from_world_matrices.clear();
    for (_, _, fog_transform) in fog_volumes.iter() {
        local_from_world_matrices.push(fog_transform.affine().inverse());
    }

    let uniform_count = view_targets
        .iter()
        .map(|(_, _, _, sun_fog, _)| {
            if sun_fog.is_some() {
                1
            } else {
                local_from_world_matrices.len()
            }
        })
        .sum();
    if uniform_count == 0 {
        for (entity, ..) in view_targets.iter() {
            commands.entity(entity).remove::<ViewVolumetricFog>();
        }
        return;
    }

    let Some(mut writer) =
        volumetric_lighting_uniform_buffer.get_writer(uniform_count, &render_device, &render_queue)
    else {
        return;
    };

    for (view_entity, extracted_view, volumetric_fog, sun_fog, spot) in view_targets.iter() {
        if let Some(sun_fog) = sun_fog {
            let local_spot_index = spot
                .map(|spot| spot.0.id())
                .filter(|&entity| {
                    local_spots.get(entity).is_ok_and(|light| {
                        light.volumetric
                            && light.shadow_maps_enabled
                            && light.spot_light_angles.is_some()
                    })
                })
                .and_then(|entity| clustered.entity_to_index.get(&entity).copied())
                .filter(|&index| index < clustered.gpu_clustered_lights.len())
                .and_then(|index| u32::try_from(index).ok())
                .unwrap_or(u32::MAX);
            if !sun_fog.sun_shadows && local_spot_index == u32::MAX {
                commands.entity(view_entity).remove::<ViewVolumetricFog>();
                continue;
            }
            let uniform_buffer_offset = writer.write(&VolumetricFogUniform {
                clip_from_local: calculate_fog_volume_clip_from_local_transforms(
                    true,
                    &extracted_view.clip_from_view,
                    &Affine3A::IDENTITY,
                ),
                step_count: volumetric_fog.step_count,
                scattering_asymmetry: sun_fog.anisotropy,
                sun_distance: sun_fog.distance_meters,
                sun_extinction: sun_fog.extinction_per_meter,
                sun_scattering_albedo: sun_fog.scattering_albedo,
                water_plane_height: sun_fog.water_plane_height.unwrap_or_default(),
                local_spot_index,
                sun_shadows: u32::from(sun_fog.sun_shadows),
                ..default()
            });
            commands
                .entity(view_entity)
                .insert(ViewVolumetricFog(vec![ViewFogVolume {
                    uniform_buffer_offset,
                    exterior: false,
                    density_texture: None,
                }]));
            continue;
        }
        let world_from_view = extracted_view.world_from_view.affine();

        let mut view_fog_volumes = vec![];

        for ((_, fog_volume, _), local_from_world) in
            fog_volumes.iter().zip(local_from_world_matrices.iter())
        {
            // Calculate the transforms to and from 1×1×1 local space.
            let local_from_view = *local_from_world * world_from_view;
            let view_from_local = local_from_view.inverse();

            // Determine whether the volume reaches the near plane, and
            // calculate the clip space transform.
            let interior =
                fog_volume_reaches_near_plane(&view_from_local, &extracted_view.clip_from_view);
            let hull_clip_from_local = calculate_fog_volume_clip_from_local_transforms(
                interior,
                &extracted_view.clip_from_view,
                &view_from_local,
            );

            // Calculate the radius of the sphere that bounds the fog volume.
            let bounding_radius = view_from_local
                .transform_vector3a(Vec3A::splat(0.5))
                .length();

            // Write out our uniform.
            let uniform_buffer_offset = writer.write(&VolumetricFogUniform {
                clip_from_local: hull_clip_from_local,
                uvw_from_world: UVW_FROM_LOCAL * *local_from_world,
                far_planes: get_far_planes(&view_from_local),
                fog_color: fog_volume.fog_color.to_linear().to_vec3(),
                light_tint: fog_volume.light_tint.to_linear().to_vec3(),
                ambient_color: volumetric_fog.ambient_color.to_linear().to_vec3(),
                ambient_intensity: volumetric_fog.ambient_intensity,
                step_count: volumetric_fog.step_count,
                bounding_radius,
                absorption: fog_volume.absorption,
                scattering: fog_volume.scattering,
                density: fog_volume.density_factor,
                density_texture_offset: fog_volume.density_texture_offset,
                scattering_asymmetry: fog_volume.scattering_asymmetry,
                light_intensity: fog_volume.light_intensity,
                jitter_strength: volumetric_fog.jitter,
                ..default()
            });

            view_fog_volumes.push(ViewFogVolume {
                uniform_buffer_offset,
                exterior: !interior,
                density_texture: fog_volume.density_texture.as_ref().map(Handle::id),
            });
        }

        commands
            .entity(view_entity)
            .insert(ViewVolumetricFog(view_fog_volumes));
    }
}

/// Marks the depth textures of participating views as readable in shaders.
///
/// The volumetric lighting pass needs to do this, and it doesn't happen by
/// default.
pub fn prepare_view_depth_textures_for_volumetric_fog(
    mut view_targets: Query<&mut Camera3d, With<VolumetricFog>>,
) {
    for mut camera in view_targets.iter_mut() {
        camera.depth_texture_usages.0 |= TextureUsages::TEXTURE_BINDING.bits();
    }
}

fn get_far_planes(view_from_local: &Affine3A) -> [Vec4; 6] {
    let (mut far_planes, mut next_index) = ([Vec4::ZERO; 6], 0);

    for &local_normal in &[
        Vec3A::X,
        Vec3A::NEG_X,
        Vec3A::Y,
        Vec3A::NEG_Y,
        Vec3A::Z,
        Vec3A::NEG_Z,
    ] {
        let view_normal = view_from_local
            .transform_vector3a(local_normal)
            .normalize_or_zero();

        let view_position = view_from_local.transform_point3a(-local_normal * 0.5);
        let plane_coords = view_normal.extend(-view_normal.dot(view_position));

        far_planes[next_index] = plane_coords;
        next_index += 1;
    }

    far_planes
}

impl VolumetricFogBindGroupLayoutKey {
    /// Creates an appropriate debug description for the bind group layout with
    /// these flags.
    fn bind_group_layout_description(&self) -> String {
        if self.is_empty() {
            return "volumetric lighting view bind group layout".to_owned();
        }

        format!(
            "volumetric lighting view bind group layout ({})",
            self.iter()
                .filter_map(|flag| {
                    if flag == VolumetricFogBindGroupLayoutKey::DENSITY_TEXTURE {
                        Some("density texture")
                    } else if flag == VolumetricFogBindGroupLayoutKey::MULTISAMPLED {
                        Some("multisampled")
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// Returns true if any corner of the fog volume is on or in front of the near plane.
fn fog_volume_reaches_near_plane(view_from_local: &Affine3A, clip_from_view: &Mat4) -> bool {
    let clip_from_local = *clip_from_view * Mat4::from(*view_from_local);
    (0..8).any(|i| {
        let corner = Vec3::new((i & 1) as f32, (i >> 1 & 1) as f32, (i >> 2 & 1) as f32) - 0.5;
        let clip = clip_from_local * corner.extend(1.0);
        clip.z >= clip.w
    })
}

/// Given the local transforms, returns the matrix that transforms model space
/// to clip space.
fn calculate_fog_volume_clip_from_local_transforms(
    interior: bool,
    clip_from_view: &Mat4,
    view_from_local: &Affine3A,
) -> Mat4 {
    if !interior {
        return *clip_from_view * Mat4::from(*view_from_local);
    }

    // If the camera is inside the fog volume, then we'll be rendering a full
    // screen quad. The shader will start its raymarch at the fragment depth
    // value, however, so we need to make sure that the depth of the full screen
    // quad is at the near clip plane `z_near`.
    let z_near = clip_from_view.w_axis[2];
    Mat4::from_cols(
        vec4(z_near, 0.0, 0.0, 0.0),
        vec4(0.0, z_near, 0.0, 0.0),
        vec4(0.0, 0.0, 0.0, 0.0),
        vec4(0.0, 0.0, z_near, z_near),
    )
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_4;

    use super::*;
    use bevy_math::{proj, Quat};

    // A rotated fog volume that doesn't reach the near plane shouldn't be treated as interior.
    #[test]
    fn orthographic_camera_outside_rotated_fog_volume() {
        let clip_from_view = proj::orthographic(-5.0, 5.0, -5.0, 5.0, 1000.0, 0.0);
        let world_from_local = Affine3A::from_rotation_translation(
            Quat::from_rotation_y(FRAC_PI_4),
            Vec3::new(1.0, 0.0, -2.0),
        );
        assert!(!fog_volume_reaches_near_plane(
            &world_from_local,
            &clip_from_view
        ));
    }
}
