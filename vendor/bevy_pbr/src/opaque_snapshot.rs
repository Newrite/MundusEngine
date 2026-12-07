//! A current-view opaque color/depth input for forward transparent materials.
pub(crate) mod compact_planar;
pub(crate) mod planar_shadow_bounds;
pub(crate) mod planar_donors;
pub use planar_donors::PlanarDonorBudget;
pub(crate) mod planar_shadows;
pub(crate) mod shared_directional;
pub use shared_directional::ShareDirectionalCascades;
pub(crate) mod planar_surface;
pub use planar_shadows::{PlanarDonorReport, PlanarShadowFootprints, PlanarSurfaceShadows};
pub use planar_surface::PlanarSurfaceSource;
use bevy_app::{App, Plugin};
use bevy_asset::{AssetId, AssetServer, embedded_asset};
use bevy_camera::{Camera, Camera3d, Camera3dDepthLoadOp, NormalizedRenderTarget, Projection, RenderTarget, visibility::RenderLayers};
use bevy_light::{Cascades, DirectionalLight, DirectionalLightShadowMap, ShadowFilteringMethod, TransmittedShadowReceiver};
use bevy_render::{occlusion_culling::OcclusionCulling, view::NoIndirectDrawing};
use bevy_core_pipeline::{
    FullscreenShader,
    core_3d::{
        AlphaMask3d, Opaque3d, main_opaque_pass_3d, main_transparent_pass_3d,
        prepare_core_3d_depth_textures,
    },
    schedule::{Core3d, Core3dSystems},
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::{entity::ContainsEntity, prelude::*};
use bevy_image::Image;
use bevy_log::trace;
use bevy_math::{Mat4, UVec2, Vec3, Vec4Swizzles};
use bevy_render::{
    Render, RenderApp, RenderStartup, RenderSystems,
    camera::ExtractedCamera,
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    diagnostic::RecordDiagnostics,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    render_phase::ViewBinnedRenderPhases,
    render_resource::{binding_types::*, *},
    renderer::{RenderContext, RenderDevice, RenderGraph, RenderGraphSystems, RenderQueue, ViewQuery},
    view::{
        ExtractedView, Msaa, ViewDepthStencilTexture, ViewTarget, ViewUniform, ViewUniformOffset,
        ViewUniforms, prepare_view_uniforms,
    },
};
#[cfg(feature = "render-debug")]
use bevy_render::sync_world::MainEntity;
use std::collections::VecDeque;

/// Attach to an HDR camera with sampleable single-sample depth.
///
/// The pass overwrites the export every frame. A new room revision invalidates
/// temporal samples and can reuse compatible export backing.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct OpaqueSnapshot {
    pub space_revision: u64,
}

mod history;
pub use history::{SsrHistoryBudget, SsrHistoryPass};

/// Normalized identity of the receiving target. Texture views and external targets
/// have no owner contract here and cannot consume the planar image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaterEyeTarget {
    Image(AssetId<Image>),
    Window(Entity),
}

/// A reciprocal contract for the single mirror and the eye allowed to sample it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanarWaterLink {
    pub eye: Entity,
    pub mirror: Entity,
    pub eye_target: WaterEyeTarget,
    pub mirror_target: AssetId<Image>,
    pub plane_height: f32,
    pub revision: u64,
}

#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarWaterReceiver(pub PlanarWaterLink);

#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarWaterCapture(pub PlanarWaterLink);

impl PlanarWaterCapture {
    /// Report the camera that actually produced this job, including a mismatched
    /// link. A link is independently verified before a receiver may sample it.
    pub fn diagnostic_view(&self, camera: Entity) -> bevy_render::diagnostic::RawGpuView {
        bevy_render::diagnostic::RawGpuView {
            role: "planar_mirror", camera: camera.to_bits(), eye: Some(self.0.eye.to_bits()),
            generation: Some(self.0.revision),
        }
    }
}

#[derive(Component)]
pub struct PlanarBinding {
    pub(crate) producer: PlanarWaterLink,
    pub(crate) view: TextureView,
    pub(crate) offset: u32,
}

impl PlanarBinding {
    /// Verify the identity of the ordinary mirror export bound by the receiving eye.
    pub fn references_export(&self, link: PlanarWaterLink, export: &SnapshotTexture) -> bool {
        self.producer == link && export.revision == link.revision && self.view.id() == export.view.id()
    }
}

/// Installs the opt-in half-resolution opaque color/depth pass.
pub struct OpaqueSnapshotPlugin;

pub(crate) fn install_cadence_guard(app: &mut App) {
    app.add_systems(
        bevy_app::PostUpdate,
        guard_cadence_cascades
            .in_set(bevy_light::SimulationLightSystems::UpdateDirectionalLightCascades)
            .after(bevy_light::cascade::build_directional_light_cascades)
            .after(shared_directional::fit),
    );
}

/// Enlarge the actual producer before its frusta, placement cuts, and mesh
/// visibility are built. `build_directional_light_cascades` starts fresh each frame.
fn guard_cadence_cascades(
    policy: Res<crate::DirectionalCascadeCadence>,
    atlas: Res<DirectionalLightShadowMap>,
    mut lights: Query<
        (&DirectionalLight, &mut Cascades, Option<&RenderLayers>),
        Without<OcclusionCulling>,
    >,
    cameras: Query<
        (
            Entity,
            &Camera,
            &Projection,
            &RenderTarget,
            Option<&ShadowFilteringMethod>,
            Option<&PlanarWaterCapture>,
            Option<&RenderLayers>,
            Has<crate::MainViewMeshLodCamera>,
        ),
        (
            With<Camera3d>,
            With<NoIndirectDrawing>,
            Without<OcclusionCulling>,
        ),
    >,
    receivers: Query<&PlanarWaterReceiver>,
    transmitted: Query<(), With<TransmittedShadowReceiver>>,
) {
    let Ok(edge) = u32::try_from(atlas.size) else {
        return;
    };
    if (policy.c2_interval.get() == 1 && policy.c3_interval.get() == 1)
        || !transmitted.is_empty()
        || !policy.is_valid()
    {
        return;
    }
    for (light, mut maps, light_layers) in &mut lights {
        if !light.shadow_maps_enabled
            || !bevy_light::shadow_spatial::fixed_directional_shadow_filter(light)
        {
            continue;
        }
        let supported = |camera: &Camera,
                         projection: &Projection,
                         filter: Option<&ShadowFilteringMethod>,
                         layers: Option<&RenderLayers>| {
            camera.is_active
                && camera.sub_camera_view.is_none()
                && matches!(projection, Projection::Perspective(_))
                && !matches!(filter, Some(ShadowFilteringMethod::Temporal))
                && light_layers
                    .unwrap_or_default()
                    .intersects(layers.unwrap_or_default())
        };
        for (eye, camera, projection, _, filter, capture, layers, main) in &cameras {
            if !main
                || capture.is_some()
                || !supported(camera, projection, filter, layers)
                || !maps.cascades.get(&eye).is_some_and(|maps| maps.len() == 4)
            {
                continue;
            }
            for (index, interval) in [(2, policy.c2_interval), (3, policy.c3_interval)] {
                if interval.get() == 1 {
                    continue;
                }
                let current = &maps.cascades[&eye][index];
                if current.receiver_corners.is_none() {
                    continue;
                }
                if let Some(peer) = current.shared_with {
                    let Ok((
                        _,
                        camera,
                        projection,
                        RenderTarget::Image(image),
                        filter,
                        Some(capture),
                        layers,
                        _,
                    )) = cameras.get(peer)
                    else {
                        continue;
                    };
                    let link = capture.0;
                    if link.eye != eye
                        || link.mirror != peer
                        || !link.plane_height.is_finite()
                        || image.handle.id() != link.mirror_target
                        || !receivers.get(eye).is_ok_and(|receiver| receiver.0 == link)
                        || !supported(camera, projection, filter, layers)
                    {
                        continue;
                    }
                    let Some(other) = maps.cascades.get(&peer).filter(|m| m.len() == 4) else {
                        continue;
                    };
                    let other = &other[index];
                    if other.shared_with != Some(eye)
                        || other.receiver_corners.is_none()
                        || other.clip_from_world != current.clip_from_world
                        || other.clip_from_cascade != current.clip_from_cascade
                        || other.world_from_cascade != current.world_from_cascade
                        || other.texel_size != current.texel_size
                    {
                        continue;
                    }
                    let Some(guarded) = current.with_receiver_guard(edge, policy.guard_texels)
                    else {
                        continue;
                    };
                    let mirror = bevy_light::cascade::Cascade {
                        receiver_corners: other.receiver_corners,
                        shared_with: Some(eye),
                        ..guarded.clone()
                    };
                    maps.cascades.get_mut(&eye).unwrap()[index] = guarded;
                    maps.cascades.get_mut(&peer).unwrap()[index] = mirror;
                } else if let Some(guarded) = current.with_receiver_guard(edge, policy.guard_texels)
                {
                    maps.cascades.get_mut(&eye).unwrap()[index] = guarded;
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn cadence_guard_preserves_near_maps_and_requires_both_shared_eyes() {
    use bevy_asset::Handle;
    use bevy_ecs::system::RunSystemOnce;
    use bevy_light::cascade::Cascade;
    use core::num::NonZeroU32;

    let mut world = World::new();
    world.insert_resource(DirectionalLightShadowMap { size: 1024 });
    world.insert_resource(crate::DirectionalCascadeCadence {
        c2_interval: NonZeroU32::MIN,
        c3_interval: NonZeroU32::new(4).unwrap(),
        max_age_seconds: 1.,
        max_sun_error_texels: 1.,
        max_deferred_static_span_texels: 0.,
        guard_texels: 16.,
    });
    let eye = world
        .spawn((Camera3d::default(), NoIndirectDrawing, crate::MainViewMeshLodCamera))
        .id();
    let image = Handle::<Image>::default();
    let mirror = world
        .spawn((
            Camera3d::default(),
            NoIndirectDrawing,
            RenderTarget::Image(image.clone().into()),
        ))
        .id();
    let link = PlanarWaterLink {
        eye,
        mirror,
        eye_target: WaterEyeTarget::Window(Entity::PLACEHOLDER),
        mirror_target: image.id(),
        plane_height: 0.,
        revision: 1,
    };
    world.entity_mut(eye).insert(PlanarWaterReceiver(link));
    world.entity_mut(mirror).insert(PlanarWaterCapture(link));
    let maps = |paired| Cascades {
        cascades: [(eye, mirror, Vec3::Y), (mirror, eye, -Vec3::Y)]
            .map(|(camera, peer, point)| {
                let mut maps = vec![
                    Cascade {
                        receiver_corners: Some([point; 8]),
                        texel_size: 1.,
                        ..Default::default()
                    };
                    4
                ];
                if paired {
                    maps[3].shared_with = Some(peer);
                }
                (camera, maps)
            })
            .into_iter()
            .collect(),
    };
    let sun = world
        .spawn((
            DirectionalLight {
                shadow_maps_enabled: true,
                ..Default::default()
            },
            maps(false),
        ))
        .id();
    world.run_system_once(guard_cadence_cascades).unwrap();
    let current = &world.get::<Cascades>(sun).unwrap().cascades;
    assert_eq!(current[&eye][3].receiver_guard_texels, 16.);
    assert_eq!(current[&mirror][3].receiver_guard_texels, 0.);
    assert!(
        current[&eye][..3]
            .iter()
            .all(|c| c.receiver_guard_texels == 0.)
    );
    world.entity_mut(sun).insert(maps(true));
    world.run_system_once(guard_cadence_cascades).unwrap();
    let current = &world.get::<Cascades>(sun).unwrap().cascades;
    let (a, b) = (&current[&eye][3], &current[&mirror][3]);
    assert_eq!(
        (a.receiver_guard_texels, b.receiver_guard_texels),
        (16., 16.)
    );
    assert_eq!(a.clip_from_world, b.clip_from_world);
    assert_ne!(a.receiver_corners, b.receiver_corners);
    let mut images = bevy_asset::Assets::<Image>::default();
    let main_image = images.add(Image::default());
    let link = PlanarWaterLink {
        eye_target: WaterEyeTarget::Image(main_image.id()),
        ..link
    };
    world.entity_mut(eye).insert((
        RenderTarget::Image(main_image.into()),
        PlanarWaterReceiver(link),
    ));
    world.entity_mut(mirror).insert(PlanarWaterCapture(link));
    world.entity_mut(sun).insert(maps(true));
    world.run_system_once(guard_cadence_cascades).unwrap();
    let current = &world.get::<Cascades>(sun).unwrap().cascades;
    assert_eq!(current[&eye][3].receiver_guard_texels, 16.);
    assert_eq!(current[&mirror][3].receiver_guard_texels, 16.);
    world.entity_mut(sun).insert(maps(true));
    world
        .entity_mut(mirror)
        .insert(ShadowFilteringMethod::Temporal);
    world.run_system_once(guard_cadence_cascades).unwrap();
    let current = &world.get::<Cascades>(sun).unwrap().cascades;
    assert!(
        [eye, mirror]
            .iter()
            .all(|eye| current[eye][3].receiver_guard_texels == 0.)
    );
}

/// Use the host's GPU budget for opaque exports and temporal backing.
pub fn set_reflection_export_budget(app: &mut App, budget: DedicatedGpuBudget) {
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render.insert_resource(ReflectionMemory(budget));
    }
}

#[derive(Resource)]
pub(super) struct ReflectionMemory(DedicatedGpuBudget);

impl ReflectionMemory {
    fn reserve(memory: Option<&Self>, bytes: u64) -> Option<Option<DedicatedGpuReservation>> {
        match memory {
            Some(memory) => Some(Some(memory.0.reserve(bytes)?)),
            None => Some(None),
        }
    }
}

impl Plugin for OpaqueSnapshotPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "opaque_snapshot.wesl");
        app.add_plugins(ExtractComponentPlugin::<OpaqueSnapshot>::default());
        app.add_plugins(ExtractComponentPlugin::<SsrHistoryBudget>::default());
        app.add_plugins((
            ExtractComponentPlugin::<PlanarWaterReceiver>::default(),
            ExtractComponentPlugin::<PlanarWaterCapture>::default(),
            ExtractComponentPlugin::<PlanarSurfaceShadows>::default(),
            ExtractComponentPlugin::<PlanarDonorBudget>::default(),
            ExtractComponentPlugin::<crate::PlanarDepthRetention>::default(),
        ));
        app.add_systems(bevy_app::PostUpdate, shared_directional::fit
            .in_set(bevy_light::SimulationLightSystems::UpdateDirectionalLightCascades)
            .after(bevy_light::cascade::build_directional_light_cascades));
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .init_resource::<shared_directional::SharedDirectionalPasses>()
                .add_systems(Render, shared_directional::prepare
                    .in_set(RenderSystems::CreateViews)
                    .after(crate::prepare_lights))
                .init_resource::<planar_shadows::TransmittedReaders>()
                .init_resource::<PlanarShadowFootprints>()
                .init_resource::<planar_donors::Donors>()
                .init_resource::<planar_donors::DonorRequests>()
                .init_resource::<ParkedSnapshots>()
                .add_systems(bevy_render::ExtractSchedule, planar_donors::extract)
                .add_systems(bevy_render::ExtractSchedule, planar_shadows::extract_transmission)
                .add_systems(Render, planar_shadows::prepare
                    .after(bevy_render::material_bind_groups::prepare_material_bind_groups)
                    .in_set(RenderSystems::PrepareBindGroups))
                .add_systems(RenderStartup, (reset_snapshots, init))
                .add_systems(
                    Render,
                    (reclaim_snapshots, prepare).chain()
                        .after(prepare_core_3d_depth_textures)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(
                    Render,
                    (history::prepare, fence_retired_snapshots).chain()
                        .after(prepare)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(
                    Render,
                    prepare_planar
                        .after(prepare)
                        .after(prepare_view_uniforms)
                        .in_set(RenderSystems::PrepareResources),
                )
                .add_systems(RenderGraph, clear_planar.in_set(RenderGraphSystems::Begin))
                .add_systems(
                    Core3d,
                    capture
                        .in_set(OpaqueSnapshotPass)
                        .after(main_opaque_pass_3d)
                        .before(crate::main_transmissive_pass_3d)
                        .before(main_transparent_pass_3d)
                        .in_set(Core3dSystems::MainPass),
                );
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub(crate) struct OpaqueSnapshotPass;

/// Opaque color/depth storage owned by one extracted camera entity.
#[derive(Component)]
pub struct SnapshotTexture {
    texture: Texture,
    pub(crate) view: TextureView,
    revision: u64,
    divisor: u32,
    history: Option<history::History>,
    allocation: Option<DedicatedGpuReservation>,
}

impl Drop for SnapshotTexture {
    fn drop(&mut self) {
        if let Some(allocation) = &mut self.allocation {
            let texture = self.texture.clone();
            allocation.destroy_after_use(move || {
                trace!(texture = ?texture.id(), "release reflection export at queue completion");
                texture.destroy();
            });
        }
    }
}

impl SnapshotTexture {
    /// Actual HDR export used by this eye's receivers (RGB and linear view depth).
    pub fn texture(&self) -> &Texture {
        &self.texture
    }

    /// Read after the opaque export in the same view's schedule.
    pub fn history_pass(&self) -> SsrHistoryPass {
        self.history.as_ref().map_or(SsrHistoryPass::Unallocated, history::History::pass)
    }
}

#[derive(Resource)]
struct SnapshotPipeline {
    layout: BindGroupLayoutDescriptor,
    temporal_layout: BindGroupLayoutDescriptor,
    temporal: std::sync::OnceLock<CachedRenderPipelineId>,
    temporal_descriptor: RenderPipelineDescriptor,
    id: CachedRenderPipelineId,
    full: CachedRenderPipelineId,
}

fn init(
    mut commands: Commands,
    cache: Res<PipelineCache>,
    assets: Res<AssetServer>,
    fullscreen: Res<FullscreenShader>,
) {
    let layout = BindGroupLayoutDescriptor::new(
        "opaque snapshot input",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_depth_2d(),
                uniform_buffer::<ViewUniform>(true),
            ),
        ),
    );
    let mut descriptor = RenderPipelineDescriptor {
        label: Some("opaque snapshot".into()),
        layout: vec![layout.clone()],
        vertex: fullscreen.to_vertex_state(),
        fragment: Some(FragmentState {
            shader: assets.load("embedded://bevy_pbr/opaque_snapshot.wesl"),
            targets: vec![Some(ColorTargetState {
                format: TextureFormat::Rgba16Float,
                blend: None,
                write_mask: ColorWrites::ALL,
            })],
            ..Default::default()
        }),
        ..Default::default()
    };
    let id = cache.queue_render_pipeline(descriptor.clone());
    let temporal_layout = BindGroupLayoutDescriptor::new(
        "SSR radiance history",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::FRAGMENT,
            (
                texture_2d(TextureSampleType::Float { filterable: false }),
                texture_depth_2d(),
                uniform_buffer::<ViewUniform>(true),
                texture_2d(TextureSampleType::Float { filterable: false }),
                uniform_buffer::<ViewUniform>(false),
            ),
        ),
    );
    let mut temporal = descriptor.clone();
    temporal.layout = vec![temporal_layout.clone()];
    temporal
        .fragment
        .as_mut()
        .unwrap()
        .shader_defs
        .push("SSR_HISTORY".into());
    descriptor
        .fragment
        .as_mut()
        .unwrap()
        .shader_defs
        .push("PLANAR_EXPORT".into());
    let full = cache.queue_render_pipeline(descriptor);
    commands.insert_resource(SnapshotPipeline {
        layout,
        id,
        full,
        temporal_layout,
        temporal: Default::default(),
        temporal_descriptor: temporal,
    });
}

#[derive(Resource, Default)]
struct ParkedSnapshots(VecDeque<SnapshotTexture>);

fn park_snapshot(commands: &mut Commands, entity: Entity, managed: bool) {
    if !managed {
        commands.entity(entity).remove::<SnapshotTexture>();
        return;
    }
    commands.queue(move |world: &mut World| {
        let Some(mut snapshot) = world
            .get_entity_mut(entity)
            .ok()
            .and_then(|mut view| view.take::<SnapshotTexture>())
        else {
            return;
        };
        snapshot.history = None;
        trace!(texture = ?snapshot.texture.id(), "park reflection export");
        world.resource_mut::<ParkedSnapshots>().0.push_back(snapshot);
    });
}

fn reset_snapshots(
    mut commands: Commands,
    mut parked: ResMut<ParkedSnapshots>,
    views: Query<Entity, With<SnapshotTexture>>,
) {
    parked.0.clear();
    for entity in &views {
        commands.entity(entity).remove::<SnapshotTexture>();
    }
}

fn reclaim_snapshots(
    mut commands: Commands,
    memory: Option<Res<ReflectionMemory>>,
    mut parked: ResMut<ParkedSnapshots>,
    mut views: Query<(Entity, &mut SnapshotTexture)>,
) {
    let Some(memory) = memory else { return };
    if memory.0.pressure() == 0 {
        return;
    }
    while let Some(snapshot) = parked.0.pop_front() {
        drop(snapshot);
        if memory.0.pressure() == 0 {
            return;
        }
    }
    // Temporal data can yield without withdrawing current-frame reflections.
    for (_, mut snapshot) in &mut views {
        snapshot.history = None;
        if memory.0.pressure() == 0 {
            return;
        }
    }
    let mut remaining = memory.0.pressure();
    for (entity, snapshot) in &views {
        if let Some(allocation) = &snapshot.allocation {
            commands.entity(entity).remove::<SnapshotTexture>();
            remaining = remaining.saturating_sub(allocation.bytes());
            if remaining == 0 {
                return;
            }
        }
    }
}

fn fence_retired_snapshots(memory: Option<Res<ReflectionMemory>>, queue: Res<RenderQueue>) {
    if let Some(memory) = memory {
        memory.0.fence_retired(&queue);
    }
}

fn prepare(
    mut commands: Commands,
    device: Res<RenderDevice>,
    memory: Option<Res<ReflectionMemory>>,
    mut parked: ResMut<ParkedSnapshots>,
    mut views: Query<(
        Entity,
        Option<&OpaqueSnapshot>,
        Option<&PlanarWaterCapture>,
        &ViewTarget,
        &ViewDepthStencilTexture,
        &Msaa,
        Option<&mut SnapshotTexture>,
    )>,
    removed: Query<
        Entity,
        (
            With<SnapshotTexture>,
            Without<OpaqueSnapshot>,
            Without<PlanarWaterCapture>,
        ),
    >,
) {
    for entity in &removed {
        park_snapshot(&mut commands, entity, memory.is_some());
    }
    for (entity, settings, mirror, target, depth, msaa, mut previous) in &mut views {
        let (revision, divisor) = match (settings, mirror) {
            (Some(s), None) => (s.space_revision, 2),
            (None, Some(m)) => (m.0.revision, 1),
            _ => {
                if previous.is_some() {
                    park_snapshot(&mut commands, entity, memory.is_some());
                }
                continue;
            }
        };
        let color = target.main_texture();
        let depth = depth.texture();
        if target.main_texture_format() != TextureFormat::Rgba16Float
            || msaa.samples() != 1
            || !color.usage().contains(TextureUsages::TEXTURE_BINDING)
            || !depth.usage().contains(TextureUsages::TEXTURE_BINDING)
            || depth.size() != color.size()
            || depth.sample_count() != 1
        {
            if previous.is_some() {
                park_snapshot(&mut commands, entity, memory.is_some());
            }
            continue;
        }
        let size = Extent3d {
            width: color.width().div_ceil(divisor),
            height: color.height().div_ceil(divisor),
            depth_or_array_layers: 1,
        };
        if let Some(old) = previous.as_deref_mut()
            && old.texture.size() == size
            && old.divisor == divisor
        {
            if old.revision != revision {
                old.revision = revision;
                old.history = None;
            }
            continue;
        }
        if previous.is_some() {
            park_snapshot(&mut commands, entity, memory.is_some());
        }
        if let Some(index) = parked
            .0
            .iter()
            .rposition(|snapshot| snapshot.texture.size() == size && snapshot.divisor == divisor)
            && let Some(mut snapshot) = parked.0.remove(index)
        {
            snapshot.revision = revision;
            trace!(texture = ?snapshot.texture.id(), "reuse reflection export");
            commands.entity(entity).insert(snapshot);
            continue;
        }
        let Some(mut allocation) = ReflectionMemory::reserve(memory.as_deref(), snapshot_bytes(size))
        else {
            continue;
        };
        let label = if mirror.is_some() {
            "mundus.lighting/reflection/planar_export"
        } else {
            "mundus.lighting/reflection/ssr_radiance"
        };
        if let Some(allocation) = &mut allocation {
            allocation.begin_allocation();
        }
        let texture = snapshot_texture(&device, size, label);
        let view = texture.create_view(&TextureViewDescriptor::default());
        if let Some(allocation) = &mut allocation {
            allocation.confirm();
            trace!(texture = ?texture.id(), bytes = allocation.bytes(), "admit reflection export");
        }
        commands.entity(entity).insert(SnapshotTexture {
            texture,
            view,
            revision,
            divisor,
            history: None,
            allocation,
        });
    }
}

fn snapshot_bytes(size: Extent3d) -> u64 {
    u64::from(size.width) * u64::from(size.height) * 8
}

fn snapshot_texture(device: &RenderDevice, size: Extent3d, label: &'static str) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba16Float,
        usage: TextureUsages::RENDER_ATTACHMENT
            | TextureUsages::TEXTURE_BINDING
            | TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

pub(crate) fn eye_target(camera: &ExtractedCamera) -> Option<WaterEyeTarget> {
    match &camera.target {
        Some(NormalizedRenderTarget::Image(image)) => {
            Some(WaterEyeTarget::Image(image.handle.id()))
        }
        Some(NormalizedRenderTarget::Window(window)) => {
            Some(WaterEyeTarget::Window(window.entity()))
        }
        _ => None,
    }
}

/// A matching target is insufficient if the auxiliary camera was parked while
/// the observer moved. Check the extracted transforms and actual GPU clip plane.
fn matches_mirror(eye: &ExtractedView, mirror: &ExtractedView, plane_height: f32) -> bool {
    !mirror.invert_culling && !eye.invert_culling && matches_mirror_optics(
        &eye.world_from_view, eye.clip_from_view, &mirror.world_from_view, mirror.clip_from_view, plane_height,
    )
}

pub(crate) fn matches_mirror_optics(
    eye_pose: &bevy_transform::components::GlobalTransform, eye_clip: Mat4,
    mirror_pose: &bevy_transform::components::GlobalTransform, mirror_clip: Mat4, plane_height: f32,
) -> bool {
    let a = eye_pose.compute_transform();
    let b = mirror_pose.compute_transform();
    let reflect = |v: Vec3| Vec3::new(v.x, -v.y, v.z);
    let distance = a.translation.y - plane_height;
    let position = Vec3::new(a.translation.x, plane_height - distance, a.translation.z);
    let near = mirror_clip.row(3) - mirror_clip.row(2);
    let near = near / near.truncate().length();
    let up = b.rotation.inverse() * Vec3::Y;
    distance > 0.0
        && b.translation.abs_diff_eq(position, 0.001)
        && (*b.forward()).abs_diff_eq(reflect(*a.forward()), 1e-4)
        && (*b.up()).abs_diff_eq(reflect(*a.up()), 1e-4)
        && near.truncate().abs_diff_eq(up, 1e-4)
        && (near.w + distance).abs() <= distance * 1e-4 + 0.0001
        && (eye_clip.y_axis.y - mirror_clip.y_axis.y).abs() < 1e-4
}

pub(crate) fn prepare_planar(
    mut commands: Commands,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    mask: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    receivers: Query<
        (
            Entity,
            &PlanarWaterReceiver,
            &ExtractedCamera,
            &ExtractedView,
        ),
        Without<compact_planar::CompactPlanarReceiver>,
    >,
    mirrors: Query<
        (
            &PlanarWaterCapture,
            &Camera3d,
            &ExtractedCamera,
            &ExtractedView,
            &ViewUniformOffset,
            &SnapshotTexture,
        ),
        Without<OpaqueSnapshot>,
    >,
    previous: Query<Entity, With<PlanarBinding>>,
) {
    let mut valid = None;
    if let Ok((entity, receiver, eye, view)) = receivers.single()
        && let Ok((capture, camera_3d, mirror, mirror_view, offset, snapshot)) = mirrors.single()
    {
        let link = receiver.0;
        let size = UVec2::new(view.viewport.z.div_ceil(2), view.viewport.w.div_ceil(2));
        if link == capture.0
            && link.eye != link.mirror
            && link.eye_target != WaterEyeTarget::Image(link.mirror_target)
            && view.retained_view_entity.main_entity.id() == link.eye
            && mirror_view.retained_view_entity.main_entity.id() == link.mirror
            && eye_target(eye) == Some(link.eye_target)
            && eye_target(mirror) == Some(WaterEyeTarget::Image(link.mirror_target))
            && matches_mirror(view, mirror_view, link.plane_height)
            && eye.hdr && mirror.hdr && mirror.sorted_camera_index_for_target == 0
            && matches!(camera_3d.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
            && mirror.order < eye.order
            // MainOpaquePass skips the whole depth/color pass if either phase is missing.
            && opaque.contains_key(&mirror_view.retained_view_entity)
            && mask.contains_key(&mirror_view.retained_view_entity)
            && snapshot.revision == link.revision
            && mirror_view.viewport.xy() == UVec2::ZERO
            && mirror_view.viewport.zw() == size
            && size == UVec2::new(snapshot.texture.width(), snapshot.texture.height())
        {
            commands.entity(entity).insert(PlanarBinding {
                producer: link,
                view: snapshot.view.clone(),
                offset: offset.offset,
            });
            valid = Some(entity);
        }
    }
    for entity in &previous {
        if Some(entity) != valid {
            commands.entity(entity).remove::<PlanarBinding>();
        }
    }
}

// Clear before the camera driver, including when a prepared mirror skips Core3d.
// Only this frame's successful opaque export can write positive depth afterwards.
fn clear_planar(views: Query<(&SnapshotTexture, &PlanarWaterCapture, Option<&ExtractedView>)>, mut ctx: RenderContext) {
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    for (snapshot, mirror, view) in &views {
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("invalidate planar water capture"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &snapshot.view,
                depth_slice: None,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(Default::default()),
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        if let Some(recorder) = diagnostics {
            if let Some(view) = view {
                let owner = mirror.diagnostic_view(view.retained_view_entity.main_entity.id());
                recorder.camera_job(&mut pass, "planar_water_invalidate", owner).end(&mut pass);
            } else {
                recorder.pass_span(&mut pass, "planar_water_invalidate").end(&mut pass);
            }
        }
    }
}

fn capture(
    #[cfg(feature = "render-debug")]
    frame: Res<FrameCount>,
    #[cfg(feature = "render-debug")]
    observation: Option<Res<bevy_render::render_phase::SubmittedGeometry>>,
    #[cfg(feature = "render-debug")]
    receivers: Query<(&MainEntity, &PlanarWaterReceiver, &PlanarBinding)>,
    view: ViewQuery<(
        &ViewTarget,
        &ViewDepthStencilTexture,
        &SnapshotTexture,
        &ViewUniformOffset,
        Option<&OpaqueSnapshot>,
        Option<&PlanarWaterCapture>,
        &ExtractedView,
        &Camera3d,
    )>,
    cache: Res<PipelineCache>,
    pipeline: Res<SnapshotPipeline>,
    uniforms: Res<ViewUniforms>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    mask: Res<ViewBinnedRenderPhases<AlphaMask3d>>,
    mut ctx: RenderContext,
) {
    #[cfg(feature = "render-debug")]
    let entity = view.entity();
    let (target, depth, snapshot, offset, settings, mirror, view, camera) = view.into_inner();
    let temporal = snapshot
        .history
        .as_ref()
        .zip(pipeline.temporal.get().copied())
        .filter(|(h, id)| {
            settings.is_some()
                && h.usable
                && matches!(camera.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
                && cache.get_render_pipeline(*id).is_some()
        });
    let (revision, id, label) = match (settings, mirror, temporal) {
        (Some(s), None, Some((_, id))) => (s.space_revision, id, "ssr_history_reproject"),
        (Some(s), None, None) => (s.space_revision, pipeline.id, "opaque_snapshot"),
        (None, Some(m), None) => (m.0.revision, pipeline.full, "planar_water_export"),
        _ => return,
    };
    let bindings = depth
        .attachment
        .depth_stencil_views()
        .depth_only_view()
        .zip(uniforms.uniforms.binding())
        .filter(|_| {
            revision == snapshot.revision
                && opaque.contains_key(&view.retained_view_entity)
                && mask.contains_key(&view.retained_view_entity)
        })
        .map(|(depth, uniform)| {
            if let Some((old, _)) = temporal {
                return ctx.render_device().create_bind_group(
                    "SSR reprojected donor",
                    &cache.get_bind_group_layout(&pipeline.temporal_layout),
                    &BindGroupEntries::sequential((
                        target.main_texture_view(),
                        depth,
                        uniform,
                        &old.view,
                        old.uniform.as_entire_binding(),
                    )),
                );
            }
            ctx.render_device().create_bind_group(
                "opaque snapshot source",
                &cache.get_bind_group_layout(&pipeline.layout),
                &BindGroupEntries::sequential((target.main_texture_view(), depth, uniform)),
            )
        });
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some("opaque snapshot"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: &snapshot.view,
            depth_slice: None,
            resolve_target: None,
            // Clear invalidates prior-frame color even while the writer pipeline compiles.
            ops: Operations {
                load: LoadOp::Clear(Default::default()),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let ready = cache.get_render_pipeline(id).zip(bindings.as_ref());
    let span = diagnostics.pass_span(
        &mut pass,
        if mirror.is_some() && ready.is_none() {
            "planar_water_export_clear_only"
        } else {
            label
        },
    );
    if let Some((gpu, bindings)) = ready {
        pass.set_render_pipeline(gpu);
        pass.set_bind_group(0, bindings, &[offset.offset]);
        pass.draw(0..3, 0..1);
    }
    span.end(&mut pass);
    drop(pass);
    #[cfg(feature = "render-debug")]
    if let Some(observation) = observation.as_deref() {
        let camera = view.retained_view_entity.main_entity;
        let record = |reciprocal, planar| {
            observation.record_reflection(bevy_render::render_phase::ReflectionExportReceipt {
                view: entity,
                camera,
                generation: revision,
                drew: ready.is_some(),
                source_render_frame: ready.map(|_| frame.0),
                viewport: view.viewport.to_array(),
                reciprocal,
                texture: snapshot.view.clone(),
                size: [snapshot.texture.width(), snapshot.texture.height()],
                history_candidate_render_frame: ready.and(temporal).map(|(old, _)| old.candidate_frame()),
                world_from_view: view.world_from_view.to_matrix().to_cols_array_2d(),
                clip_from_view: view.clip_from_view.to_cols_array_2d(),
            }, planar);
        };
        if let Some(mirror) = mirror.filter(|_| observation.mirror(camera)) {
            let link = mirror.0;
            record(receivers.iter().any(|(eye, receiver, binding)| {
                eye.id() == link.eye && receiver.0 == link && binding.references_export(link, snapshot)
            }), true);
        } else if settings.is_some() && observation.screen(camera) {
            record(true, false);
        }
    }
    // Both draw and uniform copy stay on the graphics queue. The next draw
    // sees the exact viewport, jitter and exposure which produced its texture.
    if settings.is_some()
        && ready.is_some()
        && matches!(camera.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
        && let Some(old) = &snapshot.history
        && let Some(buffer) = uniforms.uniforms.buffer()
    {
        let encoder = ctx.command_encoder();
        let span = diagnostics.time_span(encoder, "ssr_history_view_copy");
        encoder.copy_buffer_to_buffer(
            buffer,
            u64::from(offset.offset),
            &old.uniform,
            0,
            ViewUniform::min_size().get(),
        );
        span.end(encoder);
        old.record_draw(temporal.is_some());
    }
}
