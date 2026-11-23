//! A room-owned, static diffuse bounce field for admitted mounted and editor geometry.
mod albedo;
mod atlas;
pub(crate) mod authored;
mod deformed_skin;
pub(crate) mod editor_route;
pub(crate) use albedo::raster_caster;
pub(crate) mod environment;
mod exterior;
pub(crate) use direct_sun::proof as sun_route;
mod direct_sun;
mod gpu;
mod grass;
mod horizon;
mod raster_binding;
mod receiver;
mod retire;
mod scene;
mod spot;
pub(crate) mod timing;
mod view;

pub(crate) use deformed_skin::Probe as SkinPoseProbe;
pub(crate) use scene::MountedSkinScene;
pub(crate) use view::Published;

use crate::{Pilot, SceneIndex, render::MainEye, stream::Stream};
use bevy::{
    camera::visibility::RenderLayers,
    core_pipeline::schedule::camera_driver,
    light::IrradianceVolume,
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderStartup, RenderSystems,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        renderer::{RenderAdapter, RenderDevice, RenderGraph},
        settings::{WgpuSettings, WgpuSettingsPriority},
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
    transform::TransformSystems,
};
use mundus_vfs::Vfs;
use serde::Deserialize;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    grid: [u32; 3],
    rays_per_probe: u32,
    build_budget_us: u64,
    pub(super) gpu_budget_us: u64,
    /// Reuse comparable trace timing and combine the final timing and coverage readbacks.
    adaptive_trace_batches: bool,
    /// Trace the rays of one probe cooperatively and reduce each signed lobe in sample order.
    ray_workgroups: bool,
    /// Warm exclusive draw tickets for the latest demand while a valid field is held.
    prewarm_successor_pages: bool,
    /// Assemble one current editor manifest and allocate its private image while raster admission completes.
    prewarm_authored_scene: bool,
    geometry_bytes: u64,
    scene_read_bytes: u64,
    field_meters: f32,
    far_sun: bool,
    /// Per-phase elapsed time for current render grass owner and bounds checks.
    grass_clearance_budget_us: Option<std::num::NonZeroU32>,
    grass_owner_snapshot: bool,
    rigid_albedo_material: Option<String>,
    receiver: Option<receiver::Settings>,
    direct_sun: Option<direct_sun::Settings>,
    local_spot_id: Option<String>,
    spot_source_probe: bool,
    deformed_skin: Option<deformed_skin::Settings>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            grid: [6, 3, 6],
            rays_per_probe: 32,
            build_budget_us: 600,
            gpu_budget_us: 300,
            adaptive_trace_batches: false,
            ray_workgroups: false,
            prewarm_successor_pages: false,
            prewarm_authored_scene: false,
            geometry_bytes: 16 << 20,
            scene_read_bytes: 1 << 20,
            field_meters: 64.,
            far_sun: false,
            grass_clearance_budget_us: None,
            grass_owner_snapshot: false,
            rigid_albedo_material: None,
            receiver: None,
            direct_sun: None,
            local_spot_id: None,
            spot_source_probe: false,
            deformed_skin: None,
        }
    }
}

impl Settings {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        if self.deformed_skin.as_ref().is_some_and(|s| {
            s.space.is_empty()
                || s.placement.is_empty()
                || s.proof
                    .as_ref()
                    .is_some_and(|proof| !proof.held_seconds.is_finite())
        }) {
            return Err(
                "ray_irradiance deformed_skin requires space and placement IDs and a finite proof clock",
            );
        }
        if self.local_spot_id.as_ref().is_some_and(String::is_empty) {
            return Err("ray_irradiance local_spot_id must name an authored light");
        }
        if self.spot_source_probe
            && (self.local_spot_id.is_none()
                || !self.receiver.is_some_and(|r| {
                    r.hdr_deferred_probe && r.hdr_capture_phase_count.is_some_and(|n| n.get() == 8)
                }))
        {
            return Err("spot source proof needs a selected light and eight deferred HDR phases");
        }
        if self.direct_sun.is_some_and(|s| s.bytes().is_none()) {
            return Err("invalid ray_irradiance direct_sun receiver region or output byte budget");
        }
        if self.receiver.is_some_and(|settings| !settings.valid()) {
            return Err(
                "invalid ray_irradiance receiver coordinates, cadence, lifetime or HDR control",
            );
        }
        if self.grid.iter().any(|&n| n == 0 || n > 128) || !(8..=256).contains(&self.rays_per_probe)
        {
            return Err(
                "ray_irradiance requires positive grid dimensions up to 128 and 8..=256 rays per probe",
            );
        }
        if self.grid.into_iter().map(u64::from).product::<u64>() * 48 > self.geometry_bytes {
            return Err("ray_irradiance atlas exceeds geometry_bytes");
        }
        if self.build_budget_us == 0
            || !self.field_meters.is_finite()
            || self.field_meters <= 0.
            || self.gpu_budget_us == 0
            || self.geometry_bytes == 0
            || self.geometry_bytes > u64::from(u32::MAX)
            || self.scene_read_bytes == 0
        {
            return Err("invalid ray_irradiance scheduling or byte budget");
        }
        Ok(())
    }
}

pub(super) fn render_plugin() -> RenderPlugin {
    // Functionality negotiates this adapter's own feature/limit intersection.
    // Forcing unsupported features in WgpuSettings panics inside request_device.
    let w = WgpuSettings {
        backends: Some(wgpu::Backends::VULKAN),
        priority: WgpuSettingsPriority::Functionality,
        ..default()
    };
    RenderPlugin {
        render_creation: w.into(),
        ..default()
    }
}

fn device_support(device: &RenderDevice, adapter: &RenderAdapter) -> bool {
    let limits = device.limits();
    let fmt = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float);
    device.features().contains(
        wgpu::Features::EXPERIMENTAL_RAY_QUERY
            | wgpu::Features::TIMESTAMP_QUERY
            | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS,
    ) && limits.max_acceleration_structures_per_shader_stage > 0
        && limits.max_storage_buffers_per_shader_stage >= 6
        && limits.max_blas_geometry_count > 0
        && limits.max_tlas_instance_count > 0
        && limits.max_blas_primitive_count > 0
        && fmt
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
        && fmt
            .allowed_usages
            .contains(wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING)
}

fn verify_device(
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    rt: Res<Runtime>,
    mut exit: MessageWriter<AppExit>,
) {
    if !device_support(&device, &adapter) {
        error!(
            "ray_irradiance requires Vulkan ray queries, acceleration structures, six shader storage buffers, encoder timestamps and a writable filterable RGBA16F volume"
        );
        exit.write(AppExit::error());
        return;
    }
    let [x, y, z] = rt.settings.grid;
    if [x, y * 2, z * 3].into_iter().max().unwrap() > device.limits().max_texture_dimension_3d {
        error!("ray_irradiance atlas exceeds the selected GPU 3D texture limit");
        exit.write(AppExit::error());
    }
}

#[derive(Clone, Debug)]
struct Owner {
    mounted_skin_root: Option<Entity>,
    skin_pose: Option<u64>,
    spot: Option<spot::Sample>,
    draws: Option<crate::stream::RayPageSet>,
    albedo: Option<albedo::Binding>,
    uncertain_caster: Option<usize>,
    exterior_revision: u64,
    space: String,
    revision: u64,
    crossing: u32,
    layers: RenderLayers,
    eye: Entity,
}

impl Owner {
    fn draws_current(&self) -> bool {
        self.draws
            .as_ref()
            .is_none_or(crate::stream::RayPageSet::current)
    }
    fn dispatch_current(&self, published: &view::Published, generation: u64) -> bool {
        self.draws_current() && !published.rejected(generation)
    }
}

#[derive(Resource, Clone, Default, ExtractResource)]
#[extract_app(RenderApp)]
struct Dispatch(
    Option<Arc<Job>>,
    // Inventory only. The renderer cannot trace, bind, or retain a private image through this ID.
    Option<atlas::AllocationId>,
);

struct Job {
    id: u64,
    owner: Owner,
    settings: Settings,
    room: scene::Room,
    atlas: Handle<Image>,
    physical: OnceLock<atlas::Physical>,
    receipt: Arc<Mutex<Option<Result<Coverage, String>>>>,
}

enum Coverage {
    Empty,
    Black,
    Lit,
}

#[derive(Resource)]
struct Runtime {
    spot: spot::State,
    material: Option<albedo::Selection>,
    vfs: Arc<Vfs>,
    packed_stamp: Arc<OnceLock<Option<[u8; 32]>>>,
    settings: Settings,
    owner: Option<Owner>,
    failed_skin: Option<u64>,
    serial: u64,
    load: Option<(u64, Task<Result<scene::Room, String>>)>,
    prepared: Option<Arc<Job>>,
    published: Option<Entity>,
}

pub(super) fn capture_phase_count(app: &App) -> Option<std::num::NonZeroUsize> {
    app.world()
        .get_resource::<Runtime>()?
        .settings
        .receiver?
        .hdr_capture_phase_count
}

pub(super) fn install(app: &mut App, vfs: Arc<Vfs>, settings: Settings) {
    if let Some(skin) = &settings.deformed_skin {
        if vfs.is_packed_snapshot() && !app.world().contains_resource::<crate::editor::Editor>() {
            deformed_skin::install(app, skin.clone());
        } else {
            info!("ray_irradiance skin_pose_fallback reason=mounted_source_is_mutable");
        }
    }
    if let Some(id) = &settings.local_spot_id {
        app.world_mut().resource_mut::<Stream>().ray_spot_id = Some(id.clone());
        app.add_systems(PostUpdate, spot::track.before(drive));
        app.sub_app_mut(RenderApp)
            .add_systems(bevy::render::ExtractSchedule, spot::verify_extracted);
    }
    if settings.spot_source_probe {
        spot::install_probe(app, &settings);
    }
    if let Some(config) = settings.direct_sun {
        direct_sun::install(app, config);
    }
    if settings.receiver.is_some() || settings.grass_clearance_budget_us.is_some() {
        grass::install_owner_check(app);
    }
    if let Some(budget) = settings.grass_clearance_budget_us {
        grass::install(
            app,
            std::time::Duration::from_micros(u64::from(budget.get())),
            settings.grass_owner_snapshot,
        );
    }
    let material = settings.rigid_albedo_material.as_deref().and_then(|id| {
        albedo::Selection::resolve(app.world().resource::<SceneIndex>(), id)
            .inspect_err(|e| warn!("ray_irradiance albedo_unknown reason={e}"))
            .ok()
    });
    let masked_base = material.filter(|s| !s.alpha.is_opaque()).map(|s| s.base);
    crate::stream::ray_draws::install(app, settings.geometry_bytes, masked_base);
    if app.world().contains_resource::<crate::editor::Editor>() {
        app.init_resource::<authored::State>().add_systems(
            PostUpdate,
            authored::update
                .after(bevy_egui::EguiPostUpdateSet::EndPass)
                .before(drive),
        );
    } else if settings.receiver.is_some() {
        if settings.receiver.is_some_and(|s| s.hdr_deferred_probe) {
            app.sub_app_mut(RenderApp)
                .init_resource::<crate::render::viewport_depth::DeferredProbeReadback>();
        }
        crate::render::viewport_depth::install(app);
        view::install_flight_receipt(app);
        app.init_resource::<receiver::Receiver>()
            .add_systems(PostUpdate, receiver::update.before(exterior::update));
    }
    if let Some(selection) = material {
        albedo::install(app, selection);
    }
    app.world_mut().resource_mut::<Stream>().ray_environment =
        Some(environment::EnvironmentBudget::new(settings.geometry_bytes));
    if settings.ray_workgroups {
        app.sub_app_mut(RenderApp)
            .init_resource::<gpu::RayWorkgroups>();
    }
    app.insert_resource(crate::terrain::ray::TerrainRaySources::new(
        settings.geometry_bytes,
    ))
    .init_resource::<exterior::Exterior>()
    .insert_resource(Runtime {
        spot: spot::State::Absent,
        material,
        vfs,
        packed_stamp: Arc::default(),
        settings,
        owner: None,
        failed_skin: None,
        serial: 0,
        load: None,
        prepared: None,
        published: None,
    })
    .init_resource::<Dispatch>()
    .add_plugins(ExtractResourcePlugin::<Dispatch>::default())
    .init_resource::<view::Published>()
    .add_plugins(ExtractResourcePlugin::<view::Published>::default())
    .add_systems(Startup, verify_device)
    .add_systems(PostStartup, view::retain_layout)
    .add_systems(
        PostUpdate,
        (exterior::update, drive)
            .chain()
            .before(TransformSystems::Propagate),
    );
    app.sub_app_mut(RenderApp)
        .add_systems(RenderStartup, gpu::init)
        .add_systems(bevy::render::ExtractSchedule, verify_mounted_skin)
        .add_systems(
            Render,
            (albedo::suppress_stale_volume, atlas::suppress_replaced)
                .chain()
                .after(albedo::confirm)
                .after(crate::stream::ray_draws::prepare)
                .in_set(RenderSystems::PrepareMeshes),
        )
        .add_systems(
            RenderGraph,
            gpu::update
                .after(crate::render::shared_updates::UpdateAdmission::PreviewTiles)
                .before(camera_driver),
        )
        .add_systems(RenderGraph, view::observe.after(camera_driver));
}

fn verify_mounted_skin(
    rt: bevy::render::Extract<Res<Runtime>>,
    pilot: bevy::render::Extract<Res<Pilot>>,
    stream: bevy::render::Extract<Res<Stream>>,
    published: bevy::render::Extract<Res<view::Published>>,
    eye: bevy::render::Extract<Query<(Entity, &RenderLayers), With<MainEye>>>,
    sun: bevy::render::Extract<exterior::RasterSun>,
) {
    let Some(owner) = rt.owner.as_ref().filter(|o| o.mounted_skin_root.is_some()) else {
        return;
    };
    let current = pilot.space == owner.space
        && pilot.crossings == owner.crossing
        && eye
            .single()
            .is_ok_and(|(eye, layers)| eye == owner.eye && layers.intersects(&owner.layers))
        && stream
            .mounted_skin_scene(&owner.space, owner.eye)
            .is_some_and(|(root, source)| {
                Some(root) == owner.mounted_skin_root
                    && stream.room_revision(&owner.space) == owner.revision
                    && sun.current(
                        root,
                        source.sun,
                        stream.room_sun(&owner.space),
                        &owner.layers,
                    )
            });
    if !current {
        published.reject(rt.serial);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy injects the mounted scene, camera, and publication resources independently"
)]
fn drive(
    mut commands: Commands,
    mut rt: ResMut<Runtime>,
    mut dispatch: ResMut<Dispatch>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    index: Res<SceneIndex>,
    eye: Query<(Entity, &RenderLayers), With<MainEye>>,
    mut images: ResMut<Assets<Image>>,
    mut published: ResMut<view::Published>,
    exterior: Res<exterior::Exterior>,
    authored: Option<Res<authored::State>>,
    textures: Res<crate::texture::TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
    mut raster: Option<ResMut<albedo::Raster>>,
    sun: exterior::RasterSun,
    deformed: Option<Res<deformed_skin::Current>>,
) {
    // Compare the inexpensive stable fields without allocating an owner every frame.
    let layers = stream.layers(&pilot.space);
    let paged = stream.placement_page_source(&pilot.space).is_some();
    let needs_skin = authored.is_none() && !paged && stream.mounted_has_skin(&pilot.space);
    let main_eye = eye.single().ok();
    let skin = main_eye
        .filter(|_| needs_skin)
        .and_then(|(eye, _)| stream.mounted_skin_scene(&pilot.space, eye))
        .filter(|(root, source)| {
            sun.current(*root, source.sun, stream.room_sun(&pilot.space), &layers)
        });
    let mounted_skin_root = skin.map(|(root, _)| root);
    let revision = stream.room_revision(&pilot.space);
    let skin_pose = deformed.and_then(|poses| poses.lease()).filter(|pose| {
        Some(pose.generation) != rt.failed_skin
            && mounted_skin_root.is_some_and(|root| pose.belongs_to(root, revision))
    });
    let skin_epoch = skin_pose.as_ref().map(|pose| pose.generation);
    let admitted = if let Some(state) = &authored {
        state
            .ready
            .as_ref()
            .is_some_and(|input| input.uses_index(&index.0))
    } else if paged {
        exterior.ready.as_ref().is_some_and(|p| p.draws.current())
    } else if needs_skin {
        skin.is_some()
    } else {
        stream.ready(&pilot.space)
    };
    let exterior_revision = authored
        .as_ref()
        .map_or(if paged { exterior.serial } else { 0 }, |s| s.serial);
    let load_source = || {
        match (&authored, paged) {
            (Some(state), _) => state.ready.clone().map(LoadSource::Authored),
            (None, true) => exterior.ready.clone().map(LoadSource::Paged),
            (None, false) if needs_skin => {
                skin.map(|(_, s)| LoadSource::MountedSkin(s.clone(), skin_pose.clone()))
            }
            (None, false) => Some(LoadSource::Mounted),
        }
        .expect("only an admitted current owner can start a ray load")
    };
    let (spot_available, spot) = rt.spot.selection();
    let draw_ready = authored.as_deref().is_none_or(|s| s.draw_ready);
    // Private assembly may start before raster confirmation. An active or
    // dispatchable job loses its owner immediately if readiness is withdrawn.
    let private = dispatch.0.is_none() && rt.published.is_none();
    let camera = main_eye
        .filter(|(_, l)| {
            l.intersects(&layers) && spot_available && admitted && (draw_ready || private)
        })
        .map(|(e, _)| e);
    let page_material = exterior.ready.as_ref().and_then(|p| p.material);
    let uncertain_caster = rt
        .material
        .filter(|selected| {
            paged
                && !page_material
                    .and_then(|id| materials.get(id))
                    .is_some_and(|mat| albedo::raster_caster(selected.alpha, mat))
        })
        .map(|s| s.base);
    let albedo = raster.as_mut().and_then(|r| {
        r.request(rt.material?, page_material, &textures, &materials);
        r.current()
    });
    let same = match (&rt.owner, camera) {
        (None, None) => true,
        (Some(o), Some(e)) => {
            o.eye == e
                && !published.rejected(rt.serial)
                && o.mounted_skin_root == mounted_skin_root
                && o.skin_pose == skin_epoch
                && o.spot == spot
                && o.albedo == albedo
                && o.uncertain_caster == uncertain_caster
                && o.exterior_revision == exterior_revision
                && o.crossing == pilot.crossings
                && o.space == pilot.space
                && o.revision == revision
                && o.layers == layers
        }
        _ => false,
    };
    if !same {
        if let Some(o) = rt.owner.take() {
            published.reject(rt.serial);
            if let Some(e) = rt.published.take() {
                commands.entity(e).despawn();
            }
            published.volume = None;
            published.grass = None;
            published.expected = None;
            info!(
                "ray_irradiance withdraw space={} room_revision={} generation={} crossing={}",
                o.space, o.revision, rt.serial, o.crossing
            );
        }
        dispatch.0 = None;
        rt.prepared = None;
        dispatch.1 = None;
        rt.serial += 1;
        if let Some(e) = camera {
            published.expected = Some(rt.serial);
            rt.owner = Some(Owner {
                mounted_skin_root,
                skin_pose: skin_epoch,
                spot,
                draws: paged.then(|| {
                    exterior
                        .ready
                        .as_ref()
                        .expect("admitted exterior")
                        .draws
                        .clone()
                }),
                albedo,
                uncertain_caster,
                exterior_revision,
                space: pilot.space.clone(),
                revision,
                crossing: pilot.crossings,
                layers,
                eye: e,
            });
        }
    }
    // Keep a single load even when the player reverses direction repeatedly. Discard
    // late results by generation before creating GPU resources.
    if let Some((id, task)) = &mut rt.load {
        let Some(result) = block_on(poll_once(task)) else {
            return;
        };
        let id = *id;
        rt.load = None;
        if id == rt.serial {
            let owner = rt
                .owner
                .clone()
                .expect("generation belongs to current room");
            match result {
                Ok(room) => {
                    if let Some(epoch) = owner.skin_pose
                        && !room
                            .products
                            .iter()
                            .any(|product| product.key == scene::Product::SkinnedPose(epoch))
                    {
                        rt.failed_skin = Some(epoch);
                        published.reject(id);
                        return;
                    }
                    let atlas = images.add(atlas::image(rt.settings.grid));
                    if rt.settings.grass_clearance_budget_us.is_some() && room.grass_boxes > 0 {
                        published.grass = exterior.ready.as_ref().and_then(|input| {
                            Some(grass::Request {
                                generation: id,
                                atlas: atlas.clone(),
                                owner: owner.clone(),
                                domain: room.domain,
                                coord: input.region.coord?,
                                terrain: input.terrain.as_ref()?.0.clone(),
                                source: input.source.clone(),
                                grass_boxes: room.grass_boxes,
                            })
                        });
                    }
                    let job = Arc::new(Job {
                        id,
                        owner,
                        settings: rt.settings.clone(),
                        room,
                        atlas,
                        physical: OnceLock::new(),
                        receipt: Arc::default(),
                    });
                    if draw_ready {
                        dispatch.0 = Some(job);
                    } else if let Some((root, _)) =
                        stream.prepared_authored_ray_scene(&job.owner.space)
                    {
                        info!(
                            "ray_irradiance editor_prepared generation={id} space={} source_generation={} room_revision={} root={root:?}",
                            job.owner.space, job.owner.exterior_revision, job.owner.revision
                        );
                        dispatch.1 = Some(atlas::AllocationId::of(&job));
                        rt.prepared = Some(job);
                    } else {
                        published.reject(id);
                    }
                }
                Err(reason) => {
                    info!(
                        "ray_irradiance fallback space={} room_revision={} generation={} reason={reason}",
                        owner.space, owner.revision, id
                    );
                }
            }
        } else if let Some(name) = rt.owner.as_ref().map(|o| o.space.clone()) {
            start_load(&mut rt, &index, name, load_source());
        }
        return;
    }
    if !same && let Some(o) = rt.owner.clone() {
        start_load(&mut rt, &index, o.space, load_source());
        return;
    }
    if draw_ready && let Some(job) = rt.prepared.take() {
        dispatch.1 = None;
        // An owner change above discards private geometry and image together.
        let admitted = stream
            .authored_ray_scene(&job.owner.space)
            .and_then(|(root, manifest)| {
                let state = authored.as_deref()?;
                (job.id == rt.serial
                    && state.serial == job.owner.exterior_revision
                    && state
                        .ready
                        .as_ref()
                        .is_some_and(|input| Arc::ptr_eq(manifest, &input.manifest)))
                .then_some(root)
            });
        let Some(root) = admitted else {
            published.reject(job.id);
            return;
        };
        info!(
            "ray_irradiance editor_admitted generation={} space={} source_generation={} room_revision={} root={root:?}",
            job.id, job.owner.space, job.owner.exterior_revision, job.owner.revision
        );
        dispatch.0 = Some(job);
    }
    let Some(job) = dispatch.0.as_ref() else {
        return;
    };
    let Some(result) = job.receipt.lock().unwrap().take() else {
        return;
    };
    match result {
        Ok(coverage @ (Coverage::Black | Coverage::Lit)) => {
            let Some(&physical) = job.physical.get() else {
                error!(
                    "ray_irradiance fallback generation={} reason=missing_atlas_receipt",
                    job.id
                );
                dispatch.0 = None;
                return;
            };
            if matches!(coverage, Coverage::Black) {
                published.dark = Some(job.id);
            }
            let lo = Vec3::from_array(job.room.bounds.min);
            let extent = Vec3::from_array(job.room.bounds.max) - lo;
            let probe = commands
                .spawn((
                    IrradianceVolume {
                        voxels: job.atlas.clone(),
                        intensity: job
                            .settings
                            .receiver
                            .map_or(1., receiver::Settings::probe_intensity),
                        ..default()
                    },
                    bevy::pbr::IrradianceVolumeCoverage,
                    job.owner.layers.clone(),
                    Transform::from_translation(lo + extent * 0.5).with_scale(extent),
                ))
                .id();
            rt.published = Some(probe);
            published.volume = Some(view::Volume {
                owner: job.owner.clone(),
                generation: job.id,
                atlas: job.atlas.id(),
                physical,
                probe,
            });
            info!(
                "ray_irradiance publish space={} room_revision={} generation={} crossing={} eye={:?} layers={:?}",
                job.owner.space,
                job.owner.revision,
                job.id,
                job.owner.crossing,
                job.owner.eye,
                job.owner.layers
            );
        }
        Ok(Coverage::Empty) => {
            published.dark = Some(job.id);
            published.acknowledge(job.id);
            info!(
                "ray_irradiance fallback space={} generation={} reason=zero_covered_lobes",
                job.owner.space, job.id
            );
        }
        Err(reason) => error!(
            "ray_irradiance fallback space={} generation={} reason={reason}",
            job.owner.space, job.id
        ),
    }
    dispatch.0 = None;
}

enum LoadSource {
    MountedSkin(Arc<MountedSkinScene>, Option<Arc<deformed_skin::PoseLease>>),
    Mounted,
    Paged(Arc<exterior::Input>),
    Authored(Arc<authored::Input>),
}

fn start_load(rt: &mut Runtime, index: &SceneIndex, name: String, source: LoadSource) {
    let space = index
        .space(&name)
        .expect("pilot has a validated current room")
        .clone();
    let (vfs, world, slots) = (rt.vfs.clone(), index.0.clone(), index.2.clone());
    let settings = rt.settings.clone();
    let material = rt.owner.as_ref().and_then(|owner| {
        owner
            .uncertain_caster
            .map(scene::HitMaterial::UnknownOpacity)
            .or_else(|| {
                owner
                    .albedo
                    .and(rt.material)
                    .map(scene::HitMaterial::Textured)
            })
    });
    let stamp = rt.packed_stamp.clone();
    rt.load = Some((
        rt.serial,
        IoTaskPool::get().spawn(async move {
            match source {
                LoadSource::Authored(input) => {
                    scene::authored(&vfs, &world, &slots, &space, settings, &input)
                }
                LoadSource::Paged(input) => scene::paged(
                    &vfs,
                    &world,
                    &slots,
                    &space,
                    settings,
                    &input,
                    scene::Sources {
                        stamp: &stamp,
                        material,
                    },
                ),
                LoadSource::MountedSkin(source, pose) => scene::mounted_skin(
                    &vfs,
                    &world,
                    &slots,
                    &space,
                    settings,
                    &source,
                    pose.as_deref(),
                ),
                LoadSource::Mounted => scene::load(&vfs, &world, &slots, &space, settings),
            }
        }),
    ));
}
