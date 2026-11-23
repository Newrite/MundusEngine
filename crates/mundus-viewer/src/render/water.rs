//! One horizontal water plane per main eye. The mirror owns its target and the
//! receiver samples only an opaque export written earlier in the same render graph.
use super::MainEye;
use crate::{Pilot, config::ExteriorWater, stream::Stream, texture::TextureView};
use bevy::{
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
        render_resource::{TextureFormat, TextureUsages},
        view::{NoIndirectDrawing, Tonemapping},
    },
    window::PrimaryWindow,
};
use bevy_water::water::material::StandardWaterMaterial;
use std::any::TypeId;

mod visibility_probe;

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

#[derive(Default)]
struct ScreenOwner {
    room: Option<((Entity, u64, u64), u32, bool)>,
    generation: u64,
}

#[derive(Resource, Default)]
pub(crate) struct Mirror {
    request: Option<MirrorRequest>,
    producer: Option<(Entity, Handle<Image>, UVec2)>,
    depth: Option<(
        crate::config::MirrorShadowRetention,
        Option<crate::config::MirrorShadowCensus>,
        bevy::pbr::PlanarDepthRetention,
    )>,
    // An Entity includes its generation. The room root changes on readmission,
    // even if the new space occupies exactly the same coordinates.
    owner: Option<MirrorOwner>,
    generation: u64,
    forward_capture: bool,
}

impl Mirror {
    pub(crate) fn demand(&self) -> Option<&TextureView> {
        self.request.as_ref().map(|request| &request.demand)
    }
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

pub(crate) fn install(app: &mut App, water: ExteriorWater) {
    app.add_plugins(OpaqueSnapshotPlugin);
    if water.screen_reflections {
        app.add_systems(Update, screen.after(crate::terrain::update));
    }
    if water.planar_height_meters.is_some() {
        visibility_probe::install(app);
        app.init_resource::<Mirror>()
            .add_systems(
                Update,
                (
                    update_demand
                        .after(super::update_views)
                        .before(crate::stream::update_placement_demand),
                    update_capture
                        .after(update_demand)
                        .after(crate::terrain::update),
                ),
            )
            .add_systems(
                PostUpdate,
                exclude_water.after(VisibilitySystems::CheckVisibility),
            );
    }
}

mod view_lods;

pub(crate) fn enable_forward_capture(app: &mut App, authored_lods: bool) {
    if authored_lods {
        view_lods::install(app);
    }
    app.world_mut().resource_mut::<Mirror>().forward_capture = true;
    bevy::pbr::install_planar_forward_capture::<bevy_wilderness::streamed::SurfaceMaterial>(app);
}

pub(crate) fn enable_stock_lods(app: &mut App, apply: bool) {
    view_lods::install(app);
    bevy::pbr::install_stock_planar_lods(app, apply);
}

#[derive(Default)]
pub(crate) struct ForwardCapturePolicy {
    pub enabled: bool,
    pub authored_lods: bool,
    pub stock_authored_lods: Option<bool>,
}

pub(crate) fn forward_capture_policy(
    world: &mundus_vfs::Vfs,
) -> Result<ForwardCapturePolicy, Box<dyn std::error::Error>> {
    use mundus_vfs::{Mount, Vfs};
    use std::{io, path::PathBuf};

    const KEY: &str = "settings/planar-forward-capture.json";
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Policy {
        version: u32,
        enabled: bool,
        #[serde(default)]
        authored_lods: bool,
        stock_authored_lods: Option<bool>,
    }

    // A proof settings pack does not change the mounted world input stamp.
    let probe = std::env::var_os("MUNDUS_PLANAR_FORWARD_POLICY_PACK").map(PathBuf::from)
        .map(|path| Mount::packed(&path).map(|mount| Vfs::new(vec![mount]))).transpose()?;
    let bytes = match probe.as_ref().unwrap_or(world).read(KEY) {
        Ok(bytes) => bytes,
        Err(error) if probe.is_none() && error.kind() == io::ErrorKind::NotFound => {
            return Ok(ForwardCapturePolicy::default());
        }
        Err(error) => return Err(error.into()),
    };
    let policy: Policy = serde_json::from_slice(&bytes)?;
    if policy.version != 1 {
        return Err(format!("unsupported {KEY} version {}", policy.version).into());
    }
    if policy.authored_lods && !policy.enabled {
        return Err("planar authored LODs require the verified forward capture".into());
    }
    if policy.stock_authored_lods.is_some() && policy.enabled {
        return Err("stock planar LODs require the stock producer".into());
    }
    Ok(ForwardCapturePolicy {
        enabled: policy.enabled,
        authored_lods: policy.authored_lods,
        stock_authored_lods: policy.stock_authored_lods,
    })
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
    window: Single<&Window, With<PrimaryWindow>>,
    pilot: Res<Pilot>,
    exterior: Res<crate::config::ExteriorView>,
    mut ownership: Local<ScreenOwner>,
) {
    let (entity, transform, projection, camera, old) = *main;
    let layers = stream.layers(&pilot.space);
    let size = camera
        .viewport
        .as_ref()
        .map_or(window.physical_size(), |v| v.physical_size);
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

fn update_demand(
    mut state: ResMut<Mirror>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    window: Single<&Window, With<PrimaryWindow>>,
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
            .map_or(window.physical_size(), |v| v.physical_size);
        let size = UVec2::new(viewport.x.div_ceil(2), viewport.y.div_ceil(2));
        if !camera.is_active || size.min_element() == 0 {
            return None;
        }
        let frustum = projection.compute_frustum(&GlobalTransform::from(*transform));
        let height = exterior.water?.planar_height_meters?;
        let (root, _, _) = stream.reflection_room(&pilot.space)?;
        let layers = stream.layers(&pilot.space);
        patches.iter().find(|(p, l, child)| {
            child.parent() == root
                && p.horizontal_height == Some(height)
                && l.intersects(&layers)
                && frustum.intersects_obb_identity(&p.bounds)
        })?;
        let (pose, projection) = bevy_water::horizontal_mirror(*transform, projection, height)?;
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
    window: Single<Entity, With<PrimaryWindow>>,
    main: Single<
        (
            Entity,
            Ref<Transform>,
            Ref<Projection>,
            Ref<Exposure>,
            Option<Ref<EnvironmentMapLight>>,
            Option<&PlanarWaterReceiver>,
        ),
        With<MainEye>,
    >,
    mut cameras: Query<&mut Camera, (With<WaterMirror>, Without<MainEye>)>,
    exterior: Res<crate::config::ExteriorView>,
    mut images: ResMut<Assets<Image>>,
) {
    let (eye, transform, projection, exposure, environment, old) = main.into_inner();
    let request = state.request.as_ref();
    let room = request.and_then(|request| {
        stream
            .planar_source_room(&pilot.space, eye, &terrain, request.pose.translation)
            .filter(|room| room.0 == request.root)
    });
    let (Some(request), Some(room)) = (request, room) else {
        let visible = request.is_some();
        state.owner = None;
        if let Some((_, _, depth)) = &state.depth {
            depth.retire();
        }
        if old.is_some() {
            commands.entity(eye).remove::<PlanarWaterReceiver>();
        }
        if visible {
            if let Some((entity, _, _)) = &state.producer
                && let Ok(mut camera) = cameras.get_mut(*entity)
                && camera.is_active
            {
                camera.is_active = false;
                commands.entity(*entity).remove::<PlanarWaterCapture>();
            }
        } else if let Some((entity, _, _)) = state.producer.take() {
            commands.entity(entity).despawn();
        }
        return;
    };
    let (pose, clipped, size, height) = (
        request.pose,
        request.projection.clone(),
        request.size,
        request.height,
    );
    let eye_target = WaterEyeTarget::Window(*window);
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
        .is_none_or(|(_, _, extent)| *extent != size);
    let generation_changed = resize || state.owner.as_ref() != Some(&owner);
    if generation_changed {
        state.generation += 1;
        state.owner = Some(owner);
    }
    if resize {
        if let Some((old, _, _)) = state.producer.take() {
            commands.entity(old).despawn();
        }
        let mut target =
            Image::new_target_texture(size.x, size.y, TextureFormat::Rgba16Float, None);
        target.texture_descriptor.label = Some("mundus.lighting/reflection/planar_camera_target");
        let target = images.add(target);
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
            RenderTarget::Image(target.clone().into()),
        ));
        if stream.static_mesh_batch_deferred {
            camera.insert(DeferredPrepass);
        }
        if state.forward_capture {
            camera.insert(bevy::pbr::RequestPlanarForwardCapture);
        }
        state.producer = Some((camera.id(), target, size));
    }
    let (mirror, target, _) = state.producer.as_ref().expect("installed mirror target");
    let mirror = *mirror;
    if !resize
        && let Ok(mut camera) = cameras.get_mut(mirror)
        && !camera.is_active
    {
        camera.is_active = true;
    }
    let link = PlanarWaterLink {
        eye,
        mirror,
        eye_target,
        mirror_target: target.id(),
        revision: state.generation,
        plane_height: height,
    };
    let mut capture = commands.entity(mirror);
    if generation_changed || exterior.is_changed() {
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
