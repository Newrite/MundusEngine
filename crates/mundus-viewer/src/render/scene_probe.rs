//! Local reflection capture for fully resident rooms with forward primitives.
//! Paged rooms require all stock draws, including those outside the main view.
use super::{Aperture, MainEye};
use crate::{
    Pilot,
    stream::{LocalProbeHold, Stream},
};
use bevy::ecs::system::SystemParam;
use bevy::{
    camera::{
        Exposure, Hdr, RenderTarget,
        visibility::{VisibilitySystems, VisibleEntities},
    },
    light::{
        AtmosphereEnvironmentMapLight, CascadeShadowConfig, DirectionalLightShadowMap,
        EnvironmentMapLight, GeneratedEnvironmentMapLight, GlobalAmbientLight, LightProbe, Skybox,
    },
    pbr::{
        RetireSceneCube, SceneCubeCapturePlugin, SceneCubeEye, SceneCubeFace, SceneCubeGeneration,
    },
    prelude::*,
    render::{
        render_resource::*,
        renderer::{RenderAdapter, RenderDevice},
        view::{NoIndirectDrawing, Tonemapping},
    },
};
use bevy_water::water::material::StandardWaterMaterial;
use mundus_vfs::Vfs;
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    any::TypeId,
    error::Error,
    io,
    time::{Duration, Instant},
};

const SITE: &str = "world/portal-lab/reflection-probe.json";
const QUALITY: &str = "settings/scene-reflections.json";

#[derive(Resource, Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    version: u32,
    space: String,
    center: [f32; 3],
    half_extent: [f32; 3],
    falloff_fraction: f32,
}

#[derive(Resource, Deserialize)]
#[serde(deny_unknown_fields)]
struct Quality {
    version: u32,
    face_pixels: u32,
    max_age_ms: u32,
    gpu_bytes: u64,
    frame_budget_us: u32,
    raster_ns_per_pixel: u32,
    raster_us_per_draw: u32,
    filter_ns_per_sample: u32,
}

fn read<T: DeserializeOwned>(vfs: &Vfs, key: &str) -> Result<Option<T>, Box<dyn Error>> {
    match vfs.read(key) {
        Ok(data) if data.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') => Ok(Some(
            serde_json::from_slice(&data).map_err(|e| format!("invalid {key}: {e}"))?,
        )),
        Ok(_) => Err(format!("invalid {key}: expected an object").into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn install(app: &mut App, vfs: &Vfs) -> Result<(), Box<dyn Error>> {
    let Some(quality) = read::<Quality>(vfs, QUALITY)? else {
        return Ok(());
    };
    let Some(site) = read::<Site>(vfs, SITE)? else {
        return Ok(());
    };
    let extent = Vec3::from_array(site.half_extent);
    if !(0.0..=1.0).contains(&site.falloff_fraction)
        || site.version != 1
        || !app
            .world()
            .resource::<crate::SceneIndex>()
            .space(&site.space)
            .is_some_and(|space| space.bounds.contains(site.center))
        || !Vec3::from_array(site.center).is_finite()
        || !extent.is_finite()
        || extent.min_element() <= 0.
        || !(extent * 2.).is_finite()
        || quality.version != 1
        || !quality.face_pixels.is_power_of_two()
        || !(2..=8192).contains(&quality.face_pixels)
        || quality.max_age_ms == 0
        || quality.raster_ns_per_pixel == 0
        || quality.raster_us_per_draw == 0
        || quality.filter_ns_per_sample == 0
    {
        return Err("invalid scene reflection site or quality record v1".into());
    }
    app.insert_resource(site)
        .insert_resource(quality)
        .init_resource::<State>()
        .add_plugins(SceneCubeCapturePlugin)
        .add_systems(
            Update,
            update
                .after(super::update_views)
                .after(crate::environment::update),
        )
        .add_systems(
            PostUpdate,
            exclude_feedback.after(VisibilitySystems::CheckVisibility),
        );
    Ok(())
}

impl Quality {
    fn admits(&self, draws: usize, shadow_pixels: u64) -> bool {
        let edge = u64::from(self.face_pixels);
        let pixels = edge * edge;
        // Six HDR source faces, GGX and intermediate mip chains, diffuse,
        // two HDR view colors + depth + output, filter placeholders and uniforms.
        let mut side = edge;
        let mut mips = 0;
        let mut samples = 6 * 32 * 32 * 1024u64;
        let last = self.face_pixels.ilog2();
        for m in 0..=last {
            mips += side * side;
            samples += 6 * side * side * (32u64 << (4 * m / last));
            side /= 2;
        }
        let bytes = (8 * (6 * pixels + 12 * mips + 6 * 32 * 32) + 32 * pixels + 128 * 1024)
            .saturating_add(4u64.saturating_mul(shadow_pixels));
        let budget = u64::from(self.frame_budget_us);
        let raster_us = (pixels
            .saturating_add(shadow_pixels)
            .saturating_mul(u64::from(self.raster_ns_per_pixel)))
        .div_ceil(1000)
        .saturating_add((draws as u64).saturating_mul(u64::from(self.raster_us_per_draw)));
        let filter_us = samples
            .saturating_mul(u64::from(self.filter_ns_per_sample))
            .div_ceil(1000);
        bytes <= self.gpu_bytes && raster_us <= budget && filter_us <= budget
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Owner {
    root: Entity,
    placement_revision: u64,
    sun_revision: u64,
    page_revision: Option<u64>,
    eye: Entity,
    crossings: u32,
    lighting: u64,
    sky: Option<[AssetId<Image>; 2]>,
}

enum Stage {
    Face {
        entity: Entity,
        target: Handle<Image>,
        face: u8,
    },
    Filter(Entity),
    Live(Entity),
}

/// Immutable producer identity of the face camera for this request.
#[derive(Component)]
pub(crate) struct CaptureOwner {
    pub(crate) eye: Entity,
    pub(crate) generation: u64,
}

struct Job {
    owner: Owner,
    generation: SceneCubeGeneration,
    began: Instant,
    id: u64,
    stage: Stage,
}

#[derive(Resource, Default)]
pub(crate) struct State {
    job: Option<Job>,
    retiring: Option<(Entity, RetireSceneCube)>,
    serial: u64,
    lighting: u64,
    lights: usize,
    hold: Option<&'static str>,
}

#[derive(SystemParam)]
struct SourceChanges<'w, 's> {
    lights: Query<
        'w,
        's,
        (
            Ref<'static, DirectionalLight>,
            Ref<'static, Transform>,
            Ref<'static, CascadeShadowConfig>,
        ),
    >,
    shadow_map: Res<'w, DirectionalLightShadowMap>,
    ambient: Res<'w, GlobalAmbientLight>,
    materials: MessageReader<'w, 's, AssetEvent<StandardMaterial>>,
    meshes: MessageReader<'w, 's, AssetEvent<Mesh>>,
    images: MessageReader<'w, 's, AssetEvent<Image>>,
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn update(
    mut commands: Commands,
    mut state: ResMut<State>,
    site: Res<Site>,
    quality: Res<Quality>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    mut images: ResMut<Assets<Image>>,
    eye: Single<
        (
            Entity,
            &Transform,
            &Camera,
            Option<Ref<EnvironmentMapLight>>,
            Has<AtmosphereEnvironmentMapLight>,
        ),
        With<MainEye>,
    >,
    generated: Query<&EnvironmentMapLight, With<GeneratedEnvironmentMapLight>>,
    changes: SourceChanges,
    device: Option<Res<RenderDevice>>,
    adapter: Option<Res<RenderAdapter>>,
    mut supported: Local<Option<bool>>,
) {
    let (eye, pose, camera, sky, dynamic_sky) = &*eye;
    let (Some(device), Some(adapter)) = (device, adapter) else {
        return;
    };
    if !*supported.get_or_insert_with(|| bevy::pbr::scene_cube_supported(&device, &adapter))
        || quality.face_pixels > device.limits().max_texture_dimension_2d
    {
        if state.hold != Some("unsupported device") {
            info!("local reflection disabled on this device or face extent");
            state.hold = Some("unsupported device");
        }
        return;
    }
    let SourceChanges {
        lights,
        shadow_map,
        ambient,
        mut materials,
        mut meshes,
        images: mut image_changes,
    } = changes;
    let sky_ids = sky
        .as_ref()
        .map(|map| [map.diffuse_map.id(), map.specular_map.id()]);
    let sky_changed = image_changes.read().any(|event| match event {
        AssetEvent::Modified { id } | AssetEvent::Removed { id } => {
            sky_ids.is_some_and(|ids| ids.contains(id))
        }
        _ => false,
    });
    let material_changed = materials
        .read()
        .any(|e| matches!(e, AssetEvent::Modified { .. } | AssetEvent::Removed { .. }));
    let mesh_changed = meshes
        .read()
        .any(|e| matches!(e, AssetEvent::Modified { .. } | AssetEvent::Removed { .. }));
    let mut shadow_pixels = 0u64;
    let mut light_changed = false;
    let mut light_count = 0;
    for (light, pose, cascades) in &lights {
        light_count += 1;
        light_changed |= light.is_changed() || pose.is_changed() || cascades.is_changed();
        if light.shadow_maps_enabled {
            shadow_pixels = shadow_pixels.saturating_add(
                (shadow_map.size as u64)
                    .pow(2)
                    .saturating_mul(cascades.bounds.len() as u64),
            );
        }
    }
    if light_changed
        || ambient.is_changed()
        || sky_changed
        || light_count != state.lights
        || shadow_map.is_changed()
        || material_changed
        || mesh_changed
        || sky.as_ref().is_some_and(|s| s.is_changed())
    {
        state.lighting += 1;
    }
    state.lights = light_count;
    if let Some((fence, complete)) = &state.retiring {
        if !complete.complete() {
            return;
        }
        commands.entity(*fence).despawn();
        state.retiring = None;
    }

    let center = Vec3::from_array(site.center);
    let half = Vec3::from_array(site.half_extent);
    let admitted = if pilot.space != site.space
        || !camera.is_active
        || !(pose.translation - center).abs().cmple(half).all()
    {
        Err("outside site or inactive eye")
    } else if *dynamic_sky || stream.static_mesh_batch_deferred {
        Err("dynamic sky or deferred donor")
    } else {
        stream
            .local_probe_room(&site.space, *eye, |draws| {
                quality.admits(draws, shadow_pixels)
            })
            .map_err(|hold| match hold {
                LocalProbeHold::Coverage => "waiting for full forward primitive coverage",
                LocalProbeHold::Budget => "estimated time or memory exceeds budget",
            })
            .map(|room| Owner {
                root: room.root,
                placement_revision: room.placement_revision,
                sun_revision: room.sun_revision,
                page_revision: room.page_revision,
                eye: *eye,
                crossings: pilot.crossings,
                lighting: state.lighting,
                sky: sky_ids,
            })
    };
    let hold = admitted.as_ref().err().copied();
    if hold != state.hold {
        state.hold = hold;
        if let Some(reason) = hold {
            info!(reason, "local reflection using environment fallback");
        }
    }
    let demand = admitted.ok();
    if state.job.as_ref().is_some_and(|job| {
        Some(job.owner) != demand
            || job.began.elapsed() >= Duration::from_millis(u64::from(quality.max_age_ms))
    }) {
        let job = state.job.take().unwrap();
        let id = match job.stage {
            Stage::Face { entity, .. } | Stage::Filter(entity) | Stage::Live(entity) => entity,
        };
        commands.entity(id).despawn();
        let fence = RetireSceneCube::default();
        let e = commands.spawn(fence.clone()).id();
        state.retiring = Some((e, fence));
        info!(
            generation = job.id,
            age_ms = job.began.elapsed().as_millis() as u64,
            "local reflection retired"
        );
        return;
    }
    let Some(owner) = demand else {
        return;
    };
    let layers = stream.layers(&site.space);
    let size = quality.face_pixels;
    let Some(job) = &mut state.job else {
        let generation =
            SceneCubeGeneration::allocate(&mut images, size, center, crate::portal::MAIN_NEAR)
                .expect("validated cubemap size");
        let mut target = Image::new_target_texture(size, size, TextureFormat::Rgba16Float, None);
        target.texture_descriptor.label = Some("mundus.lighting/environment/face_target");
        let target = images.add(target);
        let capture = SceneCubeFace {
            generation: generation.clone(),
            face: 0,
            needs_sky: sky.is_some(),
            target: target.id(),
        };
        let mut cam = commands.spawn((
            Camera3d::default(),
            Camera {
                order: -3,
                clear_color: ClearColorConfig::Custom(Color::BLACK),
                ..default()
            },
            RenderTarget::Image(target.clone().into()),
            Hdr,
            Msaa::Off,
            Tonemapping::None,
            NoIndirectDrawing,
            bevy_grass::NoGrass,
            Projection::Perspective(generation.projection()),
            Exposure {
                ev100: -1.2_f32.log2(),
            },
            capture.pose().unwrap(),
            layers,
            capture,
        ));
        if let Some(sky) = sky {
            cam.insert((
                (**sky).clone(),
                Skybox {
                    image: Some(sky.specular_map.clone()),
                    brightness: sky.intensity,
                    rotation: sky.rotation,
                },
            ));
        }
        state.serial += 1;
        let id = state.serial;
        let entity = cam
            .insert(CaptureOwner {
                eye: owner.eye,
                generation: id,
            })
            .id();
        state.job = Some(Job {
            owner,
            generation,
            began: Instant::now(),
            id,
            stage: Stage::Face {
                entity,
                target,
                face: 0,
            },
        });
        info!(
            generation = id,
            face_pixels = size,
            "local reflection admitted"
        );
        return;
    };
    match &mut job.stage {
        Stage::Face {
            entity,
            target,
            face,
        } => {
            if job.generation.faces_complete() & (1 << *face) == 0 {
                return;
            }
            if *face < 5 {
                *face += 1;
                let capture = SceneCubeFace {
                    generation: job.generation.clone(),
                    face: *face,
                    needs_sky: sky.is_some(),
                    target: target.id(),
                };
                commands
                    .entity(*entity)
                    .insert((capture.pose().unwrap(), capture));
            } else {
                commands.entity(*entity).despawn();
                let generator = commands
                    .spawn((
                        job.generation.clone(),
                        GeneratedEnvironmentMapLight {
                            environment_map: job.generation.source().clone(),
                            intensity: 1.,
                            rotation: Quat::IDENTITY,
                            affects_lightmapped_mesh_diffuse: false,
                        },
                    ))
                    .id();
                job.stage = Stage::Filter(generator);
            }
        }
        Stage::Filter(entity) if job.generation.published() => {
            let Ok(map) = generated.get(*entity) else {
                return;
            };
            let probe = commands
                .spawn((
                    LightProbe {
                        falloff: Vec3::splat(site.falloff_fraction),
                    },
                    map.clone(),
                    SceneCubeEye(owner.eye),
                    layers,
                    Transform::from_translation(center).with_scale(2. * half),
                ))
                .id();
            commands.entity(*entity).despawn();
            job.stage = Stage::Live(probe);
            info!(
                generation = job.id,
                age_ms = job.began.elapsed().as_millis() as u64,
                faces = 6,
                mips = size.ilog2() + 1,
                "local reflection published"
            );
        }
        _ => {}
    }
}

fn exclude_feedback(
    mut views: Query<&mut VisibleEntities, With<SceneCubeFace>>,
    hidden: Query<
        (),
        Or<(
            With<MeshMaterial3d<StandardWaterMaterial>>,
            With<MeshMaterial3d<Aperture>>,
        )>,
    >,
) {
    for mut visible in &mut views {
        visible
            .get_mut(TypeId::of::<Mesh3d>())
            .retain(|entity| !hidden.contains(*entity));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_accounts_for_resolution_shadow_work_and_gpu_memory() {
        let mut q: Quality = serde_json::from_slice(include_bytes!(
            "../../../../data/scene-probe/settings/scene-reflections.json"
        ))
        .unwrap();
        assert!(q.admits(4, 0));
        assert!(!q.admits(4, 2048 * 2048));
        assert!(!q.admits(usize::MAX, 0));
        q.gpu_bytes = 1;
        assert!(!q.admits(4, 0));
        q.gpu_bytes = u64::MAX;
        q.face_pixels = 1024;
        assert!(!q.admits(4, 0));
    }
}
