use super::spot_shadow_fade::{SpotShadowTarget, VISIBILITY_SHIFT};
use super::directional_cadence;
use super::directional_shadow_source::{self, RegionalShadowQueueCoverage, RegionalWithdrawal, ShadowQueueCoverage, StaticShadowPlans};
use crate::*;
use alloc::sync::Arc;
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_camera::primitives::{
    face_index_to_name, CascadesFrusta, CubeMapFace, CubemapFrusta, Frustum, CUBE_MAP_FACES,
};
use bevy_camera::visibility::{
    CascadesVisibleEntities, CubemapVisibleEntities, NoFrustumCulling, RenderLayers,
    ViewVisibility, VisibleMeshEntities,
};
use bevy_camera::{Camera, Camera3d, RenderTarget, ShadowLodOrigin};
use bevy_color::ColorToComponents;
use bevy_core_pipeline::schedule::RootNonCameraView;
use bevy_derive::{Deref, DerefMut};
use bevy_diagnostic::FrameCount;
use bevy_ecs::schedule::ScheduleLabel;
use bevy_ecs::system::SystemChangeTick;
use bevy_ecs::{
    entity::{EntityHashMap, EntityHashSet},
    prelude::*,
    system::{SystemParam, SystemState},
};
use bevy_light::cascade::Cascade;
use bevy_light::directional_shadow_candidates::DirectionalShadowWarmup;
use bevy_light::cluster::assign::{calculate_cluster_factors, ClusterableObjectType};
use bevy_light::SunDisk;
use bevy_light::{
    spot_light_clip_from_view, spot_light_world_from_view, AmbientLight, CascadeShadowConfig,
    Cascades, DirectionalLight, DirectionalLightShadowMap, GlobalAmbientLight, PointLight,
    PointLightShadowMap, RectLight, ShadowFilteringMethod, SpotLight, VolumetricLight,
};
use bevy_log::warn_once;
use bevy_material::{
    key::{ErasedMaterialPipelineKey, ErasedMeshPipelineKey},
    MaterialProperties,
};
use bevy_math::{ops, proj, Mat4, UVec4, Vec3, Vec3Swizzles, Vec4, Vec4Swizzles};
use bevy_mesh::{Mesh, Mesh3d, MeshVertexBufferLayoutRef};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_platform::hash::FixedHasher;
use bevy_render::batching::gpu_preprocessing::{
    BuildIndirectParametersMetadata, IndirectParametersBuffers,
};
use bevy_render::camera::{DirtySpecializations, PendingQueues};
use bevy_render::diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RecordDiagnostics};
use bevy_render::erased_render_asset::ErasedRenderAssets;
use bevy_render::mesh::allocator::MeshSlabs;
use bevy_render::occlusion_culling::{
    OcclusionCulling, OcclusionCullingSubview, OcclusionCullingSubviewEntities,
};
use bevy_render::sync_world::{MainEntity, MainEntityHashMap, MainEntityHashSet, RenderEntity};
use bevy_render::view::{
    RenderExtractedShadowMapVisibleEntities, RenderExtractedVisibleEntities, RenderShadowLodOrigin,
    RenderShadowMapVisibleEntities, RenderVisibleEntities, RenderVisibleEntitiesClass,
    VisibilityExtractionSystemParam,
};
use bevy_render::{
    batching::gpu_preprocessing::{GpuPreprocessingMode, GpuPreprocessingSupport},
    camera::SortedCameras,
    mesh::allocator::MeshAllocator,
    view::{NoIndirectDrawing, RetainedViewEntity},
};
use bevy_render::{
    mesh::RenderMesh,
    render_asset::RenderAssets,
    render_phase::*,
    render_resource::*,
    renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
    texture::*,
    view::ExtractedView,
    Extract,
};
use bevy_shape::{HalfSpace, ViewFrustum};
use bevy_transform::{components::GlobalTransform, prelude::Transform};
use bevy_utils::default;
use core::{any::TypeId, hash::Hash, mem, ops::Range};
use decal::clustered::RenderClusteredDecals;
#[cfg(feature = "trace")]
use tracing::info_span;
use tracing::{error, warn};

#[derive(Component)]
#[require(PointAndSpotLightViewEntities)]
pub struct ExtractedPointLight {
    pub color: LinearRgba,
    /// luminous intensity in lumens per steradian
    pub intensity: f32,
    pub range: f32,
    pub radius: f32,
    pub transform: GlobalTransform,
    pub shadow_maps_enabled: bool,
    pub contact_shadows_enabled: bool,
    pub shadow_depth_bias: f32,
    pub shadow_normal_bias: f32,
    pub shadow_map_near_z: f32,
    pub spot_light_angles: Option<(f32, f32)>,
    spot_shadow_fade: Option<SpotShadowFade>,
    pub volumetric: bool,
    pub soft_shadows_enabled: bool,
    /// whether this point light contributes diffuse light to lightmapped meshes
    pub affects_lightmapped_mesh_diffuse: bool,
}

#[derive(Component, Debug)]
pub struct ExtractedRectLight {
    pub color: LinearRgba,
    pub intensity: f32,
    pub range: f32,
    pub width: f32,
    pub height: f32,
    pub transform: GlobalTransform,
}

#[derive(Component, Debug)]
#[require(DirectionalLightViewEntities)]
pub struct ExtractedDirectionalLight {
    pub color: LinearRgba,
    pub illuminance: f32,
    pub transform: GlobalTransform,
    pub shadow_maps_enabled: bool,
    pub contact_shadows_enabled: bool,
    pub volumetric: bool,
    /// whether this directional light contributes diffuse light to lightmapped
    /// meshes
    pub affects_lightmapped_mesh_diffuse: bool,
    pub shadow_depth_bias: f32,
    pub shadow_normal_bias: f32,
    pub cascade_shadow_config: CascadeShadowConfig,
    pub cascades: EntityHashMap<Vec<Cascade>>,
    pub frusta: EntityHashMap<Vec<Frustum>>,
    pub soft_shadow_size: Option<f32>,
    /// True if this light is using two-phase occlusion culling.
    pub occlusion_culling: bool,
    pub sun_disk_angular_size: f32,
    pub sun_disk_intensity: f32,
}

impl ExtractedDirectionalLight {
    /// Whether the current physical projection protects both cameras' receiver slices.
    pub fn is_shared(&self, view: Entity, cascade: usize) -> bool {
        self.cascades.get(&view).and_then(|maps| maps.get(cascade)).is_some_and(|map| map.shared_with.is_some())
    }
}

// NOTE: These must match the bit flags in bevy_pbr/src/render/mesh_view_types.wesl!
bitflags::bitflags! {
    #[repr(transparent)]
    struct PointLightFlags: u32 {
        const SHADOW_MAPS_ENABLED               = 1 << 0;
        const SPOT_LIGHT_Y_NEGATIVE             = 1 << 1;
        const VOLUMETRIC                        = 1 << 2;
        const AFFECTS_LIGHTMAPPED_MESH_DIFFUSE  = 1 << 3;
        const CONTACT_SHADOWS_ENABLED           = 1 << 4;
        const SPOT_LIGHT                        = 1 << 5;
        const RECT_LIGHT                        = 1 << 6;
        const NONE                              = 0;
        const UNINITIALIZED                     = 0xFFFF;
    }
}

#[derive(Copy, Clone, ShaderType, Default, Debug)]
pub struct GpuDirectionalCascade {
    clip_from_world: Mat4,
    texel_size: f32,
    far_bound: f32,
    depth_offset: Vec3,
}

#[derive(Copy, Clone, ShaderType, Default, Debug)]
pub struct GpuDirectionalLight {
    cascades: [GpuDirectionalCascade; MAX_CASCADES_PER_LIGHT],
    color: Vec4,
    dir_to_light: Vec3,
    flags: u32,
    soft_shadow_size: f32,
    shadow_depth_bias: f32,
    shadow_normal_bias: f32,
    num_cascades: u32,
    cascades_overlap_proportion: f32,
    depth_texture_base_index: u32,
    decal_index: u32,
    sun_disk_angular_size: f32,
    sun_disk_intensity: f32,
}

// NOTE: These must match the bit flags in bevy_pbr/src/render/mesh_view_types.wesl!
bitflags::bitflags! {
    #[repr(transparent)]
    struct DirectionalLightFlags: u32 {
        const SHADOW_MAPS_ENABLED               = 1 << 0;
        const VOLUMETRIC                        = 1 << 1;
        const AFFECTS_LIGHTMAPPED_MESH_DIFFUSE  = 1 << 2;
        const CONTACT_SHADOWS_ENABLED           = 1 << 3;
        const NONE                              = 0;
        const UNINITIALIZED                     = 0xFFFF;
    }
}

#[derive(Copy, Clone, ShaderType, Default, Debug)]
pub struct GpuRectLight {
    color: Vec4,
    position: Vec3,
    width: f32,
    right: Vec3,
    height: f32,
    up: Vec3,
    range: f32,
}

// NOTE: These must match the bit flags in bevy_pbr/src/render/mesh_view_types.wesl!
bitflags::bitflags! {
    #[repr(transparent)]
    struct AmbientLightFlags: u32 {
        const AFFECTS_LIGHTMAPPED_MESHES        = 1 << 0;
        const NONE                              = 0;
        const UNINITIALIZED                     = 0xFFFF;
    }
}

#[derive(Copy, Clone, Debug, ShaderType)]
pub struct GpuLights {
    directional_lights: [GpuDirectionalLight; MAX_DIRECTIONAL_LIGHTS],
    ambient_color: Vec4,
    // xyz are x/y/z cluster dimensions and w is the number of clusters
    cluster_dimensions: UVec4,
    // xy are vec2<f32>(cluster_dimensions.xy) / vec2<f32>(view.width, view.height)
    // z is cluster_dimensions.z / log(far / near)
    // w is cluster_dimensions.z * log(near) / log(far / near)
    cluster_factors: Vec4,
    n_directional_lights: u32,
    // offset from spot light's light index to spot light's shadow map index
    spot_light_shadowmap_offset: i32,
    ambient_light_flags: u32,
    // this is unused if we have access to storage buffers, in which case rect lights are clustered
    n_rect_lights: u32,
    rect_lights: [GpuRectLight; MAX_RECT_LIGHTS],
}

// NOTE: When running bevy on Adreno GPU chipsets in WebGL, any value above 1 will result in a crash
// when loading "pbr_functions.wesl" in the function apply_fog.
#[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
pub const MAX_DIRECTIONAL_LIGHTS: usize = 1;
#[cfg(any(
    not(feature = "webgl"),
    not(target_arch = "wasm32"),
    feature = "webgpu"
))]
pub const MAX_DIRECTIONAL_LIGHTS: usize = 10;
#[cfg(any(
    not(feature = "webgl"),
    not(target_arch = "wasm32"),
    feature = "webgpu"
))]
pub const MAX_CASCADES_PER_LIGHT: usize = 4;
#[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
pub const MAX_CASCADES_PER_LIGHT: usize = 1;

pub const MAX_RECT_LIGHTS: usize = 8;

#[derive(Resource, Clone)]
pub struct ShadowSamplers {
    pub point_light_comparison_sampler: Sampler,
    #[cfg(feature = "experimental_pbr_pcss")]
    pub point_light_linear_sampler: Sampler,
    pub directional_light_comparison_sampler: Sampler,
    #[cfg(feature = "experimental_pbr_pcss")]
    pub directional_light_linear_sampler: Sampler,
}

pub fn init_shadow_samplers(mut commands: Commands, render_device: Res<RenderDevice>) {
    let base_sampler_descriptor = SamplerDescriptor {
        address_mode_u: AddressMode::ClampToEdge,
        address_mode_v: AddressMode::ClampToEdge,
        address_mode_w: AddressMode::ClampToEdge,
        mag_filter: FilterMode::Linear,
        min_filter: FilterMode::Linear,
        mipmap_filter: MipmapFilterMode::Nearest,
        ..default()
    };

    commands.insert_resource(ShadowSamplers {
        point_light_comparison_sampler: render_device.create_sampler(&SamplerDescriptor {
            compare: Some(CompareFunction::GreaterEqual),
            ..base_sampler_descriptor
        }),
        #[cfg(feature = "experimental_pbr_pcss")]
        point_light_linear_sampler: render_device.create_sampler(&base_sampler_descriptor),
        directional_light_comparison_sampler: render_device.create_sampler(&SamplerDescriptor {
            compare: Some(CompareFunction::GreaterEqual),
            ..base_sampler_descriptor
        }),
        #[cfg(feature = "experimental_pbr_pcss")]
        directional_light_linear_sampler: render_device.create_sampler(&base_sampler_descriptor),
    });
}

// This is needed because of the orphan rule not allowing implementing
// foreign trait ExtractComponent on foreign type ShadowFilteringMethod
pub fn extract_shadow_filtering_method(
    mut commands: Commands,
    mut previous_len: Local<usize>,
    query: Extract<Query<(RenderEntity, &ShadowFilteringMethod)>>,
) {
    let mut values = Vec::with_capacity(*previous_len);
    for (entity, query_item) in &query {
        values.push((entity, *query_item));
    }
    *previous_len = values.len();
    commands.try_insert_batch(values);
}

// This is needed because of the orphan rule not allowing implementing
// foreign trait ExtractResource on foreign type AmbientLight
pub fn extract_ambient_light_resource(
    mut commands: Commands,
    main_resource: Extract<Option<Res<GlobalAmbientLight>>>,
    target_resource: Option<ResMut<GlobalAmbientLight>>,
) {
    if let Some(main_resource) = main_resource.as_ref() {
        if let Some(mut target_resource) = target_resource {
            if main_resource.is_changed() {
                *target_resource = (*main_resource).clone();
            }
        } else {
            commands.insert_resource((*main_resource).clone());
        }
    }
}

// This is needed because of the orphan rule not allowing implementing
// foreign trait ExtractComponent on foreign type AmbientLight
pub fn extract_ambient_light(
    mut commands: Commands,
    mut previous_len: Local<usize>,
    query: Extract<Query<(RenderEntity, &AmbientLight)>>,
) {
    let mut values = Vec::with_capacity(*previous_len);
    for (entity, query_item) in &query {
        values.push((entity, query_item.clone()));
    }
    *previous_len = values.len();
    commands.try_insert_batch(values);
}

fn directional_mesh_pairs(
    view: &mut RenderExtractedVisibleEntities,
) -> &mut Vec<(Entity, MainEntity)> {
    &mut view
        .classes
        .entry(TypeId::of::<Mesh3d>())
        .or_default()
        .entities
}

fn extract_directional_caster_list(
    output: &mut RenderExtractedShadowMapVisibleEntities,
    view: RetainedViewEntity,
    ordinary: Option<&VisibleMeshEntities>,
    visible: &CascadesVisibleEntities,
    cascades: &Cascades,
    mut map: impl FnMut(Entity) -> Entity,
) {
    let Some(ordinary) = ordinary else {
        directional_mesh_pairs(output.subviews.entry(view).or_default()).clear();
        return;
    };
    let eye = view
        .auxiliary_entity
        .map_or(Entity::PLACEHOLDER, |e| e.id());
    let index = view.subview_index as usize;
    let shared_with = |eye| cascades.cascades.get(&eye)?.get(index)?.shared_with;
    let counterpart = shared_with(eye).and_then(|other| {
        Some((
            other,
            visible
                .entities
                .get(&other)?
                .get(index)?
                .entities
                .as_slice(),
        ))
    });
    let mut pair = |&id: &Entity| (map(id), MainEntity::from(id));
    let ordinary = ordinary.entities.as_slice();
    let fill_ordinary =
        |out: &mut Vec<_>, own: &[Entity], other: Option<&[Entity]>, pair: &mut _| {
            out.clear();
            out.extend(own.iter().map(&mut *pair));
            if let Some(other) = other
                && own != other
            {
                let mut own = own.iter().peekable();
                out.extend(
                    other
                        .iter()
                        .filter(|candidate| {
                            while own.next_if(|id| id < candidate).is_some() {}
                            own.peek() != Some(candidate)
                        })
                        .map(pair),
                );
            }
        };
    if let Some((other, other_ids)) = counterpart
        && view.auxiliary_entity.is_some()
        && other != Entity::PLACEHOLDER
        && other != eye
        && shared_with(other) == Some(eye)
    {
        // Both current logical lists exist. Pick one side irrespective of the
        // hash iteration order. The renderer can still use either list alone.
        if eye < other {
            let peer = RetainedViewEntity {
                auxiliary_entity: Some(MainEntity::from(other)),
                ..view
            };
            output.subviews.entry(view).or_default();
            output.subviews.entry(peer).or_default();
            let [Some(own), Some(other)] = output.subviews.get_disjoint_mut([&view, &peer]) else {
                unreachable!("both current cascade lists were inserted");
            };
            let own = directional_mesh_pairs(own);
            let other = directional_mesh_pairs(other);
            if ordinary == other_ids {
                fill_ordinary(own, ordinary, None, &mut pair);
            } else if ordinary.is_sorted_by(|a, b| a < b) && other_ids.is_sorted_by(|a, b| a < b) {
                // Per-eye spatial and warmup policy can contribute extra rows.
                // Merge both sorted rosters before looking up each render ID.
                own.clear();
                let (mut left, mut right) = (ordinary, other_ids);
                while let (Some((&a, rest_left)), Some((&b, rest_right))) =
                    (left.split_first(), right.split_first())
                {
                    if a <= b {
                        left = rest_left;
                    }
                    if b <= a {
                        right = rest_right;
                    }
                    own.push(pair(&a.min(b)));
                }
                own.extend(left.iter().chain(right).map(&mut pair));
            } else {
                // Keep the ordinary per-eye behavior for noncanonical input.
                fill_ordinary(own, ordinary, Some(other_ids), &mut pair);
                fill_ordinary(other, other_ids, Some(ordinary), &mut pair);
                return;
            }
            other.clone_from(own);
        }
        return;
    }
    let output = directional_mesh_pairs(output.subviews.entry(view).or_default());
    fill_ordinary(output, ordinary, counterpart.map(|(_, ids)| ids), &mut pair);
}

pub fn extract_lights(
    mut commands: Commands,
    frame: Extract<Option<Res<FrameCount>>>,
    point_light_shadow_map: Extract<Res<PointLightShadowMap>>,
    directional_light_shadow_map: Extract<Res<DirectionalLightShadowMap>>,
    point_lights: Extract<
        Query<
            (
                Entity,
                RenderEntity,
                &PointLight,
                &CubemapVisibleEntities,
                &GlobalTransform,
                &ViewVisibility,
                &CubemapFrusta,
                Option<&RenderLayers>,
                Option<&VolumetricLight>,
            ),
            Or<(
                Changed<PointLight>,
                Changed<CubemapVisibleEntities>,
                Changed<GlobalTransform>,
                Changed<ViewVisibility>,
                Changed<RenderLayers>,
                Changed<CubemapFrusta>,
                Changed<VolumetricLight>,
            )>,
        >,
    >,
    spot_lights: Extract<
        Query<
            (
                Entity,
                RenderEntity,
                &SpotLight,
                &VisibleMeshEntities,
                &GlobalTransform,
                &ViewVisibility,
                &Frustum,
                Option<&RenderLayers>,
                Option<&VolumetricLight>,
                Option<&SpotShadowFade>,
            ),
            Or<(
                Changed<SpotLight>,
                Changed<VisibleMeshEntities>,
                Changed<GlobalTransform>,
                Changed<ViewVisibility>,
                Changed<RenderLayers>,
                Changed<Frustum>,
                Changed<VolumetricLight>,
                Changed<SpotShadowFade>,
            )>,
        >,
    >,
    directional_lights: Extract<
        Query<
            (
                Entity,
                RenderEntity,
                &DirectionalLight,
                &CascadesVisibleEntities,
                &Cascades,
                &CascadeShadowConfig,
                &CascadesFrusta,
                &GlobalTransform,
                &ViewVisibility,
                Option<&RenderLayers>,
                Option<&VolumetricLight>,
                Has<OcclusionCulling>,
                Option<&SunDisk>,
            ),
            (
                Without<SpotLight>,
                Or<(
                    Changed<DirectionalLight>,
                    Changed<CascadesVisibleEntities>,
                    Changed<Cascades>,
                    Changed<CascadeShadowConfig>,
                    Changed<CascadesFrusta>,
                    Changed<GlobalTransform>,
                    Changed<ViewVisibility>,
                    Changed<RenderLayers>,
                    Changed<VolumetricLight>,
                    Changed<OcclusionCulling>,
                    Changed<SunDisk>,
                )>,
            ),
        >,
    >,
    rect_lights: Extract<
        Query<
            (
                Entity,
                RenderEntity,
                &RectLight,
                &GlobalTransform,
                &ViewVisibility,
                Option<&RenderLayers>,
            ),
            Or<(
                Changed<RectLight>,
                Changed<GlobalTransform>,
                Changed<ViewVisibility>,
                Changed<RenderLayers>,
            )>,
        >,
    >,
    mut removed_volumetric_lights: Extract<RemovedComponents<VolumetricLight>>,
    visibility_extraction_system_param: VisibilityExtractionSystemParam,
    mut existing_render_shadow_map_visible_entities: Query<(
        Entity,
        &mut RenderExtractedShadowMapVisibleEntities,
        &mut RenderShadowMapVisibleEntities,
    )>,
    mut all_lights_found: Local<EntityHashSet>,
    mut rect_light_missing_luts_warning_emitted: Local<bool>,
    system_change_tick: SystemChangeTick,
) {
    let mapper = &visibility_extraction_system_param.mapper;

    // Removing the marker does not match Changed<VolumetricLight>. Clear the
    // retained flag before the ordinary extraction path applies new changes.
    for light in removed_volumetric_lights.read() {
        if let Ok(render_entity) = mapper.get(light) {
            let entity = **render_entity;
            commands.queue(move |world: &mut World| {
                if let Some(mut light) = world.get_mut::<ExtractedDirectionalLight>(entity) {
                    light.volumetric = false;
                }
                if let Some(mut light) = world.get_mut::<ExtractedPointLight>(entity) {
                    light.volumetric = false;
                }
            });
        }
    }

    // NOTE: These shadow map resources are extracted here as they are used here too so this avoids
    // races between scheduling of ExtractResourceSystems and this system.
    if point_light_shadow_map.is_changed() {
        commands.insert_resource(point_light_shadow_map.clone());
    }
    if directional_light_shadow_map.is_changed() {
        commands.insert_resource(directional_light_shadow_map.clone());
    }

    // This is the point light shadow map texel size for one face of the cube as a distance of 1.0
    // world unit from the light.
    // point_light_texel_size = 2.0 * 1.0 * tan(PI / 4.0) / cube face width in texels
    // PI / 4.0 is half the cube face fov, tan(PI / 4.0) = 1.0, so this simplifies to:
    // point_light_texel_size = 2.0 / cube face width in texels
    // NOTE: When using various PCF kernel sizes, this will need to be adjusted, according to:
    // https://catlikecoding.com/unity/tutorials/custom-srp/point-and-spot-shadows/
    let point_light_texel_size = 2.0 / point_light_shadow_map.size as f32;

    all_lights_found.clear();

    for (
        main_entity,
        render_entity,
        point_light,
        cubemap_visible_entities,
        transform,
        view_visibility,
        frusta,
        maybe_render_layers,
        volumetric_light,
    ) in point_lights.iter()
    {
        if !view_visibility.get() {
            if let Ok(mut entity_commands) = commands.get_entity(render_entity) {
                entity_commands.remove::<ExtractedPointLight>();
            }
            continue;
        }

        if point_light.shadow_maps_enabled {
            // Fetch or create the visible entities for each cubemap face.
            let (
                mut render_extracted_shadow_map_visible_entities,
                mut render_shadow_map_visible_entities,
            ) = match existing_render_shadow_map_visible_entities.get_mut(render_entity) {
                Ok((
                    _,
                    ref mut existing_extracted_shadow_map_visible_entities,
                    ref mut existing_shadow_map_visible_entities,
                )) => (
                    mem::take(&mut **existing_extracted_shadow_map_visible_entities),
                    mem::take(&mut **existing_shadow_map_visible_entities),
                ),
                Err(_) => (
                    RenderExtractedShadowMapVisibleEntities::default(),
                    RenderShadowMapVisibleEntities::default(),
                ),
            };

            all_lights_found.insert(render_entity);

            for face_index in 0..6 {
                let retained_view_entity = RetainedViewEntity {
                    main_entity: MainEntity::from(main_entity),
                    auxiliary_entity: None,
                    subview_index: face_index,
                };
                render_shadow_map_visible_entities
                    .subviews
                    .entry(retained_view_entity)
                    .or_insert_with(|| (system_change_tick.this_run(), Default::default()));

                // Extract the visible entities to the list for this face.
                let extracted_entities = &mut render_extracted_shadow_map_visible_entities
                    .subviews
                    .entry(retained_view_entity)
                    .or_default()
                    .classes
                    .entry(TypeId::of::<Mesh3d>())
                    .or_default()
                    .entities;
                extracted_entities.clear();
                let visible_mesh_entities = cubemap_visible_entities.get(face_index as usize);
                extracted_entities.extend(visible_mesh_entities.entities.iter().map(
                    |main_entity| {
                        let render_entity = match mapper.get(*main_entity) {
                            Ok(render_entity) => **render_entity,
                            Err(_) => Entity::PLACEHOLDER,
                        };
                        (render_entity, MainEntity::from(*main_entity))
                    },
                ));
            }

            // Clear out visible entity lists corresponding to subviews that no
            // longer exist.
            render_extracted_shadow_map_visible_entities
                .subviews
                .retain(|view_entity, _| {
                    view_entity.main_entity.entity() == main_entity
                        && view_entity.auxiliary_entity.is_none()
                        && view_entity.subview_index < 6
                });
            render_shadow_map_visible_entities
                .subviews
                .retain(|view_entity, _| {
                    view_entity.main_entity.entity() == main_entity
                        && view_entity.auxiliary_entity.is_none()
                        && view_entity.subview_index < 6
                });

            let mut entity_commands = commands.entity(render_entity);
            entity_commands.insert((
                render_extracted_shadow_map_visible_entities,
                render_shadow_map_visible_entities,
            ));
        }

        let mut entity_commands = commands.entity(render_entity);
        let extracted_point_light = ExtractedPointLight {
            color: point_light.color.into(),
            // NOTE: Map from luminous power in lumens to luminous intensity in lumens per steradian
            // for a point light. See https://google.github.io/filament/Filament.md.html#mjx-eqn-pointLightLuminousPower
            // for details.
            intensity: point_light.intensity / (4.0 * core::f32::consts::PI),
            range: point_light.range,
            radius: point_light.radius,
            transform: *transform,
            shadow_maps_enabled: point_light.shadow_maps_enabled,
            contact_shadows_enabled: point_light.contact_shadows_enabled,
            shadow_depth_bias: point_light.shadow_depth_bias,
            // The factor of SQRT_2 is for the worst-case diagonal offset
            shadow_normal_bias: point_light.shadow_normal_bias
                * point_light_texel_size
                * core::f32::consts::SQRT_2,
            shadow_map_near_z: point_light.shadow_map_near_z,
            spot_light_angles: None,
            spot_shadow_fade: None,
            volumetric: volumetric_light.is_some(),
            affects_lightmapped_mesh_diffuse: point_light.affects_lightmapped_mesh_diffuse,
            #[cfg(feature = "experimental_pbr_pcss")]
            soft_shadows_enabled: point_light.soft_shadows_enabled,
            #[cfg(not(feature = "experimental_pbr_pcss"))]
            soft_shadows_enabled: false,
        };
        entity_commands.insert((
            extracted_point_light,
            (*frusta).clone(),
            MainEntity::from(main_entity),
            maybe_render_layers.unwrap_or_default().clone(),
        ));
    }

    for (
        main_entity,
        render_entity,
        spot_light,
        visible_entities,
        transform,
        view_visibility,
        frustum,
        maybe_render_layers,
        volumetric_light,
        spot_shadow_fade,
    ) in spot_lights.iter()
    {
        if !view_visibility.get() {
            if let Ok(mut entity_commands) = commands.get_entity(render_entity) {
                // An invisible spot has no current shadow phase. Retire its
                // root view and attachment as well as its extracted light.
                entity_commands.remove::<(ExtractedPointLight, PointAndSpotLightViewEntities)>();
            }
            continue;
        }

        if spot_light.shadow_maps_enabled {
            // Fetch or create the visible entities.
            let (
                mut render_extracted_shadow_map_visible_entities,
                mut render_shadow_map_visible_entities,
            ) = match existing_render_shadow_map_visible_entities.get_mut(render_entity) {
                Ok((
                    _,
                    ref mut existing_extracted_shadow_map_visible_entities,
                    ref mut existing_shadow_map_visible_entities,
                )) => (
                    mem::take(&mut **existing_extracted_shadow_map_visible_entities),
                    mem::take(&mut **existing_shadow_map_visible_entities),
                ),
                Err(_) => (
                    RenderExtractedShadowMapVisibleEntities::default(),
                    RenderShadowMapVisibleEntities::default(),
                ),
            };

            all_lights_found.insert(render_entity);

            let retained_view_entity = RetainedViewEntity {
                main_entity: MainEntity::from(main_entity),
                auxiliary_entity: None,
                subview_index: 0,
            };
            render_shadow_map_visible_entities
                .subviews
                .entry(retained_view_entity)
                .or_insert_with(|| (system_change_tick.this_run(), Default::default()));

            // Extract the visible CPU culled entities to the list.
            let entities_cpu_culling = &mut render_extracted_shadow_map_visible_entities
                .subviews
                .entry(retained_view_entity)
                .or_default()
                .classes
                .entry(TypeId::of::<Mesh3d>())
                .or_default()
                .entities;
            entities_cpu_culling.clear();
            entities_cpu_culling.extend(visible_entities.entities.iter().map(|main_entity| {
                let render_entity = match mapper.get(*main_entity) {
                    Ok(render_entity) => **render_entity,
                    Err(_) => Entity::PLACEHOLDER,
                };
                (render_entity, MainEntity::from(*main_entity))
            }));

            // Clear out visible entity lists corresponding to subviews that no
            // longer exist.
            render_extracted_shadow_map_visible_entities
                .subviews
                .retain(|view_entity, _| retained_view_entity == *view_entity);
            render_shadow_map_visible_entities
                .subviews
                .retain(|view_entity, _| retained_view_entity == *view_entity);

            let mut entity_commands = commands.entity(render_entity);
            entity_commands.insert((
                render_extracted_shadow_map_visible_entities,
                render_shadow_map_visible_entities,
            ));
        }

        // `outer_angle` must be <ПЂ/2.
        let (inner_angle, outer_angle) = {
            let mut outer_angle = spot_light.outer_angle;
            if outer_angle >= core::f32::consts::FRAC_PI_2 {
                warn_once!(
                    "A `SpotLight` has `outer_angle` {} >= ПЂ/2 (~1.57079), clamping it to just below ПЂ/2. \
                     Spot lights require `outer_angle < ПЂ/2`",
                    outer_angle
                );
                outer_angle = core::f32::consts::FRAC_PI_2 - 1e-4;
            }
            // Keep inner_angle <= outer_angle after clamping.
            (spot_light.inner_angle.min(outer_angle), outer_angle)
        };

        let texel_size = 2.0 * ops::tan(outer_angle) / directional_light_shadow_map.size as f32;

        let mut entity_commands = commands.entity(render_entity);
        let extracted_spot_light = ExtractedPointLight {
            color: spot_light.color.into(),
            // NOTE: Map from luminous power in lumens to luminous intensity in lumens per steradian
            // for a point light. See https://google.github.io/filament/Filament.md.html#mjx-eqn-pointLightLuminousPower
            // for details.
            // Note: Filament uses a divisor of PI for spot lights. We choose to use the same 4*PI divisor
            // in both cases so that toggling between point light and spot light keeps lit areas lit equally,
            // which seems least surprising for users
            intensity: spot_light.intensity / (4.0 * core::f32::consts::PI),
            range: spot_light.range,
            radius: spot_light.radius,
            transform: *transform,
            shadow_maps_enabled: spot_light.shadow_maps_enabled,
            contact_shadows_enabled: spot_light.contact_shadows_enabled,
            shadow_depth_bias: spot_light.shadow_depth_bias,
            // The factor of SQRT_2 is for the worst-case diagonal offset
            shadow_normal_bias: spot_light.shadow_normal_bias
                * texel_size
                * core::f32::consts::SQRT_2,
            shadow_map_near_z: spot_light.shadow_map_near_z,
            spot_light_angles: Some((inner_angle, outer_angle)),
            spot_shadow_fade: spot_shadow_fade.cloned(),
            volumetric: volumetric_light.is_some(),
            affects_lightmapped_mesh_diffuse: spot_light.affects_lightmapped_mesh_diffuse,
            #[cfg(feature = "experimental_pbr_pcss")]
            soft_shadows_enabled: spot_light.soft_shadows_enabled,
            #[cfg(not(feature = "experimental_pbr_pcss"))]
            soft_shadows_enabled: false,
        };
        entity_commands.insert((
            extracted_spot_light,
            *frustum,
            MainEntity::from(main_entity),
            maybe_render_layers.unwrap_or_default().clone(),
        ));
    }

    for (
        main_entity,
        render_entity,
        directional_light,
        visible_entities,
        cascades,
        cascade_config,
        frusta,
        transform,
        view_visibility,
        maybe_render_layers,
        volumetric_light,
        occlusion_culling,
        sun_disk,
    ) in &directional_lights
    {
        if !view_visibility.get() {
            commands
                .get_entity(render_entity)
                .expect("Light entity wasn't synced.")
                .remove::<(
                    ExtractedDirectionalLight,
                    RenderExtractedShadowMapVisibleEntities,
                )>();
            continue;
        }

        // TODO: update in place instead of reinserting.
        let mut extracted_cascades = EntityHashMap::default();
        let mut extracted_frusta = EntityHashMap::default();

        if directional_light.shadow_maps_enabled {
            // Fetch or create the visible entities set for each cascade.
            let (
                mut existing_extracted_shadow_map_visible_entities,
                mut existing_shadow_map_visible_entities,
            ) = match existing_render_shadow_map_visible_entities.get_mut(render_entity) {
                Ok((
                    _,
                    ref mut existing_extracted_shadow_map_visible_entities,
                    ref mut existing_shadow_map_visible_entities,
                )) => (
                    mem::take(&mut **existing_extracted_shadow_map_visible_entities),
                    mem::take(&mut **existing_shadow_map_visible_entities),
                ),
                Err(_) => (
                    RenderExtractedShadowMapVisibleEntities::default(),
                    RenderShadowMapVisibleEntities::default(),
                ),
            };

            all_lights_found.insert(render_entity);

            for (e, v) in cascades.cascades.iter() {
                if let Ok(entity) = mapper.get(*e) {
                    extracted_cascades.insert(**entity, v.clone());
                }
            }
            for (e, v) in frusta.frusta.iter() {
                if let Ok(entity) = mapper.get(*e) {
                    extracted_frusta.insert(**entity, v.clone());
                }
            }
            // Calculate the added and removed entities for each cascade.
            let started = tracing::enabled!(target: "bevy_pbr::directional_work", tracing::Level::DEBUG)
                .then(std::time::Instant::now);
            let mut pairs = 0;
            let mut all_cascades_seen = HashSet::new();
            for (main_auxiliary_entity, visible_mesh_entities_list) in
                visible_entities.entities.iter()
            {
                for subview_index in 0..(cascade_config.bounds.len() as u32) {
                    let retained_view_entity = RetainedViewEntity {
                        main_entity: MainEntity::from(main_entity),
                        auxiliary_entity: (*main_auxiliary_entity != Entity::PLACEHOLDER)
                            .then_some(MainEntity::from(*main_auxiliary_entity)),
                        subview_index,
                    };
                    all_cascades_seen.insert(retained_view_entity);

                    existing_shadow_map_visible_entities
                        .subviews
                        .entry(retained_view_entity)
                        .or_insert_with(|| (system_change_tick.this_run(), Default::default()));

                    extract_directional_caster_list(
                        &mut existing_extracted_shadow_map_visible_entities,
                        retained_view_entity,
                        visible_mesh_entities_list.get(subview_index as usize),
                        visible_entities,
                        cascades,
                        |id| mapper.get(id).map_or(Entity::PLACEHOLDER, |r| **r),
                    );
                    if started.is_some() && let Some(list) = visible_mesh_entities_list.get(subview_index as usize) {
                        pairs += list.entities.len();
                    }
                }
            }
            if let Some(started) = started {
                tracing::debug!(target: "bevy_pbr::directional_work", frame = ?frame.as_ref().map(|frame| frame.0),
                    light = ?main_entity, views = all_cascades_seen.len(), pairs,
                    cpu_us = started.elapsed().as_micros() as u64, "extract directional caster pairs");
            }

            // Clear out visible entity lists corresponding to cascades that no
            // longer exist.
            existing_extracted_shadow_map_visible_entities
                .subviews
                .retain(|cascade_entity, _| all_cascades_seen.contains(cascade_entity));
            existing_shadow_map_visible_entities
                .subviews
                .retain(|cascade_entity, _| all_cascades_seen.contains(cascade_entity));

            let mut entity_commands = commands.entity(render_entity);
            entity_commands.insert((
                existing_extracted_shadow_map_visible_entities,
                existing_shadow_map_visible_entities,
            ));
        }

        let extracted_directional_light = ExtractedDirectionalLight {
            color: directional_light.color.into(),
            illuminance: directional_light.illuminance,
            transform: *transform,
            volumetric: volumetric_light.is_some(),
            affects_lightmapped_mesh_diffuse: directional_light.affects_lightmapped_mesh_diffuse,
            #[cfg(feature = "experimental_pbr_pcss")]
            soft_shadow_size: directional_light.soft_shadow_size,
            #[cfg(not(feature = "experimental_pbr_pcss"))]
            soft_shadow_size: None,
            shadow_maps_enabled: directional_light.shadow_maps_enabled,
            contact_shadows_enabled: directional_light.contact_shadows_enabled,
            shadow_depth_bias: directional_light.shadow_depth_bias,
            // The factor of SQRT_2 is for the worst-case diagonal offset
            shadow_normal_bias: directional_light.shadow_normal_bias * core::f32::consts::SQRT_2,
            cascade_shadow_config: cascade_config.clone(),
            cascades: extracted_cascades,
            frusta: extracted_frusta,
            occlusion_culling,
            sun_disk_angular_size: sun_disk.unwrap_or_default().angular_size,
            sun_disk_intensity: sun_disk.unwrap_or_default().intensity,
        };

        let mut entity_commands = commands
            .get_entity(render_entity)
            .expect("Light entity wasn't synced.");
        entity_commands.insert((
            extracted_directional_light,
            MainEntity::from(main_entity),
            maybe_render_layers.unwrap_or_default().clone(),
        ));
    }

    for (main_entity, render_entity, rect_light, transform, view_visibility, maybe_render_layers) in
        &rect_lights
    {
        if !cfg!(feature = "area_light_luts") && !*rect_light_missing_luts_warning_emitted {
            warn!(
                "RectLight will not work properly because the `area_light_luts` cargo feature is not enabled."
            );
            *rect_light_missing_luts_warning_emitted = true;
        }
        if !view_visibility.get() {
            if let Ok(mut entity_commands) = commands.get_entity(render_entity) {
                entity_commands.remove::<ExtractedRectLight>();
            }
            continue;
        }

        all_lights_found.insert(render_entity);

        let affine = transform.affine();
        let effective_width = rect_light.width * affine.matrix3.x_axis.length();
        let effective_height = rect_light.height * affine.matrix3.y_axis.length();
        let mut entity_commands = commands
            .get_entity(render_entity)
            .expect("RectLight entity wasn't synced.");
        entity_commands.insert((
            ExtractedRectLight {
                color: rect_light.color.into(),
                intensity: rect_light.intensity
                    / (effective_width * effective_height * core::f32::consts::PI),
                width: effective_width,
                height: effective_height,
                range: rect_light.range,
                transform: *transform,
            },
            MainEntity::from(main_entity),
            maybe_render_layers.unwrap_or_default().clone(),
        ));
    }

    // Clear out any shadow maps that correspond to lights that have become
    // invisible or have their shadow mapping turned off.
    for (render_entity, _, _) in existing_render_shadow_map_visible_entities
        .iter()
        .filter(|(render_entity, _, _)| !all_lights_found.contains(render_entity))
    {
        let Ok(mut entity_commands) = commands.get_entity(render_entity) else {
            return;
        };
        entity_commands.remove::<(
            RenderExtractedShadowMapVisibleEntities,
            RenderShadowMapVisibleEntities,
        )>();
    }
}

#[derive(Component, Default, Deref, DerefMut)]
/// Component automatically attached to a light entity to track light-view entities
/// for each view.
pub struct DirectionalLightViewEntities(EntityHashMap<Vec<Entity>>);

pub(crate) fn remove_light_view_entities(
    remove: On<Remove<DirectionalLightViewEntities>>,
    query: Query<&DirectionalLightViewEntities>,
    mut commands: Commands,
) {
    if let Ok(entities) = query.get(remove.entity) {
        for v in entities.0.values() {
            for e in v.iter().copied() {
                if let Ok(mut v) = commands.get_entity(e) {
                    v.despawn();
                }
            }
        }
    }
}

pub(crate) fn remove_point_and_spot_light_view_entities(
    remove: On<Remove<PointAndSpotLightViewEntities>>,
    query: Query<&PointAndSpotLightViewEntities>,
    mut commands: Commands,
) {
    if let Ok(entities) = query.get(remove.entity) {
        for e in entities.views.iter().copied() {
            if let Ok(mut v) = commands.get_entity(e) {
                v.despawn();
            }
        }
    }
}

/// A component that stores the shadow maps associated with a point or spot
/// light.
///
/// This component is placed on the light, because these types of shadow maps
/// aren't associated with views.
#[derive(Component, Default, Deref, DerefMut)]
pub struct PointAndSpotLightViewEntities {
    #[deref]
    views: Vec<Entity>,
    target: Option<LocalShadowTarget>,
}

/// The first face of a point cube, or the slice for a spot, in the physical stock array.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LocalShadowTarget {
    texture: TextureId,
    first_layer: u32,
}

impl PointAndSpotLightViewEntities {
    fn matches(&self, target: LocalShadowTarget, view_count: usize) -> bool {
        self.target == Some(target) && self.views.len() == view_count
    }

    fn bind(&mut self, target: LocalShadowTarget, view_count: usize, commands: &mut Commands) {
        if self.views.len() != view_count {
            self.clear(commands);
            self.views
                .extend((0..view_count).map(|_| commands.spawn_empty().id()));
        }
        for (face, &entity) in self.views.iter().enumerate() {
            commands.entity(entity).insert(super::StockLocalDepth::new(target.texture, target.first_layer + face as u32));
        }
        self.target = Some(target);
    }

    fn clear(&mut self, commands: &mut Commands) {
        self.target = None;
        despawn_entities(commands, mem::take(&mut self.views));
    }
}

#[derive(Component)]
pub struct ShadowView {
    pub depth_attachment: DepthStencilViewAttachment,
    pub pass_name: String,
}

#[derive(Component)]
pub struct ViewShadowBindings {
    pub point_light_depth_texture: Texture,
    pub point_light_depth_texture_view: TextureView,
    pub directional_light_depth_texture: Texture,
    pub directional_light_depth_texture_view: TextureView,
    /// Converts authored directional cascade texel spacing to the spacing sampled by this view.
    pub directional_texel_scale: f32,
}

/// A component that holds the shadow cascade views for all shadow cascades
/// associated with a camera.
///
/// Note: Despite the name, this component actually holds the shadow cascade
/// views, not the lights themselves.
#[derive(Component)]
pub struct ViewLightEntities {
    /// The shadow cascade views for all shadow cascades associated with a
    /// camera.
    ///
    /// Note: Despite the name, this component actually holds the shadow cascade
    /// views, not the lights themselves.
    pub lights: Vec<Entity>,
}

#[derive(Component)]
pub struct ViewLightsUniformOffset {
    pub offset: u32,
    pub(crate) sky_lights: Option<(u64, Vec<[u32; 6]>)>,
}

#[derive(Resource, Default)]
pub struct LightMeta {
    pub view_gpu_lights: DynamicUniformBuffer<GpuLights>,
}

#[derive(Component)]
pub enum LightEntity {
    Directional {
        light_entity: Entity,
        cascade_index: usize,
    },
    Point {
        light_entity: Entity,
        face_index: usize,
    },
    Spot {
        light_entity: Entity,
    },
}

/// Empty bindings still need a complete cube or array layer to satisfy the PBR layout.
pub(super) fn stock_shadow_extent(size: u32, maps: usize, layers_per_map: u32) -> Extent3d {
    let edge = if maps == 0 { 1 } else { size };
    Extent3d {
        width: edge,
        height: edge,
        depth_or_array_layers: maps.max(1) as u32 * layers_per_map,
    }
}

struct CameraLights {
    entity: Entity,
    gpu: GpuLights,
    views: Vec<Entity>,
}

pub(super) struct PendingDirectionalView {
    extracted: ExtractedView,
    frustum: Frustum,
    light: Entity,
    light_layers: RenderLayers,
    light_index: usize,
    layer: u32,
    frame: u32,
    direct: bool,
    occlusion_culling: bool,
    sampling: Option<DirectionalDepthSampling>,
}

impl PendingDirectionalView {
    fn prepare(self, commands: &mut Commands, view: Entity, texture: &Texture) {
        let depth_texture_view = texture.create_view(&TextureViewDescriptor {
            label: Some("directional_light_shadow_map_array_texture_view"),
            format: None,
            dimension: Some(TextureViewDimension::D2),
            usage: None,
            aspect: TextureAspect::All,
            base_mip_level: 0,
            mip_level_count: None,
            base_array_layer: self.layer,
            array_layer_count: Some(1),
        });

        // Each directional view needs a fresh clear, even when cameras use the same layer.
        let depth_attachment = DepthStencilViewAttachment::new(
            DepthStencilViews::DepthOnly {
                depth_view: depth_texture_view.clone(),
            },
            Some(0.0),
            None,
        );
        let light_index = self.light_index;
        let cascade_index = self.extracted.retained_view_entity.subview_index as usize;
        let mut entity = commands.entity(view);
        entity.insert((
            ShadowView {
                depth_attachment,
                pass_name: format!("shadow_directional_light_{light_index}_cascade_{cascade_index}"),
            },
            DirectionalShadowLayer {
                stock_texture: texture.id(),
                attachment: depth_texture_view.id(),
                layer: self.layer,
                light_index: light_index as u32,
                frame: self.frame,
                direct: self.direct,
                occlusion_culling: self.occlusion_culling,
            },
            self.extracted,
            self.frustum,
            LightEntity::Directional {
                light_entity: self.light,
                cascade_index,
            },
            self.light_layers,
        ));
        if self.direct {
            entity.insert(NoIndirectDrawing);
        }
        if self.occlusion_culling {
            entity.insert((
                OcclusionCulling,
                OcclusionCullingSubview {
                    depth_texture_view,
                    depth_texture_size: texture.width(),
                },
            ));
        }
        if let Some(sampling) = self.sampling {
            entity.insert(sampling);
        }
    }
}

#[derive(SystemParam)]
pub struct DirectionalCadencePreparation<'w, 's> {
    #[cfg(feature = "render-debug")]
    geometry: Option<Res<'w, bevy_render::render_phase::SubmittedGeometry>>,
    policy: Option<Res<'w, DirectionalCascadeCadence>>,
    caster_content: Option<Res<'w, DirectionalCasterContent>>,
    cameras: directional_cadence::Cameras<'w, 's>,
    dirty: ResMut<'w, DirtySpecializations>,
    camera_lights: Local<'s, Vec<CameraLights>>,
    claims: Local<'s, Vec<directional_cadence::Claim>>,
}

pub fn prepare_lights(
    mut commands: Commands,
    (mut stock, stock_budget, history): (
        ResMut<StockShadowTargets>,
        Option<Res<StockShadowBudget>>,
        Option<Res<DirectionalDepthHistory>>,
    ),
    (render_device, render_queue): (Res<RenderDevice>, Res<RenderQueue>),
    mut global_clusterable_object_meta: ResMut<GlobalClusterableObjectMeta>,
    mut light_meta: ResMut<LightMeta>,
    views: Query<
        (
            Entity,
            MainEntity,
            &ExtractedView,
            &ExtractedClusterConfig,
            Option<&RenderLayers>,
            Has<NoIndirectDrawing>,
            Option<&AmbientLight>,
            Has<PlanarDepthRetention>,
        ),
        With<Camera3d>,
    >,
    ambient_light: Res<GlobalAmbientLight>,
    point_light_shadow_map: Res<PointLightShadowMap>,
    directional_light_shadow_map: Res<DirectionalLightShadowMap>,
    mut shadow_render_phases: ResMut<ViewBinnedRenderPhases<Shadow>>,
    (
        mut max_directional_lights_warning_emitted,
        mut max_rect_lights_warning_emitted,
        mut max_cascades_per_light_warning_emitted,
        mut live_shadow_mapping_lights,
    ): (
        Local<bool>,
        Local<bool>,
        Local<bool>,
        Local<HashSet<RetainedViewEntity>>,
    ),
    (
        mut point_lights,
        changed_point_lights,
        directional_lights,
        rect_lights,
        mut directional_light_view_entities,
    ): (
        Query<(
            Entity,
            &MainEntity,
            &ExtractedPointLight,
            &mut PointAndSpotLightViewEntities,
            &RenderLayers,
            AnyOf<(&CubemapFrusta, &Frustum)>,
        )>,
        Query<
            (),
            Or<(
                Changed<ExtractedPointLight>,
                Changed<CubemapFrusta>,
                Changed<Frustum>,
                Changed<RenderLayers>,
            )>,
        >,
        Query<(
            Entity,
            &MainEntity,
            &ExtractedDirectionalLight,
            &RenderLayers,
        )>,
        Query<(Entity, &MainEntity, &ExtractedRectLight, &RenderLayers)>,
        Query<&mut DirectionalLightViewEntities>,
    ),
    (sorted_cameras, frame): (Res<SortedCameras>, Res<FrameCount>),
    cadence_inputs: DirectionalCadencePreparation,
    (gpu_preprocessing_support, reuse, lut_reuse, decals): (
        Res<GpuPreprocessingSupport>,
        Option<Res<crate::AtmosphereEnvironmentReuse>>,
        Option<Res<crate::AtmosphereLutReuse>>,
        Option<Res<RenderClusteredDecals>>,
    ),
    (
        existing_shadow_views,
        existing_spot_targets,
        mut light_key_cache,
        mut specialized_shadow_material_pipeline_cache,
    ): (
        Query<&ShadowView>,
        Query<&SpotShadowTarget>,
        ResMut<LightKeyCache>,
        ResMut<SpecializedShadowMaterialPipelineCache>,
    ),
) {
    let DirectionalCadencePreparation {
        #[cfg(feature = "render-debug")]
        geometry,
        policy, caster_content, cameras: cadence_cameras, dirty: mut dirty_shadows,
        mut camera_lights, claims: mut directional_claims,
    } = cadence_inputs;
    if !sorted_cameras
        .0
        .iter()
        .any(|camera| views.contains(camera.entity))
    {
        if let Some(history) = &history {
            history.select(None);
        }
        // Local shadows are independent root views. Withdraw them, and all sampled
        // bindings, before allowing the shared owner to retire these textures.
        if stock.withdraw_bindings() {
            for (_, _, _, mut owner, _, _) in &mut point_lights {
                owner.clear(&mut commands);
            }
            for mut owner in &mut directional_light_view_entities {
                for (_, entities) in owner.drain() {
                    despawn_entities(&mut commands, entities);
                }
            }
            for (entity, ..) in &views {
                commands.entity(entity).remove::<(
                    ViewShadowBindings,
                    ViewLightEntities,
                    ViewLightsUniformOffset,
                )>();
            }
            shadow_render_phases.clear();
            light_key_cache.clear();
            specialized_shadow_material_pipeline_cache.clear();
        }
        return;
    }
    let views_iter = views.iter();
    let views_count = views_iter.len();
    let Some(mut view_gpu_lights_writer) =
        light_meta
            .view_gpu_lights
            .get_writer(views_count, &render_device, &render_queue)
    else {
        stock.clear_requests();
        if let Some(history) = &history {
            history.select(None);
        }
        return;
    };

    // Pre-calculate for PointLights
    let cube_face_rotations = CUBE_MAP_FACES
        .iter()
        .map(|CubeMapFace { target, up }| Transform::IDENTITY.looking_at(*target, *up))
        .collect::<Vec<_>>();

    global_clusterable_object_meta.entity_to_index.clear();

    let mut point_light_entities: Vec<_> = point_lights
        .iter()
        .map(|(entity, _, _, _, _, _)| entity)
        .collect::<Vec<_>>();
    let mut directional_light_entities: Vec<_> = directional_lights
        .iter()
        .map(|(entity, _, _, _)| entity)
        .collect::<Vec<_>>();
    let rect_light_entities: Vec<_> = rect_lights
        .iter()
        .map(|(entity, _, _, _)| entity)
        .collect::<Vec<_>>();

    #[cfg(any(
        not(feature = "webgl"),
        not(target_arch = "wasm32"),
        feature = "webgpu"
    ))]
    let max_texture_array_layers = render_device.limits().max_texture_array_layers as usize;
    #[cfg(any(
        not(feature = "webgl"),
        not(target_arch = "wasm32"),
        feature = "webgpu"
    ))]
    let max_texture_cubes = if cfg!(target_abi = "sim") {
        1
    } else {
        max_texture_array_layers / 6
    };
    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
    let max_texture_array_layers = 1;
    #[cfg(all(feature = "webgl", target_arch = "wasm32", not(feature = "webgpu")))]
    let max_texture_cubes = 1;

    // When storage buffers are available, rect lights are clustered.
    // Otherwise they fall back to a non-clustered uniform capped at `MAX_RECT_LIGHTS`.
    let rect_lights_are_clustered = global_clusterable_object_meta
        .gpu_clustered_lights
        .is_storage_buffer();

    if !*max_directional_lights_warning_emitted
        && directional_light_entities.len() > MAX_DIRECTIONAL_LIGHTS
    {
        warn!(
            "The amount of directional lights of {} is exceeding the supported limit of {}.",
            directional_light_entities.len(),
            MAX_DIRECTIONAL_LIGHTS
        );
        *max_directional_lights_warning_emitted = true;
    }

    // The `MAX_RECT_LIGHTS` cap only applies on the non-clustered path.
    if !rect_lights_are_clustered
        && !*max_rect_lights_warning_emitted
        && rect_light_entities.len() > MAX_RECT_LIGHTS
    {
        warn!(
            "The amount of rectangle area lights of {} is exceeding the supported limit of {}.",
            rect_light_entities.len(),
            MAX_RECT_LIGHTS
        );
        *max_rect_lights_warning_emitted = true;
    }

    if !*max_cascades_per_light_warning_emitted
        && directional_lights.iter().any(|(_, _, light, _)| {
            light.cascade_shadow_config.bounds.len() > MAX_CASCADES_PER_LIGHT
        })
    {
        warn!(
            "The number of cascades configured for a directional light exceeds the supported limit of {}.",
            MAX_CASCADES_PER_LIGHT
        );
        *max_cascades_per_light_warning_emitted = true;
    }

    let point_light_count = point_lights
        .iter()
        .filter(|light| light.2.spot_light_angles.is_none())
        .count();

    let point_light_volumetric_enabled_count = point_lights
        .iter()
        .filter(|(_, _, light, _, _, _)| light.volumetric && light.spot_light_angles.is_none())
        .count()
        .min(max_texture_cubes);

    let point_light_shadow_maps_count = point_lights
        .iter()
        .filter(|light| light.2.shadow_maps_enabled && light.2.spot_light_angles.is_none())
        .count()
        .min(max_texture_cubes);

    let directional_shadow_enabled_count = directional_lights
        .iter()
        .take(MAX_DIRECTIONAL_LIGHTS)
        .filter(|(_, _, light, _)| light.shadow_maps_enabled)
        .count()
        .min(max_texture_array_layers / MAX_CASCADES_PER_LIGHT);

    let spot_light_volumetric_enabled_count = point_lights
        .iter()
        .filter(|(_, _, light, _, _, _)| light.volumetric && light.spot_light_angles.is_some())
        .count()
        .min(max_texture_array_layers - directional_shadow_enabled_count * MAX_CASCADES_PER_LIGHT);

    let spot_light_shadow_maps_count = point_lights
        .iter()
        .filter(|(_, _, light, _, _, _)| {
            light.shadow_maps_enabled && light.spot_light_angles.is_some()
        })
        .count()
        .min(max_texture_array_layers - directional_shadow_enabled_count * MAX_CASCADES_PER_LIGHT);

    // Sort lights by
    // - point-light vs spot-light, so that we can iterate point lights and spot lights in contiguous blocks in the fragment shader,
    // - then those with shadows enabled first, so that the index can be used to render at most `point_light_shadow_maps_count`
    //   point light shadows and `spot_light_shadow_maps_count` spot light shadow maps,
    // - then by entity as a stable key to ensure that a consistent set of lights are chosen if the light count limit is exceeded.
    point_light_entities.sort_by_cached_key(|entity| {
        (
            point_or_spot_light_to_clusterable(point_lights.get(*entity).unwrap().2).ordering(),
            *entity,
        )
    });

    // Preserve a deterministic pack order. Fog checks the flags of each entry.
    directional_light_entities.sort_by_cached_key(|entity| {
        let light = directional_lights.get(*entity).unwrap().2;
        (light.volumetric, light.shadow_maps_enabled, *entity)
    });

    let mut retain_mirror_depth = false;
    // iterate the views once to find the maximum number of cascade shadowmaps we will need
    let mut num_directional_cascades_enabled = 0usize;
    for (
        _entity,
        _camera_main_entity,
        _extracted_view,
        _clusters,
        maybe_layers,
        _no_indirect_drawing,
        _maybe_ambient_override,
        retain_depth,
    ) in sorted_cameras
        .0
        .iter()
        .filter_map(|sorted_camera| views.get(sorted_camera.entity).ok())
    {
        retain_mirror_depth |= retain_depth;
        let mut num_directional_cascades_for_this_view = 0usize;
        let render_layers = maybe_layers.unwrap_or_default();

        for light_entity in directional_light_entities.iter() {
            let (_, _, light, light_render_layers) = directional_lights.get(*light_entity).unwrap();
            if light.shadow_maps_enabled && light_render_layers.intersects(render_layers) {
                num_directional_cascades_for_this_view += light
                    .cascade_shadow_config
                    .bounds
                    .len()
                    .min(MAX_CASCADES_PER_LIGHT);
            }
        }

        num_directional_cascades_enabled = num_directional_cascades_enabled
            .max(num_directional_cascades_for_this_view)
            .min(max_texture_array_layers);
    }

    if !stock.ensure_bindings(stock_budget.as_deref(), &render_device) {
        if let Some(history) = &history {
            history.select(None);
        }
        warn_once!("Insufficient physical memory for the minimum stock depth bindings");
        return;
    }
    let Some((point_light_depth_texture, point_light_shadow_maps_count)) = stock.prepare(
        stock_budget.as_deref(),
        &render_device,
        super::stock_shadow::Role::Point,
        point_light_shadow_map.size as u32,
        point_light_shadow_maps_count,
        false,
    ) else {
        if let Some(history) = &history {
            history.select(None);
        }
        return;
    };
    let Some((directional_light_depth_texture, usable_layers)) = stock.prepare(
        stock_budget.as_deref(),
        &render_device,
        super::stock_shadow::Role::DirectionalSpot,
        directional_light_shadow_map.size as u32,
        (num_directional_cascades_enabled + spot_light_shadow_maps_count)
            .min(max_texture_array_layers),
        retain_mirror_depth,
    ) else {
        if let Some(history) = &history {
            history.select(None);
        }
        return;
    };
    let num_directional_cascades_enabled = num_directional_cascades_enabled.min(usable_layers);
    let spot_light_shadow_maps_count =
        spot_light_shadow_maps_count.min(usable_layers - num_directional_cascades_enabled);
    let point_size = point_light_depth_texture.texture.width();
    let directional_size = directional_light_depth_texture.texture.width();
    if let Some(history) = &history {
        history.select(Some((
            directional_light_depth_texture.texture.id(),
            directional_size,
            num_directional_cascades_enabled,
        )));
    }
    let point_texel_scale = point_light_shadow_map.size as f32 / point_size as f32;
    let directional_texel_scale = directional_light_shadow_map.size as f32 / directional_size as f32;
    let cadence = policy.as_deref().zip(history.as_deref()).map(|(&policy, history)| {
        directional_cadence::Frame {
            policy,
            history,
            content: caster_content.as_deref(),
            texture: directional_light_depth_texture.texture.id(),
            queue: render_queue.submission_snapshot().map(|queue| queue.queue_id),
            frame: frame.0,
        }
    });
    camera_lights.clear();
    directional_claims.clear();

    if global_clusterable_object_meta.entity_to_index.capacity() < point_light_entities.len() {
        global_clusterable_object_meta
            .entity_to_index
            .reserve(point_light_entities.len());
    }

    global_clusterable_object_meta.gpu_clustered_lights.clear();

    for (index, entity) in point_light_entities.iter().enumerate() {
        let light = point_lights.get(*entity).unwrap().2;

        let mut flags = PointLightFlags::NONE;

        // Lights are sorted, shadow enabled lights are first
        if light.shadow_maps_enabled
            && (index < point_light_shadow_maps_count
                || (light.spot_light_angles.is_some()
                    && index - point_light_count < spot_light_shadow_maps_count))
        {
            flags |= PointLightFlags::SHADOW_MAPS_ENABLED;
        }

        if light.contact_shadows_enabled {
            flags |= PointLightFlags::CONTACT_SHADOWS_ENABLED;
        }

        let cube_face_projection = proj::perspective_infinite_reverse(
            core::f32::consts::FRAC_PI_2,
            1.0,
            light.shadow_map_near_z,
        );
        if flags.contains(PointLightFlags::SHADOW_MAPS_ENABLED)
            && light.volumetric
            && (index < point_light_volumetric_enabled_count
                || (light.spot_light_angles.is_some()
                    && index - point_light_count < spot_light_volumetric_enabled_count))
        {
            flags |= PointLightFlags::VOLUMETRIC;
        }

        if light.affects_lightmapped_mesh_diffuse {
            flags |= PointLightFlags::AFFECTS_LIGHTMAPPED_MESH_DIFFUSE;
        }

        let (light_custom_data, spot_light_tan_angle) = match light.spot_light_angles {
            Some((inner, outer)) => {
                flags |= PointLightFlags::SPOT_LIGHT;

                let light_direction = light.transform.forward();
                if light_direction.y.is_sign_negative() {
                    flags |= PointLightFlags::SPOT_LIGHT_Y_NEGATIVE;
                }

                let cos_outer = ops::cos(outer);
                let spot_scale = 1.0 / f32::max(ops::cos(inner) - cos_outer, 1e-4);
                let spot_offset = -cos_outer * spot_scale;

                (
                    // For spot lights: the direction (x,z), spot_scale and spot_offset
                    light_direction.xz().extend(spot_scale).extend(spot_offset),
                    ops::tan(outer),
                )
            }
            None => {
                (
                    // For point lights: the lower-right 2x2 values of the projection matrix [2][2] [2][3] [3][2] [3][3]
                    Vec4::new(
                        cube_face_projection.z_axis.z,
                        cube_face_projection.z_axis.w,
                        cube_face_projection.w_axis.z,
                        cube_face_projection.w_axis.w,
                    ),
                    // unused
                    0.0,
                )
            }
        };

        global_clusterable_object_meta
            .gpu_clustered_lights
            .add(GpuClusteredLight {
                light_custom_data,
                // premultiply color by intensity
                // we don't use the alpha at all, so no reason to multiply only [0..3]
                color_inverse_square_range: (light.color.to_vec4() * light.intensity)
                    .xyz()
                    .extend(1.0 / (light.range * light.range)),
                position_radius: light.transform.translation().extend(light.radius),
                flags: flags.bits(),
                shadow_depth_bias: light.shadow_depth_bias,
                shadow_normal_bias: light.shadow_normal_bias
                    * if light.spot_light_angles.is_some() {
                        directional_texel_scale
                    } else {
                        point_texel_scale
                    },
                shadow_map_near_z: light.shadow_map_near_z,
                spot_light_tan_angle,
                decal_index: decals
                    .as_ref()
                    .and_then(|decals| decals.get(*entity))
                    .and_then(|index| index.try_into().ok())
                    .unwrap_or(u32::MAX),
                range: light.range,
                soft_shadow_size: if light.soft_shadows_enabled {
                    light.radius
                } else {
                    0.0
                },
            });
        global_clusterable_object_meta
            .entity_to_index
            .insert(*entity, index);
        debug_assert_eq!(
            global_clusterable_object_meta.entity_to_index.len(),
            global_clusterable_object_meta.gpu_clustered_lights.len()
        );
    }

    if rect_lights_are_clustered {
        for entity in &rect_light_entities {
            let light = rect_lights.get(*entity).unwrap().2;

            let index = global_clusterable_object_meta.gpu_clustered_lights.len();
            global_clusterable_object_meta
                .gpu_clustered_lights
                .add(GpuClusteredLight {
                    light_custom_data: Vec4::from(light.transform.rotation()),
                    color_inverse_square_range: (light.color.to_vec4() * light.intensity)
                        .xyz()
                        .extend(light.height),
                    position_radius: light.transform.translation().extend(light.width),
                    flags: PointLightFlags::RECT_LIGHT.bits(),
                    shadow_depth_bias: 0.0,
                    shadow_normal_bias: 0.0,
                    shadow_map_near_z: 0.0,
                    spot_light_tan_angle: 0.0,
                    decal_index: u32::MAX,
                    range: light.range,
                    soft_shadow_size: 0.0,
                });
            global_clusterable_object_meta
                .entity_to_index
                .insert(*entity, index);
            debug_assert_eq!(
                global_clusterable_object_meta.entity_to_index.len(),
                global_clusterable_object_meta.gpu_clustered_lights.len()
            );
        }
    }

    live_shadow_mapping_lights.clear();

    let mut point_light_depth_attachments = HashMap::<u32, DepthStencilViewAttachment>::default();
    let mut directional_light_depth_attachments =
        HashMap::<u32, DepthStencilViewAttachment>::default();

    let mut live_views = EntityHashSet::with_capacity(views_count);

    // TODO: this should select lights based on relevance to the view instead of the first ones that show up in a query
    for (light_index, light_entity) in point_light_entities
        .iter()
        .take(point_light_count)
        .enumerate()
    {
        let (
            _,
            light_main_entity,
            light,
            mut point_and_spot_light_view_entities,
            light_render_layers,
            (point_light_frusta, _),
        ) = point_lights.get_mut(*light_entity).unwrap();

        if light_index >= point_light_shadow_maps_count || !light.shadow_maps_enabled {
            // A light displaced by the device layer limit can still own last frame's root views.
            point_and_spot_light_view_entities.clear(&mut commands);
            continue;
        }

        let target = LocalShadowTarget {
            texture: point_light_depth_texture.texture.id(),
            first_layer: (light_index * 6) as u32,
        };
        let rebind = !point_and_spot_light_view_entities.matches(target, 6);
        if rebind {
            point_and_spot_light_view_entities.bind(target, 6, &mut commands);
        }
        if rebind || changed_point_lights.get(*light_entity).is_ok() {
            create_point_shadow_maps(
                &mut commands,
                &mut point_light_depth_attachments,
                (light_index, target.first_layer),
                (
                    &cube_face_rotations,
                    point_light_frusta,
                    &point_and_spot_light_view_entities.views,
                ),
                &point_light_depth_texture,
                (light_entity, light_main_entity, light, light_render_layers),
                point_size,
                gpu_preprocessing_support.max_supported_mode,
            );
        }

        // Initialize the shadow render phases. We have to do this even if we've
        // already created the views in order to clear out old data.
        for face_index in 0..6 {
            let retained_view_entity =
                RetainedViewEntity::new(*light_main_entity, None, face_index);
            shadow_render_phases.prepare_for_new_frame(
                retained_view_entity,
                gpu_preprocessing_support.max_supported_mode,
            );
            live_shadow_mapping_lights.insert(retained_view_entity);
        }
    }

    // spot lights
    for (light_index, light_entity) in point_light_entities
        .iter()
        .skip(point_light_count)
        .enumerate()
    {
        let (
            _,
            light_main_entity,
            light,
            mut point_and_spot_light_view_entities,
            light_render_layers,
            (_, spot_light_frustum),
        ) = point_lights.get_mut(*light_entity).unwrap();

        if light_index >= spot_light_shadow_maps_count || !light.shadow_maps_enabled {
            point_and_spot_light_view_entities.clear(&mut commands);
            continue;
        }

        // Spot light shadow maps are shared across all cameras,
        // so the retained view entity must not include the camera.
        let retained_view_entity = RetainedViewEntity::new(*light_main_entity, None, 0);

        let slice = LocalShadowTarget {
            texture: directional_light_depth_texture.texture.id(),
            first_layer: (num_directional_cascades_enabled + light_index) as u32,
        };
        let rebind = !point_and_spot_light_view_entities.matches(slice, 1);
        if rebind {
            point_and_spot_light_view_entities.bind(slice, 1, &mut commands);
        }
        let view_light_entity = point_and_spot_light_view_entities.views[0];
        let existing_target = existing_spot_targets.get(view_light_entity).ok();
        let mut new_target = None;
        if let Some(fade) = &light.spot_shadow_fade {
            let texture = slice.texture;
            let layer = slice.first_layer;
            let light = light_main_entity.id();
            let previous_target =
                existing_target.filter(|target| target.matches(texture, layer, light, fade));
            let target = previous_target.unwrap_or_else(|| {
                new_target.insert(SpotShadowTarget::new(texture, layer, light, fade))
            });
            if let Some(gpu_light) = global_clusterable_object_meta
                .gpu_clustered_lights
                .light_mut(point_light_count + light_index)
            {
                if let Some(flags) = target.visibility_flags(fade) {
                    gpu_light.flags |= flags;
                } else {
                    gpu_light.flags |= u32::from(u8::MAX) << VISIBILITY_SHIFT;
                    // Keep reserving and writing the map. Disable actual sampling
                    // for all receivers, including custom PBR and fog shaders.
                    gpu_light.flags &= !(PointLightFlags::SHADOW_MAPS_ENABLED
                        | PointLightFlags::VOLUMETRIC).bits();
                }
            }
        } else if existing_target.is_some() {
            commands
                .entity(view_light_entity)
                .remove::<SpotShadowTarget>();
        }

        if rebind || new_target.is_some() || changed_point_lights.get(*light_entity).is_ok() {
            create_spot_shadow_map(
                &mut commands,
                &mut directional_light_depth_attachments,
                (slice.first_layer, light_index),
                &directional_light_depth_texture,
                view_light_entity,
                (light_entity, light_main_entity, light, light_render_layers),
                spot_light_frustum,
                directional_size,
                gpu_preprocessing_support.max_supported_mode,
            );
            if let Some(target) = new_target {
                commands.entity(view_light_entity).insert(target);
            }
        }

        shadow_render_phases.prepare_for_new_frame(
            retained_view_entity,
            gpu_preprocessing_support.max_supported_mode,
        );
        live_shadow_mapping_lights.insert(retained_view_entity);
    }

    global_clusterable_object_meta
        .gpu_clustered_lights
        .write_buffer(&render_device, &render_queue);

    // set up light data for each view
    for (
        entity,
        camera_main_entity,
        extracted_view,
        clusters,
        maybe_layers,
        no_indirect_drawing,
        maybe_ambient_override,
        _retain_depth,
    ) in sorted_cameras
        .0
        .iter()
        .filter_map(|sorted_camera| views.get(sorted_camera.entity).ok())
    {
        live_views.insert(entity);

        let view_layers = maybe_layers.unwrap_or_default();
        let mut view_lights = Vec::new();
        let mut view_occlusion_culling_lights = Vec::new();

        let gpu_preprocessing_mode = gpu_preprocessing_support.min(if !no_indirect_drawing {
            GpuPreprocessingMode::Culling
        } else {
            GpuPreprocessingMode::PreprocessingOnly
        });

        let is_orthographic = extracted_view.clip_from_view.w_axis.w == 1.0;
        let cluster_factors_zw = calculate_cluster_factors(
            clusters.near,
            clusters.far,
            clusters.dimensions.z as f32,
            is_orthographic,
        );

        let n_clusters = clusters.dimensions.x * clusters.dimensions.y * clusters.dimensions.z;
        let ambient_light = AmbientLight {
            color: ambient_light.color,
            brightness: ambient_light.brightness,
            affects_lightmapped_meshes: ambient_light.affects_lightmapped_meshes,
        };
        let ambient_light = maybe_ambient_override.unwrap_or(&ambient_light);

        let mut gpu_directional_lights = [GpuDirectionalLight::default(); MAX_DIRECTIONAL_LIGHTS];
        let mut num_directional_cascades_enabled_for_this_view = 0usize;
        let mut num_directional_lights_for_this_view = 0usize;
        for (index, light_entity) in directional_light_entities
            .iter()
            .filter(|light_entity| {
                directional_lights
                    .get(**light_entity)
                    .unwrap()
                    .3
                    .intersects(view_layers)
            })
            .enumerate()
            .take(MAX_DIRECTIONAL_LIGHTS)
        {
            let light = directional_lights.get(*light_entity).unwrap().2;

            num_directional_lights_for_this_view += 1;

            let mut flags = DirectionalLightFlags::NONE;

            let mut num_cascades = 0;
            if light.shadow_maps_enabled {
                let cascades = light
                    .cascade_shadow_config
                    .bounds
                    .len()
                    .min(MAX_CASCADES_PER_LIGHT);

                num_cascades = cascades.min(
                    num_directional_cascades_enabled
                        - num_directional_cascades_enabled_for_this_view,
                );
                if num_cascades > 0 {
                    flags |= DirectionalLightFlags::SHADOW_MAPS_ENABLED;
                    if light.volumetric {
                        flags |= DirectionalLightFlags::VOLUMETRIC;
                    }
                }
            }

            if light.contact_shadows_enabled {
                flags |= DirectionalLightFlags::CONTACT_SHADOWS_ENABLED;
            }

            if light.affects_lightmapped_mesh_diffuse {
                flags |= DirectionalLightFlags::AFFECTS_LIGHTMAPPED_MESH_DIFFUSE;
            }

            gpu_directional_lights[index] = GpuDirectionalLight {
                // Filled in later.
                cascades: [GpuDirectionalCascade::default(); MAX_CASCADES_PER_LIGHT],
                // premultiply color by illuminance
                // we don't use the alpha at all, so no reason to multiply only [0..3]
                color: Vec4::from_slice(&light.color.to_f32_array()) * light.illuminance,
                // direction is negated to be ready for N.L
                dir_to_light: light.transform.back().into(),
                flags: flags.bits(),
                soft_shadow_size: light.soft_shadow_size.unwrap_or_default(),
                shadow_depth_bias: light.shadow_depth_bias,
                shadow_normal_bias: light.shadow_normal_bias,
                num_cascades: num_cascades as u32,
                cascades_overlap_proportion: light.cascade_shadow_config.overlap_proportion,
                depth_texture_base_index: num_directional_cascades_enabled_for_this_view as u32,
                sun_disk_angular_size: light.sun_disk_angular_size,
                sun_disk_intensity: light.sun_disk_intensity,
                decal_index: decals
                    .as_ref()
                    .and_then(|decals| decals.get(*light_entity))
                    .and_then(|index| index.try_into().ok())
                    .unwrap_or(u32::MAX),
            };
            num_directional_cascades_enabled_for_this_view += num_cascades;
        }

        let mut ambient_light_flags = AmbientLightFlags::NONE;

        if ambient_light.affects_lightmapped_meshes {
            ambient_light_flags |= AmbientLightFlags::AFFECTS_LIGHTMAPPED_MESHES;
        }

        let mut gpu_lights = GpuLights {
            directional_lights: gpu_directional_lights,
            ambient_color: Vec4::from_slice(&LinearRgba::from(ambient_light.color).to_f32_array())
                * ambient_light.brightness,
            cluster_factors: Vec4::new(
                clusters.dimensions.x as f32 / extracted_view.viewport.z as f32,
                clusters.dimensions.y as f32 / extracted_view.viewport.w as f32,
                cluster_factors_zw.x,
                cluster_factors_zw.y,
            ),
            cluster_dimensions: clusters.dimensions.extend(n_clusters),
            n_directional_lights: num_directional_lights_for_this_view as u32,
            // spotlight shadow maps are stored in the directional light array, starting at num_directional_cascades_enabled.
            // the spot lights themselves start in the light array at point_light_count. so to go from light
            // index to shadow map index, we need to subtract point light count and add directional shadowmap count.
            spot_light_shadowmap_offset: num_directional_cascades_enabled as i32
                - point_light_count as i32,
            ambient_light_flags: ambient_light_flags.bits(),
            n_rect_lights: 0,
            rect_lights: [GpuRectLight::default(); MAX_RECT_LIGHTS],
        };

        // directional lights
        // clear entities for lights that don't intersect the layer
        for light_entity in directional_light_entities.iter().filter(|light_entity| {
            !directional_lights
                .get(**light_entity)
                .unwrap()
                .3
                .intersects(view_layers)
        }) {
            let Ok(mut light_view_entities) =
                directional_light_view_entities.get_mut(*light_entity)
            else {
                continue;
            };
            if let Some(entities) = light_view_entities.remove(&entity) {
                despawn_entities(&mut commands, entities);
            }
        }

        let mut directional_depth_texture_array_index = 0u32;
        for (light_index, light_entity) in directional_light_entities
            .iter()
            .filter(|light_entity| {
                directional_lights
                    .get(**light_entity)
                    .unwrap()
                    .3
                    .intersects(view_layers)
            })
            .enumerate()
            .take(MAX_DIRECTIONAL_LIGHTS)
        {
            let (_, light_main_entity, light, light_render_layers) =
                directional_lights.get(*light_entity).unwrap();

            let Ok(mut light_view_entities) =
                directional_light_view_entities.get_mut(*light_entity)
            else {
                continue;
            };

            let gpu_light = &mut gpu_lights.directional_lights[light_index];

            // Only deal with cascades when shadows are enabled.
            if (gpu_light.flags & DirectionalLightFlags::SHADOW_MAPS_ENABLED.bits()) == 0u32 {
                if let Some(entities) = light_view_entities.remove(&entity) {
                    despawn_entities(&mut commands, entities);
                }
                continue;
            }

            let cascades = light
                .cascades
                .get(&entity)
                .unwrap()
                .iter()
                .take(gpu_light.num_cascades as usize);
            let frusta = light
                .frusta
                .get(&entity)
                .unwrap()
                .iter()
                .take(gpu_light.num_cascades as usize);

            let iter = cascades
                .zip(frusta)
                .zip(&light.cascade_shadow_config.bounds);

            let light_view_entities = light_view_entities.entry(entity).or_insert_with(|| {
                (0..iter.len())
                    .map(|_| commands.spawn_empty().id())
                    .collect()
            });
            if light_view_entities.len() != iter.len() {
                let entities = mem::take(light_view_entities);
                despawn_entities(&mut commands, entities);
                light_view_entities.extend((0..iter.len()).map(|_| commands.spawn_empty().id()));
            }

            for (cascade_index, (((cascade, frustum), bound), view_light_entity)) in
                iter.zip(light_view_entities.iter().copied()).enumerate()
            {
                gpu_light.cascades[cascade_index] = GpuDirectionalCascade {
                    clip_from_world: cascade.clip_from_world,
                    texel_size: cascade.texel_size * directional_texel_scale,
                    far_bound: *bound,
                    depth_offset: gpu_light.dir_to_light * light.shadow_depth_bias,
                };

                let sampling = (history.is_some() && matches!(cascade_index, 2 | 3))
                    .then(|| DirectionalDepthSampling {
                        texel_size: gpu_light.cascades[cascade_index].texel_size,
                        dir_to_light: gpu_light.dir_to_light,
                        guarded: cascade.receiver_guard_texels > 0.,
                        caster_receiver_region: cascade.caster_receiver_region.clone(),
                    });
                let physical_layer = directional_depth_texture_array_index;
                directional_depth_texture_array_index += 1;

                let mut frustum = *frustum;
                // Push the near clip plane out to infinity for directional lights
                frustum.half_spaces[ViewFrustum::NEAR_PLANE_IDX] = HalfSpace::new(
                    frustum.half_spaces[ViewFrustum::NEAR_PLANE_IDX]
                        .normal()
                        .extend(f32::INFINITY),
                );

                let retained_view_entity = RetainedViewEntity::new(
                    *light_main_entity,
                    Some(camera_main_entity.into()),
                    cascade_index as u32,
                );

                let pending_view = PendingDirectionalView {
                    extracted: ExtractedView {
                        retained_view_entity,
                        viewport: UVec4::new(0, 0, directional_size, directional_size),
                        world_from_view: GlobalTransform::from(cascade.world_from_cascade),
                        clip_from_view: cascade.clip_from_cascade,
                        clip_from_world: Some(cascade.clip_from_world),
                        target_format: CORE_3D_SHADOW_MAP_FORMAT,
                        color_grading: Default::default(),
                        invert_culling: false,
                    },
                    frustum,
                    light: *light_entity,
                    light_layers: (*light_render_layers).clone(),
                    light_index,
                    layer: physical_layer,
                    frame: frame.0,
                    direct: !matches!(gpu_preprocessing_mode, GpuPreprocessingMode::Culling),
                    occlusion_culling: light.occlusion_culling,
                    sampling,
                };

                view_lights.push(view_light_entity);

                // If this light is using occlusion culling, add the appropriate components.
                if light.occlusion_culling {
                    view_occlusion_culling_lights.push(view_light_entity);
                }

                if cadence.is_some() {
                    let expected_layer = gpu_light.depth_texture_base_index + cascade_index as u32;
                    let candidate = directional_cadence::Candidate::new(
                        cascade,
                        matches!(cascade_index, 2 | 3)
                            && expected_layer == physical_layer
                            && no_indirect_drawing
                            && !light.occlusion_culling
                            && !light.volumetric
                            && light.soft_shadow_size.unwrap_or_default() == 0.,
                        [light.shadow_depth_bias, light.shadow_normal_bias],
                        Vec3::from(light.transform.back()),
                        light_render_layers,
                    );
                    directional_claims.push(directional_cadence::Claim {
                        camera: entity,
                        camera_index: camera_lights.len(),
                        view: view_light_entity,
                        retained: retained_view_entity,
                        light_index,
                        layer: physical_layer,
                        preprocessing: gpu_preprocessing_mode,
                        candidate,
                        pending_view: Some(pending_view),
                    });
                } else {
                    pending_view.prepare(
                        &mut commands,
                        view_light_entity,
                        &directional_light_depth_texture.texture,
                    );
                    shadow_render_phases
                        .prepare_for_new_frame(retained_view_entity, gpu_preprocessing_mode);
                    live_shadow_mapping_lights.insert(retained_view_entity);
                }
            }
        }

        // Make a link from the camera to all shadow cascades with occlusion
        // culling enabled.
        if !view_occlusion_culling_lights.is_empty() {
            commands
                .entity(entity)
                .insert(OcclusionCullingSubviewEntities(
                    view_occlusion_culling_lights,
                ));
        }

        // Set up rect lights.
        //
        // These are per-view because we have no mechanism for "non-clustered but non-view-specific" lights.
        // We could introduce such a thing, but it may not be worth it for this fallback path that's only used
        // when we have too few storage buffers to cluster area lights.
        gpu_lights.n_rect_lights = 0;
        if !rect_lights_are_clustered {
            // TODO use light_render_layers whenever that is supported for rect_lights
            for (index, (_, _, rect_light, _)) in
                rect_lights.iter().enumerate().take(MAX_RECT_LIGHTS)
            {
                let right = rect_light.transform.right().into();
                let up = rect_light.transform.up().into();
                gpu_lights.rect_lights[index] = GpuRectLight {
                    color: rect_light.color.to_vec4() * rect_light.intensity,
                    position: rect_light.transform.translation(),
                    right,
                    up,
                    width: rect_light.width,
                    height: rect_light.height,
                    range: rect_light.range,
                };
                gpu_lights.n_rect_lights += 1;
            }
        }

        commands.entity(entity).insert(ViewShadowBindings {
                point_light_depth_texture: point_light_depth_texture.texture.clone(),
                point_light_depth_texture_view: point_light_depth_texture.default_view.clone(),
                directional_light_depth_texture: directional_light_depth_texture.texture.clone(),
                directional_texel_scale,
                directional_light_depth_texture_view: directional_light_depth_texture
                    .default_view
                    .clone(),
            });
        camera_lights.push(CameraLights { entity, gpu: gpu_lights, views: view_lights });
    }

    if let Some(cadence) = cadence {
        directional_claims.sort_unstable_by_key(|claim| (claim.layer, claim.camera_index));
        let now = bevy_platform::time::Instant::now();
        for claims in directional_claims.chunk_by_mut(|a, b| a.layer == b.layer) {
            let decision = cadence.retain(claims, &cadence_cameras, &sorted_cameras, now);
            for claim in claims {
                let retained = claim.retained;
                let cascade = retained.subview_index;
                let eye_bits = retained.auxiliary_entity.unwrap().id().to_bits();
                if let Ok(write) = &decision {
                    let camera = &mut camera_lights[claim.camera_index];
                    let gpu = &mut camera.gpu.directional_lights[claim.light_index].cascades[cascade as usize];
                    gpu.clip_from_world = Mat4::from_cols_array(&write.producer.clip_from_world.map(f32::from_bits));
                    gpu.texel_size = write.sampling.texel_size;
                    gpu.depth_offset = write.sampling.dir_to_light * f32::from_bits(write.producer.depth_bias);
                    #[cfg(feature = "render-debug")]
                    if let Some(capture) = geometry.as_deref().filter(|capture| capture.directional(retained)) {
                        use bevy_render::render_phase::{DirectionalGeometrySource, GeometryConsumer, GeometryPassReceipt, GeometryPassState, GeometryView};
                        let mut receipt = GeometryPassReceipt::new(
                            GeometryView { consumer: GeometryConsumer::Directional, view: claim.view, retained, pass: "directional_cadence" },
                            GeometryPassState::Retained { source_frame: write.producer.frame },
                        );
                        receipt.directional = Some(DirectionalGeometrySource {
                            atlas: write.producer.stock_texture,
                            layer: claim.layer,
                            clip_from_world: gpu.clip_from_world.to_cols_array_2d(),
                        });
                        capture.record_pass(receipt);
                    }
                    camera.views.retain(|&view| view != claim.view);
                    commands.entity(claim.view).remove::<(
                        ShadowView, DirectionalShadowLayer, DirectionalDepthSampling, LightEntity, ExtractedView, Frustum,
                    )>();
                    tracing::debug!(target: "bevy_pbr::directional_cadence",
                        frame = frame.0, cascade, view = ?write.producer.view,
                        camera = ?claim.camera, eye_bits, source_frame = write.producer.frame,
                        action = "reuse", reason = "within_budget", queued = false,
                        "directional cascade decision");
                } else {
                    claim.pending_view.take().unwrap().prepare(
                        &mut commands,
                        claim.view,
                        &directional_light_depth_texture.texture,
                    );
                    // A dormant phase has no retained bins or material specialization.
                    if !shadow_render_phases.contains_key(&retained) {
                        dirty_shadows.views.insert(retained);
                    }
                    shadow_render_phases.prepare_for_new_frame(retained, claim.preprocessing);
                    live_shadow_mapping_lights.insert(retained);
                    if matches!(cascade, 2 | 3) {
                        tracing::debug!(target: "bevy_pbr::directional_cadence",
                            frame = frame.0, cascade, view = ?claim.view, camera = ?claim.camera, eye_bits,
                            action = "update", reason = decision.as_ref().err().copied().unwrap_or("update"),
                            queued = true, "directional cascade decision");
                    }
                }
            }
        }
    }

    for CameraLights { entity, gpu: gpu_lights, views } in camera_lights.drain(..) {
        commands.entity(entity).insert((
            ViewLightEntities { lights: views },
            ViewLightsUniformOffset {
                offset: view_gpu_lights_writer.write(&gpu_lights),
                sky_lights: reuse
                    .as_ref()
                    .map(|c| c.epoch)
                    .or_else(|| lut_reuse.as_ref().map(|c| c.epoch))
                    .map(|epoch| {
                        (
                            epoch,
                            gpu_lights.directional_lights
                                [..gpu_lights.n_directional_lights as usize]
                                .iter()
                                .map(|sun| {
                                    [
                                        sun.dir_to_light.x,
                                        sun.dir_to_light.y,
                                        sun.dir_to_light.z,
                                        sun.color.x,
                                        sun.color.y,
                                        sun.color.z,
                                    ]
                                    .map(f32::to_bits)
                                })
                                .collect(),
                        )
                    }),
            },
        ));
    }

    // Mark the existing shadow maps as unused this frame so that the first
    // drawcall to them will clear them.
    for existing_shadow_view in &existing_shadow_views {
        existing_shadow_view
            .depth_attachment
            .prepare_for_new_frame();
    }

    // Despawn light-view entities for views that no longer exist
    for mut entities in &mut directional_light_view_entities {
        for (_, light_view_entities) in
            entities.extract_if(|entity, _| !live_views.contains(entity))
        {
            despawn_entities(&mut commands, light_view_entities);
        }
    }

    shadow_render_phases.retain(|entity, _| live_shadow_mapping_lights.contains(entity));
    light_key_cache.retain(|entity, _| live_shadow_mapping_lights.contains(entity));
    specialized_shadow_material_pipeline_cache
        .retain(|entity, _| live_shadow_mapping_lights.contains(entity));
}

/// Creates six point shadow maps for a `RetainedViewEntity` identified by the `light_main_entity`
/// and the six cube face rotation indices. These shadow maps are shared across
/// all cameras.
fn create_point_shadow_maps(
    commands: &mut Commands,
    point_light_depth_attachments: &mut HashMap<u32, DepthStencilViewAttachment>,
    (light_index, first_layer): (usize, u32),
    (cube_face_rotations, point_light_frusta, light_view_entities): (
        &Vec<Transform>,
        Option<&CubemapFrusta>,
        &Vec<Entity>,
    ),
    point_light_depth_texture: &CachedTexture,
    (light_entity, light_main_entity, light, light_render_layers): (
        &Entity,
        &MainEntity,
        &ExtractedPointLight,
        &RenderLayers,
    ),
    point_light_shadow_map_size: u32,
    gpu_preprocessing_support_max_supported_mode: GpuPreprocessingMode,
) {
    // ignore scale because we don't want to effectively scale light radius and range
    // by applying those as a view transform to shadow map rendering of objects
    // and ignore rotation because we want the shadow map projections to align with the axes
    let view_translation = GlobalTransform::from_translation(light.transform.translation());

    let cube_face_projection = proj::perspective_infinite_reverse(
        core::f32::consts::FRAC_PI_2,
        1.0,
        light.shadow_map_near_z,
    );

    for (face_index, ((view_rotation, frustum), view_light_entity)) in cube_face_rotations
        .iter()
        .zip(&point_light_frusta.unwrap().frusta)
        .zip(light_view_entities.iter().copied())
        .enumerate()
    {
        let base_array_layer = first_layer + face_index as u32;

        let depth_attachment = point_light_depth_attachments
            .entry(base_array_layer)
            .or_insert_with(|| {
                let depth_texture_view =
                    point_light_depth_texture
                        .texture
                        .create_view(&TextureViewDescriptor {
                            label: Some("point_light_shadow_map_texture_view"),
                            format: None,
                            dimension: Some(TextureViewDimension::D2),
                            usage: None,
                            aspect: TextureAspect::All,
                            base_mip_level: 0,
                            mip_level_count: None,
                            base_array_layer,
                            array_layer_count: Some(1u32),
                        });

                DepthStencilViewAttachment::new(
                    DepthStencilViews::DepthOnly {
                        depth_view: depth_texture_view,
                    },
                    Some(0.0),
                    None,
                )
            })
            .clone();

        // Point light shadow maps are shared across all cameras,
        // so the retained view entity must not include the camera.
        let retained_view_entity =
            RetainedViewEntity::new(*light_main_entity, None, face_index as u32);

        commands.entity(view_light_entity).insert((
            ShadowView {
                depth_attachment,
                pass_name: format!(
                    "shadow_point_light_{}_{}",
                    light_index,
                    face_index_to_name(face_index)
                ),
            },
            ExtractedView {
                retained_view_entity,
                viewport: UVec4::new(
                    0,
                    0,
                    point_light_shadow_map_size,
                    point_light_shadow_map_size,
                ),
                world_from_view: view_translation * *view_rotation,
                clip_from_world: None,
                clip_from_view: cube_face_projection,
                target_format: CORE_3D_SHADOW_MAP_FORMAT,
                color_grading: Default::default(),
                invert_culling: false,
            },
            *frustum,
            LightEntity::Point {
                light_entity: *light_entity,
                face_index,
            },
            (*light_render_layers).clone(),
            RootNonCameraView(Core3d.intern()),
        ));

        if !matches!(
            gpu_preprocessing_support_max_supported_mode,
            GpuPreprocessingMode::Culling
        ) {
            commands.entity(view_light_entity).insert(NoIndirectDrawing);
        }
    }
}

/// Creates the spot shadow map for a `RetainedViewEntity` identified by the `light_main_entity`.
/// This shadow map is shared across all cameras.
fn create_spot_shadow_map(
    commands: &mut Commands,
    directional_light_depth_attachments: &mut HashMap<u32, DepthStencilViewAttachment>,
    (base_array_layer, light_index): (u32, usize),
    directional_light_depth_texture: &CachedTexture,
    view_light_entity: Entity,
    (light_entity, light_main_entity, light, light_render_layers): (
        &Entity,
        &MainEntity,
        &ExtractedPointLight,
        &RenderLayers,
    ),
    spot_light_frustum: Option<&Frustum>,
    directional_light_shadow_map_size: u32,
    gpu_preprocessing_support_max_supported_mode: GpuPreprocessingMode,
) {
    let spot_world_from_view = spot_light_world_from_view(&light.transform);
    let spot_world_from_view = spot_world_from_view.into();

    let angle = light.spot_light_angles.expect("lights should be sorted so that \
                [point_light_count..point_light_count + spot_light_shadow_maps_count] are spot lights").1;
    let spot_projection = spot_light_clip_from_view(angle, light.shadow_map_near_z);

    let depth_attachment = directional_light_depth_attachments
        .entry(base_array_layer)
        .or_insert_with(|| {
            let depth_texture_view =
                directional_light_depth_texture
                    .texture
                    .create_view(&TextureViewDescriptor {
                        label: Some("spot_light_shadow_map_texture_view"),
                        format: None,
                        dimension: Some(TextureViewDimension::D2),
                        usage: None,
                        aspect: TextureAspect::All,
                        base_mip_level: 0,
                        mip_level_count: None,
                        base_array_layer,
                        array_layer_count: Some(1u32),
                    });

            DepthStencilViewAttachment::new(
                DepthStencilViews::DepthOnly {
                    depth_view: depth_texture_view,
                },
                Some(0.0),
                None,
            )
        })
        .clone();

    let retained_view_entity = RetainedViewEntity::new(*light_main_entity, None, 0);
    commands.entity(view_light_entity).insert((
        ShadowView {
            depth_attachment,
            pass_name: format!("shadow_spot_light_{light_index}"),
        },
        ExtractedView {
            retained_view_entity,
            viewport: UVec4::new(
                0,
                0,
                directional_light_shadow_map_size,
                directional_light_shadow_map_size,
            ),
            world_from_view: spot_world_from_view,
            clip_from_view: spot_projection,
            clip_from_world: None,
            target_format: CORE_3D_SHADOW_MAP_FORMAT,
            color_grading: Default::default(),
            invert_culling: false,
        },
        *spot_light_frustum.unwrap(),
        LightEntity::Spot {
            light_entity: *light_entity,
        },
        (*light_render_layers).clone(),
        RootNonCameraView(Core3d.intern()),
    ));

    if !matches!(
        gpu_preprocessing_support_max_supported_mode,
        GpuPreprocessingMode::Culling
    ) {
        commands.entity(view_light_entity).insert(NoIndirectDrawing);
    }
}

fn despawn_entities(commands: &mut Commands, entities: Vec<Entity>) {
    if entities.is_empty() {
        return;
    }
    commands.queue(move |world: &mut World| {
        for entity in entities {
            world.despawn(entity);
        }
    });
}

#[derive(Resource, Deref, DerefMut, Default, Debug, Clone)]
pub struct LightKeyCache(HashMap<RetainedViewEntity, MeshPipelineKey>);

#[derive(Resource, Deref, DerefMut, Default)]
pub struct SpecializedShadowMaterialPipelineCache {
    // view light entity -> view pipeline cache
    #[deref]
    map: HashMap<RetainedViewEntity, SpecializedShadowMaterialViewPipelineCache>,
}

#[derive(Deref, DerefMut, Default)]
pub struct SpecializedShadowMaterialViewPipelineCache {
    #[deref]
    map: MainEntityHashMap<(CachedRenderPipelineId, DrawFunctionId, bool)>,
}

/// Profiling control that treats StandardMaterial alpha masks as solid coverage
/// in one directional shadow view. Camera and material identities stay intact.
#[derive(Resource, Default)]
pub struct ShadowMaskBypass {
    pub view: Option<RetainedViewEntity>,
}

impl ShadowMaskBypass {
    /// Materials whose shadow samples are included in the diagnostic.
    pub fn eligible_material(material_type: TypeId, alpha: AlphaMode) -> bool {
        material_type == TypeId::of::<StandardMaterial>() && matches!(alpha, AlphaMode::Mask(_))
    }
}

pub fn check_views_lights_need_specialization(
    view_light_entities: Query<(&LightEntity, &ExtractedView)>,
    shadow_render_phases: Res<ViewBinnedRenderPhases<Shadow>>,
    mut light_key_cache: ResMut<LightKeyCache>,
    mut dirty_specializations: ResMut<DirtySpecializations>,
    bypass: Option<Res<ShadowMaskBypass>>,
    mut previous_bypass: Local<Option<RetainedViewEntity>>,
) {
    let target = bypass.and_then(|b| b.view);
    if target != *previous_bypass {
        dirty_specializations.views.extend(*previous_bypass);
        dirty_specializations.views.extend(target);
        *previous_bypass = target;
    }
    for (light_entity, extracted_view_light) in &view_light_entities {
        if !shadow_render_phases.contains_key(&extracted_view_light.retained_view_entity) {
            continue;
        }

        let is_directional_light = matches!(light_entity, LightEntity::Directional { .. });
        let mut light_key = MeshPipelineKey::DEPTH_PREPASS;
        light_key.set(
            MeshPipelineKey::VIEW_PROJECTION_ORTHOGRAPHIC | MeshPipelineKey::UNCLIPPED_DEPTH_ORTHO,
            is_directional_light,
        );
        light_key.set(
            MeshPipelineKey::VIEW_PROJECTION_PERSPECTIVE,
            !is_directional_light,
        );
        if let Some(current_key) =
            light_key_cache.get_mut(&extracted_view_light.retained_view_entity)
        {
            if *current_key != light_key {
                light_key_cache.insert(extracted_view_light.retained_view_entity, light_key);
                dirty_specializations
                    .views
                    .insert(extracted_view_light.retained_view_entity);
            }
        } else {
            light_key_cache.insert(extracted_view_light.retained_view_entity, light_key);
            dirty_specializations
                .views
                .insert(extracted_view_light.retained_view_entity);
        }
    }
}

pub(crate) struct ShadowSpecializationWorkItem {
    visible_entity: MainEntity,
    retained_view_entity: RetainedViewEntity,
    mesh_key: MeshPipelineKey,
    layout: MeshVertexBufferLayoutRef,
    properties: Arc<MaterialProperties>,
    material_type_id: TypeId,
    warmup: Option<ShadowWarmupAssets>,
}

/// Holds all entities with mesh materials for which the shadow pass couldn't be
/// specialized and/or queued because their materials hadn't loaded yet.
///
/// See the [`PendingQueues`] documentation for more information.
#[derive(Default, Deref, DerefMut, Resource)]
pub struct PendingShadowQueues(pub PendingQueues);

#[derive(Clone, Copy, PartialEq, Eq)]
struct ShadowWarmupAssets {
    mesh: AssetId<Mesh>,
    material: UntypedAssetId,
    lightmapped: bool,
}

struct ShadowWarmupRequest {
    render: Entity,
    main: MainEntity,
    assets: ShadowWarmupAssets,
}

struct ShadowWarmupPipeline {
    assets: ShadowWarmupAssets,
    pipeline: CachedRenderPipelineId,
    requested_frame: u32,
}

/// Directional pipeline requests and receipts for draws outside the current
/// cascade visibility lists.
#[derive(Default, Resource)]
pub struct DirectionalShadowPipelineWarmups {
    requests: HashMap<(MainEntity, MainEntity), Vec<ShadowWarmupRequest>>,
    specialized: HashMap<RetainedViewEntity, MainEntityHashMap<ShadowWarmupPipeline>>,
}

impl DirectionalShadowPipelineWarmups {
    /// Returns the shader-only pipeline for the exact assets of an off-frustum draw.
    pub fn pipeline(
        &self,
        view: RetainedViewEntity,
        main: MainEntity,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
        lightmapped: bool,
    ) -> Option<CachedRenderPipelineId> {
        let receipt = self.specialized.get(&view)?.get(&main)?;
        let assets = ShadowWarmupAssets {
            mesh,
            material,
            lightmapped,
        };
        (receipt.assets == assets).then_some(receipt.pipeline)
    }
}

pub(crate) fn clear_directional_shadow_warmups(mut warmups: ResMut<DirectionalShadowPipelineWarmups>) {
    warmups.requests.values_mut().for_each(Vec::clear);
}

pub(crate) fn extract_directional_shadow_warmups<M: Material>(
    mut warmups: ResMut<DirectionalShadowPipelineWarmups>,
    draws: Extract<
        Query<
            (
                Entity,
                Option<&RenderEntity>,
                &DirectionalShadowWarmup,
                &Mesh3d,
                &MeshMaterial3d<M>,
                Has<Lightmap>,
            ),
            (With<NoFrustumCulling>, Without<bevy_light::NotShadowCaster>),
        >,
    >,
) {
    for (main, render, warmup, mesh, material, lightmapped) in &draws {
        warmups
            .requests
            .entry((warmup.0.light.into(), warmup.0.camera.into()))
            .or_default()
            .push(ShadowWarmupRequest {
                render: render.map_or(Entity::PLACEHOLDER, |render| render.id()),
                main: main.into(),
                assets: ShadowWarmupAssets {
                    mesh: mesh.id(),
                    material: material.id().untyped(),
                    lightmapped,
                },
            });
    }
}

fn off_frustum_warmups<'a>(
    requested: &'a [ShadowWarmupRequest],
    visible: &'a RenderVisibleEntitiesClass,
) -> impl Iterator<Item = &'a ShadowWarmupRequest> + Clone {
    requested.iter().filter(|request| {
        !visible.entity_pair_is_visible(request.render, request.main)
            && !visible.entity_pair_is_visible(Entity::PLACEHOLDER, request.main)
    })
}

#[derive(SystemParam)]
pub(crate) struct SpecializeShadowsSystemParam<'w, 's> {
    mask_bypass: Option<Res<'w, ShadowMaskBypass>>,
    warmups: ResMut<'w, DirectionalShadowPipelineWarmups>,
    frame: Res<'w, FrameCount>,
    render_meshes: Res<'w, RenderAssets<RenderMesh>>,
    render_mesh_instances: Res<'w, RenderMeshInstances>,
    render_materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    render_material_instances: Res<'w, RenderMaterialInstances>,
    shadow_render_phases: Res<'w, ViewBinnedRenderPhases<Shadow>>,
    render_lightmaps: Res<'w, RenderLightmaps>,
    view_light_entities: Query<'w, 's, (&'static LightEntity, &'static ExtractedView)>,
    shadow_map_visible_entities_query: Query<'w, 's, &'static RenderShadowMapVisibleEntities>,
    light_key_cache: Res<'w, LightKeyCache>,
    specialized_shadow_material_pipeline_cache: ResMut<'w, SpecializedShadowMaterialPipelineCache>,
    pending_shadow_queues: ResMut<'w, PendingShadowQueues>,
    dirty_specializations: Res<'w, DirtySpecializations>,
}

pub(crate) fn specialize_shadows(
    world: &mut World,
    state: &mut SystemState<SpecializeShadowsSystemParam>,
    mut work_items: Local<Vec<ShadowSpecializationWorkItem>>,
    mut all_shadow_views: Local<HashSet<RetainedViewEntity, FixedHasher>>,
) {
    let started = tracing::enabled!(target: "bevy_pbr::directional_work", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    work_items.clear();
    all_shadow_views.clear();

    {
        let SpecializeShadowsSystemParam {
            mask_bypass,
            mut warmups,
            frame,
            render_meshes,
            render_mesh_instances,
            render_materials,
            render_material_instances,
            shadow_render_phases,
            render_lightmaps,
            view_light_entities,
            shadow_map_visible_entities_query,
            light_key_cache,
            mut specialized_shadow_material_pipeline_cache,
            mut pending_shadow_queues,
            dirty_specializations,
        } = state.get_mut(world).unwrap();

        let DirectionalShadowPipelineWarmups {
            requests,
            specialized: warmup_pipelines,
        } = &mut *warmups;
        requests.retain(|_, requests| !requests.is_empty());
        for (light_entity, extracted_view_light) in &view_light_entities {
            all_shadow_views.insert(extracted_view_light.retained_view_entity);
            let bypass_mask = matches!(light_entity, LightEntity::Directional { .. })
                && mask_bypass.as_ref().and_then(|b| b.view)
                    == Some(extracted_view_light.retained_view_entity);

            if !shadow_render_phases.contains_key(&extracted_view_light.retained_view_entity) {
                continue;
            }
            let Some(light_key) = light_key_cache.get(&extracted_view_light.retained_view_entity)
            else {
                continue;
            };

            let visible_entities = get_shadow_map_visible_entities(
                &shadow_map_visible_entities_query,
                light_entity,
                extracted_view_light,
            );

            let mut maybe_specialized_shadow_material_pipeline_cache =
                specialized_shadow_material_pipeline_cache
                    .get_mut(&extracted_view_light.retained_view_entity);

            // Remove cached pipeline IDs corresponding to entities that
            // either have been removed or need to be respecialized.
            if let Some(ref mut specialized_shadow_material_pipeline_cache) =
                maybe_specialized_shadow_material_pipeline_cache
            {
                if dirty_specializations
                    .must_wipe_specializations_for_view(extracted_view_light.retained_view_entity)
                {
                    specialized_shadow_material_pipeline_cache.clear();
                } else {
                    for &renderable_entity in dirty_specializations.iter_to_despecialize() {
                        specialized_shadow_material_pipeline_cache.remove(&renderable_entity);
                    }
                }
            }

            // Initialize the pending queues.
            let view_pending_shadow_queues = pending_shadow_queues
                .prepare_for_new_frame(extracted_view_light.retained_view_entity);

            // NOTE: Lights with shadow mapping disabled will have no visible entities
            // so no meshes will be queued

            let retained = extracted_view_light.retained_view_entity;
            let requested = retained
                .auxiliary_entity
                .and_then(|camera| requests.get(&(retained.main_entity, camera)))
                .map_or(&[][..], Vec::as_slice);
            let mut warmed = warmup_pipelines.get_mut(&retained);
            if let Some(warmed) = warmed.as_deref_mut() {
                if dirty_specializations.must_wipe_specializations_for_view(retained) {
                    warmed.clear();
                } else {
                    for &entity in dirty_specializations.iter_to_despecialize() {
                        warmed.remove(&entity);
                    }
                }
            }
            let empty = default();
            let visible_entities = match visible_entities.get::<Mesh3d>() {
                Some(visible) => visible,
                None if !requested.is_empty() => &empty,
                None => continue,
            };
            let warm_only = off_frustum_warmups(requested, visible_entities);
            if !requested.is_empty() {
                tracing::debug!(
                    frame = frame.0,
                    ?retained,
                    requested = requested.len(),
                    warm_only = warm_only.clone().count(),
                    "directional shadow pipeline warmup"
                );
            }

            // Shader-only requests never enter the physical draw retry queue.
            let physical = dirty_specializations
                .iter_to_specialize(
                    retained,
                    visible_entities,
                    &view_pending_shadow_queues.prev_frame,
                )
                .map(|(&render, &main)| (render, main, None));
            let warm_only = warm_only
                .map(|request| (request.render, request.main, Some(request.assets)));
            let pending = &mut view_pending_shadow_queues.current_frame;
            for (render_entity, visible_entity, warmup) in physical.chain(warm_only) {
                let mut defer = || {
                    if warmup.is_none() {
                        pending.insert((render_entity, visible_entity));
                    }
                };
                let assets = if let Some(assets) = warmup {
                    assets
                } else {
                    if maybe_specialized_shadow_material_pipeline_cache
                        .as_ref()
                        .is_some_and(|cache| cache.contains_key(&visible_entity))
                    {
                        continue;
                    }
                    let Some(material) = render_material_instances.instances.get(&visible_entity) else {
                        defer();
                        continue;
                    };
                    let Some(mesh) = render_mesh_instances.render_mesh_queue_data(visible_entity) else {
                        defer();
                        continue;
                    };
                    if !mesh.flags().contains(RenderMeshInstanceFlags::SHADOW_CASTER) {
                        continue;
                    }
                    ShadowWarmupAssets {
                        mesh: mesh.mesh_asset_id(),
                        material: material.asset_id,
                        lightmapped: render_lightmaps.render_lightmaps.contains_key(&visible_entity),
                    }
                };
                let Some(material) = render_materials.get(assets.material) else {
                    defer();
                    continue;
                };
                if !material.properties.shadows_enabled {
                    continue;
                }
                let Some(mesh) = render_meshes.get(assets.mesh) else {
                    defer();
                    continue;
                };
                if warmup.is_some()
                    && let Some(receipt) = warmed.as_deref_mut().and_then(|warmed| warmed.get_mut(&visible_entity))
                    && receipt.assets == assets
                {
                    receipt.requested_frame = frame.0;
                    continue;
                }

                let mut mesh_key =
                    *light_key | MeshPipelineKey::from_bits_retain(mesh.key_bits.bits());

                // Even though we don't use the lightmap in the shadow map, the
                // `SetMeshBindGroup` render command will bind the data for it. So
                // we need to include the appropriate flag in the mesh pipeline key
                // to ensure that the necessary bind group layout entries are
                // present.
                if assets.lightmapped {
                    mesh_key |= MeshPipelineKey::LIGHTMAPPED;
                }

                mesh_key |= match material.properties.alpha_mode {
                    alpha
                        if bypass_mask
                            && ShadowMaskBypass::eligible_material(
                                assets.material.type_id(),
                                alpha,
                            ) =>
                    {
                        MeshPipelineKey::NONE
                    }
                    AlphaMode::Mask(_)
                    | AlphaMode::Blend
                    | AlphaMode::Premultiplied
                    | AlphaMode::Add
                    | AlphaMode::AlphaToCoverage => MeshPipelineKey::MAY_DISCARD,
                    _ => MeshPipelineKey::NONE,
                };

                if material.properties.prepass_reads_material() {
                    mesh_key |= MeshPipelineKey::PREPASS_READS_MATERIAL;
                }

                work_items.push(ShadowSpecializationWorkItem {
                    visible_entity,
                    retained_view_entity: retained,
                    mesh_key,
                    layout: mesh.layout.clone(),
                    properties: material.properties.clone(),
                    material_type_id: assets.material.type_id(),
                    warmup,
                });
            }
        }

        pending_shadow_queues.expire_stale_views(&all_shadow_views);
        warmup_pipelines.retain(|_, receipts| {
            receipts.retain(|_, receipt| receipt.requested_frame == frame.0);
            !receipts.is_empty()
        });
    }

    let gathered = started.map(|_| std::time::Instant::now());
    let requested = work_items.len();
    let frame = world.resource::<FrameCount>().0;
    let depth_clip_control_supported = world
        .resource::<PrepassPipeline>()
        .depth_clip_control_supported;

    for item in work_items.drain(..) {
        let Some(prepass_specialize) = item.properties.prepass_specialize else {
            continue;
        };

        let key = ErasedMaterialPipelineKey {
            type_id: item.material_type_id,
            mesh_key: ErasedMeshPipelineKey::new(item.mesh_key),
            material_key: item.properties.material_key.clone(),
        };

        let emulate_unclipped_depth = item
            .mesh_key
            .contains(MeshPipelineKey::UNCLIPPED_DEPTH_ORTHO)
            && !depth_clip_control_supported;
        let is_depth_only_opaque = !item
            .mesh_key
            .intersects(MeshPipelineKey::MAY_DISCARD | MeshPipelineKey::PREPASS_READS_MATERIAL)
            && !emulate_unclipped_depth;
        let draw_function = if is_depth_only_opaque {
            item.properties
                .get_draw_function(ShadowsDepthOnlyDrawFunction)
        } else {
            item.properties.get_draw_function(ShadowsDrawFunction)
        };

        let Some(draw_function) = draw_function else {
            continue;
        };

        match prepass_specialize(world, &key, &item.layout, &item.properties) {
            Ok(pipeline_id) => {
                if let Some(assets) = item.warmup {
                    world
                        .resource_mut::<DirectionalShadowPipelineWarmups>()
                        .specialized
                        .entry(item.retained_view_entity)
                        .or_default()
                        .insert(
                            item.visible_entity,
                            ShadowWarmupPipeline {
                                assets,
                                pipeline: pipeline_id,
                                requested_frame: frame,
                            },
                        );
                    continue;
                }
                world
                    .resource_mut::<SpecializedShadowMaterialPipelineCache>()
                    .entry(item.retained_view_entity)
                    .or_default()
                    .insert(
                        item.visible_entity,
                        (pipeline_id, draw_function, is_depth_only_opaque),
                    );
            }
            Err(err) => error!("{}", err),
        }
    }

    // Delete specialized pipelines belonging to views that have expired.
    world
        .resource_mut::<SpecializedShadowMaterialPipelineCache>()
        .retain(|view, _| all_shadow_views.contains(view));
    if let Some((started, gathered)) = started.zip(gathered) {
        tracing::debug!(target: "bevy_pbr::directional_work",
            frame = world.resource::<FrameCount>().0, requested,
            gather_us = gathered.duration_since(started).as_micros() as u64,
            resolve_us = gathered.elapsed().as_micros() as u64, "specialize stock shadow views");
    }
}

/// Stock inputs shared by incremental shadow queueing and keyed draw inspection.
pub(super) struct StockShadowQueue<'a> {
    pub meshes: &'a RenderMeshInstances,
    pub materials: &'a ErasedRenderAssets<PreparedMaterial>,
    pub material_instances: &'a RenderMaterialInstances,
    pub allocator: &'a MeshAllocator,
    pub preprocessing: &'a GpuPreprocessingSupport,
}

pub(super) enum StockShadowQueueResult {
    Pending,
    Ineligible,
    Ready(ShadowBatchSetKey, ShadowBinKey, InputUniformIndex, BinnedRenderPhaseType),
}

impl<'a> StockShadowQueue<'a> {
    pub(super) fn from_world(world: &'a World) -> Option<Self> {
        Some(Self {
            meshes: world.get_resource()?,
            materials: world.get_resource()?,
            material_instances: world.get_resource()?,
            allocator: world.get_resource()?,
            preprocessing: world.get_resource()?,
        })
    }

    #[inline]
    pub(super) fn classify(
        &self,
        main: MainEntity,
        specialized: &SpecializedShadowMaterialViewPipelineCache,
        layers: &RenderLayers,
    ) -> StockShadowQueueResult {
        use StockShadowQueueResult::{Ineligible, Pending, Ready};
        let Some(&(pipeline, draw_function, depth_only)) = specialized.get(&main) else {
            return Ineligible;
        };
        let Some(mesh) = self.meshes.render_mesh_queue_data(main) else {
            return Pending;
        };
        if !Self::matches_view(&mesh, layers) {
            return Ineligible;
        }
        let material_bind_group_index = if depth_only {
            None
        } else {
            let Some(instance) = self.material_instances.instances.get(&main) else {
                return Ineligible;
            };
            let Some(material) = self.materials.get(instance.asset_id) else {
                return Pending;
            };
            Some(material.binding.group.0)
        };
        let Some(slabs) = self.allocator.mesh_slabs(&mesh.mesh_asset_id()) else {
            return Ineligible;
        };
        Ready(
            ShadowBatchSetKey {
                pipeline,
                draw_function,
                material_bind_group_index,
                slabs,
            },
            ShadowBinKey {
                asset_id: mesh.mesh_asset_id().into(),
            },
            mesh.current_uniform_index,
            BinnedRenderPhaseType::mesh(mesh.should_batch(), self.preprocessing),
        )
    }

    fn matches_view(mesh: &crate::RenderMeshQueueData<'_>, layers: &RenderLayers) -> bool {
        mesh.flags().contains(RenderMeshInstanceFlags::SHADOW_CASTER)
            && layers.intersects(mesh.render_layers.as_ref().unwrap_or_default())
    }
}

/// For each shadow cascade, iterates over all the meshes "visible" from it and
/// adds them to [`BinnedRenderPhase`]s or [`SortedRenderPhase`]s as
/// appropriate.
pub fn queue_shadows(
    render_mesh_instances: Res<RenderMeshInstances>,
    render_materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    render_material_instances: Res<RenderMaterialInstances>,
    mut shadow_render_phases: ResMut<ViewBinnedRenderPhases<Shadow>>,
    (gpu_preprocessing_support, groups, group_commands, gpu_scene): (
        Res<GpuPreprocessingSupport>, Res<StaticMeshInstanceBuffers>, Res<LocalShadowGroupCommands>,
        Option<Res<crate::render::mesh::StaticGpuSceneEnabled>>,
    ),
    mesh_allocator: Res<MeshAllocator>,
    view_light_entities: Query<(
        Entity, &LightEntity, &ExtractedView, &RenderLayers, Has<NoIndirectDrawing>, Has<OcclusionCulling>,
    )>,
    shadow_map_visible_entities_query: Query<&RenderShadowMapVisibleEntities>,
    specialized_material_pipeline_cache: Res<SpecializedShadowMaterialPipelineCache>,
    mut pending_shadow_queues: ResMut<PendingShadowQueues>,
    dirty_specializations: Res<DirtySpecializations>,
    mut mesh_instances_queued_this_iteration_scratch_space: Local<MainEntityHashSet>,
    frame: Res<FrameCount>,
    replacement: (Option<ResMut<StaticShadowPlans>>, Option<ResMut<crate::ForestShadowPacket>>, Option<ResMut<crate::QueuedDirectionalForest>>),
    mut static_coverage: Local<ShadowQueueCoverage>,
    (mut restored, mut previous_carriers, mut regional_coverage, mut retention): (
        Local<MainEntityHashMap<Entity>>,
        Local<HashMap<RetainedViewEntity, Vec<MainEntity>>>,
        ResMut<RegionalShadowQueueCoverage>,
        Local<Option<(bool, bool)>>,
    ),
) {
    let (mut static_depth, mut forest, mut directional_forest) = replacement;
    let (retain_stock_bins, retain_external_bins) = *retention.get_or_insert_with(|| {
        match std::env::var("MUNDUS_STATIC_SHADOW_QUEUE").as_deref() {
            Ok("stock") => (false, false),
            Ok("external") => (false, true),
            _ => (true, true),
        }
    });
    let trace_work = tracing::enabled!(target: "bevy_pbr::directional_work", tracing::Level::DEBUG);
    let queue_inputs = StockShadowQueue {
        meshes: &render_mesh_instances,
        materials: &render_materials,
        material_instances: &render_material_instances,
        allocator: &mesh_allocator,
        preprocessing: &gpu_preprocessing_support,
    };
    if let Some(plans) = static_depth.as_deref_mut() {
        directional_shadow_source::begin_queue(plans, frame.0);
    }
    for (view_entity, light_entity, extracted_view_light, view_light_render_layers, direct, occlusion) in &view_light_entities {
        let directional = matches!(light_entity, LightEntity::Directional { .. });
        let started = (trace_work && directional).then(std::time::Instant::now);
        let Some(shadow_phase) =
            shadow_render_phases.get_mut(&extracted_view_light.retained_view_entity)
        else {
            continue;
        };

        static_coverage.keep(extracted_view_light.retained_view_entity);
        // A carrier can be a covered source in a different incoming selection.
        // Remove its old custom item even if the source coverage itself is identical.
        let mut previous_spatial_items_removed = 0;
        if let Some(carriers) = previous_carriers.remove(&extracted_view_light.retained_view_entity) {
            for main in carriers {
                if shadow_phase.queued_batch(main).is_some() {
                    shadow_phase.remove(main);
                    previous_spatial_items_removed += 1;
                }
            }
        }
        let ready =
            directional_shadow_source::queued_seed(static_depth.as_deref(), view_entity, frame.0);
        let forest_coverage = forest.as_deref_mut().and_then(|packet|
            packet.commit(view_entity, frame.0, ready.is_none())
        );
        let (spatial, mut regional) = directional_forest.as_deref_mut().map_or((None, None), |plans|
            plans.commit(view_entity, frame.0, ready.is_none() && forest_coverage.is_none())
        );
        let Some(view_specialized_material_pipeline_cache) =
            specialized_material_pipeline_cache.get(&extracted_view_light.retained_view_entity)
        else {
            continue;
        };

        // Fetch the pending mesh material queues for this view.
        let view_pending_shadow_queues = pending_shadow_queues
            .get_mut(&extracted_view_light.retained_view_entity)
            .expect("View pending shadow queues should have been created in `specialize_shadows`");

        let visible_entities = get_shadow_map_visible_entities(
            &shadow_map_visible_entities_query,
            light_entity,
            extracted_view_light,
        );

        let Some(visible_entities) = visible_entities.get::<Mesh3d>() else {
            continue;
        };
        let local = matches!(light_entity, LightEntity::Point { .. } | LightEntity::Spot { .. });
        let scene = gpu_scene.is_some() && direct && !occlusion && directional;
        let retain_stock = direct && !occlusion && directional && retain_stock_bins;
        let retain_external = scene && retain_external_bins;
        let view = extracted_view_light.retained_view_entity;

        let coverage = ready.map(|(seed, _)| &seed.covered).or(forest_coverage).or_else(|| spatial.map(|plan| &plan.covered));
        restored.clear();
        let mut removed_binned = 0_u32;
        static_coverage.update(
            extracted_view_light.retained_view_entity,
            coverage,
            |main| {
                if shadow_phase.queued_batch(main).is_some() {
                    shadow_phase.remove(main);
                    removed_binned += 1;
                }
            },
            |main, render| {
                restored.insert(main, render);
            },
        );
        let mut regional_removed_binned = 0_u32;
        let mut regional_newly_covered = 0_u32;
        let mut regional_withdrawn = 0;
        let initial_groups = regional.as_deref_mut().and_then(|plan| plan.take_initial_groups());
        let (regional_groups, regional_rosters_changed) = regional_coverage.update(
            extracted_view_light.retained_view_entity,
            regional.iter().flat_map(|plan| plan.rosters()),
            initial_groups,
            |main| {
                regional_newly_covered += 1;
                if shadow_phase.queued_batch(main).is_some() {
                    shadow_phase.remove(main);
                    regional_removed_binned += 1;
                }
            },
            |withdrawal| {
                let cpu = &visible_entities.entities_cpu_culling;
                let gpu = &visible_entities.entities_gpu_culling;
                let mut restore = |main| {
                    let render = cpu.binary_search_by_key(&main, |&(_, id)| id).ok()
                        .map(|index| cpu[index].0)
                        .or_else(|| gpu.get(&main).copied());
                    if let Some(render) = render {
                        restored.insert(main, render);
                    }
                };
                match withdrawal {
                    RegionalWithdrawal::Member(main) => {
                        regional_withdrawn += 1;
                        restore(main);
                    }
                    RegionalWithdrawal::All(groups) => {
                        regional_withdrawn += groups.len();
                        // When the camera leaves an entire cut, intersect its
                        // old membership with the smaller current stock roster.
                        if cpu.len() + gpu.len() < groups.len() {
                            for (&main, &render) in gpu {
                                if groups.contains_key(&main) {
                                    restored.insert(main, render);
                                }
                            }
                            for &(render, main) in cpu {
                                if groups.contains_key(&main) {
                                    restored.insert(main, render);
                                }
                            }
                        } else {
                            groups.keys().copied().for_each(restore);
                        }
                    }
                }
            },
        );

        let coverage_done = started.map(|_| std::time::Instant::now());
        let mut hidden = 0;
        // Fitted CPU visibility controls activation without changing prepared bin keys.
        // Bindings, role changes and view specialization invalidate even hidden bins.
        for &(_, main) in &visible_entities.removed_entities {
            let retained = if retain_stock {
                shadow_phase.hide_mesh(main)
            } else {
                retain_external && shadow_phase.hide_external(main)
            };
            if retained {
                hidden += usize::from(started.is_some());
            } else {
                shadow_phase.remove(main);
            }
        }
        if dirty_specializations.must_wipe_specializations_for_view(view) {
            if retain_stock {
                shadow_phase.clear_hidden_meshes();
            } else if retain_external {
                shadow_phase.clear_hidden_external();
            }
        }
        for &main in dirty_specializations.iter_to_invalidate_bins(view, visible_entities) {
            shadow_phase.remove(main);
        }

        // A representative can gain or lose its own model rows while its mesh and
        // visibility stay unchanged. Remove its previous kind before adding the new bin.
        if retain_stock || retain_external || (local || scene) && !shadow_phase.is_empty() {
            for (&main, &render) in groups.local_role_changes() {
                let was_active = shadow_phase.queued_batch(main).is_some();
                if retain_stock || retain_external || was_active {
                    shadow_phase.remove(main);
                }
                if was_active {
                    restored.insert(main, render);
                }
            }
        }
        let invalidation_done = started.map(|_| std::time::Instant::now());

        let mut skipped = 0_u32;
        let mut revealed = 0;
        let mut stock_revealed = 0;
        let mut classified = 0;
        let mut external_ready = 0;
        let mut stock_direct_ready = 0;
        let mut stock_batched_ready = 0;
        let mut stock_model_owners = 0;
        let mut pending_classifications = 0;
        let mut ineligible = 0;
        let pending = &mut view_pending_shadow_queues.current_frame;
        let mut queue = |render_entity, main_entity| {
            if regional_groups.is_some_and(|excluded| excluded.contains_key(&main_entity))
                || directional_shadow_source::covered(coverage.map(|map| &**map), main_entity, render_entity)
            {
                skipped += 1;
                return false;
            }
            if (retain_stock || retain_external)
                && shadow_phase.reveal_mesh(main_entity, render_entity, |key| {
                    let &(pipeline, draw, _) =
                        view_specialized_material_pipeline_cache.get(&main_entity)?;
                    if key.batch_set_key.pipeline != pipeline
                        || key.batch_set_key.draw_function != draw
                    {
                        return None;
                    }
                    if key.phase_type == BinnedRenderPhaseType::ExternalMesh {
                        revealed += usize::from(retain_external && started.is_some());
                        return retain_external.then(InputUniformIndex::default);
                    }
                    if !retain_stock {
                        return None;
                    }
                    // Visibility can discard a Bevy input row even while the
                    // source persists. Always reactivate using the current row.
                    let mesh = render_mesh_instances.render_mesh_queue_data(main_entity)?;
                    let batchable = key.phase_type != BinnedRenderPhaseType::UnbatchableMesh;
                    if !StockShadowQueue::matches_view(&mesh, view_light_render_layers)
                        || key.bin_key.asset_id != mesh.mesh_asset_id().untyped()
                        || batchable != mesh.should_batch()
                    {
                        return None;
                    }
                    stock_revealed += usize::from(started.is_some());
                    Some(mesh.current_uniform_index)
                })
            {
                return true;
            }
            classified += usize::from(started.is_some());
            match queue_inputs.classify(
                main_entity,
                view_specialized_material_pipeline_cache,
                view_light_render_layers,
            ) {
                StockShadowQueueResult::Ready(mut batch, bin, uniform, mut kind) => {
                    if local
                        && let Some((mesh, material)) = groups.local_group_source(main_entity)
                        && mesh.untyped() == bin.asset_id
                        && render_material_instances.mesh_material(main_entity) == Some(material.untyped())
                        && let Some(draw) = group_commands.direct(batch.draw_function)
                    {
                        // CPU visibility already tested the group's union bounds. Indirect
                        // parameters would address only the representative's ordinary row.
                        batch.draw_function = draw;
                        kind = BinnedRenderPhaseType::NonMesh;
                    }
                    if scene
                        && let Ok(mesh) = bin.asset_id.try_typed::<bevy_mesh::Mesh>()
                        && let Some(material) = render_material_instances.mesh_material(main_entity)
                        && groups.owns_rigid_rows(main_entity, mesh, material)
                        && group_commands.direct(batch.draw_function).is_some()
                    {
                        kind = BinnedRenderPhaseType::ExternalMesh;
                    }
                    if started.is_some() {
                        match kind {
                            BinnedRenderPhaseType::ExternalMesh => external_ready += 1,
                            BinnedRenderPhaseType::UnbatchableMesh | BinnedRenderPhaseType::NonMesh => {
                                stock_direct_ready += 1;
                            }
                            _ => stock_batched_ready += 1,
                        }
                        if kind != BinnedRenderPhaseType::ExternalMesh && groups.contains_group(main_entity) {
                            stock_model_owners += 1;
                        }
                    }
                    shadow_phase.add(batch, bin, (render_entity, main_entity), uniform, kind);
                    true
                }
                StockShadowQueueResult::Pending => {
                    pending_classifications += usize::from(started.is_some());
                    pending.insert((render_entity, main_entity));
                    false
                }
                StockShadowQueueResult::Ineligible => {
                    ineligible += usize::from(started.is_some());
                    false
                }
            }
        };

        // Normal visibility and material deltas still drive the stock phase.
        // Coverage withdrawal also requeues unchanged visible entity pairs.
        let mut restored_visible = 0_usize;
        let mut restored_queued = 0_usize;
        for (&render_entity, &main_entity) in dirty_specializations.iter_to_queue(
            extracted_view_light.retained_view_entity,
            visible_entities,
            &view_pending_shadow_queues.prev_frame,
            &mut mesh_instances_queued_this_iteration_scratch_space,
        ) {
            let was_restored = restored.remove(&main_entity).is_some();
            let added = queue(render_entity, main_entity);
            restored_visible += usize::from(was_restored);
            restored_queued += usize::from(was_restored && added);
        }
        for (&main, &render) in restored.iter() {
            if visible_entities.entity_pair_is_visible(render, main) {
                restored_queued += usize::from(queue(render, main));
                restored_visible += 1;
            }
        }
        if let Some(plan) = spatial {
            plan.queue(shadow_phase);
            previous_carriers.insert(extracted_view_light.retained_view_entity, plan.carriers().collect());
        }
        if let Some(((started, coverage_done), invalidation_done)) =
            started.zip(coverage_done).zip(invalidation_done)
        {
            tracing::debug!(target: "bevy_pbr::directional_work", frame = frame.0,
                view = ?view_entity, cascade = view.subview_index,
                cpu_visible = visible_entities.entities_cpu_culling.len(),
                gpu_visible = visible_entities.entities_gpu_culling.len(),
                added = visible_entities.added_entities.len(), removed = visible_entities.removed_entities.len(),
                hidden, revealed, stock_revealed, classified, retain_stock, retain_external,
                external_ready, stock_direct_ready, stock_batched_ready, stock_model_owners,
                pending = pending_classifications, ineligible,
                coverage_us = coverage_done.duration_since(started).as_micros() as u64,
                invalidate_us = invalidation_done.duration_since(coverage_done).as_micros() as u64,
                admit_us = invalidation_done.elapsed().as_micros() as u64,
                "directional stock queue work");
        }
        if ready.is_some() || forest_coverage.is_some() || spatial.is_some() || regional.is_some() || restored_visible != 0 {
            let cascade = extracted_view_light.retained_view_entity.subview_index;
            tracing::debug!(frame = frame.0, view = ?view_entity,
                retained = ?extracted_view_light.retained_view_entity,
                generation = ?ready.map(|(_, generation)| generation.revision),
                approximate_forest = forest_coverage.is_some(), spatial_sources_excluded = spatial.map_or(0, |p| p.covered.len()),
                spatial_phase_items = spatial.map_or(0, |p| p.carriers().count()),
                regional_sources_excluded = regional_groups.map_or(0, |groups| groups.len()),
                regional_rosters_changed, regional_newly_covered, regional_withdrawn,
                regional_removed_binned,
                previous_spatial_items_removed, removed_binned, skipped, restored_visible, restored_queued,
                "directional C{cascade} source queue");
        }
    }
    static_coverage.finish();
    regional_coverage.retain(|view| shadow_render_phases.contains_key(&view));
    previous_carriers.retain(|view, _| shadow_render_phases.contains_key(view));
}

pub struct Shadow {
    /// Determines which objects can be placed into a *batch set*.
    ///
    /// Objects in a single batch set can potentially be multi-drawn together,
    /// if it's enabled and the current platform supports it.
    pub batch_set_key: ShadowBatchSetKey,
    /// Information that separates items into bins.
    pub bin_key: ShadowBinKey,
    pub representative_entity: (Entity, MainEntity),
    pub batch_range: Range<u32>,
    pub extra_index: PhaseItemExtraIndex,
}

/// Information that must be identical in order to place opaque meshes in the
/// same *batch set*.
///
/// A batch set is a set of batches that can be multi-drawn together, if
/// multi-draw is in use.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShadowBatchSetKey {
    /// The identifier of the render pipeline.
    pub pipeline: CachedRenderPipelineId,

    /// The function used to draw.
    pub draw_function: DrawFunctionId,

    /// The ID of a bind group specific to the material.
    ///
    /// In the case of PBR, this is the `MaterialBindGroupIndex`.
    pub material_bind_group_index: Option<u32>,

    /// The IDs of the slabs of GPU memory in the mesh allocator that contain
    /// the mesh data.
    ///
    /// For non-mesh items, you can fill the [`MeshSlabs::vertex_slab_id`] with
    /// 0 if your items can be multi-drawn, or with a unique value if they
    /// can't.
    pub slabs: MeshSlabs,
}

impl PhaseItemBatchSetKey for ShadowBatchSetKey {
    fn indexed(&self) -> bool {
        self.slabs.index_slab_id.is_some()
    }
}

/// Data used to bin each object in the shadow map phase.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShadowBinKey {
    /// The object.
    pub asset_id: UntypedAssetId,
}

impl PhaseItem for Shadow {
    #[inline]
    fn entity(&self) -> Entity {
        self.representative_entity.0
    }

    fn main_entity(&self) -> MainEntity {
        self.representative_entity.1
    }

    #[inline]
    fn draw_function(&self) -> DrawFunctionId {
        self.batch_set_key.draw_function
    }

    #[inline]
    fn batch_range(&self) -> &Range<u32> {
        &self.batch_range
    }

    #[inline]
    fn batch_range_mut(&mut self) -> &mut Range<u32> {
        &mut self.batch_range
    }

    #[inline]
    fn extra_index(&self) -> PhaseItemExtraIndex {
        self.extra_index.clone()
    }

    #[inline]
    fn batch_range_and_extra_index_mut(&mut self) -> (&mut Range<u32>, &mut PhaseItemExtraIndex) {
        (&mut self.batch_range, &mut self.extra_index)
    }
}

impl BinnedPhaseItem for Shadow {
    type BatchSetKey = ShadowBatchSetKey;
    type BinKey = ShadowBinKey;

    #[inline]
    fn new(
        batch_set_key: Self::BatchSetKey,
        bin_key: Self::BinKey,
        representative_entity: (Entity, MainEntity),
        batch_range: Range<u32>,
        extra_index: PhaseItemExtraIndex,
    ) -> Self {
        Shadow {
            batch_set_key,
            bin_key,
            representative_entity,
            batch_range,
            extra_index,
        }
    }
}

impl CachedRenderPipelinePhaseItem for Shadow {
    #[inline]
    fn cached_pipeline(&self) -> CachedRenderPipelineId {
        self.batch_set_key.pipeline
    }
}

/// Prepare directional indirect arguments after the physical views and their
/// geometry choices are final.
#[derive(SystemSet, Clone, Debug, PartialEq, Eq, Hash)]
pub struct PrepareDirectionalGpuScene;

pub const EARLY_SHADOW_PASS: bool = false;
pub const LATE_SHADOW_PASS: bool = true;

/// Renders the shadow maps that aren't associated with a specific view.
///
/// At present, these consist of the point and spot light shadow maps.
pub fn shared_shadow_pass<const IS_LATE: bool>(
    world: &World,
    view_light_query: ViewQuery<(Entity, &ShadowView, &ExtractedView, Has<OcclusionCulling>)>,
    shadow_render_phases: Res<ViewBinnedRenderPhases<Shadow>>,
    mut ctx: RenderContext,
) {
    let (view_light_entity, view_light, extracted_light_view, occlusion_culling) =
        view_light_query.into_inner();
    let diagnostics = if cfg!(feature = "trace") || world.contains_resource::<RawGpuPassSpans>() {
        ctx.diagnostic_recorder()
    } else {
        None
    };
    let local = world.get::<super::StockLocalDepth>(view_light_entity);
    let mixed = world.get_resource::<crate::MixedLocalShadowSeeds>();
    // The early pass owns all writes to an exact mixed slice. Entering a
    // write-capable pass consumes the receipt, including the stock fallback.
    let previous_mixed = local
        .filter(|_| mixed.is_some() && (!IS_LATE || occlusion_culling))
        .and_then(super::StockLocalDepth::take_mixed_write);
    let force_raster = !IS_LATE && local.is_some_and(|local| local.take_raster_request());
    let seed = local.filter(|_| !IS_LATE).and_then(|local| local.plan(world, view_light_entity, extracted_light_view, occlusion_culling));
    if seed.as_ref().is_some_and(|seed| seed.hit) { return; }
    if !IS_LATE && !force_raster && seed.is_none()
        && let Some(local) = local
        && let Some(owner) = mixed
        && let Some(phase) = shadow_render_phases.get(&extracted_light_view.retained_view_entity)
        && owner.render(world, view_light_entity, view_light, extracted_light_view, local, occlusion_culling, phase, previous_mixed, &mut ctx)
    {
        return;
    }
    let recorded = view_shadow_pass::<IS_LATE>(
        view_light_entity,
        view_light,
        extracted_light_view,
        occlusion_culling,
        world,
        &shadow_render_phases,
        diagnostics.as_deref(),
        None,
        None,
        seed.as_ref(),
        &mut ctx,
    );
    if !recorded && !IS_LATE && let Some(local) = local { local.withdraw(); }
    if recorded
        && !IS_LATE
        && let Some(target) = world.get::<SpotShadowTarget>(view_light_entity)
        && let Some(complete) = target.claim()
    {
        ctx.command_encoder().on_submitted_work_done(complete);
    }
}

/// Renders the shadow maps that are associated with a specific view.
///
/// At present, these consist of the directional light shadows.
pub fn per_view_shadow_pass<const IS_LATE: bool>(
    world: &World,
    view: ViewQuery<(
        &ViewLightEntities,
        Option<(
            Entity,
            &PlanarWaterCapture,
            &PlanarDepthRetention,
            &ViewShadowBindings,
            &ExtractedView,
            &bevy_render::camera::ExtractedCamera,
            Option<&RenderLayers>,
        )>,
    )>,
    view_light_query: Query<(
        &ShadowView,
        &ExtractedView,
        Has<OcclusionCulling>,
        Has<PreprocessBindGroups>,
        Has<SkipGpuPreprocess>,
        Has<NoIndirectDrawing>,
    )>,
    shadow_render_phases: Res<ViewBinnedRenderPhases<Shadow>>,
    preprocess_pipelines: Option<Res<PreprocessPipelines>>,
    build_indirect_params_bind_groups: Option<Res<BuildIndirectParametersBindGroups>>,
    pipeline_cache: Res<PipelineCache>,
    indirect_parameters_buffers: Option<Res<IndirectParametersBuffers>>,
    build_indirect_parameters_metadata: Option<Res<BuildIndirectParametersMetadata>>,
    mut ctx: RenderContext,
) {
    let camera = view.entity();
    let (view_lights, mirror) = view.into_inner();

    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let mut time_span = None;
    let per_shadow = diagnostics
        .filter(|_| cfg!(feature = "trace") || world.contains_resource::<RawGpuPassSpans>());

    let families = world.get_resource::<crate::opaque_snapshot::shared_directional::SharedDirectionalPasses>();
    // Each cascade writes a separate depth layer. Keep graph order for shared
    // receivers, but let the submission owner finish the encoders in parallel.
    let split = !cfg!(target_arch = "wasm32") && !IS_LATE
        && world.get_resource::<crate::render::mesh::StaticGpuSceneEnabled>()
            .is_some_and(|scene| scene.split_shadow_encoders);
    let mut previous = false;
    for view_light_entity in view_lights.lights.iter().copied() {
        let shared = families.and_then(|state| state.owners.get(&view_light_entity));
        if let Some(pass) = shared {
            if IS_LATE { continue; }
            if camera == pass.primary && pass.complete() {
                tracing::debug!(frame = world.resource::<FrameCount>().0, ?view_light_entity,
                    ?camera, "shared directional layer consumed");
                continue;
            }
        }
        let Ok((
            view_light,
            extracted_light_view,
            occlusion_culling,
            has_preprocess_bind_groups,
            has_skip_gpu_preprocess,
            has_no_indirect_drawing,
        )) = view_light_query.get(view_light_entity)
        else {
            continue;
        };

        // Make sure to build indirect parameters here, as the normal
        // `*_prepass_build_indirect_parameters` functions only run for root
        // views, and this shadow view isn't a root view.
        let indirect = if has_preprocess_bind_groups
            && !has_skip_gpu_preprocess
            && !has_no_indirect_drawing
        {
            preprocess_pipelines
                .as_deref()
                .zip(build_indirect_parameters_metadata.as_deref())
        } else {
            None
        };
        if IS_LATE && !occlusion_culling && indirect.is_none() {
            continue;
        }
        if split && previous && shared.is_none() && indirect.is_none() {
            ctx.split_command_encoder();
        }
        previous = true;
        if diagnostics.is_some() {
            time_span.get_or_insert_with(|| {
                diagnostics.time_span(ctx.command_encoder(), "per_view_shadow_pass")
            });
        }
        if let Some((preprocess_pipelines, build_indirect_parameters_metadata)) = indirect
        {
            run_build_indirect_parameters(
                &mut ctx,
                extracted_light_view.retained_view_entity,
                build_indirect_params_bind_groups.as_deref(),
                &pipeline_cache,
                indirect_parameters_buffers.as_deref(),
                build_indirect_parameters_metadata,
                if IS_LATE {
                    &preprocess_pipelines.late_phase
                } else {
                    &preprocess_pipelines.early_phase
                },
                if IS_LATE {
                    "late_view_shadow_indirect_parameters_building"
                } else {
                    "early_view_shadow_indirect_parameters_building"
                },
            );
        }

        // Draw the shadow map.
        let lattice = if !IS_LATE && extracted_light_view.retained_view_entity.subview_index == 2 {
            super::shadow_c2_probe::current(world, camera, view_light_entity)
        } else {
            None
        };
        // A shared phase always renders the complete primary map. If the
        // earlier camera skipped or failed its pass, the primary starts fresh.
        if shared.is_some() { view_light.depth_attachment.prepare_for_new_frame(); }
        let recorded = view_shadow_pass::<IS_LATE>(
            view_light_entity, view_light, extracted_light_view, occlusion_culling,
            world, &shadow_render_phases, per_shadow,
            mirror.filter(|_| shared.is_none()), lattice, None, &mut ctx,
        );
        if recorded && let Some(pass) = shared && camera == pass.mirror {
            pass.publish();
            let layer = world.get::<DirectionalShadowLayer>(view_light_entity).unwrap();
            let seeded = directional_shadow_source::queued_seed(world.get_resource::<StaticShadowPlans>(), view_light_entity, layer.frame).is_some();
            tracing::debug!(frame = layer.frame, seeded, ?camera, primary = ?pass.primary,
                ?view_light_entity, cascade = extracted_light_view.retained_view_entity.subview_index,
                layer = layer.layer, texture = ?layer.stock_texture, "shared directional layer recorded");
        }
    }

    if let Some(time_span) = time_span {
        time_span.end(ctx.command_encoder());
    }
}

/// Optional functional-proof timestamp pair for a single direct shadow view.
#[derive(Resource, Default)]
pub struct ShadowPassTimeProbe(pub Option<(Entity, QuerySet)>);

/// Validates a potentially occluded unbatchable draw in the current frame.
pub trait ShadowDepthSeedProof: Send + Sync {
    fn omitted_indices(&self, draws: &ShadowDepthSeedDraws<'_>, item: &Shadow) -> Option<u64>;
}

/// Receives a bounded slice of the actual ordinary stock shadow commands.
pub trait ShadowDepthSeedObserver: Send + Sync {
    fn observe(&self, world: &World, draws: &ShadowDepthSeedDraws<'_>, item: &Shadow) -> bool;
    fn finish(&self, next_ordinal: u64, complete: bool, items: u32, elapsed: core::time::Duration);
}

pub enum ShadowDepthSeedWork {
    Omit {
        proof: Arc<dyn ShadowDepthSeedProof>,
        revoke: bool,
    },
    Observe {
        from: u64,
        limit: core::time::Duration,
        max_items: u32,
        observer: Arc<dyn ShadowDepthSeedObserver>,
    },
}

/// One current direct C3 shadow plan. The original phase must issue the
/// required terrain prefix before candidate observation or omission.
#[derive(Resource)]
pub struct ShadowDepthSeedOmissions {
    pub view: crate::ShadowOverlayView,
    pub seed: Vec<u64>,
    pub work: ShadowDepthSeedWork,
    pub trace_each_frame: bool,
}

/// A common helper function to render a shadow map.
fn view_shadow_pass<const IS_LATE: bool>(
    view_light_entity: Entity,
    view_light: &ShadowView,
    extracted_light_view: &ExtractedView,
    occlusion_culling: bool,
    world: &World,
    shadow_render_phases: &ViewBinnedRenderPhases<Shadow>,
    diagnostics: Option<&DiagnosticsRecorder>,
    mirror: Option<super::mirror_depth::MirrorView<'_>>,
    lattice: Option<&super::shadow_c2_probe::Stamp>,
    local_seed: Option<&super::stock_local_depth::Plan<'_>>,
    ctx: &mut RenderContext,
) -> bool {
    if IS_LATE && !occlusion_culling {
        return false;
    }

    let Some(shadow_phase) = shadow_render_phases.get(&extracted_light_view.retained_view_entity)
    else {
        return false;
    };

    #[cfg(feature = "trace")]
    let _shadow_pass_span = info_span!("", "{}", view_light.pass_name).entered();

    use crate::opaque_snapshot::{PlanarShadowFootprints, planar_shadow_bounds::Footprint};
    let shared_pass = world.get_resource::<crate::opaque_snapshot::shared_directional::SharedDirectionalPasses>()
        .and_then(|passes| passes.owners.get(&view_light_entity));
    // A mirror-only donor footprint cannot restrict a map read by both receivers.
    let footprint = if shared_pass.is_some() {
        Footprint::Full
    } else {
        world.get_resource::<PlanarShadowFootprints>()
            .map_or(Footprint::Full, |regions| regions.get(view_light_entity))
    };

    let static_depth = (!IS_LATE)
        .then(|| {
            directional_shadow_source::queued_seed(
                world.get_resource::<StaticShadowPlans>(),
                view_light_entity,
                world.get_resource::<FrameCount>()?.0,
            )
        })
        .flatten();
    let local = (!IS_LATE).then(|| world.get::<super::StockLocalDepth>(view_light_entity)).flatten();
    let mut attachment = view_light.depth_attachment.get_attachment(StoreOp::Store);
    if local.is_some() && let Some(ops) = attachment.depth_ops.as_mut() { ops.load = LoadOp::Clear(0.0); }
    let depth_stencil_attachment = Some(attachment);
    let depth_load = depth_stencil_attachment
        .as_ref()
        .and_then(|d| d.depth_ops.map(|ops| ops.load));
    let clear = matches!(depth_load, Some(LoadOp::Clear(value)) if value == 0.0);
    let mirror = mirror.filter(|_| clear && !IS_LATE && !occlusion_culling && static_depth.is_none());
    let stock_observation = mirror.and_then(|view| {
        super::mirror_depth::observe_stock(
            world,
            view_light_entity,
            view,
            extracted_light_view.retained_view_entity.subview_index,
            shadow_phase,
        )
    });
    let retention = mirror.and_then(|view| {
        super::mirror_depth::candidate(world, view_light_entity, view, shadow_phase, footprint)
    });
    // Every path from here writes the attachment (restore, clear or raster).
    // Begin before restore and before ClearOnly can end the pass early.
    let history_write = world.get_resource::<DirectionalDepthHistory>().and_then(|history| {
        let layer = world.get::<DirectionalShadowLayer>(view_light_entity)?;
        let full = !IS_LATE && clear && !occlusion_culling && static_depth.is_none()
            && matches!(footprint, Footprint::Full)
            && matches!(extracted_light_view.retained_view_entity.subview_index, 2 | 3)
            && world.get_resource::<ShadowDepthSeedOmissions>()
                .is_none_or(|plan| plan.view.view != view_light_entity);
        let candidate = full.then(|| {
            let producer = ShadowOverlayView::current(world, view_light_entity)?;
            let sampling = world.get::<DirectionalDepthSampling>(view_light_entity)?.clone();
            let caster_frustum = *world.get::<Frustum>(view_light_entity)?;
            let light_layers = world.get::<RenderLayers>(view_light_entity)?.clone();
            let content_revision = world.get_resource::<DirectionalCasterContent>()
                .and_then(DirectionalCasterContent::revision)
                .filter(|_| world.get_resource::<PendingShadowQueues>()
                    .and_then(|queues| queues.get(&producer.retained))
                    .is_some_and(|queue| queue.current_frame.is_empty()));
            let shared_with = shared_pass.and_then(|pass| world.get::<MainEntity>(pass.mirror)).copied();
            (sampling.texel_size.is_finite() && sampling.texel_size > 0.0
                && sampling.dir_to_light.is_normalized())
                .then(|| DirectionalDepthWrite { producer, sampling, shared_with, content_revision, light_layers, caster_frustum,
                    spatial_caster_validation: false,
                    opaque_casters: None,
                    recorded_at: bevy_platform::time::Instant::now() })
        }).flatten();
        let check_content = candidate.as_ref().is_some_and(|write| write.content_revision.is_some());
        history.begin_write(layer.stock_texture, layer.layer, candidate)
            .map(|ticket| (ticket, check_content))
    });
    #[cfg(feature = "render-debug")]
    let geometry = world.get_resource::<bevy_render::render_phase::SubmittedGeometry>()
        .filter(|capture| capture.directional(extracted_light_view.retained_view_entity))
        .zip(world.get::<DirectionalShadowLayer>(view_light_entity));
    #[cfg(feature = "render-debug")]
    let receipt_for = |state| {
        use bevy_render::render_phase::{DirectionalGeometrySource, GeometryConsumer, GeometryPassReceipt, GeometryView};
        let (_, layer) = geometry?;
        let mut receipt = GeometryPassReceipt::new(GeometryView {
            consumer: GeometryConsumer::Directional,
            view: view_light_entity,
            retained: extracted_light_view.retained_view_entity,
            pass: if IS_LATE { "directional_late" } else { "directional_early" },
        }, state);
        receipt.directional = Some(DirectionalGeometrySource {
            atlas: layer.stock_texture,
            layer: layer.layer,
            clip_from_world: extracted_light_view.clip_from_world.unwrap_or_else(|| {
                extracted_light_view.clip_from_view * extracted_light_view.world_from_view.to_matrix().inverse()
            }).to_cols_array_2d(),
        });
        Some(receipt)
    };
    if let Some(candidate) = &retention
        && stock_observation.is_none()
        && !world.contains_resource::<ShadowLayerDrawProbe>()
        && !world
            .get_resource::<ShadowPassTimeProbe>()
            .is_some_and(|probe| {
                probe
                    .0
                    .as_ref()
                    .is_some_and(|(view, _)| *view == view_light_entity)
            })
        && let Some(source_frame) = candidate.restore(ctx)
    {
        #[cfg(feature = "render-debug")]
        if let Some((capture, _)) = geometry
            && let Some(receipt) = receipt_for(bevy_render::render_phase::GeometryPassState::Restored { source_frame })
        {
            capture.record_pass(receipt);
        }
        #[cfg(not(feature = "render-debug"))]
        let _ = source_frame;
        return false;
    }

    let observation = world
        .get_resource::<ShadowLayerDrawProbe>()
        .filter(|_| !IS_LATE)
        .and_then(|probe| {
            let current = probe.claim(world, view_light_entity)?;
            Some((current, probe.receipt()))
        });
    let observed_view = observation
        .as_ref()
        .map(|(view, _)| view)
        .or(stock_observation.as_ref().map(|(view, _)| view));
    let queued_forest = (!IS_LATE).then(|| {
        world.get_resource::<crate::QueuedDirectionalForest>()?.committed(view_light_entity, world.resource::<FrameCount>().0)
    }).flatten();
    let queued_regional = (!IS_LATE).then(|| {
        world.get_resource::<crate::QueuedDirectionalForest>()?.committed_regional(view_light_entity, world.resource::<FrameCount>().0)
    }).flatten();
    let exact = static_depth.map(|(seed, _)| &*seed.covered);
    let draw_forest = queued_forest.is_none()
        && queued_regional.is_none()
        && !IS_LATE
        && clear
        && !occlusion_culling
        && !matches!(footprint, Footprint::ClearOnly)
        && observed_view.is_none()
        && retention.is_none()
        && world
            .get_resource::<ShadowDepthSeedOmissions>()
            .is_none_or(|plan| plan.view.view != view_light_entity);
    let forest = (!IS_LATE)
        .then(|| {
            world.get_resource::<ForestDirectionalCuts>()?.prepare(
                world,
                view_light_entity,
                extracted_light_view.retained_view_entity,
                shadow_phase,
                draw_forest,
                exact,
            )
        })
        .flatten();
    // Inspect phase membership only for the requested, actually selected physical pass.
    let fragment_sample = world
        .get_resource::<super::ShadowFragmentProbe>()
        .and_then(|probe| {
            if IS_LATE
                || probe.cascade != extracted_light_view.retained_view_entity.subview_index
                || extracted_light_view
                    .retained_view_entity
                    .auxiliary_entity
                    .map(|e| e.id())
                    != Some(probe.eye)
                || world.resource::<FrameCount>().0 != probe.frame
            {
                return None;
            }
            let view = crate::ShadowOverlayView::current(world, view_light_entity)?;
            if !probe.matches(&view) {
                return None;
            }
            let raster = match footprint {
                Footprint::Full => [0, 0, view.size[0], view.size[1]],
                Footprint::Scissor(rect) => rect.to_array(),
                Footprint::ClearOnly => [0; 4],
            };
            let overlap = world.contains_resource::<RawGpuPassSpans>()
                || observed_view.is_some()
                || retention.is_some()
                || world.contains_resource::<ShadowPassTimeProbe>()
                || world
                    .get_resource::<ShadowDepthSeedOmissions>()
                    .is_some_and(|plan| plan.view.view == view_light_entity);
            let invalid = if overlap {
                Some("overlapping_observer")
            } else if !clear || occlusion_culling || raster[2] == 0 || raster[3] == 0 {
                Some("unsupported_shadow_raster")
            } else {
                None
            };
            let mut classes = invalid
                .is_none()
                .then(|| super::shadow_fragments::classes(world, shadow_phase))
                .flatten();
            if let (Some(regional), Some(classes)) = (queued_regional, classes.as_mut()) {
                regional.certify_fragment_class(classes);
            }
            let query = (probe.begin)(
                world,
                &view,
                raster,
                forest.as_ref().map(|cut| cut.sampled_cut_key()),
                static_depth.is_some(),
                invalid.or_else(|| classes.is_none().then_some("unverified_phase_membership")),
            )?;
            Some((
                view,
                bevy_render::render_phase::FragmentSegments::new(query, classes?),
                probe.finish,
            ))
        });
    let mut render_pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some(&view_light.pass_name),
        color_attachments: &[],
        depth_stencil_attachment,
        timestamp_writes: world.get_resource::<ShadowPassTimeProbe>()
            .and_then(|probe| probe.0.as_ref())
            .filter(|(entity,_)| !IS_LATE && *entity == view_light_entity)
            .map(|(_, query_set)| RenderPassTimestampWrites {
                query_set, beginning_of_pass_write_index: Some(0), end_of_pass_write_index: Some(1),
            }),
        occlusion_query_set: None,
        multiview_mask: None,
    });

    // Pipeline statistics cannot nest. Only the sampled pass uses this query set.
    let pass_span = diagnostics.filter(|_| fragment_sample.is_none()).map(|recorder| {
        let name = match footprint {
            Footprint::Full if static_depth.is_some() => format!("{}_cached", view_light.pass_name),
            Footprint::Scissor(_) if static_depth.is_some() => format!("{}_mirror_scissor_cached", view_light.pass_name),
            Footprint::Full => view_light.pass_name.clone(),
            Footprint::ClearOnly => format!("{}_mirror_clear", view_light.pass_name),
            Footprint::Scissor(_) => format!("{}_mirror_scissor", view_light.pass_name),
        };
        recorder.pass_span(&mut render_pass, name)
    });
    match footprint {
        Footprint::Full => {}
        Footprint::ClearOnly if observed_view.is_some() => {}
        Footprint::ClearOnly => {
            #[cfg(feature = "render-debug")]
            if let Some((capture, _)) = geometry
                && let Some(receipt) = receipt_for(bevy_render::render_phase::GeometryPassState::ClearOnly)
            {
                capture.record_pass(receipt);
            }
            if let Some(span) = pass_span { span.end(&mut render_pass); }
            return false;
        }
        Footprint::Scissor(rect) => render_pass.set_scissor_rect(rect.x, rect.y, rect.z, rect.w),
    }
    if let Some((seed, _)) = static_depth {
        seed.record(&mut render_pass);
    }
    let census = !IS_LATE
        && world
            .get_resource::<ShadowPassTimeProbe>()
            .and_then(|probe| probe.0.as_ref())
            .is_some_and(|(view, _)| *view == view_light_entity);
    let local_census = local.and_then(|_| world.get_resource::<crate::LocalShadowGroupDrawProbe>())
        .filter(|probe| probe.observes_stock());
    let observe_items = observed_view.is_some() || retention.is_some() || local_seed.is_some() || local_census.is_some();
    let measure_static_residual = static_depth.is_some()
        && world.contains_resource::<RawGpuPassSpans>()
        && tracing::enabled!(tracing::Level::DEBUG);
    let lattice = lattice.filter(|_| clear && !occlusion_culling);
    let measure_forest = (forest.is_some() || queued_forest.is_some() || queued_regional.is_some())
        && tracing::enabled!(tracing::Level::DEBUG);
    let measure_directional = !IS_LATE
        && world.contains_resource::<RawGpuPassSpans>()
        && matches!(world.get::<LightEntity>(view_light_entity), Some(LightEntity::Directional { .. }))
        && tracing::enabled!(tracing::Level::DEBUG);
    let measure_commands = census || observe_items || measure_static_residual
        || lattice.is_some() || measure_forest || measure_directional;
    if measure_commands {
        render_pass.start_draw_census();
    }
    #[cfg(feature = "render-debug")]
    {
        use bevy_render::render_phase::GeometryPassState;
        let state = match (static_depth, footprint) {
            (Some((seed, generation)), _) => GeometryPassState::RasterWithDepthSeed {
                generation: generation.revision.get(),
                covered_groups: seed.covered.len(),
            },
            (_, Footprint::ClearOnly) => GeometryPassState::ClearOnly,
            _ => GeometryPassState::Raster,
        };
        if let Some(receipt) = receipt_for(state) {
            render_pass.observe_geometry(receipt);
        }
    }
    let check_history = history_write.as_ref().is_some_and(|(_, check)| *check);
    let opaque_policy = (!IS_LATE && !observe_items && static_depth.is_none())
        .then(|| world.get_resource::<StaticMeshShadowLods>())
        .flatten()
        .filter(|lods| lods.has_opaque_policy(view_light_entity))
        .filter(|_| check_history || tracing::enabled!(target: "bevy_pbr::directional_opaque", tracing::Level::DEBUG));
    if (check_history || opaque_policy.is_some()) && !observe_items {
        render_pass.check_phase_draws();
    }
    if opaque_policy.is_some() {
        render_pass.collect_mesh_draw_receipts();
    }
    // An optional static depth seed has already been issued. It is a known
    // fullscreen depth restore, excluded from both mask commands and intervals.
    let fragment_receipt = fragment_sample.map(|(view, segments, finish)| {
        render_pass.start_fragment_segments(segments);
        (view, finish)
    });
    // Compact commands can replace the pending stock pipeline with a compatible
    // variant. Bind only the pipeline used by the next draw.
    let defer_pipeline = !IS_LATE
        && !occlusion_culling
        && ((world.contains_resource::<crate::CompactShadowGeometry>()
            && world.get::<NoIndirectDrawing>(view_light_entity).is_some()
            && matches!(
                world.get::<LightEntity>(view_light_entity),
                Some(LightEntity::Directional { .. })
            ))
            || world
                .get_resource::<PairedShadowCards>()
                .is_some_and(|cards| cards.defers_pipeline(view_light_entity)));
    if defer_pipeline {
        render_pass.start_pipeline_deferral();
    }
    let mut observed_items = observe_items.then(Default::default);
    if let Some(plan) = queued_forest { plan.begin_pass(); }
    let result = match observed_items.as_mut() {
        Some(_) if matches!(footprint, Footprint::ClearOnly) => Ok(()),
        Some(items) => {
            shadow_phase.render_observed(&mut render_pass, world, view_light_entity, items)
        }
        None if let Some(forest) = &forest => {
            forest.render(&mut render_pass, world, shadow_phase)
        }
        None => {
            let plan = world
                .get_resource::<ShadowDepthSeedOmissions>()
                .filter(|plan| {
                    !IS_LATE
                        && static_depth.is_none()
                        && clear
                        && !occlusion_culling
                        && matches!(footprint, Footprint::Full)
                        && plan.view.view == view_light_entity
                        && !plan.seed.is_empty()
                });
            if let Some(plan) = plan
                && let Some(current) = ShadowDepthSeedDraws::new(world, &plan.view)
            {
                let start = std::time::Instant::now();
                let mut revoked = 0_u64;
                let mut next = 0;
                let mut items = 0;
                let mut elapsed = core::time::Duration::ZERO;
                let mut stopped = false;
                shadow_phase
                    .render_with_depth_seed(
                        &mut render_pass,
                        world,
                        view_light_entity,
                        &plan.seed,
                        |ordinal, item| match &plan.work {
                            ShadowDepthSeedWork::Omit { proof, revoke } => {
                                let indices = proof.omitted_indices(&current, item)?;
                                if *revoke {
                                    revoked += 1;
                                    None
                                } else {
                                    Some(indices)
                                }
                            }
                            ShadowDepthSeedWork::Observe {
                                from,
                                limit,
                                max_items,
                                observer,
                            } => {
                                if ordinal >= *from && !stopped {
                                    stopped = items >= *max_items || elapsed >= *limit;
                                    if !stopped {
                                        let item_start = std::time::Instant::now();
                                        stopped = !observer.observe(world, &current, item);
                                        elapsed += item_start.elapsed();
                                        items += 1;
                                        next = ordinal + 1;
                                    }
                                }
                                None
                            }
                        },
                    )
                    .map(|((draws, indices), prefix_verified)| {
                        let encode_us = start.elapsed().as_micros() as u64;
                        match &plan.work {
                            ShadowDepthSeedWork::Observe { from, observer, .. }
                                if prefix_verified =>
                            {
                                observer.finish(next.max(*from), !stopped, items, elapsed);
                            }
                            ShadowDepthSeedWork::Omit { revoke: true, .. } => {
                                tracing::info!(
                                    frame = plan.view.frame,
                                    draws = revoked,
                                    encode_us,
                                    "stock C3 terrain omission revoked"
                                );
                            }
                            ShadowDepthSeedWork::Omit { .. }
                                if census
                                    || plan.trace_each_frame
                                    || plan.view.frame.is_multiple_of(60) =>
                            {
                                tracing::info!(
                                    frame = plan.view.frame,
                                    draws,
                                    indices,
                                    encode_us,
                                    "stock C3 terrain omissions"
                                );
                            }
                            _ => {}
                        }
                    })
            } else {
                if IS_LATE
                    && let Some(commands) = world.get_resource::<LocalShadowGroupCommands>()
                    && matches!(world.get::<LightEntity>(view_light_entity),
                        Some(LightEntity::Point { .. } | LightEntity::Spot { .. }))
                {
                    // GPU late occlusion has new indirect arguments. A CPU-visible static
                    // group already wrote the full range during the early pass.
                    shadow_phase.render_filtered(&mut render_pass, world, view_light_entity, |item, kind| {
                        core::ops::ControlFlow::Continue(commands.renders_late(kind, item.draw_function()))
                    }).map(|_| ())
                } else if !IS_LATE
                    && clear
                    && !occlusion_culling
                    && matches!(footprint, Footprint::Full)
                    && static_depth.is_none()
                    && lattice.is_none()
                    && !census
                    && !check_history
                    && opaque_policy.is_none()
                    && fragment_receipt.is_none()
                    && world.get_resource::<PairedShadowCards>()
                        .is_none_or(|cards| !cards.observes(view_light_entity))
                    && plan.is_none()
                    && let Some(result) = super::shadow_tile_overlay::render_directional_stock_runs(
                        world,
                        view_light_entity,
                        shadow_phase,
                        &mut render_pass,
                    )
                {
                    result
                } else {
                    shadow_phase.render(&mut render_pass, world, view_light_entity)
                }
            }
        }
    };
    if let Some(regional) = queued_regional {
        regional.record(&mut render_pass);
    }
    if defer_pipeline {
        render_pass.end_pipeline_deferral();
    }
    let fragment_receipt = fragment_receipt.and_then(|(view, finish)| {
        render_pass
            .finish_fragment_segments()
            .map(|counts| (view, finish, counts))
    });
    #[cfg(feature = "render-debug")]
    if let Some((capture, _)) = geometry {
        capture.finish_pass(&mut render_pass);
    }
    let counts = measure_commands
        .then(|| render_pass.end_draw_census())
        .flatten();
    if measure_directional && let Some(counts) = &counts {
        tracing::debug!(frame = world.resource::<FrameCount>().0, view = ?view_light_entity,
            cascade = extracted_light_view.retained_view_entity.subview_index,
            physical_draws = counts.draws, direct_draws = counts.direct_draws,
            raw_pass_accesses = counts.raw_accesses,
            direct_index_references = counts.direct_index_references,
            direct_vertex_references = counts.direct_vertex_references,
            seeded = static_depth.is_some(), complete = result.is_ok(),
            "directional shadow pass census");
    }
    if result.is_ok() && let (Some(forest), Some(counts)) = (&forest, &counts) {
        let atlas_seed_draws = u64::from(static_depth.is_some());
        tracing::debug!(frame = world.resource::<FrameCount>().0, ?view_light_entity,
            retained = ?extracted_light_view.retained_view_entity,
            physical_draws = counts.draws + atlas_seed_draws,
            residual_physical_draws = counts.draws, residual_direct_draws = counts.direct_draws,
            atlas_seed_draws,
            stock_equivalent_residual_draws = counts.draws.saturating_add(forest.draw_delta() as u64),
            "directional forest pass commands");
    }
    if result.is_ok() && let (Some(stamp), Some(counts)) = (lattice, counts.as_ref()) {
        super::shadow_c2_probe::record(world, stamp, footprint, static_depth, counts);
    }
    if census && let Some(counts) = counts.as_ref() {
        let cascade = extracted_light_view.retained_view_entity.subview_index;
        tracing::info!("c{cascade}_still_physical view={view_light_entity:?} draws={} private=0 raw={} completed={} pipeline_sets={} direct={} order={:016x}",
            counts.draws, counts.raw_accesses, result.is_ok(), counts.pipeline_sets, counts.direct_draws, counts.direct_order);
    }
    if let Some((seed, generation)) = static_depth {
        let cascade = seed.view.retained.subview_index;
        tracing::debug!(frame = seed.view.frame, view = ?view_light_entity, layer = seed.view.layer,
            ?generation, tiles = seed.tiles.get(), coverage_groups = seed.covered.len(),
            residual_draws = ?counts.as_ref().map(|counts| counts.draws), complete = result.is_ok(),
            "recorded static depth and directional C{cascade} residual");
    }
    if let Err(err) = &result {
        error!("Error encountered while rendering the shadow phase {err:?}");
    }
    if result.is_ok() && clear && !IS_LATE && !occlusion_culling
        && extracted_light_view.retained_view_entity.subview_index == 3
        && matches!(footprint, Footprint::Full)
        && let Some(packet) = world.get_resource::<crate::ForestShadowPacket>()
    {
        packet.finish_full_pass(view_light_entity, world.resource::<FrameCount>().0);
    }
    pass_span.into_iter().for_each(|span| span.end(&mut render_pass));
    let phase_draws_complete = render_pass.phase_draws_complete();
    let opaque_receipts = render_pass.take_mesh_draw_receipts();
    drop(render_pass);
    let opaque_casters = if let (Some(lods), Some(receipts)) = (opaque_policy, opaque_receipts)
        && result.is_ok() && phase_draws_complete
    {
        if tracing::enabled!(target: "bevy_pbr::directional_opaque", tracing::Level::DEBUG) {
            tracing::debug!(target: "bevy_pbr::directional_opaque",
                frame = world.resource::<FrameCount>().0, view = ?view_light_entity,
                cascade = extracted_light_view.retained_view_entity.subview_index,
                groups = receipts.len(),
                alternate_groups = receipts.iter().filter(|draw| draw.source != draw.emitted).count(),
                index_references = receipts.iter().map(|draw| draw.index_references).sum::<u64>(),
                "directional opaque geometry issued");
        }
        if check_history && !receipts.is_empty() {
            Some(Arc::new(receipts.into_iter().filter_map(|draw| {
                let family = lods.opaque_family(draw.source)?;
                family.iter().any(|tier| tier.mesh == Some(draw.emitted))
                    .then(|| (draw.entity, Arc::clone(family)))
            }).collect()))
        } else {
            None
        }
    } else {
        None
    };
    if let Some(history) = world.get_resource::<DirectionalDepthHistory>()
        && let Some(layer) = world.get::<DirectionalShadowLayer>(view_light_entity)
        && matches!(extracted_light_view.retained_view_entity.subview_index, 2 | 3)
    {
        let encoded = history_write.as_ref().is_some_and(|(_, check)| {
            result.is_ok() && (!check || phase_draws_complete)
        });
        if encoded && let Some((ticket, _)) = history_write.as_ref() {
            // Independent meshes and regional replacements need their own world
            // bounds before changes can be tested against stock caster support.
            let bounded_casters = forest.is_none() && queued_regional.is_none()
                && queued_forest.is_none_or(|plan| plan.covered.is_empty())
                && world.get_resource::<crate::ForestShadowPacket>().is_none_or(|packet| {
                    !packet.replaces_stock(view_light_entity, layer.frame)
                })
                && world.get_resource::<crate::StaticMeshShadowLods>().is_none_or(|lods| {
                    !lods.has_alternates(view_light_entity, layer.frame)
                });
            history.encoded(layer.stock_texture, layer.layer, ticket, bounded_casters, opaque_casters);
        }
        tracing::debug!(target: "bevy_pbr::directional_cadence", frame = layer.frame,
            view = ?view_light_entity, cascade = extracted_light_view.retained_view_entity.subview_index,
            encoded, began = history_write.is_some(), checked = history_write.as_ref().is_some_and(|(_, check)| *check),
            draws_complete = phase_draws_complete, "directional depth write");
    }
    if result.is_ok() && let Some((complete, check_content)) = history_write
        && (!check_content || phase_draws_complete)
    {
        ctx.command_encoder().on_submitted_work_done(move || {
            complete.store(true, core::sync::atomic::Ordering::Release);
        });
    }
    if let (Some(probe), Some(items), Some(commands)) = (local_census, &observed_items, &counts)
        && result.is_ok() && clear && super::stock_local_depth::recorded_all(items, commands)
    {
        probe.stock(world.resource::<FrameCount>().0, view_light_entity, items.issued_success, commands.draws);
    }
    if let Some(local) = local {
        let complete = local_seed.filter(|_| result.is_ok() && clear && matches!(footprint, Footprint::Full))
            .and_then(|seed| seed.completion(observed_items.as_ref()?, counts.as_ref()?));
        local.raster(world.resource::<FrameCount>().0, local_seed.filter(|_| complete.is_some()).map(|seed| seed.members()), None);
        if let Some(complete) = complete { ctx.command_encoder().on_submitted_work_done(complete); }
    }
    if let Some((view, finish, counts)) = fragment_receipt {
        finish(world, &view, counts, result.is_ok(), ctx);
    }
    if result.is_ok() && let Some(forest) = &forest {
        ctx.command_encoder().on_submitted_work_done(forest.completion());
    }
    if result.is_ok() && let Some(done) = queued_forest.and_then(|forest| forest.completion(view_light_entity, counts.as_ref())) {
        ctx.command_encoder().on_submitted_work_done(done);
    }
    if result.is_ok() && let Some(regional) = queued_regional {
        ctx.command_encoder().on_submitted_work_done(regional.completion(view_light_entity));
    }
    if let (Some(candidate), Some(items), Some(commands)) = (retention, &observed_items, &counts) {
        candidate.capture(ctx, result.is_ok(), items, commands);
    }
    if let (Some(producer), Some(depth_load), Some(items), Some(commands)) =
        (observed_view, depth_load, observed_items, counts)
    {
        let raster_rect = match footprint {
            Footprint::Full => Some([0, 0, producer.size[0], producer.size[1]]),
            Footprint::ClearOnly => None,
            Footprint::Scissor(rect) => Some(rect.to_array()),
        };
        let receipt = ShadowLayerDrawReceipt {
            producer: producer.clone(),
            depth_load,
            raster_rect,
            phase_ok: result.is_ok(),
            items,
            commands,
        };
        let stock_revision = stock_observation.map(|(_, revision)| revision);
        let ticket = observation.map(|(_, ticket)| ticket);
        ctx.command_encoder().on_submitted_work_done(move || {
            if let Some(revision) = stock_revision
                && let Some(camera) = receipt.producer.retained.auxiliary_entity
            {
                tracing::info!(
                    frame = receipt.producer.frame,
                    shadow_view = receipt.producer.view.to_bits(),
                    camera = (*camera).to_bits(),
                    cascade = receipt.producer.retained.subview_index,
                    revision,
                    ?receipt,
                    "mirror_stock_shadow_receipt"
                );
            }
            if let Some(ticket) = ticket {
                let _ = ticket.set(receipt);
            }
        });
    }
    result.is_ok() && !matches!(footprint, Footprint::ClearOnly)
}

/// Creates the [`ClusterableObjectType`] data for a point or spot light.
fn point_or_spot_light_to_clusterable(point_light: &ExtractedPointLight) -> ClusterableObjectType {
    match point_light.spot_light_angles {
        Some((_, outer_angle)) => ClusterableObjectType::SpotLight {
            outer_angle,
            shadow_maps_enabled: point_light.shadow_maps_enabled,
            volumetric: point_light.volumetric,
        },
        None => ClusterableObjectType::PointLight {
            shadow_maps_enabled: point_light.shadow_maps_enabled,
            volumetric: point_light.volumetric,
        },
    }
}

/// Returns the [`RenderShadowMapVisibleEntities`] table corresponding to the
/// given [`LightEntity`].
fn get_shadow_map_visible_entities<'w, 's: 'w>(
    shadow_map_visible_entities_query: &'w Query<'w, 's, &'_ RenderShadowMapVisibleEntities>,
    light_entity: &'_ LightEntity,
    extracted_view_light: &'_ ExtractedView,
) -> &'w RenderVisibleEntities {
    match light_entity {
        LightEntity::Directional { light_entity, .. } => {
            let retained_view_entity = extracted_view_light.retained_view_entity;
            &shadow_map_visible_entities_query
                .get(*light_entity)
                .expect("Failed to get directional light visible entities")
                .subviews
                .get(&retained_view_entity)
                .expect("Failed to get directional light visible entities for cascade")
                .1
        }
        LightEntity::Point {
            light_entity,
            face_index,
        } => {
            // We replace the auxiliary entity with `None`
            // because all cubemap views for a single point light
            // currently share the same set of visible entities.
            let retained_view_entity = RetainedViewEntity {
                main_entity: extracted_view_light.retained_view_entity.main_entity,
                auxiliary_entity: None,
                subview_index: *face_index as u32,
            };
            &shadow_map_visible_entities_query
                .get(*light_entity)
                .expect("Failed to get point light visible entities")
                .subviews
                .get(&retained_view_entity)
                .expect("Failed to get point light visible entity for face")
                .1
        }
        LightEntity::Spot { light_entity } => {
            // We replace the auxiliary entity with `None`
            // because all shadow maps for a single spot light
            // currently share the same set of visible entities.
            let retained_view_entity = RetainedViewEntity {
                main_entity: extracted_view_light.retained_view_entity.main_entity,
                auxiliary_entity: None,
                subview_index: 0,
            };
            &shadow_map_visible_entities_query
                .get(*light_entity)
                .expect("Failed to get spot light visible entities")
                .subviews
                .get(&retained_view_entity)
                .expect("Failed to get spot light visible entity for view")
                .1
        }
    }
}

/// An extraction system that determines the origin for LOD computation for
/// point and spot light shadow maps and updates the [`RenderShadowLodOrigin`]
/// with the result.
///
/// See [`ShadowLodOrigin`] for more details on the algorithm that this system
/// uses.
pub fn extract_shadow_lod_origin(
    global_transform_query: Extract<Query<&GlobalTransform>>,
    mut camera_query: Extract<Query<(Entity, &RenderTarget), With<Camera>>>,
    mut shadow_lod_origin_query: Extract<Query<Entity, With<ShadowLodOrigin>>>,
    mut lights_query: Extract<Query<Entity, Or<(With<PointLight>, With<SpotLight>)>>>,
    mut render_shadow_lod_origin: ResMut<RenderShadowLodOrigin>,
) {
    match bevy_light::get_shadow_lod_origin(
        camera_query.transmute_lens_filtered(),
        shadow_lod_origin_query.transmute_lens_filtered(),
        lights_query.transmute_lens_filtered(),
    )
    .and_then(|shadow_lod_origin_entity| global_transform_query.get(shadow_lod_origin_entity).ok())
    {
        Some(global_transform) => {
            render_shadow_lod_origin.0 = global_transform.translation();
        }
        None => render_shadow_lod_origin.0 = Default::default(),
    }
}

#[cfg(test)]
mod stock_shadow_tests {
    use super::*;

    #[test]
    fn directional_external_bin_survives_crop_but_withdraws_when_invalidated() {
        let mut world = World::new();
        let render = world.spawn_empty().id();
        let main = MainEntity::from(world.spawn_empty().id());
        let view = RetainedViewEntity::new(main, None, 3);
        let batch = ShadowBatchSetKey {
            pipeline: CachedRenderPipelineId::INVALID,
            draw_function: DrawFunctionId(1),
            material_bind_group_index: Some(2),
            slabs: default(),
        };
        let bin = ShadowBinKey {
            asset_id: bevy_asset::AssetId::<bevy_mesh::Mesh>::default().untyped(),
        };
        let mut phases = ViewBinnedRenderPhases::<Shadow>::default();
        phases.prepare_for_new_frame(view, GpuPreprocessingMode::None);
        let phase = phases.get_mut(&view).unwrap();
        phase.add(batch.clone(), bin, (render, main), default(), BinnedRenderPhaseType::ExternalMesh);
        assert!(phase.hide_external(main));
        assert!(phase.external_item(main).is_none());
        assert!(!phase.reveal_external(main, render, |key| key.draw_function == DrawFunctionId(2)));
        assert!(phase.reveal_external(main, render, |key| key == &batch));
        assert!(phase.external_item(main).is_some());
        assert!(phase.hide_external(main));
        phase.remove(main);
        assert!(!phase.reveal_external(main, render, |_| true));
    }

    #[test]
    fn directional_stock_bin_reuses_descriptor_with_current_input_row() {
        let mut world = World::new();
        let render = world.spawn_empty().id();
        let main = MainEntity::from(world.spawn_empty().id());
        let view = RetainedViewEntity::new(main, None, 3);
        let batch = ShadowBatchSetKey {
            pipeline: CachedRenderPipelineId::INVALID,
            draw_function: DrawFunctionId(1),
            material_bind_group_index: None,
            slabs: default(),
        };
        let bin = ShadowBinKey {
            asset_id: bevy_asset::AssetId::<bevy_mesh::Mesh>::default().untyped(),
        };
        let mut phases = ViewBinnedRenderPhases::<Shadow>::default();
        phases.prepare_for_new_frame(view, GpuPreprocessingMode::PreprocessingOnly);
        let phase = phases.get_mut(&view).unwrap();
        phase.add(
            batch.clone(),
            bin.clone(),
            (render, main),
            InputUniformIndex(2),
            BinnedRenderPhaseType::BatchableMesh,
        );
        assert!(phase.hide_mesh(main));
        assert!(phase.batchable_meshes.is_empty());
        assert!(phase.queued_batch(main).is_none());
        assert!(!phase.reveal_mesh(main, render, |_| None));
        assert!(phase.reveal_mesh(main, render, |key| {
            assert!(key.batch_set_key == batch);
            assert!(key.bin_key == bin);
            Some(InputUniformIndex(7))
        }));
        assert_eq!(
            phase.batchable_meshes[&(batch, bin)].entities()[&main],
            InputUniformIndex(7),
        );
        assert!(phase.hide_mesh(main));
        phase.clear_hidden_meshes();
        assert!(!phase.reveal_mesh(main, render, |_| Some(InputUniformIndex(7))));
    }

    #[test]
    fn reciprocal_directional_cascades_map_one_union_into_independent_current_lists() {
        let mut world = World::new();
        let light = world.spawn_empty().id().into();
        let mut eyes = [world.spawn_empty().id(), world.spawn_empty().id()];
        eyes.sort_unstable();
        let mut casters = core::array::from_fn::<_, 3, _>(|_| world.spawn_empty().id());
        casters.sort_unstable();
        let [a, b, c] = casters;
        let old_render = world.spawn_empty().id();
        let new_render = world.spawn_empty().id();
        let other_render = world.spawn_empty().id();
        world.entity_mut(c).insert(RenderEntity::from(other_render));
        let mut cascades = Cascades::default();
        let mut visible = CascadesVisibleEntities::default();
        for i in 0..eyes.len() {
            cascades.cascades.insert(
                eyes[i],
                vec![
                    Cascade {
                        shared_with: Some(eyes[1 - i]),
                        ..default()
                    };
                    4
                ],
            );
            let ids = if i == 0 { vec![a, b] } else { vec![b, c] };
            visible
                .entities
                .insert(eyes[i], vec![VisibleMeshEntities { entities: ids }; 4]);
        }
        let mut output = RenderExtractedShadowMapVisibleEntities::default();
        for index in [2, 3] {
            let views = eyes.map(|eye| RetainedViewEntity::new(light, Some(eye.into()), index));
            for render in [old_render, new_render] {
                world.entity_mut(a).insert(RenderEntity::from(render));
                let mut mapped = Vec::new();
                for i in [1, 0] {
                    extract_directional_caster_list(
                        &mut output,
                        views[i],
                        visible.entities[&eyes[i]].get(index as usize),
                        &visible,
                        &cascades,
                        |id| {
                            mapped.push(id);
                            world
                                .get::<RenderEntity>(id)
                                .map_or(Entity::PLACEHOLDER, |id| **id)
                        },
                    );
                }
                assert_eq!(mapped, casters);
                let expected = [
                    (render, a.into()),
                    (Entity::PLACEHOLDER, b.into()),
                    (other_render, c.into()),
                ];
                for view in views {
                    assert_eq!(
                        directional_mesh_pairs(output.subviews.get_mut(&view).unwrap()),
                        &expected
                    );
                }
                // A later per-eye receiver filter can still mutate its logical list.
                directional_mesh_pairs(output.subviews.get_mut(&views[0]).unwrap()).pop();
                assert_eq!(
                    directional_mesh_pairs(output.subviews.get_mut(&views[1]).unwrap()),
                    &expected
                );
            }
        }
    }

    #[test]
    fn directional_cascade_copy_requires_both_current_reciprocal_lists() {
        let mut world = World::new();
        let light = world.spawn_empty().id().into();
        let mut eyes = [world.spawn_empty().id(), world.spawn_empty().id()];
        eyes.sort_unstable();
        let caster = world.spawn_empty().id();
        let views = eyes.map(|eye| RetainedViewEntity::new(light, Some(eye.into()), 0));
        let mut cascades = Cascades::default();
        let mut visible = CascadesVisibleEntities::default();
        for i in 0..eyes.len() {
            cascades.cascades.insert(
                eyes[i],
                vec![Cascade {
                    shared_with: Some(eyes[1 - i]),
                    ..default()
                }],
            );
            visible
                .entities
                .insert(eyes[i], vec![VisibleMeshEntities::default()]);
        }
        let mut output = RenderExtractedShadowMapVisibleEntities::default();
        let mut extract = |visible: &CascadesVisibleEntities, cascades: &Cascades| {
            for (i, eye) in eyes.iter().enumerate() {
                if let Some(lists) = visible.entities.get(eye) {
                    extract_directional_caster_list(
                        &mut output,
                        views[i],
                        lists.first(),
                        visible,
                        cascades,
                        |id| id,
                    );
                }
            }
            // The same retained-key rule used after extracting the current views.
            output.subviews.retain(|view, _| {
                view.auxiliary_entity
                    .is_some_and(|eye| visible.entities.contains_key(&eye.id()))
            });
            views.map(|view| {
                output
                    .subviews
                    .get_mut(&view)
                    .map(|view| directional_mesh_pairs(view).len())
            })
        };
        visible.entities.get_mut(&eyes[1]).unwrap()[0]
            .entities
            .push(caster);
        assert_eq!(extract(&visible, &cascades), [Some(1), Some(1)]);
        visible.entities.get_mut(&eyes[1]).unwrap()[0]
            .entities
            .clear();
        assert_eq!(extract(&visible, &cascades), [Some(0), Some(0)]);
        visible.entities.get_mut(&eyes[0]).unwrap()[0]
            .entities
            .push(caster);
        visible.entities.get_mut(&eyes[1]).unwrap().clear();
        assert_eq!(extract(&visible, &cascades), [Some(1), Some(0)]);
        visible
            .entities
            .get_mut(&eyes[1])
            .unwrap()
            .push(VisibleMeshEntities::default());
        cascades.cascades.get_mut(&eyes[0]).unwrap()[0].shared_with = None;
        assert_eq!(extract(&visible, &cascades), [Some(1), Some(1)]);
        visible.entities.remove(&eyes[0]);
        assert_eq!(extract(&visible, &cascades), [None, Some(0)]);
    }

    #[test]
    fn off_frustum_warmups_are_specialization_only() {
        let mut world = World::new();
        let visible_pair = (Entity::PLACEHOLDER, world.spawn_empty().id().into());
        let warm_pair = (Entity::PLACEHOLDER, world.spawn_empty().id().into());
        let mut visibility = RenderVisibleEntitiesClass::default();
        visibility.update_cpu_culled_entities(&[visible_pair]);
        let mesh = AssetId::<Mesh>::default();
        let material = AssetId::<StandardMaterial>::default().untyped();
        let assets = ShadowWarmupAssets {
            mesh,
            material,
            lightmapped: false,
        };
        let requested = [visible_pair, warm_pair]
            .map(|(render, main)| ShadowWarmupRequest { render, main, assets });
        let mut warm_only = off_frustum_warmups(&requested, &visibility);
        assert_eq!(
            warm_only.next().map(|request| (request.render, request.main)),
            Some(warm_pair)
        );
        assert!(warm_only.next().is_none());
        assert!(!visibility.entity_pair_is_visible(warm_pair.0, warm_pair.1));
    }

    #[test]
    fn hidden_directional_warmup_extracts_current_assets() {
        let mut main = bevy_render::MainWorld::default();
        let light = main.spawn_empty().id();
        let camera = main.spawn_empty().id();
        let mesh = Handle::<Mesh>::default();
        let material = Handle::<StandardMaterial>::default();
        let entity = main
            .spawn((
                Mesh3d(mesh.clone()),
                MeshMaterial3d(material.clone()),
                ViewVisibility::default(),
                DirectionalShadowWarmup(
                    bevy_light::directional_shadow_candidates::DirectionalShadowView {
                        camera,
                        light,
                    },
                ),
                NoFrustumCulling,
            ))
            .id();
        assert!(!main.get::<ViewVisibility>(entity).unwrap().get());

        let mut render = World::new();
        render.insert_resource(main);
        render.init_resource::<DirectionalShadowPipelineWarmups>();
        let mut schedule = Schedule::default();
        schedule.add_systems(
            (
                clear_directional_shadow_warmups,
                extract_directional_shadow_warmups::<StandardMaterial>,
            )
                .chain(),
        );
        schedule.run(&mut render);

        let warmups = render.resource::<DirectionalShadowPipelineWarmups>();
        let [request] = warmups.requests[&(light.into(), camera.into())].as_slice() else {
            panic!("expected one warmup request for the hidden caster");
        };
        assert_eq!(request.main, entity.into());
        assert_eq!(request.assets.mesh, mesh.id());
        assert_eq!(request.assets.material, material.id().untyped());
    }

    #[test]
    fn first_and_last_shadow_users_switch_binding_extents() {
        for (layers_per_map, size) in [(6, 1024), (1, 2048)] {
            let extents =
                [0, 1, 3, 1, 0].map(|maps| stock_shadow_extent(size, maps, layers_per_map));
            let expected = [
                (1, layers_per_map),
                (size, layers_per_map),
                (size, 3 * layers_per_map),
                (size, layers_per_map),
                (1, layers_per_map),
            ];
            for (extent, (edge, layers)) in extents.into_iter().zip(expected) {
                assert_eq!(
                    (extent.width, extent.height, extent.depth_or_array_layers),
                    (edge, edge, layers)
                );
            }
        }
    }

    #[test]
    fn retained_local_views_follow_physical_slice_and_backing() {
        for faces in [1, 6] {
            let mut world = World::new();
            let mut owner = PointAndSpotLightViewEntities::default();
            let original = LocalShadowTarget {
                texture: TextureId::new(),
                first_layer: 0,
            };
            assert!(!owner.matches(original, faces));
            owner.bind(original, faces, &mut world.commands());
            world.flush();
            let views = owner.views.clone();
            assert!(owner.matches(original, faces));

            let moved = LocalShadowTarget {
                first_layer: faces as u32,
                ..original
            };
            let replacement = LocalShadowTarget {
                texture: TextureId::new(),
                ..moved
            };
            for target in [moved, replacement] {
                assert!(!owner.matches(target, faces));
                owner.bind(target, faces, &mut world.commands());
                assert!(owner.matches(target, faces));
                assert_eq!(owner.views, views);
            }
            owner.clear(&mut world.commands());
            world.flush();
            assert!(!owner.matches(replacement, faces));
            assert!(views.iter().all(|view| world.get_entity(*view).is_err()));
        }
    }
}
