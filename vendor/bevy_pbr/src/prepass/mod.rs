mod alpha_mask_coverage;
mod normal_timing;
mod prepass_bindings;
mod pipeline_warmup;

use crate::{
    alpha_mode_pipeline_key, binding_arrays_are_usable, buffer_layout,
    collect_meshes_for_gpu_building, init_material_pipeline, set_mesh_motion_vector_flags,
    setup_morph_and_skinning_defs, skin, DeferredAlphaMaskDrawFunction, DeferredFragmentShader,
    DeferredOpaqueDrawFunction, DeferredVertexShader, DrawMesh, MaterialPipeline,
    MaterialPropertiesExt, MeshLayouts, MeshPipeline, MeshPipelineKey, PreparedMaterial,
    PrepassAlphaMaskDrawFunction, PrepassFragmentShader, PrepassOpaqueDepthOnlyDrawFunction,
    PrepassOpaqueDrawFunction, PrepassVertexShader, RenderLightmaps, RenderMaterialInstances,
    RenderMeshInstanceFlags, RenderMeshInstances, SetMaterialBindGroup, SetMeshBindGroup,
    ShadowView,
};
use bevy_app::{App, Plugin, PreUpdate};
use bevy_asset::{embedded_asset, load_embedded_asset, AssetServer, Handle};
use bevy_camera::{Camera, Camera3d, MainPassResolutionOverride};
use bevy_core_pipeline::{core_3d::CORE_3D_DEPTH_FORMAT, deferred::*, prepass::*};
use bevy_ecs::{
    prelude::*,
    system::{
        lifetimeless::{Read, SRes},
        SystemParam, SystemParamItem, SystemState,
    },
};
use bevy_material::{
    key::{ErasedMaterialPipelineKey, ErasedMeshPipelineKey},
    AlphaMode, MaterialProperties, OpaqueRendererMethod, RenderPhaseType,
};
use bevy_math::{Affine3A, Mat4, Vec2, Vec4};
use bevy_mesh::{Mesh, Mesh3d, MeshAttributeCompressionFlags, MeshVertexBufferLayoutRef};
use bevy_render::{
    batching::gpu_preprocessing::GpuPreprocessingSupport,
    camera::{DirtySpecializations, PendingQueues, TemporalJitter},
    globals::{GlobalsBuffer, GlobalsUniform},
    mesh::{allocator::MeshAllocator, RenderMesh},
    render_asset::{prepare_assets, RenderAssets},
    render_phase::*,
    render_resource::{binding_types::uniform_buffer, *},
    renderer::{RenderAdapter, RenderDevice, RenderQueue},
    sync_world::{MainEntityHashSet, RenderEntity},
    view::{
        ExtractedView, Msaa, RenderVisibilityRanges, RenderVisibleEntities, RetainedViewEntity,
        ViewUniform, ViewUniformOffset, ViewUniforms, VISIBILITY_RANGES_STORAGE_BUFFER_COUNT,
    },
    Extract, ExtractSchedule, GpuResourceAppExt, Render, RenderApp, RenderDebugFlags,
    RenderStartup, RenderSystems,
};
use bevy_shader::{load_shader_library, Shader, ShaderDefVal};
use bevy_transform::prelude::GlobalTransform;
use core::any::TypeId;
pub(crate) use alpha_mask_coverage::{MASK_COVERAGE_SHADER_DEF, deferred_mask_coverage_requested};
pub use alpha_mask_coverage::{DeferredMaskCoverageCohort, deferred_mask_coverage_cohort};
pub use normal_timing::{install_normal_prepass_timing, NormalPrepassTimingVariants};
pub use pipeline_warmup::DeferredMeshPipelineWarmup;
pub use prepass_bindings::*;
use tracing::{error, warn};

#[cfg(feature = "meshlet")]
use crate::meshlet::{
    prepare_material_meshlet_meshes_prepass, queue_material_meshlet_meshes, InstanceManager,
    MeshletMesh3d,
};

use alloc::sync::Arc;
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::{change_detection::Tick, system::SystemChangeTick};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_platform::hash::FixedHasher;
use bevy_render::{
    erased_render_asset::ErasedRenderAssets,
    sync_world::{MainEntity, MainEntityHashMap},
    RenderSystems::{PrepareAssets, PrepareResources},
};
use bevy_utils::default;

/// Sets up everything required to use the prepass pipeline.
///
/// This does not add the actual prepasses, see [`PrepassPlugin`] for that.
pub struct PrepassPipelinePlugin;

impl Plugin for PrepassPipelinePlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "prepass.wesl");

        load_shader_library!(app, "bindings.wesl");
        load_shader_library!(app, "utils.wesl");
        load_shader_library!(app, "io.wesl");

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .add_systems(
                RenderStartup,
                (
                    init_prepass_pipeline.after(init_material_pipeline),
                    init_prepass_view_bind_group,
                )
                    .chain(),
            )
            .add_systems(
                Render,
                (
                    prepare_prepass_view_bind_group.in_set(RenderSystems::PrepareBindGroups),
                    prepare_no_motion_prepass_view_bind_group
                        .after(bevy_render::view::prepare_view_uniforms)
                        .before(RenderSystems::Queue),
                ),
            )
            .init_gpu_resource::<SpecializedMeshPipelines<PrepassPipelineSpecializer>>();
    }
}

/// Sets up the prepasses for a material.
///
/// This depends on the [`PrepassPipelinePlugin`].
pub struct PrepassPlugin {
    /// Debugging flags that can optionally be set when constructing the renderer.
    pub debug_flags: RenderDebugFlags,
}

impl PrepassPlugin {
    /// Creates a new [`PrepassPlugin`] with the given debug flags.
    pub fn new(debug_flags: RenderDebugFlags) -> Self {
        PrepassPlugin { debug_flags }
    }
}

impl Plugin for PrepassPlugin {
    fn build(&self, app: &mut App) {
        let no_prepass_plugin_loaded = app
            .world()
            .get_resource::<AnyPrepassPluginLoaded>()
            .is_none();

        if no_prepass_plugin_loaded {
            app.insert_resource(AnyPrepassPluginLoaded)
                // At the start of each frame, last frame's GlobalTransforms become this frame's PreviousGlobalTransforms
                // and last frame's view projection matrices become this frame's PreviousViewProjections
                .add_systems(
                    PreUpdate,
                    (
                        update_mesh_previous_global_transforms,
                        update_previous_view_data,
                    ),
                )
                .add_plugins((
                    BinnedRenderPhasePlugin::<Opaque3dPrepass, MeshPipeline>::new(self.debug_flags),
                    BinnedRenderPhasePlugin::<AlphaMask3dPrepass, MeshPipeline>::new(
                        self.debug_flags,
                    ),
                ));
        }

        if app.get_sub_app(RenderApp).is_none() {
            return;
        }

        if no_prepass_plugin_loaded {
            crate::render::mesh::deferred_static::install(app);
        }
        let render_app = app.sub_app_mut(RenderApp);
        if no_prepass_plugin_loaded {
            render_app
                .insert_resource(crate::render::mesh::deferred_static::draw())
                .add_systems(ExtractSchedule, extract_camera_previous_view_data)
                .add_systems(
                    Render,
                    prepare_previous_view_uniforms.in_set(PrepareResources),
                );
        }

        render_app
            .init_gpu_resource::<ViewKeyPrepassCache>()
            .init_gpu_resource::<SpecializedPrepassMaterialPipelineCache>()
            .init_gpu_resource::<PendingPrepassMeshMaterialQueues>()
            .add_render_command::<Opaque3dPrepass, DrawPrepass>()
            .add_render_command::<Opaque3dPrepass, DrawDepthOnlyPrepass>()
            .add_render_command::<AlphaMask3dPrepass, DrawPrepass>()
            .add_render_command::<Opaque3dDeferred, DrawPrepass>()
            .add_render_command::<AlphaMask3dDeferred, DrawPrepass>()
            .add_systems(
                Render,
                (
                    check_prepass_views_need_specialization.in_set(PrepareAssets),
                    specialize_prepass_material_meshes
                        .in_set(RenderSystems::PrepareMeshes)
                        .after(prepare_assets::<RenderMesh>)
                        .after(collect_meshes_for_gpu_building)
                        .after(set_mesh_motion_vector_flags),
                    queue_prepass_material_meshes.in_set(RenderSystems::QueueMeshes),
                ),
            );

        #[cfg(feature = "meshlet")]
        render_app.add_systems(
            Render,
            prepare_material_meshlet_meshes_prepass
                .in_set(RenderSystems::QueueMeshes)
                .before(queue_material_meshlet_meshes)
                .run_if(resource_exists::<InstanceManager>),
        );
    }
}

#[derive(Resource)]
struct AnyPrepassPluginLoaded;

pub fn update_previous_view_data(
    mut commands: Commands,
    query: Query<(Entity, &Camera, &GlobalTransform), Or<(With<Camera3d>, With<ShadowView>)>>,
) {
    for (entity, camera, camera_transform) in &query {
        let world_from_view = camera_transform.affine();
        let view_from_world = Mat4::from(world_from_view.inverse());
        let view_from_clip = camera.clip_from_view().inverse();

        // Note: this main-world system cannot know the temporal jitter (it's applied in
        // the render world). Jitter is applied in `prepare_previous_view_uniforms`
        // using `PreviousTemporalJitter`.
        commands.entity(entity).try_insert(PreviousViewData {
            view_from_world,
            clip_from_world: camera.clip_from_view() * view_from_world,
            unjittered_clip_from_world: camera.clip_from_view() * view_from_world,
            clip_from_view: camera.clip_from_view(),
            world_from_clip: Mat4::from(world_from_view) * view_from_clip,
            view_from_clip,
        });
    }
}

#[derive(Component, PartialEq, Clone, Default)]
pub struct PreviousGlobalTransform(pub Affine3A);

#[cfg(not(feature = "meshlet"))]
type PreviousMeshFilter = With<Mesh3d>;
#[cfg(feature = "meshlet")]
type PreviousMeshFilter = Or<(With<Mesh3d>, With<MeshletMesh3d>)>;

pub fn update_mesh_previous_global_transforms(
    mut commands: Commands,
    views: Query<&Camera, Or<(With<Camera3d>, With<ShadowView>)>>,
    new_meshes: Query<
        (Entity, &GlobalTransform),
        (PreviousMeshFilter, Without<PreviousGlobalTransform>),
    >,
    mut meshes: Query<(Ref<GlobalTransform>, &mut PreviousGlobalTransform), PreviousMeshFilter>,
) {
    if !views.iter().any(|camera| camera.is_active) {
        return;
    }

    for (entity, transform) in &new_meshes {
        let new_previous_transform = PreviousGlobalTransform(transform.affine());
        commands.entity(entity).try_insert(new_previous_transform);
    }
    meshes.par_iter_mut().for_each(|(transform, mut previous)| {
        if transform.is_changed_after(previous.last_changed()) {
            *previous = PreviousGlobalTransform(transform.affine());
        }
    });
}

#[derive(Resource, Clone)]
pub struct PrepassPipeline {
    pub view_layout_motion_vectors: BindGroupLayoutDescriptor,
    pub view_layout_no_motion_vectors: BindGroupLayoutDescriptor,
    pub mesh_layouts: MeshLayouts,
    pub empty_layout: BindGroupLayoutDescriptor,
    pub default_prepass_shader: Handle<Shader>,

    /// Whether skins will use uniform buffers on account of storage buffers
    /// being unavailable on this platform.
    pub skins_use_uniform_buffers: bool,

    /// Whether mesh metadata will use uniform buffers on account of storage buffers
    /// being unavailable on this platform.
    pub metadata_use_uniform_buffers: bool,

    pub depth_clip_control_supported: bool,

    /// Whether binding arrays (a.k.a. bindless textures) are usable on the
    /// current render device.
    pub binding_arrays_are_usable: bool,
    pub material_pipeline: MaterialPipeline,
}

pub fn init_prepass_pipeline(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    render_adapter: Res<RenderAdapter>,
    mesh_pipeline: Res<MeshPipeline>,
    material_pipeline: Res<MaterialPipeline>,
    asset_server: Res<AssetServer>,
) {
    let visibility_ranges_buffer_binding_type =
        render_device.get_supported_read_only_binding_type(VISIBILITY_RANGES_STORAGE_BUFFER_COUNT);

    let view_layout_motion_vectors = BindGroupLayoutDescriptor::new(
        "prepass_view_layout_motion_vectors",
        &BindGroupLayoutEntries::with_indices(
            ShaderStages::VERTEX_FRAGMENT,
            (
                // View
                (0, uniform_buffer::<ViewUniform>(true)),
                // Globals
                (1, uniform_buffer::<GlobalsUniform>(false)),
                // PreviousViewUniforms
                (2, uniform_buffer::<PreviousViewData>(true)),
                // VisibilityRanges
                (
                    14,
                    buffer_layout(
                        visibility_ranges_buffer_binding_type,
                        false,
                        Some(Vec4::min_size()),
                    )
                    .visibility(ShaderStages::VERTEX),
                ),
            ),
        ),
    );

    let view_layout_no_motion_vectors = BindGroupLayoutDescriptor::new(
        "prepass_view_layout_no_motion_vectors",
        &BindGroupLayoutEntries::with_indices(
            ShaderStages::VERTEX_FRAGMENT,
            (
                // View
                (0, uniform_buffer::<ViewUniform>(true)),
                // Globals
                (1, uniform_buffer::<GlobalsUniform>(false)),
                // VisibilityRanges
                (
                    14,
                    buffer_layout(
                        visibility_ranges_buffer_binding_type,
                        false,
                        Some(Vec4::min_size()),
                    )
                    .visibility(ShaderStages::VERTEX),
                ),
            ),
        ),
    );

    let depth_clip_control_supported = render_device
        .features()
        .contains(WgpuFeatures::DEPTH_CLIP_CONTROL);
    commands.insert_resource(PrepassPipeline {
        view_layout_motion_vectors,
        view_layout_no_motion_vectors,
        mesh_layouts: mesh_pipeline.mesh_layouts.clone(),
        default_prepass_shader: load_embedded_asset!(asset_server.as_ref(), "prepass.wesl"),
        skins_use_uniform_buffers: skin::skins_use_uniform_buffers(&render_device.limits()),
        metadata_use_uniform_buffers: bevy_render::storage_buffers_are_unsupported(
            &render_device.limits(),
        ),
        depth_clip_control_supported,
        binding_arrays_are_usable: binding_arrays_are_usable(&render_device, &render_adapter),
        empty_layout: BindGroupLayoutDescriptor::new("prepass_empty_layout", &[]),
        material_pipeline: material_pipeline.clone(),
    });
}

pub struct PrepassPipelineSpecializer {
    pub pipeline: PrepassPipeline,
    pub properties: Arc<MaterialProperties>,
}

impl SpecializedMeshPipeline for PrepassPipelineSpecializer {
    type Key = ErasedMaterialPipelineKey;

    fn specialize(
        &self,
        key: Self::Key,
        layout: &MeshVertexBufferLayoutRef,
    ) -> Result<RenderPipelineDescriptor, SpecializedMeshPipelineError> {
        let mut shader_defs = Vec::new();
        if self.properties.bindless {
            shader_defs.push("BINDLESS".into());
        }
        let mut descriptor = self.pipeline.specialize(
            key.mesh_key.downcast(),
            shader_defs,
            layout,
            &self.properties,
        )?;

        // This is a bit risky because it's possible to change something that would
        // break the prepass but be fine in the main pass.
        // Since this api is pretty low-level it doesn't matter that much, but it is a potential issue.
        if let Some(specialize) = self.properties.user_specialize {
            specialize(
                &self.pipeline.material_pipeline,
                &mut descriptor,
                layout,
                key,
            )?;
        }

        Ok(descriptor)
    }
}

fn is_depth_only_opaque_prepass(mesh_key: MeshPipelineKey) -> bool {
    let material_free_id = !mesh_key
        .contains(MeshPipelineKey::PLACEMENT_ID_PREPASS | MeshPipelineKey::VISIBILITY_RANGE_DITHER);
    material_free_id
        && mesh_key
            .intersection(MeshPipelineKey::ALL_PREPASS_BITS)
            .difference(MeshPipelineKey::PLACEMENT_ID_PREPASS)
            == MeshPipelineKey::DEPTH_PREPASS
}

impl PrepassPipeline {
    fn specialize(
        &self,
        mesh_key: MeshPipelineKey,
        shader_defs: Vec<ShaderDefVal>,
        layout: &MeshVertexBufferLayoutRef,
        material_properties: &MaterialProperties,
    ) -> Result<RenderPipelineDescriptor, SpecializedMeshPipelineError> {
        let mut shader_defs = shader_defs;
        let mut bind_group_layouts = vec![
            if mesh_key.contains(MeshPipelineKey::MOTION_VECTOR_PREPASS) {
                self.view_layout_motion_vectors.clone()
            } else {
                self.view_layout_no_motion_vectors.clone()
            },
            self.empty_layout.clone(),
        ];
        let mut vertex_attributes = Vec::new();

        // Let the shader code know that it's running in a prepass pipeline.
        // (PBR code will use this to detect that it's running in deferred mode,
        // since that's the only time it gets called from a prepass pipeline.)
        shader_defs.push("PREPASS_PIPELINE".into());

        shader_defs.push(ShaderDefVal::UInt(
            "MATERIAL_BIND_GROUP".into(),
            crate::MATERIAL_BIND_GROUP_INDEX as u32,
        ));
        // For directional light shadow map views, use unclipped depth via either the native GPU feature,
        // or emulated by setting depth in the fragment shader for GPUs that don't support it natively.
        let emulate_unclipped_depth = mesh_key.contains(MeshPipelineKey::UNCLIPPED_DEPTH_ORTHO)
            && !self.depth_clip_control_supported;
        let material_free = is_depth_only_opaque_prepass(mesh_key)
            && !emulate_unclipped_depth
            && !material_properties.prepass_reads_material();
        if material_free {
            // Depth and placement identity can use the model binding alone for opaque draws.
            bind_group_layouts.push(self.empty_layout.clone());
        } else {
            bind_group_layouts.push(
                material_properties
                    .material_layout
                    .as_ref()
                    .unwrap()
                    .clone(),
            );
        }
        #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
        shader_defs.push("WEBGL2".into());
        shader_defs.push("VERTEX_OUTPUT_INSTANCE_INDEX".into());
        let view_projection = mesh_key.intersection(MeshPipelineKey::VIEW_PROJECTION_RESERVED_BITS);
        if view_projection == MeshPipelineKey::VIEW_PROJECTION_NONSTANDARD {
            shader_defs.push("VIEW_PROJECTION_NONSTANDARD".into());
        } else if view_projection == MeshPipelineKey::VIEW_PROJECTION_PERSPECTIVE {
            shader_defs.push("VIEW_PROJECTION_PERSPECTIVE".into());
        } else if view_projection == MeshPipelineKey::VIEW_PROJECTION_ORTHOGRAPHIC {
            shader_defs.push("VIEW_PROJECTION_ORTHOGRAPHIC".into());
        }
        if mesh_key.contains(MeshPipelineKey::DEPTH_PREPASS) {
            shader_defs.push("DEPTH_PREPASS".into());
        }
        if mesh_key.contains(MeshPipelineKey::MAY_DISCARD) {
            shader_defs.push("MAY_DISCARD".into());
        }
        let blend_key = mesh_key.intersection(MeshPipelineKey::BLEND_RESERVED_BITS);
        if blend_key == MeshPipelineKey::BLEND_PREMULTIPLIED_ALPHA {
            shader_defs.push("BLEND_PREMULTIPLIED_ALPHA".into());
        }
        if blend_key == MeshPipelineKey::BLEND_ALPHA {
            shader_defs.push("BLEND_ALPHA".into());
        }
        if layout.0.contains(Mesh::ATTRIBUTE_POSITION) {
            shader_defs.push("VERTEX_POSITIONS".into());
            if layout
                .0
                .get_attribute_compression()
                .contains(MeshAttributeCompressionFlags::COMPRESS_POSITION)
            {
                shader_defs.push("VERTEX_POSITIONS_COMPRESSED".into());
            }
            vertex_attributes.push(Mesh::ATTRIBUTE_POSITION.at_shader_location(0));
        }
        if emulate_unclipped_depth {
            shader_defs.push("UNCLIPPED_DEPTH_ORTHO_EMULATION".into());
            // PERF: This line forces the "prepass fragment shader" to always run in
            // common scenarios like "directional light calculation". Doing so resolves
            // a pretty nasty depth clamping bug, but it also feels a bit excessive.
            // We should try to find a way to resolve this without forcing the fragment
            // shader to run.
            // https://github.com/bevyengine/bevy/pull/8877
            shader_defs.push("PREPASS_FRAGMENT".into());
        }
        let unclipped_depth = mesh_key.contains(MeshPipelineKey::UNCLIPPED_DEPTH_ORTHO)
            && self.depth_clip_control_supported;
        if layout.0.contains(Mesh::ATTRIBUTE_UV_0) {
            shader_defs.push("VERTEX_UVS".into());
            shader_defs.push("VERTEX_UVS_A".into());
            if layout
                .0
                .get_attribute_compression()
                .contains(MeshAttributeCompressionFlags::COMPRESS_UV0)
            {
                shader_defs.push("VERTEX_UVS_A_COMPRESSED".into());
            }
            vertex_attributes.push(Mesh::ATTRIBUTE_UV_0.at_shader_location(1));
        }
        if layout.0.contains(Mesh::ATTRIBUTE_UV_1) {
            shader_defs.push("VERTEX_UVS".into());
            shader_defs.push("VERTEX_UVS_B".into());
            if layout
                .0
                .get_attribute_compression()
                .contains(MeshAttributeCompressionFlags::COMPRESS_UV1)
            {
                shader_defs.push("VERTEX_UVS_B_COMPRESSED".into());
            }
            vertex_attributes.push(Mesh::ATTRIBUTE_UV_1.at_shader_location(2));
        }
        if mesh_key.contains(MeshPipelineKey::NORMAL_PREPASS) {
            shader_defs.push("NORMAL_PREPASS".into());
        }
        if mesh_key.intersects(MeshPipelineKey::NORMAL_PREPASS | MeshPipelineKey::DEFERRED_PREPASS)
        {
            shader_defs.push("NORMAL_PREPASS_OR_DEFERRED_PREPASS".into());
            if layout.0.contains(Mesh::ATTRIBUTE_NORMAL) {
                shader_defs.push("VERTEX_NORMALS".into());
                if layout
                    .0
                    .get_attribute_compression()
                    .contains(MeshAttributeCompressionFlags::COMPRESS_NORMAL)
                {
                    shader_defs.push("VERTEX_NORMALS_COMPRESSED".into());
                }
                vertex_attributes.push(Mesh::ATTRIBUTE_NORMAL.at_shader_location(3));
            } else if mesh_key.contains(MeshPipelineKey::NORMAL_PREPASS) {
                warn!(
                    "The default normal prepass expects the mesh to have vertex normal attributes."
                );
            }
            if layout.0.contains(Mesh::ATTRIBUTE_TANGENT) {
                shader_defs.push("VERTEX_TANGENTS".into());
                if layout
                    .0
                    .get_attribute_compression()
                    .contains(MeshAttributeCompressionFlags::COMPRESS_TANGENT)
                {
                    shader_defs.push("VERTEX_TANGENTS_COMPRESSED".into());
                }
                vertex_attributes.push(Mesh::ATTRIBUTE_TANGENT.at_shader_location(4));
            }
        }
        if mesh_key
            .intersects(MeshPipelineKey::MOTION_VECTOR_PREPASS | MeshPipelineKey::DEFERRED_PREPASS)
        {
            shader_defs.push("MOTION_VECTOR_PREPASS_OR_DEFERRED_PREPASS".into());
        }
        if mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS) {
            shader_defs.push("DEFERRED_PREPASS".into());
        }
        if mesh_key.contains(MeshPipelineKey::PLACEMENT_ID_PREPASS) {
            shader_defs.push("PLACEMENT_ID_PREPASS".into());
        }
        if mesh_key.contains(MeshPipelineKey::LIGHTMAPPED) {
            shader_defs.push("LIGHTMAP".into());
        }
        if mesh_key.contains(MeshPipelineKey::LIGHTMAP_BICUBIC_SAMPLING) {
            shader_defs.push("LIGHTMAP_BICUBIC_SAMPLING".into());
        }
        if layout.0.contains(Mesh::ATTRIBUTE_COLOR) {
            shader_defs.push("VERTEX_COLORS".into());
            vertex_attributes.push(Mesh::ATTRIBUTE_COLOR.at_shader_location(7));
        }
        if mesh_key.contains(MeshPipelineKey::MOTION_VECTOR_PREPASS) {
            shader_defs.push("MOTION_VECTOR_PREPASS".into());
        }
        if mesh_key.contains(MeshPipelineKey::HAS_PREVIOUS_SKIN) {
            shader_defs.push("HAS_PREVIOUS_SKIN".into());
        }
        if mesh_key.contains(MeshPipelineKey::HAS_PREVIOUS_MORPH) {
            shader_defs.push("HAS_PREVIOUS_MORPH".into());
        }
        if self.binding_arrays_are_usable {
            shader_defs.push("MULTIPLE_LIGHTMAPS_IN_ARRAY".into());
        }
        if mesh_key.contains(MeshPipelineKey::VISIBILITY_RANGE_DITHER) {
            shader_defs.push("VISIBILITY_RANGE_DITHER".into());
        }
        if mesh_key.intersects(
            MeshPipelineKey::NORMAL_PREPASS
                | MeshPipelineKey::MOTION_VECTOR_PREPASS
                | MeshPipelineKey::DEFERRED_PREPASS
                | MeshPipelineKey::PLACEMENT_ID_PREPASS,
        ) {
            shader_defs.push("PREPASS_FRAGMENT".into());
        }
        if self.metadata_use_uniform_buffers {
            shader_defs.push("METADATA_USE_UNIFORM_BUFFERS".into());
        }
        let bind_group = setup_morph_and_skinning_defs(
            &self.mesh_layouts,
            layout,
            5,
            &mesh_key,
            &mut shader_defs,
            &mut vertex_attributes,
            self.skins_use_uniform_buffers,
        );
        bind_group_layouts.insert(2, bind_group);
        let vertex_buffer_layout = layout.0.get_layout(&vertex_attributes)?;
        // Setup prepass fragment targets - normals in slot 0 (or None if not needed), motion vectors in slot 1
        let mut targets = prepass_target_descriptors(
            mesh_key.contains(MeshPipelineKey::NORMAL_PREPASS),
            mesh_key.contains(MeshPipelineKey::MOTION_VECTOR_PREPASS),
            mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS),
            mesh_key.contains(MeshPipelineKey::PLACEMENT_ID_PREPASS),
        );

        if targets.iter().all(Option::is_none) {
            // if no targets are required then clear the list, so that no fragment shader is required
            // (though one may still be used for discarding depth buffer writes)
            targets.clear();
        }

        // Color outputs, material discard and emulated depth clamping need a fragment stage.
        let fragment_required = !targets.is_empty()
            || emulate_unclipped_depth
            || (mesh_key.contains(MeshPipelineKey::MAY_DISCARD)
                && material_properties
                    .get_shader(PrepassFragmentShader)
                    .is_some());

        let fragment = fragment_required.then(|| {
            // Use the fragment shader from the material
            let frag_shader_handle = if material_free {
                self.default_prepass_shader.clone()
            } else if mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS) {
                match material_properties.get_shader(DeferredFragmentShader) {
                    Some(frag_shader_handle) => frag_shader_handle,
                    None => self.default_prepass_shader.clone(),
                }
            } else {
                match material_properties.get_shader(PrepassFragmentShader) {
                    Some(frag_shader_handle) => frag_shader_handle,
                    None => self.default_prepass_shader.clone(),
                }
            };

            FragmentState {
                shader: frag_shader_handle,
                shader_defs: shader_defs.clone(),
                targets,
                ..default()
            }
        });

        // Use the vertex shader from the material if present
        let vert_shader_handle = if mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS) {
            if let Some(handle) = material_properties.get_shader(DeferredVertexShader) {
                handle
            } else {
                self.default_prepass_shader.clone()
            }
        } else if let Some(handle) = material_properties.get_shader(PrepassVertexShader) {
            handle
        } else {
            self.default_prepass_shader.clone()
        };
        let descriptor = RenderPipelineDescriptor {
            vertex: VertexState {
                shader: vert_shader_handle,
                shader_defs,
                buffers: vec![vertex_buffer_layout],
                ..default()
            },
            fragment,
            layout: bind_group_layouts,
            primitive: PrimitiveState {
                topology: mesh_key.primitive_topology(),
                strip_index_format: mesh_key.strip_index_format(),
                unclipped_depth,
                ..default()
            },
            depth_stencil: Some(DepthStencilState {
                format: CORE_3D_DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(CompareFunction::GreaterEqual),
                stencil: StencilState {
                    front: StencilFaceState::IGNORE,
                    back: StencilFaceState::IGNORE,
                    read_mask: 0,
                    write_mask: 0,
                },
                bias: DepthBiasState {
                    constant: 0,
                    slope_scale: 0.0,
                    clamp: 0.0,
                },
            }),
            multisample: MultisampleState {
                count: mesh_key.msaa_samples(),
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            label: Some("prepass_pipeline".into()),
            ..default()
        };
        Ok(descriptor)
    }
}

// Extract the render phases for the prepass
pub fn extract_camera_previous_view_data(
    mut commands: Commands,
    cameras_3d: Extract<Query<(RenderEntity, &Camera, Option<&PreviousViewData>), With<Camera3d>>>,
) {
    for (entity, camera, maybe_previous_view_data) in cameras_3d.iter() {
        let mut entity = commands
            .get_entity(entity)
            .expect("Camera entity wasn't synced.");
        if camera.is_active {
            if let Some(previous_view_data) = maybe_previous_view_data {
                entity.insert(previous_view_data.clone());
            }
        } else {
            entity.remove::<PreviousViewData>();
        }
    }
}

pub fn prepare_previous_view_uniforms(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    mut previous_view_uniforms: ResMut<PreviousViewUniforms>,
    views: Query<
        (
            Entity,
            &ExtractedView,
            Option<&PreviousViewData>,
            Option<&PreviousTemporalJitter>,
            Option<&TemporalJitter>,
            Option<&MainPassResolutionOverride>,
        ),
        Or<(With<Camera3d>, With<ShadowView>)>,
    >,
) {
    let views_iter = views.iter();
    let view_count = views_iter.len();
    let Some(mut writer) =
        previous_view_uniforms
            .uniforms
            .get_writer(view_count, &render_device, &render_queue)
    else {
        return;
    };

    for (
        entity,
        camera,
        maybe_previous_view_uniforms,
        maybe_previous_jitter,
        maybe_jitter,
        resolution_override,
    ) in views_iter
    {
        let mut prev_view_data = match maybe_previous_view_uniforms {
            Some(previous_view) => previous_view.clone(),
            None => {
                let world_from_view = camera.world_from_view.affine();
                let view_from_world = Mat4::from(world_from_view.inverse());
                let view_from_clip = camera.clip_from_view.inverse();

                PreviousViewData {
                    view_from_world,
                    clip_from_world: camera.clip_from_view * view_from_world,
                    unjittered_clip_from_world: camera.clip_from_view * view_from_world,
                    clip_from_view: camera.clip_from_view,
                    world_from_clip: Mat4::from(world_from_view) * view_from_clip,
                    view_from_clip,
                }
            }
        };

        // The previous frame's depth/gbuffer were rasterized with that frame's temporal
        // jitter, but `PreviousViewData` is recorded in the main world, which doesn't know
        // the jitter (it's applied in the render world). Re-apply it here so that
        // reconstructing positions from the previous frame's textures through these
        // matrices is exact.
        if let Some(previous_jitter) = maybe_previous_jitter {
            let mut clip_from_view = prev_view_data.clip_from_view;
            previous_jitter
                .jitter
                .jitter_projection(&mut clip_from_view, previous_jitter.view_size);
            let view_from_clip = clip_from_view.inverse();
            let world_from_view = prev_view_data.view_from_world.inverse();

            prev_view_data.clip_from_view = clip_from_view;
            prev_view_data.view_from_clip = view_from_clip;
            prev_view_data.clip_from_world = clip_from_view * prev_view_data.view_from_world;
            prev_view_data.world_from_clip = world_from_view * view_from_clip;
        }

        commands.entity(entity).insert(PreviousViewUniformOffset {
            offset: writer.write(&prev_view_data),
        });

        // Record this frame's jitter so next frame's iteration (above) can reproduce the
        // jittered matrices this frame's depth/gbuffer were rasterized with.
        match maybe_jitter {
            Some(jitter) => {
                let mut view_size = Vec2::new(camera.viewport.z as f32, camera.viewport.w as f32);
                if let Some(resolution_override) = resolution_override {
                    view_size = resolution_override.0.as_vec2();
                }

                commands.entity(entity).insert(PreviousTemporalJitter {
                    jitter: jitter.clone(),
                    view_size,
                });
            }
            None => {
                commands.entity(entity).remove::<PreviousTemporalJitter>();
            }
        }
    }
}

/// Render-world component recording the [`TemporalJitter`] a view was rendered with, plus
/// the viewport size it applies to, so that the *next* frame's [`prepare_previous_view_uniforms`]
/// can reproduce the jittered matrices the previous frame's depth/gbuffer were rasterized with.
#[derive(Component, Clone)]
pub struct PreviousTemporalJitter {
    pub jitter: TemporalJitter,
    pub view_size: Vec2,
}

#[derive(Resource)]
pub struct PrepassViewBindGroup {
    pub motion_vectors: Option<BindGroup>,
    pub no_motion_vectors: Option<BindGroup>,
    pub(crate) no_motion_frame: Option<u32>,
    pub empty_bind_group: BindGroup,
}

pub fn init_prepass_view_bind_group(
    mut commands: Commands,
    render_device: Res<RenderDevice>,
    pipeline_cache: Res<PipelineCache>,
    pipeline: Res<PrepassPipeline>,
) {
    let empty_bind_group = render_device.create_bind_group(
        "prepass_view_empty_bind_group",
        &pipeline_cache.get_bind_group_layout(&pipeline.empty_layout),
        &[],
    );
    commands.insert_resource(PrepassViewBindGroup {
        motion_vectors: None,
        no_motion_vectors: None,
        no_motion_frame: None,
        empty_bind_group,
    });
}

pub(crate) fn prepare_no_motion_prepass_view_bind_group(
    render_device: Res<RenderDevice>,
    pipeline_cache: Res<PipelineCache>,
    prepass_pipeline: Res<PrepassPipeline>,
    view_uniforms: Res<ViewUniforms>,
    globals_buffer: Res<GlobalsBuffer>,
    visibility_ranges: Res<RenderVisibilityRanges>,
    mut prepass_view_bind_group: ResMut<PrepassViewBindGroup>,
) {
    prepass_view_bind_group.no_motion_frame = None;
    if let (Some(view_binding), Some(globals_binding), Some(visibility_ranges_buffer)) = (
        view_uniforms.uniforms.binding(),
        globals_buffer.buffer.binding(),
        visibility_ranges.buffer().buffer(),
    ) {
        prepass_view_bind_group.no_motion_vectors = Some(render_device.create_bind_group(
            "prepass_view_no_motion_vectors_bind_group",
            &pipeline_cache.get_bind_group_layout(&prepass_pipeline.view_layout_no_motion_vectors),
            &BindGroupEntries::with_indices((
                (0, view_binding),
                (1, globals_binding),
                (14, visibility_ranges_buffer.as_entire_binding()),
            )),
        ));
        prepass_view_bind_group.no_motion_frame = view_uniforms.prepared_frame;
    }
}

pub fn prepare_prepass_view_bind_group(
    render_device: Res<RenderDevice>,
    pipeline_cache: Res<PipelineCache>,
    prepass_pipeline: Res<PrepassPipeline>,
    view_uniforms: Res<ViewUniforms>,
    globals_buffer: Res<GlobalsBuffer>,
    previous_view_uniforms: Res<PreviousViewUniforms>,
    visibility_ranges: Res<RenderVisibilityRanges>,
    mut prepass_view_bind_group: ResMut<PrepassViewBindGroup>,
) {
    if let (Some(view_binding), Some(globals_binding), Some(visibility_ranges_buffer)) = (
        view_uniforms.uniforms.binding(),
        globals_buffer.buffer.binding(),
        visibility_ranges.buffer().buffer(),
    ) {
        if let Some(previous_view_uniforms_binding) = previous_view_uniforms.uniforms.binding() {
            prepass_view_bind_group.motion_vectors = Some(render_device.create_bind_group(
                "prepass_view_motion_vectors_bind_group",
                &pipeline_cache.get_bind_group_layout(&prepass_pipeline.view_layout_motion_vectors),
                &BindGroupEntries::with_indices((
                    (0, view_binding),
                    (1, globals_binding),
                    (2, previous_view_uniforms_binding),
                    (14, visibility_ranges_buffer.as_entire_binding()),
                )),
            ));
        }
    }
}

/// Stores the [`SpecializedPrepassMaterialViewPipelineCache`] for each view.
#[derive(Resource, Deref, DerefMut, Default)]
pub struct SpecializedPrepassMaterialPipelineCache {
    // view_entity -> view pipeline cache
    #[deref]
    map: HashMap<RetainedViewEntity, SpecializedPrepassMaterialViewPipelineCache>,
}

/// Stores the cached render pipeline ID for each entity in a single view, as
/// well as the last time it was changed.
#[derive(Default)]
pub struct SpecializedPrepassMaterialViewPipelineCache {
    map: MainEntityHashMap<PrepassSpecialization>,
}

impl SpecializedPrepassMaterialViewPipelineCache {
    pub fn get(&self, entity: &MainEntity) -> Option<&(Tick, CachedRenderPipelineId, DrawFunctionId)> {
        self.map.get(entity).map(|entry| &entry.pipeline)
    }
}

#[derive(Clone, Copy)]
struct PrepassSpecialization {
    pipeline: (Tick, CachedRenderPipelineId, DrawFunctionId),
    phase: PrepassPhase,
}

#[derive(Clone, Copy)]
enum PrepassPhase {
    Opaque,
    Masked,
    DeferredOpaque,
    DeferredMasked,
}

#[derive(Resource, Deref, DerefMut, Default, Clone)]
pub struct ViewKeyPrepassCache(HashMap<RetainedViewEntity, MeshPipelineKey>);

pub fn check_prepass_views_need_specialization(
    mut view_key_cache: ResMut<ViewKeyPrepassCache>,
    mut dirty_specializations: ResMut<DirtySpecializations>,
    mut views: Query<(
        &ExtractedView,
        &Msaa,
        Option<&DepthPrepass>,
        Option<&NormalPrepass>,
        Option<&MotionVectorPrepass>,
        Has<PlacementIdPrepass>,
    )>,
) {
    for (view, msaa, depth_prepass, normal_prepass, motion_vector_prepass, placement_id) in
        views.iter_mut()
    {
        let mut view_key = MeshPipelineKey::from_msaa_samples(msaa.samples());
        if depth_prepass.is_some() {
            view_key |= MeshPipelineKey::DEPTH_PREPASS;
        }
        if normal_prepass.is_some() {
            view_key |= MeshPipelineKey::NORMAL_PREPASS;
        }
        if motion_vector_prepass.is_some() {
            view_key |= MeshPipelineKey::MOTION_VECTOR_PREPASS;
        }
        if placement_id {
            view_key |= MeshPipelineKey::PLACEMENT_ID_PREPASS;
        }

        if let Some(current_key) = view_key_cache.get_mut(&view.retained_view_entity) {
            if *current_key != view_key {
                view_key_cache.insert(view.retained_view_entity, view_key);
                dirty_specializations
                    .views
                    .insert(view.retained_view_entity);
            }
        } else {
            view_key_cache.insert(view.retained_view_entity, view_key);
            dirty_specializations
                .views
                .insert(view.retained_view_entity);
        }
    }
}

pub(crate) struct PrepassSpecializationWorkItem {
    visible_entity: MainEntity,
    retained_view_entity: RetainedViewEntity,
    mesh_key: MeshPipelineKey,
    layout: MeshVertexBufferLayoutRef,
    properties: Arc<MaterialProperties>,
    material_type_id: TypeId,
}

fn prepass_material_mesh_key(
    view: MeshPipelineKey,
    mesh: MeshPipelineKey,
    msaa: &Msaa,
    properties: &MaterialProperties,
    deferred: bool,
) -> MeshPipelineKey {
    let mut key = view | mesh | alpha_mode_pipeline_key(properties.alpha_mode, msaa);
    if deferred {
        key |= MeshPipelineKey::DEFERRED_PREPASS;
    }
    if properties.prepass_reads_material() {
        key |= MeshPipelineKey::PREPASS_READS_MATERIAL;
    }
    key
}

fn prepass_specialization_key(
    material_type_id: TypeId,
    mesh_key: MeshPipelineKey,
    properties: &MaterialProperties,
) -> ErasedMaterialPipelineKey {
    ErasedMaterialPipelineKey {
        type_id: material_type_id,
        mesh_key: ErasedMeshPipelineKey::new(mesh_key),
        material_key: properties.material_key.clone(),
    }
}

fn prepass_draw_function(
    properties: &MaterialProperties,
    mesh_key: MeshPipelineKey,
    depth_clip_control_supported: bool,
) -> Option<(DrawFunctionId, bool)> {
    let emulated_clip =
        mesh_key.contains(MeshPipelineKey::UNCLIPPED_DEPTH_ORTHO) && !depth_clip_control_supported;
    let deferred = mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS);
    let depth_only = !deferred
        && matches!(properties.render_phase_type, RenderPhaseType::Opaque)
        && is_depth_only_opaque_prepass(mesh_key)
        && !emulated_clip;
    let draw = match properties.render_phase_type {
        RenderPhaseType::Opaque if deferred => {
            properties.get_draw_function(DeferredOpaqueDrawFunction)
        }
        RenderPhaseType::Opaque if depth_only => {
            properties.get_draw_function(PrepassOpaqueDepthOnlyDrawFunction)
        }
        RenderPhaseType::Opaque => properties.get_draw_function(PrepassOpaqueDrawFunction),
        RenderPhaseType::AlphaMask if deferred => {
            properties.get_draw_function(DeferredAlphaMaskDrawFunction)
        }
        RenderPhaseType::AlphaMask => properties.get_draw_function(PrepassAlphaMaskDrawFunction),
        RenderPhaseType::Transmissive | RenderPhaseType::Transparent => None,
    };
    draw.map(|draw| (draw, depth_only))
}

/// Holds all entities with mesh materials for which the prepass couldn't be
/// specialized and/or queued because their materials hadn't loaded yet.
///
/// See the [`PendingQueues`] documentation for more information.
#[derive(Default, Deref, DerefMut, Resource)]
pub struct PendingPrepassMeshMaterialQueues(pub PendingQueues);

#[derive(SystemParam)]
pub(crate) struct SpecializePrepassSystemParam<'w, 's> {
    render_meshes: Res<'w, RenderAssets<RenderMesh>>,
    render_materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    render_mesh_instances: Res<'w, RenderMeshInstances>,
    render_material_instances: Res<'w, RenderMaterialInstances>,
    render_lightmaps: Res<'w, RenderLightmaps>,
    render_visibility_ranges: Res<'w, RenderVisibilityRanges>,
    view_key_cache: Res<'w, ViewKeyPrepassCache>,
    views: Query<
        'w,
        's,
        (
            &'static ExtractedView,
            &'static RenderVisibleEntities,
            &'static Msaa,
            Option<&'static MotionVectorPrepass>,
            Option<&'static DeferredPrepass>,
        ),
    >,
    opaque_prepass_render_phases: Res<'w, ViewBinnedRenderPhases<Opaque3dPrepass>>,
    alpha_mask_prepass_render_phases: Res<'w, ViewBinnedRenderPhases<AlphaMask3dPrepass>>,
    opaque_deferred_render_phases: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    alpha_mask_deferred_render_phases: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    specialized_prepass_material_pipeline_cache:
        ResMut<'w, SpecializedPrepassMaterialPipelineCache>,
    pending_prepass_mesh_material_queues: ResMut<'w, PendingPrepassMeshMaterialQueues>,
    dirty_specializations: Res<'w, DirtySpecializations>,
    this_run: SystemChangeTick,
}

pub(crate) fn specialize_prepass_material_meshes(
    world: &mut World,
    state: &mut SystemState<SpecializePrepassSystemParam>,
    mut work_items: Local<Vec<PrepassSpecializationWorkItem>>,
    mut removals: Local<Vec<(RetainedViewEntity, MainEntity)>>,
    mut all_views: Local<HashSet<RetainedViewEntity, FixedHasher>>,
) {
    work_items.clear();
    removals.clear();
    all_views.clear();

    let this_run;

    {
        let SpecializePrepassSystemParam {
            render_meshes,
            render_materials,
            render_mesh_instances,
            render_material_instances,
            render_lightmaps,
            render_visibility_ranges,
            view_key_cache,
            views,
            opaque_prepass_render_phases,
            alpha_mask_prepass_render_phases,
            opaque_deferred_render_phases,
            alpha_mask_deferred_render_phases,
            mut specialized_prepass_material_pipeline_cache,
            mut pending_prepass_mesh_material_queues,
            dirty_specializations,
            this_run: system_change_tick,
        } = state.get_mut(world).unwrap();

        this_run = system_change_tick.this_run();

        for (extracted_view, visible_entities, msaa, motion_vector_prepass, deferred_prepass) in
            &views
        {
            if !opaque_deferred_render_phases.contains_key(&extracted_view.retained_view_entity)
                && !alpha_mask_deferred_render_phases
                    .contains_key(&extracted_view.retained_view_entity)
                && !opaque_prepass_render_phases.contains_key(&extracted_view.retained_view_entity)
                && !alpha_mask_prepass_render_phases
                    .contains_key(&extracted_view.retained_view_entity)
            {
                continue;
            }

            let Some(view_key) = view_key_cache.get(&extracted_view.retained_view_entity) else {
                continue;
            };

            all_views.insert(extracted_view.retained_view_entity);

            let Some(render_visible_mesh_entities) = visible_entities.get::<Mesh3d>() else {
                continue;
            };

            // Fetch the pending mesh material queues for this view.
            let view_pending_prepass_mesh_material_queues = pending_prepass_mesh_material_queues
                .prepare_for_new_frame(extracted_view.retained_view_entity);

            // Initialize the pending queues.
            let mut maybe_specialized_prepass_material_pipeline_cache =
                specialized_prepass_material_pipeline_cache
                    .get_mut(&extracted_view.retained_view_entity);

            // Remove cached pipeline IDs corresponding to entities that
            // either have been removed or need to be respecialized.
            if let Some(ref mut specialized_prepass_material_pipeline_cache) =
                maybe_specialized_prepass_material_pipeline_cache
            {
                if dirty_specializations
                    .must_wipe_specializations_for_view(extracted_view.retained_view_entity)
                {
                    specialized_prepass_material_pipeline_cache.map.clear();
                } else {
                    for &renderable_entity in dirty_specializations.iter_to_despecialize() {
                        specialized_prepass_material_pipeline_cache.map.remove(&renderable_entity);
                    }
                }
            }

            // Now process all meshes that need to be specialized.
            for (render_entity, visible_entity) in dirty_specializations.iter_to_specialize(
                extracted_view.retained_view_entity,
                render_visible_mesh_entities,
                &view_pending_prepass_mesh_material_queues.prev_frame,
            ) {
                if maybe_specialized_prepass_material_pipeline_cache
                    .as_ref()
                    .is_some_and(|specialized_prepass_material_pipeline_cache| {
                        specialized_prepass_material_pipeline_cache.map.contains_key(visible_entity)
                    })
                {
                    continue;
                }

                // Check for material instance, mesh, and material. If any of
                // these fail, it's probably because the relevant asset hasn't
                // loaded yet. In that case, add the entity to the list of
                // pending mesh materials and bail.
                let Some(material_instance) =
                    render_material_instances.instances.get(visible_entity)
                else {
                    view_pending_prepass_mesh_material_queues
                        .current_frame
                        .insert((*render_entity, *visible_entity));
                    continue;
                };
                let Some(mesh_instance) =
                    render_mesh_instances.render_mesh_queue_data(*visible_entity)
                else {
                    view_pending_prepass_mesh_material_queues
                        .current_frame
                        .insert((*render_entity, *visible_entity));
                    continue;
                };
                let Some(material) = render_materials.get(material_instance.asset_id) else {
                    view_pending_prepass_mesh_material_queues
                        .current_frame
                        .insert((*render_entity, *visible_entity));
                    continue;
                };
                if !material.properties.prepass_enabled {
                    // If the material was previously specialized for prepass, remove it
                    removals.push((extracted_view.retained_view_entity, *visible_entity));
                    continue;
                }
                let Some(mesh) = render_meshes.get(mesh_instance.mesh_asset_id()) else {
                    view_pending_prepass_mesh_material_queues
                        .current_frame
                        .insert((*render_entity, *visible_entity));
                    continue;
                };

                if !matches!(
                    material.properties.alpha_mode,
                    AlphaMode::Opaque | AlphaMode::AlphaToCoverage | AlphaMode::Mask(_)
                ) {
                    // In case this material was previously in a valid alpha_mode, remove it to
                    // stop the queue system from assuming its retained cache to be valid.
                    removals.push((extracted_view.retained_view_entity, *visible_entity));
                    continue;
                }

                if material.properties.reads_view_transmission_texture {
                    // No-op: Materials reading from `ViewTransmissionTexture` are not rendered in the `Opaque3d`
                    // phase, and are therefore also excluded from the prepass much like alpha-blended materials.
                    removals.push((extracted_view.retained_view_entity, *visible_entity));
                    continue;
                }

                let forward = match material.properties.render_method {
                    OpaqueRendererMethod::Forward => true,
                    OpaqueRendererMethod::Deferred => false,
                    OpaqueRendererMethod::Auto => unreachable!(),
                };
                if !forward && deferred_prepass.is_none() {
                    continue;
                }

                let deferred = !forward;

                let mut mesh_key = prepass_material_mesh_key(
                    *view_key,
                    MeshPipelineKey::from_bits_retain(mesh.key_bits.bits()),
                    msaa,
                    &material.properties,
                    deferred,
                );

                if let Some(lightmap) = render_lightmaps.render_lightmaps.get(visible_entity) {
                    // Even though we don't use the lightmap in the forward prepass, the
                    // `SetMeshBindGroup` render command will bind the data for it. So
                    // we need to include the appropriate flag in the mesh pipeline key
                    // to ensure that the necessary bind group layout entries are
                    // present.
                    mesh_key |= MeshPipelineKey::LIGHTMAPPED;

                    if lightmap.bicubic_sampling && deferred {
                        mesh_key |= MeshPipelineKey::LIGHTMAP_BICUBIC_SAMPLING;
                    }
                }

                if render_visibility_ranges
                    .entity_has_crossfading_visibility_ranges(*visible_entity)
                {
                    mesh_key |= MeshPipelineKey::VISIBILITY_RANGE_DITHER;
                }

                // If the previous frame has skins or morph targets, note that.
                if motion_vector_prepass.is_some() {
                    if mesh_instance
                        .flags()
                        .contains(RenderMeshInstanceFlags::HAS_PREVIOUS_SKIN)
                    {
                        mesh_key |= MeshPipelineKey::HAS_PREVIOUS_SKIN;
                    }
                    if mesh_instance
                        .flags()
                        .contains(RenderMeshInstanceFlags::HAS_PREVIOUS_MORPH)
                    {
                        mesh_key |= MeshPipelineKey::HAS_PREVIOUS_MORPH;
                    }
                }

                work_items.push(PrepassSpecializationWorkItem {
                    visible_entity: *visible_entity,
                    retained_view_entity: extracted_view.retained_view_entity,
                    mesh_key,
                    layout: mesh.layout.clone(),
                    properties: material.properties.clone(),
                    material_type_id: material_instance.asset_id.type_id(),
                });
            }
        }

        pending_prepass_mesh_material_queues.expire_stale_views(&all_views);
    }

    let depth_clip_control_supported = world
        .resource::<PrepassPipeline>()
        .depth_clip_control_supported;
    let time_normals = world.contains_resource::<NormalPrepassTimingVariants>();

    for item in work_items.drain(..) {
        let Some(prepass_specialize) = item.properties.prepass_specialize else {
            continue;
        };

        let key =
            prepass_specialization_key(item.material_type_id, item.mesh_key, &item.properties);

        let Some((draw_function, _)) = prepass_draw_function(
            &item.properties,
            item.mesh_key,
            depth_clip_control_supported,
        ) else {
            continue;
        };

        match prepass_specialize(world, &key, &item.layout, &item.properties) {
            Ok(pipeline_id) => {
                let deferred = item.mesh_key.contains(MeshPipelineKey::DEFERRED_PREPASS);
                let phase = match (item.properties.render_phase_type, deferred) {
                    (RenderPhaseType::Opaque, false) => PrepassPhase::Opaque,
                    (RenderPhaseType::AlphaMask, false) => PrepassPhase::Masked,
                    (RenderPhaseType::Opaque, true) => PrepassPhase::DeferredOpaque,
                    (RenderPhaseType::AlphaMask, true) => PrepassPhase::DeferredMasked,
                    _ => continue,
                };
                world
                    .resource_mut::<SpecializedPrepassMaterialPipelineCache>()
                    .entry(item.retained_view_entity)
                    .or_default()
                    .map
                    .insert(item.visible_entity, PrepassSpecialization {
                        phase,
                        pipeline: (this_run, pipeline_id, draw_function),
                    });
                if time_normals && item.mesh_key.contains(MeshPipelineKey::NORMAL_PREPASS) {
                    let off_mesh_key = item.mesh_key.difference(MeshPipelineKey::NORMAL_PREPASS);
                    let Some((off_draw, depth_only)) = prepass_draw_function(
                        &item.properties,
                        off_mesh_key,
                        depth_clip_control_supported,
                    ) else {
                        continue;
                    };
                    let off_key = ErasedMaterialPipelineKey {
                        mesh_key: ErasedMeshPipelineKey::new(off_mesh_key),
                        ..key
                    };
                    match prepass_specialize(world, &off_key, &item.layout, &item.properties) {
                        Ok(off_pipeline) => {
                            world.resource_mut::<NormalPrepassTimingVariants>().record(
                                pipeline_id,
                                draw_function,
                                off_pipeline,
                                off_draw,
                                depth_only,
                            )
                        }
                        Err(err) => {
                            tracing::warn!(?err, "normal prepass witness variant unavailable")
                        }
                    }
                }
            }
            Err(err) => error!("{}", err),
        }
    }

    if !removals.is_empty() {
        let mut cache = world.resource_mut::<SpecializedPrepassMaterialPipelineCache>();
        for (view, entity) in removals.drain(..) {
            if let Some(view_cache) = cache.get_mut(&view) {
                view_cache.map.remove(&entity);
            }
        }
    }

    world
        .resource_mut::<SpecializedPrepassMaterialPipelineCache>()
        .retain(|view, _| all_views.contains(view));
}

pub fn queue_prepass_material_meshes(
    render_mesh_instances: Res<RenderMeshInstances>,
    render_materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    render_material_instances: Res<RenderMaterialInstances>,
    mesh_allocator: Res<MeshAllocator>,
    (gpu_preprocessing_support, packet_buffers, gpu_scene, opaque_draws, mask_draws): (
        Res<GpuPreprocessingSupport>,
        Res<crate::StaticMeshInstanceBuffers>,
        Option<Res<crate::render::mesh::StaticColorSceneEnabled>>,
        Res<DrawFunctions<Opaque3dDeferred>>,
        Res<DrawFunctions<AlphaMask3dDeferred>>,
    ),
    mut opaque_prepass_render_phases: ResMut<ViewBinnedRenderPhases<Opaque3dPrepass>>,
    mut alpha_mask_prepass_render_phases: ResMut<ViewBinnedRenderPhases<AlphaMask3dPrepass>>,
    mut opaque_deferred_render_phases: ResMut<ViewBinnedRenderPhases<Opaque3dDeferred>>,
    mut alpha_mask_deferred_render_phases: ResMut<ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    views: Query<(
        &ExtractedView,
        &RenderVisibleEntities,
        Has<crate::MainViewMeshLodCamera>,
        Has<bevy_render::view::NoIndirectDrawing>,
    )>,
    specialized_material_pipeline_cache: Res<SpecializedPrepassMaterialPipelineCache>,
    mut pending_prepass_mesh_material_queues: ResMut<PendingPrepassMeshMaterialQueues>,
    dirty_specializations: Res<DirtySpecializations>,
    mut mesh_instances_queued_this_iteration_scratch_space: Local<MainEntityHashSet>,
    frame: Res<bevy_diagnostic::FrameCount>,
) {
    let started = tracing::enabled!(target: "bevy_render::frame_preparation", tracing::Level::DEBUG)
        .then(bevy_platform::time::Instant::now);
    let stock_opaque = opaque_draws.read().get_id::<DrawPrepass>();
    let stock_mask = mask_draws.read().get_id::<DrawPrepass>();
    for (extracted_view, visible_entities, main_lod, direct) in &views {
        let external = main_lod && direct && gpu_scene.is_some();
        let role_changes = external.then(|| packet_buffers.local_role_changes());
        let (
            mut opaque_phase,
            mut alpha_mask_phase,
            mut opaque_deferred_phase,
            mut alpha_mask_deferred_phase,
        ) = (
            opaque_prepass_render_phases.get_mut(&extracted_view.retained_view_entity),
            alpha_mask_prepass_render_phases.get_mut(&extracted_view.retained_view_entity),
            opaque_deferred_render_phases.get_mut(&extracted_view.retained_view_entity),
            alpha_mask_deferred_render_phases.get_mut(&extracted_view.retained_view_entity),
        );

        let Some(view_specialized_material_pipeline_cache) =
            specialized_material_pipeline_cache.get(&extracted_view.retained_view_entity)
        else {
            continue;
        };

        // Skip if there's no place to put the mesh.
        if opaque_phase.is_none()
            && alpha_mask_phase.is_none()
            && opaque_deferred_phase.is_none()
            && alpha_mask_deferred_phase.is_none()
        {
            continue;
        }

        let Some(render_visible_mesh_entities) = visible_entities.get::<Mesh3d>() else {
            continue;
        };

        // Fetch the pending mesh material queues for this view.
        let view_pending_prepass_mesh_material_queues = pending_prepass_mesh_material_queues
            .get_mut(&extracted_view.retained_view_entity)
            .expect(
                "View pending prepass mesh material queues should have been created in \
                 `specialize_prepass_material_meshes`",
            );

        let view = extracted_view.retained_view_entity;
        let wipe = dirty_specializations.must_wipe_specializations_for_view(view);
        let specialized = &view_specialized_material_pipeline_cache.map;
        // The old lane survives an ordinary visibility exit. A view policy
        // change has already cleared the previous specialization records.
        for &(_, main) in &render_visible_mesh_entities.removed_entities {
            if !wipe {
                match specialized.get(&main).map(|entry| entry.phase) {
                    Some(PrepassPhase::Opaque) => withdraw_prepass(opaque_phase.as_deref_mut(), main, direct),
                    Some(PrepassPhase::Masked) => withdraw_prepass(alpha_mask_phase.as_deref_mut(), main, direct),
                    Some(PrepassPhase::DeferredOpaque) => withdraw_prepass(opaque_deferred_phase.as_deref_mut(), main, direct),
                    Some(PrepassPhase::DeferredMasked) => withdraw_prepass(alpha_mask_deferred_phase.as_deref_mut(), main, direct),
                    None => (),
                }
                continue;
            }
            if let Some(phase) = &mut opaque_phase {
                phase.remove(main);
            }
            if let Some(phase) = &mut alpha_mask_phase {
                phase.remove(main);
            }
            if let Some(phase) = &mut opaque_deferred_phase {
                phase.remove(main);
            }
            if let Some(phase) = &mut alpha_mask_deferred_phase {
                phase.remove(main);
            }
        }
        if wipe {
            if let Some(phase) = &mut opaque_phase {
                phase.clear_hidden_meshes();
            }
            if let Some(phase) = &mut alpha_mask_phase {
                phase.clear_hidden_meshes();
            }
            if let Some(phase) = &mut opaque_deferred_phase {
                phase.clear_hidden_meshes();
            }
            if let Some(phase) = &mut alpha_mask_deferred_phase {
                phase.clear_hidden_meshes();
            }
        }

        // Binding or pipeline changes invalidate the cached descriptor as well.
        for &main_entity in dirty_specializations.iter_to_invalidate_bins(
            view, render_visible_mesh_entities,
        )
        .chain(packet_buffers.primary_rebin(extracted_view.retained_view_entity))
        .chain(role_changes.into_iter().flat_map(|roles| roles.keys()))
        {
            if let Some(ref mut opaque_phase) = opaque_phase {
                opaque_phase.remove(main_entity);
            }
            if let Some(ref mut alpha_mask_phase) = alpha_mask_phase {
                alpha_mask_phase.remove(main_entity);
            }
            if let Some(ref mut opaque_deferred_phase) = opaque_deferred_phase {
                opaque_deferred_phase.remove(main_entity);
            }
            if let Some(ref mut alpha_mask_deferred_phase) = alpha_mask_deferred_phase {
                alpha_mask_deferred_phase.remove(main_entity);
            }
        }

        let mut absent = 0;
        let mut reactivated = 0;
        let mut classified = 0;
        // Now iterate through all newly-visible entities and those needing respecialization.
        for (render_entity, visible_entity) in dirty_specializations.iter_to_queue(
            extracted_view.retained_view_entity,
            render_visible_mesh_entities,
            &view_pending_prepass_mesh_material_queues.prev_frame,
            &mut mesh_instances_queued_this_iteration_scratch_space,
        )
        .filter(|(render, id)| {
            !role_changes.is_some_and(|roles| roles.contains_key(*id))
                && !packet_buffers.primary_rebin_contains(extracted_view.retained_view_entity, id)
                && (!packet_buffers.primary_source_witness(extracted_view.retained_view_entity, **id)
                    || render_visible_mesh_entities.entity_pair_is_visible(**render, **id))
        })
        .chain(packet_buffers.primary_requeue(extracted_view.retained_view_entity, render_visible_mesh_entities))
        .chain(role_changes.into_iter().flat_map(|roles| roles.iter()).filter_map(|(id, render)| {
            (!packet_buffers.primary_rebin_contains(extracted_view.retained_view_entity, id)
                && render_visible_mesh_entities.entity_pair_is_visible(*render, *id))
                .then_some((render, id))
        })) {
            let Some(&PrepassSpecialization { phase, pipeline: (_, pipeline_id, draw_function) }) =
                specialized.get(visible_entity)
            else {
                absent += usize::from(started.is_some());
                continue;
            };

            if direct {
                let input = |key: &OpaqueNoLightmap3dBatchSetKey, kind, asset_id| {
                    if key.pipeline != pipeline_id || key.draw_function != draw_function {
                        return None;
                    }
                    if kind == BinnedRenderPhaseType::ExternalMesh {
                        // Primary source and alias transitions invalidate the
                        // saved lane via primary_rebin before any reveal.
                        return external.then(InputUniformIndex::default);
                    }
                    let mesh = render_mesh_instances.render_mesh_queue_data(*visible_entity)?;
                    let batchable = mesh.should_batch()
                        && !packet_buffers.primary_source_witness(view, *visible_entity)
                        && !(main_lod && mesh.main_view_singleton_lod());
                    (asset_id == mesh.mesh_asset_id().untyped()
                        && batchable == (kind != BinnedRenderPhaseType::UnbatchableMesh))
                        .then_some(mesh.current_uniform_index)
                };
                let (main, render) = (*visible_entity, *render_entity);
                let revealed = match phase {
                    PrepassPhase::Opaque => reveal_prepass(opaque_phase.as_deref_mut(), main, render, input),
                    PrepassPhase::Masked => reveal_prepass(alpha_mask_phase.as_deref_mut(), main, render, input),
                    PrepassPhase::DeferredOpaque => reveal_prepass(opaque_deferred_phase.as_deref_mut(), main, render, input),
                    PrepassPhase::DeferredMasked => reveal_prepass(alpha_mask_deferred_phase.as_deref_mut(), main, render, input),
                };
                if revealed {
                    reactivated += usize::from(started.is_some());
                    continue;
                }
            }
            classified += usize::from(started.is_some());

            // Check for material instance, mesh, and material. If any of these
            // fail, it's probably because the relevant asset hasn't loaded yet.
            // In that case, add the entity to the list of pending mesh
            // materials and bail.
            let Some(material_instance) = render_material_instances.instances.get(visible_entity)
            else {
                view_pending_prepass_mesh_material_queues
                    .current_frame
                    .insert((*render_entity, *visible_entity));
                continue;
            };
            let Some(mesh_instance) = render_mesh_instances.render_mesh_queue_data(*visible_entity)
            else {
                view_pending_prepass_mesh_material_queues
                    .current_frame
                    .insert((*render_entity, *visible_entity));
                continue;
            };
            let Some(material) = render_materials.get(material_instance.asset_id) else {
                view_pending_prepass_mesh_material_queues
                    .current_frame
                    .insert((*render_entity, *visible_entity));
                continue;
            };
            let Some(mesh_slabs) = mesh_allocator.mesh_slabs(&mesh_instance.mesh_asset_id()) else {
                continue;
            };

            let deferred = matches!(phase, PrepassPhase::DeferredOpaque | PrepassPhase::DeferredMasked);

            let view = extracted_view.retained_view_entity;
            let phase_type = if deferred && packet_buffers.primary_alias(view, *visible_entity) {
                BinnedRenderPhaseType::NonMesh
            } else if deferred
                && external
                && !packet_buffers.primary_source_witness(view, *visible_entity)
                && match material.properties.render_phase_type {
                    RenderPhaseType::Opaque => stock_opaque,
                    RenderPhaseType::AlphaMask => stock_mask,
                    _ => None,
                } == Some(draw_function)
                && packet_buffers.owns_rigid_rows(*visible_entity, mesh_instance.mesh_asset_id(), material_instance.asset_id)
            {
                BinnedRenderPhaseType::ExternalMesh
            } else {
                BinnedRenderPhaseType::mesh(
                    mesh_instance.should_batch()
                        && !packet_buffers.primary_source_witness(view, *visible_entity)
                        && !(main_lod && direct && mesh_instance.main_view_singleton_lod()),
                    &gpu_preprocessing_support,
                )
            };

            match material.properties.render_phase_type {
                RenderPhaseType::Opaque => {
                    if deferred {
                        let Some(phase) = &mut opaque_deferred_phase else { continue; };
                        phase.add(
                            OpaqueNoLightmap3dBatchSetKey {
                                draw_function,
                                pipeline: pipeline_id,
                                material_bind_group_index: Some(material.binding.group.0),
                                slabs: mesh_slabs,
                            },
                            OpaqueNoLightmap3dBinKey {
                                asset_id: mesh_instance.mesh_asset_id().into(),
                            },
                            (*render_entity, *visible_entity),
                            mesh_instance.current_uniform_index,
                            phase_type,
                        );
                    } else if let Some(opaque_phase) = opaque_phase.as_mut() {
                        let depth_only_draw_function = material
                            .properties
                            .get_draw_function(PrepassOpaqueDepthOnlyDrawFunction);
                        let material_bind_group_index =
                            if Some(draw_function) == depth_only_draw_function {
                                None
                            } else {
                                Some(material.binding.group.0)
                            };
                        opaque_phase.add(
                            OpaqueNoLightmap3dBatchSetKey {
                                draw_function,
                                pipeline: pipeline_id,
                                material_bind_group_index,
                                slabs: mesh_slabs,
                            },
                            OpaqueNoLightmap3dBinKey {
                                asset_id: mesh_instance.mesh_asset_id().into(),
                            },
                            (*render_entity, *visible_entity),
                            mesh_instance.current_uniform_index,
                            phase_type,
                        );
                    }
                }
                RenderPhaseType::AlphaMask => {
                    if deferred {
                        let Some(phase) = &mut alpha_mask_deferred_phase else { continue; };
                        phase.add(
                            OpaqueNoLightmap3dBatchSetKey {
                                draw_function,
                                pipeline: pipeline_id,
                                material_bind_group_index: Some(material.binding.group.0),
                                slabs: mesh_slabs,
                            },
                            OpaqueNoLightmap3dBinKey {
                                asset_id: mesh_instance.mesh_asset_id().into(),
                            },
                            (*render_entity, *visible_entity),
                            mesh_instance.current_uniform_index,
                            phase_type,
                        );
                    } else if let Some(alpha_mask_phase) = alpha_mask_phase.as_mut() {
                        alpha_mask_phase.add(
                            OpaqueNoLightmap3dBatchSetKey {
                                draw_function,
                                pipeline: pipeline_id,
                                material_bind_group_index: Some(material.binding.group.0),
                                slabs: mesh_slabs,
                            },
                            OpaqueNoLightmap3dBinKey {
                                asset_id: mesh_instance.mesh_asset_id().into(),
                            },
                            (*render_entity, *visible_entity),
                            mesh_instance.current_uniform_index,
                            phase_type,
                        );
                    }
                }
                _ => {}
            }
        }
        if started.is_some() {
            tracing::debug!(target: "bevy_render::prepass_queue", frame = frame.0, view = ?view, main_lod,
                added = render_visible_mesh_entities.added_entities().len(),
                exits = render_visible_mesh_entities.removed_entities.len(),
                absent, reactivated, classified, "prepass phase participation");
        }
    }
    if let Some(started) = started {
        tracing::debug!(target: "bevy_render::frame_preparation",
            frame = frame.0, cpu_us = started.elapsed().as_micros() as u64, "queue prepass materials");
    }
}

fn withdraw_prepass<P: BinnedPhaseItem>(phase: Option<&mut BinnedRenderPhase<P>>, main: MainEntity, retain: bool) {
    if let Some(phase) = phase
        && !(retain && phase.hide_mesh(main))
    {
        phase.remove(main);
    }
}

fn reveal_prepass<P: BinnedPhaseItem<BatchSetKey = OpaqueNoLightmap3dBatchSetKey, BinKey = OpaqueNoLightmap3dBinKey>>(
    phase: Option<&mut BinnedRenderPhase<P>>,
    main: MainEntity,
    render: Entity,
    input: impl FnOnce(&OpaqueNoLightmap3dBatchSetKey, BinnedRenderPhaseType, bevy_asset::UntypedAssetId) -> Option<InputUniformIndex>,
) -> bool {
    phase.is_some_and(|phase| phase.reveal_mesh(main, render, |key| {
        input(&key.batch_set_key, key.phase_type, key.bin_key.asset_id)
    }))
}

pub struct SetPrepassViewBindGroup<const I: usize>;
impl<P: PhaseItem, const I: usize> RenderCommand<P> for SetPrepassViewBindGroup<I> {
    type Param = SRes<PrepassViewBindGroup>;
    type ViewQuery = (
        Read<ViewUniformOffset>,
        Has<MotionVectorPrepass>,
        Option<Read<PreviousViewUniformOffset>>,
    );
    type ItemQuery = ();

    #[inline]
    fn render<'w>(
        _item: &P,
        (view_uniform_offset, has_motion_vector_prepass, previous_view_uniform_offset): (
            &'_ ViewUniformOffset,
            bool,
            Option<&'_ PreviousViewUniformOffset>,
        ),
        _entity: Option<()>,
        prepass_view_bind_group: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let prepass_view_bind_group = prepass_view_bind_group.into_inner();

        match previous_view_uniform_offset {
            Some(previous_view_uniform_offset) if has_motion_vector_prepass => {
                pass.set_bind_group(
                    I,
                    prepass_view_bind_group.motion_vectors.as_ref().unwrap(),
                    &[
                        view_uniform_offset.offset,
                        previous_view_uniform_offset.offset,
                    ],
                );
            }
            _ => {
                pass.set_bind_group(
                    I,
                    prepass_view_bind_group.no_motion_vectors.as_ref().unwrap(),
                    &[view_uniform_offset.offset],
                );
            }
        }
        RenderCommandResult::Success
    }
}

pub struct SetPrepassViewEmptyBindGroup<const I: usize>;
impl<P: PhaseItem, const I: usize> RenderCommand<P> for SetPrepassViewEmptyBindGroup<I> {
    type Param = SRes<PrepassViewBindGroup>;
    type ViewQuery = ();
    type ItemQuery = ();

    #[inline]
    fn render<'w>(
        _item: &P,
        _view: (),
        _entity: Option<()>,
        prepass_view_bind_group: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let prepass_view_bind_group = prepass_view_bind_group.into_inner();
        pass.set_bind_group(I, &prepass_view_bind_group.empty_bind_group, &[]);
        RenderCommandResult::Success
    }
}

pub struct SetPrepassEmptyMaterialBindGroup<const I: usize>;
impl<P: PhaseItem, const I: usize> RenderCommand<P> for SetPrepassEmptyMaterialBindGroup<I> {
    type Param = SRes<PrepassViewBindGroup>;
    type ViewQuery = ();
    type ItemQuery = ();

    #[inline]
    fn render<'w>(
        _item: &P,
        _view: (),
        _entity: Option<()>,
        prepass_view_bind_group: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let prepass_view_bind_group = prepass_view_bind_group.into_inner();
        pass.set_bind_group(I, &prepass_view_bind_group.empty_bind_group, &[]);
        RenderCommandResult::Success
    }
}

pub type DrawPrepass<D = DrawMesh> = (
    SetItemPipeline,
    SetPrepassViewBindGroup<0>,
    SetPrepassViewEmptyBindGroup<1>,
    SetMeshBindGroup<2>,
    SetMaterialBindGroup<3>,
    D,
);

pub type DrawDepthOnlyPrepass<D = DrawMesh> = (
    SetItemPipeline,
    SetPrepassViewBindGroup<0>,
    SetPrepassViewEmptyBindGroup<1>,
    SetMeshBindGroup<2>,
    SetPrepassEmptyMaterialBindGroup<3>,
    D,
);
