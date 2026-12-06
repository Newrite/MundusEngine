//! One horizontal water plane per main eye. The mirror owns its target and the
//! receiver samples only an opaque export written earlier in the same render graph.
use super::MainEye;
use crate::{
    Pilot,
    config::ExteriorWater,
    memory::{Account, BackingKind, Consumer, Lease, Memory},
    stream::Stream,
    texture::TextureView,
};
use bevy::{
    asset::{AssetId, RenderAssetUsages},
    camera::{
        CameraProjection, Exposure, Hdr, RenderTarget,
        primitives::Aabb,
        visibility::{RenderLayers, VisibilitySystems, VisibleEntities},
    },
    core_pipeline::prepass::{DeferredPrepass, DepthPrepass},
    light::EnvironmentMapLight,
    pbr::{
        OpaqueSnapshot, OpaqueSnapshotPlugin, PlanarWaterCapture, PlanarWaterLink,
        PlanarWaterReceiver, WaterEyeTarget,
    },
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp, RenderStartup,
        render_asset::{AssetExtractionSystems, ExtractedAssets, RenderAssets},
        render_resource::{Extent3d, TextureDimension, TextureFormat, TextureUsages},
        renderer::RenderQueue,
        texture::GpuImage,
        view::{NoIndirectDrawing, Tonemapping},
    },
    window::PrimaryWindow,
};
use bevy_water::water::material::StandardWaterMaterial;
use std::any::TypeId;

#[derive(Component)]
pub(crate) struct WaterBounds {
    pub horizontal_height: Option<f32>,
    bounds: Aabb,
}

impl WaterBounds {
    pub(crate) fn from_vertices(vertices: &[[f32; 3]]) -> Option<Self> {
        let first = Vec3::from_array(*vertices.first()?);
        let mut low = first;
        let mut high = first;
        for &vertex in vertices {
            let point = Vec3::from_array(vertex);
            low = low.min(point);
            high = high.max(point);
        }
        Some(Self {
            horizontal_height: (low.y == high.y).then_some(first.y),
            bounds: Aabb {
                center: low.as_dvec3().midpoint(high.as_dvec3()).as_vec3().into(),
                half_extents: ((high.as_dvec3() - low.as_dvec3()) * 0.5).as_vec3().into(),
            },
        })
    }
}

#[derive(Component)]
struct WaterMirror;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PreparePlanarCamera;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PreparePlanarDemand;

#[derive(Default)]
struct ScreenOwner {
    room: Option<((Entity, u64, u64), u32, bool)>,
    generation: u64,
}

struct MirrorProducer {
    camera: Option<Entity>,
    target: Handle<Image>,
    size: UVec2,
    lease: Lease,
}

impl MirrorProducer {
    fn retire(self) -> RetiredTarget {
        let Self {
            target, mut lease, ..
        } = self;
        lease.retire();
        RetiredTarget {
            id: target.id(),
            unused_extracted: false,
            lease,
        }
    }
}

struct RetiredTarget {
    id: AssetId<Image>,
    unused_extracted: bool,
    lease: Lease,
}

#[derive(Resource, Default)]
struct PlanarTargetEpoch(u64);

#[derive(Resource)]
pub(crate) struct Mirror {
    request: Option<MirrorRequest>,
    producer: Option<MirrorProducer>,
    retired_targets: Vec<RetiredTarget>,
    memory: Account,
    budget_denied: bool,
    depth: Option<(
        crate::config::MirrorShadowRetention,
        Option<crate::config::MirrorShadowCensus>,
        bevy::pbr::PlanarDepthRetention,
    )>,
    // An Entity includes its generation. The room root changes on readmission,
    // even if the new space occupies exactly the same coordinates.
    owner: Option<MirrorOwner>,
    generation: u64,
    forest_hlod: bool,
}

/// Current camera recipe, checked again against the extracted camera before draw admission.
pub(crate) struct ForestCapture {
    pub link: PlanarWaterLink,
    pub root: Entity,
    pub pose: Transform,
    pub size: UVec2,
    pub projection: PerspectiveProjection,
}

impl Mirror {
    #[cfg(feature = "render-debug")]
    pub(super) fn diagnostic_preparing(&self) -> bool {
        self.request.is_some() && self.owner.is_none() && !self.budget_denied
    }

    fn new(memory: Account, forest_hlod: bool) -> Self {
        Self {
            request: None,
            producer: None,
            retired_targets: Vec::new(),
            memory,
            budget_denied: false,
            depth: None,
            owner: None,
            generation: 0,
            forest_hlod,
        }
    }

    pub(crate) fn demand(&self) -> Option<&TextureView> {
        self.request
            .as_ref()
            .filter(|_| !self.budget_denied)
            .map(|request| &request.demand)
    }

    pub(crate) fn forest_capture(&self) -> Option<ForestCapture> {
        self.forest_hlod.then(|| self.ordinary_capture()).flatten()
    }

    pub(crate) fn ordinary_capture(&self) -> Option<ForestCapture> {
        let request = self.request.as_ref()?;
        let owner = self.owner.as_ref()?;
        let producer = self.producer.as_ref()?;
        if owner.room.0 != request.root || request.size != producer.size {
            return None;
        }
        let size = producer.size;
        let mut projection = request.projection.clone();
        projection.update(size.x as f32, size.y as f32);
        Some(ForestCapture {
            link: PlanarWaterLink {
                eye: owner.eye,
                mirror: producer.camera?,
                eye_target: owner.target,
                mirror_target: producer.target.id(),
                revision: self.generation,
                plane_height: request.height,
            },
            root: request.root,
            pose: request.pose,
            size,
            projection,
        })
    }

    fn suspend(&mut self, eye: Entity, has_receiver: bool, commands: &mut Commands) {
        if self.owner.take().is_some()
            && let Some((_, _, depth)) = &self.depth
        {
            depth.retire();
        }
        if has_receiver {
            commands.entity(eye).remove::<PlanarWaterReceiver>();
        }
        if let Some(producer) = &mut self.producer
            && let Some(camera) = producer.camera.take()
        {
            // Camera-owned depth and HDR attachments leave with the camera.
            commands.entity(camera).despawn();
            trace!(target_id = ?producer.target.id(), "park planar target");
        }
    }

    fn retire_target(&mut self, commands: &mut Commands, reason: &'static str) {
        if let Some(producer) = self.producer.take() {
            trace!(target_id = ?producer.target.id(), reason, "retire planar target");
            if let Some(camera) = producer.camera {
                commands.entity(camera).despawn();
            }
            self.retired_targets.push(producer.retire());
        }
    }

    /// Recheck the inputs which can withdraw or replace the current camera at
    /// its later Update. An old target or link is never sufficient for demand.
    pub(crate) fn forest_capture_for_demand(
        &self,
        stream: &Stream,
        terrain: &crate::terrain::TerrainStream,
        pilot: &Pilot,
    ) -> Result<ForestCapture, &'static str> {
        let capture = self
            .forest_capture()
            .ok_or("no current ordinary mirror camera recipe")?;
        let owner = self.owner.as_ref().ok_or("no ordinary mirror owner")?;
        if owner.crossing != pilot.crossings || owner.plane != capture.link.plane_height.to_bits() {
            return Err("current mirror crossing or water plane changed");
        }
        let room = stream
            .planar_source_room(
                &pilot.space,
                capture.link.eye,
                terrain,
                capture.pose.translation,
            )
            .ok_or("current mirror room or terrain is unready")?;
        if room != owner.room {
            return Err("current mirror room revision changed");
        }
        Ok(capture)
    }
}

struct ReflectedView {
    root: Entity,
    pose: Transform,
    projection: PerspectiveProjection,
}

struct MirrorRequest {
    root: Entity,
    demand: TextureView,
    pose: Transform,
    projection: PerspectiveProjection,
    size: UVec2,
    height: f32,
}

#[derive(PartialEq)]
struct MirrorOwner {
    room: (Entity, u64, u64),
    eye: Entity,
    target: WaterEyeTarget,
    crossing: u32,
    plane: u32,
}

pub(crate) mod cache;
mod compact;
mod view_lods;

pub(crate) fn install(app: &mut App, water: ExteriorWater) {
    app.add_plugins(OpaqueSnapshotPlugin);
    if water.screen_reflections || water.planar_height_meters.is_some() {
        let account = app
            .world()
            .resource::<Memory>()
            .account(Consumer::Reflection, BackingKind::Dedicated);
        bevy::pbr::set_reflection_export_budget(
            app,
            crate::memory::dedicated_render_budget(account),
        );
    }
    if water.screen_reflections {
        app.add_systems(Update, screen.after(crate::terrain::update));
    }
    if water.planar_height_meters.is_some() {
        let memory = app
            .world()
            .resource::<Memory>()
            .account(Consumer::Reflection, BackingKind::Dedicated);
        app.insert_resource(Mirror::new(memory, water.planar_forest_hlod))
            .add_systems(
                Update,
                update_demand
                    .after(super::update_views)
                    .in_set(PreparePlanarDemand)
                    .before(crate::stream::update_placement_demand),
            );
        if let Some(policy) = water.compact_planar {
            compact::install(app, policy);
            return;
        }
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .init_resource::<PlanarTargetEpoch>()
                .add_systems(RenderStartup, advance_target_epoch)
                .add_systems(
                    ExtractSchedule,
                    observe_targets.after(AssetExtractionSystems),
                );
        }
        app.add_systems(
            Update,
            update_capture
                .after(update_demand)
                .after(crate::terrain::update)
                .in_set(PreparePlanarCamera),
        )
        .add_systems(
            PostUpdate,
            exclude_water.after(VisibilitySystems::CheckVisibility),
        );
        if let Some(lods) = water.planar_mesh_lods
            && (lods.enabled || lods.receipts)
        {
            view_lods::install(app);
            bevy::pbr::install_stock_planar_lods(app, lods.enabled, lods.receipts);
        }
    }
}

fn screen(
    mut commands: Commands,
    main: Single<
        (
            Entity,
            &Transform,
            &Projection,
            &Camera,
            Option<&OpaqueSnapshot>,
        ),
        With<MainEye>,
    >,
    stream: Res<Stream>,
    terrain: Res<crate::terrain::TerrainStream>,
    surfaces: Query<(&WaterBounds, &RenderLayers)>,
    viewport: crate::main_view::MainViewport,
    pilot: Res<Pilot>,
    exterior: Res<crate::config::ExteriorView>,
    mut ownership: Local<ScreenOwner>,
) {
    let (entity, transform, projection, camera, old) = *main;
    let layers = stream.layers(&pilot.space);
    let Some(size) = camera
        .viewport
        .as_ref()
        .map(|v| v.physical_size)
        .or_else(|| viewport.size())
    else {
        return;
    };
    let frustum = projection.compute_frustum(&GlobalTransform::from(*transform));
    let room = stream.reflection_room(&pilot.space);
    if room.is_none()
        || !camera.is_active
        || size.min_element() == 0
        || !surfaces
            .iter()
            .any(|(s, l)| l.intersects(&layers) && frustum.intersects_obb_identity(&s.bounds))
    {
        if old.is_some() {
            commands
                .entity(entity)
                .remove::<(OpaqueSnapshot, bevy::pbr::SsrHistoryBudget)>();
        }
        ownership.room = None;
        return;
    }
    let owner = room.map(|room| {
        (
            room,
            pilot.crossings,
            terrain.reflection_revision_committed(&pilot.space, room.0),
        )
    });
    if ownership.room != owner {
        ownership.room = owner;
        ownership.generation = ownership.generation.wrapping_add(1);
    }
    let space_revision = ownership.generation;
    if old.is_none_or(|s| s.space_revision != space_revision) || exterior.is_changed() {
        let mut eye = commands.entity(entity);
        eye.insert(OpaqueSnapshot { space_revision });
        if let Some(budget) = exterior.water.and_then(|w| w.screen_history) {
            eye.insert(bevy::pbr::SsrHistoryBudget {
                max_bytes: budget.max_bytes,
                max_gpu_us: budget.max_gpu_us,
                estimated_ns_per_pixel: budget.estimated_ns_per_pixel,
            });
        } else {
            eye.remove::<bevy::pbr::SsrHistoryBudget>();
        }
    }
}

fn visible_reflection(
    stream: &Stream,
    space: &str,
    eye: Transform,
    projection: &PerspectiveProjection,
    height: f32,
    patches: &Query<(&WaterBounds, &RenderLayers, &ChildOf)>,
) -> Option<ReflectedView> {
    let frustum = projection.compute_frustum(&GlobalTransform::from(eye));
    let (root, _, _) = stream.reflection_room(space)?;
    let layers = stream.layers(space);
    patches.iter().find(|(patch, layer, parent)| {
        parent.parent() == root
            && patch.horizontal_height == Some(height)
            && layer.intersects(&layers)
            && frustum.intersects_obb_identity(&patch.bounds)
    })?;
    let (pose, projection) = bevy_water::horizontal_mirror(eye, projection, height)?;
    Some(ReflectedView {
        root,
        pose,
        projection,
    })
}

fn update_demand(
    mut state: ResMut<Mirror>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    viewport: crate::main_view::MainViewport,
    main: Single<(&Transform, &Projection, &Camera), With<MainEye>>,
    patches: Query<(&WaterBounds, &RenderLayers, &ChildOf)>,
    exterior: Res<crate::config::ExteriorView>,
) {
    let (transform, projection, camera) = *main;
    let visible = || {
        let Projection::Perspective(projection) = projection else {
            return None;
        };
        let viewport = camera
            .viewport
            .as_ref()
            .map(|v| v.physical_size)
            .or_else(|| viewport.size())?;
        let size = UVec2::new(viewport.x.div_ceil(2), viewport.y.div_ceil(2));
        if !camera.is_active || size.min_element() == 0 {
            return None;
        }
        let height = exterior.water?.planar_height_meters?;
        let ReflectedView {
            root,
            pose,
            projection,
        } = visible_reflection(
            &stream,
            &pilot.space,
            *transform,
            projection,
            height,
            &patches,
        )?;
        Some(MirrorRequest {
            root,
            // Horizontal reflection leaves the page footprint in XZ. Mesh and
            // texture LOD also need the oriented, clipped reflected view.
            demand: TextureView::reflected(pose, size, projection.fov, height),
            pose,
            projection,
            size,
            height,
        })
    };
    state.request = visible();
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn update_capture(
    mut commands: Commands,
    mut state: ResMut<Mirror>,
    stream: Res<Stream>,
    terrain: Res<crate::terrain::TerrainStream>,
    pilot: Res<Pilot>,
    windows: Query<Entity, With<PrimaryWindow>>,
    main: Single<
        (
            Entity,
            Ref<Transform>,
            Ref<Projection>,
            &RenderTarget,
            Ref<Exposure>,
            Option<Ref<EnvironmentMapLight>>,
            Option<&PlanarWaterReceiver>,
        ),
        With<MainEye>,
    >,
    exterior: Res<crate::config::ExteriorView>,
    mut images: ResMut<Assets<Image>>,
) {
    let (eye, transform, projection, target, exposure, environment, old) = main.into_inner();
    let Some(eye_target) = eye_target(target, windows.single().ok()) else {
        state.suspend(eye, old.is_some(), &mut commands);
        return;
    };
    if state.producer.is_some() && state.memory.pressure() != 0 {
        state.budget_denied = true;
        state.suspend(eye, old.is_some(), &mut commands);
        state.retire_target(&mut commands, "pressure");
        return;
    }
    let request = state.request.as_ref();
    let room = request.and_then(|request| {
        stream
            .planar_source_room(&pilot.space, eye, &terrain, request.pose.translation)
            .filter(|room| room.0 == request.root)
    });
    let (Some(request), Some(room)) = (request, room) else {
        state.suspend(eye, old.is_some(), &mut commands);
        return;
    };
    let (pose, clipped, size, height) = (
        request.pose,
        request.projection.clone(),
        request.size,
        request.height,
    );
    let owner = MirrorOwner {
        room,
        eye,
        target: eye_target,
        crossing: pilot.crossings,
        plane: height.to_bits(),
    };
    let resize = state
        .producer
        .as_ref()
        .is_none_or(|producer| producer.size != size);
    let generation_changed = resize || state.owner.as_ref() != Some(&owner);
    if resize {
        state.suspend(eye, old.is_some(), &mut commands);
        state.retire_target(&mut commands, "resize");
        let format = TextureFormat::Rgba16Float;
        let bytes = u64::from(size.x)
            .checked_mul(u64::from(size.y))
            .and_then(|pixels| pixels.checked_mul(u64::from(format.block_copy_size(None)?)));
        let Some((bytes, lease)) =
            bytes.and_then(|bytes| state.memory.reserve(bytes).map(|lease| (bytes, lease)))
        else {
            state.budget_denied = true;
            return;
        };
        state.budget_denied = false;
        let mut target = Image::new_uninit(
            Extent3d {
                width: size.x,
                height: size.y,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            format,
            RenderAssetUsages::default(),
        );
        target.texture_descriptor.usage = TextureUsages::TEXTURE_BINDING
            | TextureUsages::COPY_DST
            | TextureUsages::RENDER_ATTACHMENT;
        target.texture_descriptor.label = Some("mundus.lighting/reflection/planar_camera_target");
        let target = images.add(target);
        trace!(target_id = ?target.id(), ?size, bytes, "admit planar target");
        state.producer = Some(MirrorProducer {
            camera: None,
            target,
            size,
            lease,
        });
    }
    if generation_changed {
        state.generation += 1;
        state.owner = Some(owner);
    }
    let producer = state.producer.as_mut().expect("installed mirror target");
    let mirror = *producer.camera.get_or_insert_with(|| {
        if !resize {
            trace!(target_id = ?producer.target.id(), "reuse planar target");
        }
        let mut camera3d = Camera3d::default();
        camera3d.depth_texture_usages.0 |= TextureUsages::TEXTURE_BINDING.bits();
        let mut camera = commands.spawn((
            WaterMirror,
            camera3d,
            Camera {
                order: -2,
                ..default()
            },
            Hdr,
            DepthPrepass,
            Msaa::Off,
            Tonemapping::None,
            NoIndirectDrawing,
            bevy_grass::NoGrass,
            RenderTarget::Image(producer.target.clone().into()),
        ));
        if stream.static_mesh_batch_deferred {
            camera.insert(DeferredPrepass);
        }
        camera.id()
    });
    let link = PlanarWaterLink {
        eye,
        mirror,
        eye_target,
        mirror_target: producer.target.id(),
        revision: state.generation,
        plane_height: height,
    };
    let mut capture = commands.entity(mirror);
    if generation_changed || exterior.is_changed() {
        if exterior
            .water
            .is_some_and(|w| w.planar_shared_directional_shadows)
        {
            capture.insert(bevy::pbr::ShareDirectionalCascades);
        } else {
            capture.remove::<bevy::pbr::ShareDirectionalCascades>();
        }
        if exterior.water.is_some_and(|w| w.planar_surface_shadows) {
            capture.insert(bevy::pbr::PlanarSurfaceShadows);
        } else {
            capture.remove::<bevy::pbr::PlanarSurfaceShadows>();
        }
        if let Some(budget) = exterior.water.and_then(|w| w.planar_shadow_retention) {
            let census = exterior.water.and_then(|w| w.planar_shadow_census);
            if state
                .depth
                .as_ref()
                .is_none_or(|(old, old_census, _)| (*old, *old_census) != (budget, census))
            {
                let limit = budget.max_bytes.get();
                let us = budget.max_copy_us.get();
                let ns = budget.estimated_copy_ns_per_kib.get();
                let mut depth = match &state.depth {
                    Some((_, _, old)) => old.rebudget(limit, us, ns),
                    None => bevy::pbr::PlanarDepthRetention::new(limit, us, ns),
                };
                if let Some(census) = census {
                    depth = depth.with_census::<bevy_wilderness::streamed::SurfaceMaterial>(
                        std::time::Duration::from_millis(census.delay_ms),
                        std::time::Duration::from_micros(u64::from(census.max_cpu_us.get())),
                    );
                }
                state.depth = Some((budget, census, depth));
            }
            capture.insert(state.depth.as_ref().unwrap().2.clone());
        } else {
            capture.remove::<bevy::pbr::PlanarDepthRetention>();
        }
        if let Some(water) = exterior.water
            && let Some(limit) = water.planar_donor_bounds_us
        {
            capture.insert(bevy::pbr::PlanarDonorBudget {
                max_cpu_us: limit.get(),
                sealed_surfaces: water.planar_sealed_terrain_bounds,
            });
        } else {
            capture.remove::<bevy::pbr::PlanarDonorBudget>();
        }
    }
    if exterior
        .water
        .is_none_or(|w| w.planar_shadow_retention.is_none())
        && let Some((_, _, depth)) = &state.depth
    {
        depth.retire();
    }
    if generation_changed || transform.is_changed() || projection.is_changed() {
        capture.insert((
            pose,
            Projection::Perspective(clipped),
            stream.layers(&pilot.space),
        ));
    }
    if generation_changed || exposure.is_changed() {
        capture.insert(*exposure);
    }
    if let Some(environment) = environment {
        if generation_changed || environment.is_changed() {
            capture.insert((*environment).clone());
        }
    } else {
        capture.remove::<EnvironmentMapLight>();
    }
    if generation_changed {
        info!(
            "water mirror generation={} root={:?} extent={}x{} plane_m={height}",
            state.generation, room.0, size.x, size.y
        );
        capture.insert(PlanarWaterCapture(link));
    }
    if old.is_none_or(|r| r.0 != link) {
        commands.entity(eye).insert(PlanarWaterReceiver(link));
    }
}

fn advance_target_epoch(mut epoch: ResMut<PlanarTargetEpoch>) {
    epoch.0 = epoch.0.wrapping_add(1);
}

fn withdraw_recovered_targets(world: &mut World, extracted: &mut ExtractedAssets<GpuImage>) {
    world.resource_scope(|world, mut mirror: Mut<Mirror>| {
        if let Some(owner) = mirror.owner.take()
            && let Ok(mut eye) = world.get_entity_mut(owner.eye)
        {
            eye.remove::<PlanarWaterReceiver>();
        }
        if let Some((_, _, depth)) = mirror.depth.take() {
            depth.retire();
        }
        if let Some(producer) = mirror.producer.take() {
            if let Some(camera) = producer.camera {
                world.despawn(camera);
            }
            world.resource_mut::<Assets<Image>>().remove(producer.target.id());
            trace!(target_id = ?producer.target.id(), reason = "device recovery", "retire planar target");
            mirror.retired_targets.push(producer.retire());
            mirror.budget_denied = true;
        }
        // Bevy may already have extracted the old descriptors. Finish
        // their usual retirement; setup for the new device requires fresh admission.
        for target in &mirror.retired_targets {
            extracted.extracted.retain(|(id, _)| *id != target.id);
            extracted.added.remove(&target.id);
            extracted.modified.remove(&target.id);
        }
    });
}

fn observe_targets(
    mut world: ResMut<MainWorld>,
    images: Res<RenderAssets<GpuImage>>,
    mut extracted: ResMut<ExtractedAssets<GpuImage>>,
    queue: Res<RenderQueue>,
    epoch: Res<PlanarTargetEpoch>,
    mut seen_epoch: Local<Option<u64>>,
) {
    if seen_epoch
        .replace(epoch.0)
        .is_some_and(|previous| previous != epoch.0)
    {
        withdraw_recovered_targets(&mut world, &mut extracted);
    }
    let mut state = world.resource_mut::<Mirror>();
    if let Some(producer) = &mut state.producer
        && images.get(producer.target.id()).is_some()
    {
        producer.lease.confirm_upload(0, 0);
    }
    for index in (0..state.retired_targets.len()).rev() {
        let retired = &mut state.retired_targets[index];
        retired.unused_extracted |= extracted.removed.contains(&retired.id);
        if retired.unused_extracted && images.get(retired.id).is_none() {
            let retired = state.retired_targets.swap_remove(index);
            queue.on_submitted_work_done(move || {
                trace!(target_id = ?retired.id, "release planar target at queue completion");
                drop(retired.lease);
            });
        }
    }
}

// The aperture occupies layer zero and never enters this room-only view.
// Water shares room layers for lighting, but cannot enter the mirror's draw
// list. The viewer's water meshes all use normal CPU visibility extraction.
fn exclude_water(
    mut views: Query<&mut VisibleEntities, With<WaterMirror>>,
    water: Query<(), With<MeshMaterial3d<StandardWaterMaterial>>>,
) {
    for mut visible in &mut views {
        visible
            .get_mut(TypeId::of::<Mesh3d>())
            .retain(|entity| !water.contains(*entity));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::SubjectBounds;

    #[test]
    fn device_recovery_withdraws_owned_target_and_preserves_retirement_charge() {
        let mut app = App::new();
        crate::memory::install(
            &mut app,
            crate::memory::Settings {
                streaming_limit_bytes: std::num::NonZeroU64::new(64),
                ..default()
            },
        );
        let account = app
            .world()
            .resource::<Memory>()
            .account(Consumer::Reflection, BackingKind::Dedicated);
        let world = app.world_mut();
        world.init_resource::<Assets<Image>>();
        let image = Image::new_uninit(
            Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            TextureFormat::Rgba16Float,
            RenderAssetUsages::default(),
        );
        let target = world.resource_mut::<Assets<Image>>().add(image.clone());
        let unrelated = world.resource_mut::<Assets<Image>>().add(image.clone());
        let id = target.id();
        let camera = world.spawn_empty().id();
        let eye = world.spawn_empty().id();
        let owner = MirrorOwner {
            room: (eye, 0, 0),
            eye,
            target: WaterEyeTarget::Window(eye),
            crossing: 0,
            plane: 0,
        };
        world
            .entity_mut(eye)
            .insert(PlanarWaterReceiver(PlanarWaterLink {
                eye,
                mirror: camera,
                eye_target: owner.target,
                mirror_target: id,
                revision: 1,
                plane_height: 0.0,
            }));
        let mut mirror = Mirror::new(account.clone(), false);
        let mut lease = account.reserve(32).unwrap();
        lease.confirm_upload(0, 0);
        mirror.owner = Some(owner);
        mirror.producer = Some(MirrorProducer {
            camera: Some(camera),
            target,
            size: UVec2::splat(2),
            lease,
        });
        world.insert_resource(mirror);

        let mut extracted = ExtractedAssets::<GpuImage>::default();
        extracted
            .extracted
            .extend([(id, image.clone()), (unrelated.id(), image)]);
        extracted.added.extend([id, unrelated.id()]);
        extracted.modified.insert(id);
        withdraw_recovered_targets(world, &mut extracted);

        assert!(world.get_entity(camera).is_err());
        assert!(world.get::<PlanarWaterReceiver>(eye).is_none());
        assert!(world.resource::<Assets<Image>>().get(id).is_none());
        let mirror = world.resource::<Mirror>();
        assert!(mirror.producer.is_none() && mirror.owner.is_none());
        assert!(mirror.budget_denied);
        assert_eq!(mirror.retired_targets.len(), 1);
        assert_eq!(mirror.retired_targets[0].id, id);
        assert!(!mirror.retired_targets[0].unused_extracted);
        assert!(account.reserve(40).is_none());
        assert_eq!(extracted.extracted.len(), 1);
        assert_eq!(extracted.extracted[0].0, unrelated.id());
        assert!(extracted.added.contains(&unrelated.id()));
        assert!(!extracted.added.contains(&id) && !extracted.modified.contains(&id));
    }

    #[test]
    fn sloped_receivers_keep_bounds_and_match_no_horizontal_capture() {
        let vertices = [[-1., 3., -4.], [1., 3., -4.], [1., 3., -8.]];
        let flat = WaterBounds::from_vertices(&vertices).unwrap();
        assert_eq!(flat.horizontal_height, Some(3.));
        let mut slope = vertices;
        slope[1][1] = 3.125;
        assert!(
            WaterBounds::from_vertices(&slope)
                .unwrap()
                .horizontal_height
                .is_none()
        );
    }

    #[test]
    fn offscreen_donor_requires_the_reflected_lod_volume() {
        let size = UVec2::new(512, 384);
        let eye = Transform::from_xyz(0., 2., 6.).looking_at(Vec3::ZERO, Vec3::Y);
        let projection = PerspectiveProjection {
            aspect_ratio: 4. / 3.,
            ..default()
        };
        let (mirror, _) = bevy_water::horizontal_mirror(eye, &projection, 0.).unwrap();
        let donor = SubjectBounds::authored_mesh(
            Transform::IDENTITY,
            mundus_world::Bounds {
                min: [1.2, 5.8, -7.1],
                max: [1.6, 6.2, -6.9],
            },
        );
        let primary = TextureView::main(eye, size);
        let reflected = TextureView::reflected(mirror, size / 2, projection.fov, 0.);
        assert!(primary.pixels(&donor).is_none());
        assert!(reflected.pixels(&donor).is_some_and(|n| n > 0));
        assert_eq!(eye.translation.xz(), mirror.translation.xz());
        let below = SubjectBounds::authored_mesh(
            Transform::IDENTITY,
            mundus_world::Bounds {
                min: [1.2, -2., -7.1],
                max: [1.6, -1., -6.9],
            },
        );
        assert_eq!(reflected.pixels(&below), None);
        assert!(bevy_water::horizontal_mirror(eye, &projection, 2.1).is_none());
    }
}

pub(crate) fn eye_target(target: &RenderTarget, primary: Option<Entity>) -> Option<WaterEyeTarget> {
    normalized_eye_target(&target.normalize(primary)?)
}

fn normalized_eye_target(target: &bevy::camera::NormalizedRenderTarget) -> Option<WaterEyeTarget> {
    use bevy::camera::NormalizedRenderTarget;
    match target {
        NormalizedRenderTarget::Image(image) => Some(WaterEyeTarget::Image(image.handle.id())),
        NormalizedRenderTarget::Window(window) => Some(WaterEyeTarget::Window(window.entity())),
        _ => None,
    }
}
