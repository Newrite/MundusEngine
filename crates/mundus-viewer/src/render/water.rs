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
    room: Option<((Entity, u64, u64), u32)>,
    generation: u64,
}

#[derive(Resource, Default)]
pub(crate) struct Mirror {
    pub demand: Option<TextureView>,
    producer: Option<(Entity, Handle<Image>, UVec2)>,
    depth: Option<(
        crate::config::MirrorShadowRetention,
        Option<crate::config::MirrorShadowCensus>,
        bevy::pbr::PlanarDepthRetention,
    )>,
    // An Entity includes its generation. The room root changes on readmission,
    // even if the new space occupies exactly the same coordinates.
    owner: Option<(Entity, u64, u32)>,
    generation: u64,
}

pub(crate) fn install(app: &mut App, water: ExteriorWater) {
    app.add_plugins(OpaqueSnapshotPlugin);
    if water.screen_reflections {
        app.add_systems(Update, screen.after(super::update_views));
    }
    if water.planar_height_meters.is_some() {
        app.init_resource::<Mirror>()
            .add_systems(
                Update,
                update
                    .after(super::update_views)
                    .before(crate::stream::update_placement_demand),
            )
            .add_systems(
                PostUpdate,
                exclude_water.after(VisibilitySystems::CheckVisibility),
            );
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
    let owner = room.map(|room| (room, pilot.crossings));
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

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn update(
    mut commands: Commands,
    mut state: ResMut<Mirror>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    main: Single<
        (
            Entity,
            Ref<Transform>,
            Ref<Projection>,
            &Camera,
            Ref<Exposure>,
            Option<Ref<EnvironmentMapLight>>,
            Option<&PlanarWaterReceiver>,
        ),
        With<MainEye>,
    >,
    patches: Query<(&WaterBounds, &RenderLayers, &ChildOf)>,
    exterior: Res<crate::config::ExteriorView>,
    mut images: ResMut<Assets<Image>>,
) {
    let (eye, transform, projection, camera, exposure, environment, old) = main.into_inner();
    let (window, surface) = *window;
    let layers = stream.layers(&pilot.space);
    let viewport = camera
        .viewport
        .as_ref()
        .map_or(surface.physical_size(), |v| v.physical_size);
    let size = UVec2::new(viewport.x.div_ceil(2), viewport.y.div_ceil(2));
    let visible = || {
        let Projection::Perspective(projection) = &*projection else {
            return None;
        };
        if !camera.is_active || size.min_element() == 0 {
            return None;
        }
        let frustum = projection.compute_frustum(&GlobalTransform::from(*transform));
        let height = exterior.water?.planar_height_meters?;
        let (_, _, root) = patches.iter().find(|(p, l, _)| {
            p.horizontal_height == Some(height)
                && l.intersects(&layers)
                && frustum.intersects_obb_identity(&p.bounds)
        })?;
        let (pose, clipped) = bevy_water::horizontal_mirror(*transform, projection, height)?;
        Some((root.parent(), pose, clipped, height))
    };
    let Some((root, pose, clipped, height)) = visible() else {
        state.demand = None;
        if let Some((_, _, depth)) = &state.depth {
            depth.retire();
        }
        if state.owner.take().is_some() {
            commands.entity(eye).remove::<PlanarWaterReceiver>();
            if let Some((entity, _, _)) = &state.producer {
                commands.entity(*entity).despawn();
            }
            state.producer = None;
        }
        return;
    };
    // Horizontal reflection preserves XZ exactly. Both terrain residency and
    // placement pages use XZ and the main far range. Oriented mesh/texture
    // LOD additionally needs the clipped half-resolution reflected view.
    state.demand = Some(TextureView::reflected(pose, size, clipped.fov, height));
    let owner = (root, stream.room_revision(&pilot.space), pilot.crossings);
    let resize = state
        .producer
        .as_ref()
        .is_none_or(|(_, _, extent)| *extent != size);
    let generation_changed = resize || state.owner != Some(owner);
    if generation_changed {
        state.generation += 1;
        state.owner = Some(owner);
    }
    if resize {
        if let Some((old, _, _)) = state.producer.take() {
            commands.entity(old).despawn();
        }
        let mut target = Image::new_target_texture(
            size.x,
            size.y,
            TextureFormat::Rgba16Float,
            None,
        );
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
        state.producer = Some((camera.id(), target, size));
    }
    let (mirror, target, _) = state.producer.as_ref().expect("installed mirror target");
    let mirror = *mirror;
    let link = PlanarWaterLink {
        eye,
        mirror,
        eye_target: WaterEyeTarget::Window(window),
        mirror_target: target.id(),
        revision: state.generation,
        plane_height: height,
    };
    let mut capture = commands.entity(mirror);
    if resize || exterior.is_changed() {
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
                    depth = depth.with_census(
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
        if let Some(limit) = exterior.water.and_then(|w| w.planar_donor_bounds_us) {
            capture.insert(bevy::pbr::PlanarDonorBudget {
                max_cpu_us: limit.get(),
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
        capture.insert((pose, Projection::Perspective(clipped), layers));
    }
    if resize || exposure.is_changed() {
        capture.insert(*exposure);
    }
    if let Some(environment) = environment {
        if resize || environment.is_changed() {
            capture.insert((*environment).clone());
        }
    } else {
        capture.remove::<EnvironmentMapLight>();
    }
    if generation_changed {
        info!(
            "water mirror generation={} root={root:?} extent={}x{} plane_m={height}",
            state.generation, size.x, size.y
        );
        capture.insert(PlanarWaterCapture(link));
    }
    // Both camera centers have the same horizontal page footprint. Withhold
    // publication while its source room or placement/terrain pages are unknown.
    let covered = stream.ready(&pilot.space);
    if !covered {
        if old.is_some() {
            commands.entity(eye).remove::<PlanarWaterReceiver>();
        }
    } else if old.is_none_or(|r| r.0 != link) {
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
