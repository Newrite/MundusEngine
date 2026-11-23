//! Opt-in prewarm of the active exterior's fixed cooked caster buffers.

use crate::render::shared_updates::{SharedUpdates, TileEnvelopeCalibration, UpdateAdmission};

use super::{
    super::Surface,
    tile_arena::{ArenaError, ArenaLimits, CasterArenaUpload, build_caster_upload},
    tile_atlas_gpu::TileCapture,
    tile_coverage::TileGrid,
    tile_payload::OpaqueCasters,
    tile_producer::PackedTileProducer,
    tile_transfer::WriteBudget,
    tile_upload::{ArenaUploader, CasterArena},
};
use crate::{
    Pilot, SceneIndex,
    config::{CookedShadowUpload, MaskedShadowReplacement},
    geometry::MeshStream,
    stream::{BatchPlan, Stream},
    texture::TextureStream,
};
use bevy::{
    camera::NormalizedRenderTarget,
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    ecs::schedule::ScheduleLabel,
    pbr::StaticMeshInstances,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        camera::{ExtractedCamera, SortedCameras},
        diagnostic::RawGpuPassSpans,
        renderer::{RenderContext, RenderDevice, RenderGraph, RenderQueue, ViewQuery},
        sync_world::MainEntity,
        view::{ExtractedView, ExtractedWindow},
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_world::{Placement, PlacementPages};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "tile_runtime_masked.rs"]
mod masked;
#[path = "tile_runtime_optics.rs"]
mod optics;

pub(super) fn install(
    app: &mut App,
    settings: CookedShadowUpload,
    mesh_ids: &[String],
    masked: Option<MaskedShadowReplacement>,
) {
    let masked = masked.map(Arc::new);
    app.insert_resource(Build::new(settings, mesh_ids.into(), masked.clone()))
        .add_systems(Update, prepare_scene);
    app.sub_app_mut(RenderApp)
        .insert_resource(Upload {
            settings,
            wanted: None,
            pending: None,
            resident: None,
            retiring: None,
            current_rays: None,
            projected_rays: None,
            reported_coverage: None,
            eye: None,
            sun: None,
            submission: 0,
            producer: None,
            attempted_raster: false,
        })
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            (
                issue.in_set(RenderSystems::Prepare),
                acknowledge
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
    if settings.raster.is_some() {
        let render = app.sub_app_mut(RenderApp);
        render.add_systems(Core3d, private_raster.before(Core3dSystems::MainPass));
        if render.world().contains_resource::<SharedUpdates>() {
            render.add_systems(
                RenderGraph,
                preview_tiles.in_set(UpdateAdmission::PreviewTiles),
            );
        }
    }
    if let Some(receiver) = settings.raster.and_then(|raster| raster.receiver) {
        optics::install(app.sub_app_mut(RenderApp), receiver, masked);
    }
}

#[derive(Clone)]
struct Scene {
    room: Entity,
    placements: Arc<PlacementPages>,
    masked: Option<masked::Owners>,
}

impl PartialEq for Scene {
    fn eq(&self, other: &Self) -> bool {
        self.room == other.room
            && Arc::ptr_eq(&self.placements, &other.placements)
            && self.masked == other.masked
    }
}

#[derive(Resource)]
struct Build {
    settings: CookedShadowUpload,
    mesh_ids: Arc<[String]>,
    masked: Option<Arc<MaskedShadowReplacement>>,
    wanted: Option<Scene>,
    attempted: Option<Scene>,
    job: Option<Job>,
    ready: Mutex<Option<(Scene, [u32; 3], CasterArenaUpload)>>,
    current_rays: Option<[f32; 3]>,
    eye: Option<Entity>,
    sun: Option<Entity>,
    last_rejection: Option<&'static str>,
}

impl Build {
    fn new(
        settings: CookedShadowUpload,
        mesh_ids: Arc<[String]>,
        masked: Option<Arc<MaskedShadowReplacement>>,
    ) -> Self {
        Self {
            settings,
            mesh_ids,
            masked,
            wanted: None,
            attempted: None,
            job: None,
            ready: Mutex::new(None),
            current_rays: None,
            eye: None,
            sun: None,
            last_rejection: None,
        }
    }
}

struct Job {
    scene: Scene,
    projected_rays: [u32; 3],
    cancel: Arc<AtomicBool>,
    task: Task<Result<CasterArenaUpload, ArenaError>>,
}

fn prepare_scene(
    surface: Option<Res<Surface>>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    index: Res<SceneIndex>,
    device: Option<Res<RenderDevice>>,
    transforms: Query<&GlobalTransform>,
    mut build: ResMut<Build>,
) {
    build.eye = surface.map(|surface| surface.main_camera);
    let sun = stream.exterior_sun(&pilot.space);
    build.sun = sun;
    let selected = (|| -> Result<Scene, &'static str> {
        let (room, placements) = stream
            .placement_page_source(&pilot.space)
            .ok_or("no cooked placement snapshot")?;
        // This first producer uses exterior world-coordinate meshes.
        if transforms
            .get(room)
            .map_err(|_| "room transform is unprepared")?
            .to_matrix()
            != Mat4::IDENTITY
        {
            return Err("room transform is outside the fixed world atlas");
        }
        let masked = if let Some(profile) = &build.masked {
            let eye = build.eye.ok_or("masked C3 camera missing")?;
            let pages = stream
                .cooked_shadow_pages(&pilot.space, room, placements, eye)
                .ok_or("masked C3 source pages are not prepared")?;
            let allowance = build
                .settings
                .raster
                .and_then(|raster| raster.receiver)
                .ok_or("masked C3 receiver missing")?
                .membership_budget_us
                .get();
            Some(
                masked::Owners::capture(
                    profile,
                    placements,
                    &pages,
                    &geometry,
                    &textures,
                    Instant::now() + Duration::from_micros(u64::from(allowance)),
                )
                .ok_or("masked C3 mesh, mip tail or page owner is not current")?,
            )
        } else {
            None
        };
        let scene = Scene {
            room,
            placements: placements.clone(),
            masked,
        };
        if sun.is_none() && build.wanted.as_ref() != Some(&scene) {
            return Err("no exterior sun");
        }
        Ok(scene)
    })();
    build.current_rays = sun
        .and_then(|sun| transforms.get(sun).ok())
        .map(|sun| (sun.rotation() * Vec3::NEG_Z).to_array())
        .filter(|rays| rays.iter().all(|value| value.is_finite()));
    let rejection = selected.as_ref().err().copied();
    if rejection != build.last_rejection {
        if let Some(reason) = rejection {
            info!(reason, space = %pilot.space, "cooked sun arena awaiting source");
        }
        build.last_rejection = rejection;
    }
    let scene = selected.ok();
    if build.wanted != scene {
        if let Some(job) = &build.job {
            job.cancel.store(true, Ordering::Release);
        }
        *build.ready.get_mut().expect("cooked sun warm result") = None;
        build.wanted = scene;
        build.attempted = None;
    }
    if let Some(job) = &mut build.job {
        let Some(result) = block_on(poll_once(&mut job.task)) else {
            return;
        };
        let job = build.job.take().expect("polled cooked warm job");
        if build.wanted.as_ref() == Some(&job.scene) {
            match result {
                Ok(plan) => {
                    info!(
                        pages = plan.pages.len(),
                        poses = plan.pose_count,
                        gpu_bytes = plan.body_bytes,
                        "cooked sun arena prepared"
                    );
                    *build.ready.get_mut().expect("cooked sun warm result") =
                        Some((job.scene, job.projected_rays, plan));
                }
                Err(ArenaError::Source(error)) => {
                    warn!(reason = ?error, "cooked sun arena source rejected")
                }
                Err(error) => warn!(reason = ?error, "cooked sun arena preparation rejected"),
            }
        }
    }
    let Some(wanted) = build.wanted.clone() else {
        return;
    };
    if build.attempted.as_ref() == Some(&wanted) {
        return;
    }
    let Some(rays) = build.current_rays else {
        return;
    };
    let settings = build.settings;
    let opaque = settings
        .raster
        .and_then(|raster| raster.receiver)
        .filter(|receiver| receiver.replace_stock_c3 && build.masked.is_none());
    if opaque.is_some() && device.is_none() {
        return;
    }
    build.attempted = Some(wanted.clone());
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let source = wanted.placements.clone();
    let direction = rays.map(f64::from);
    let variants = super::depth_probe::arena_mesh_variants();
    let mesh_ids = build.mesh_ids.clone();
    let masked = build.masked.clone();
    let slots = index.2.clone();
    let capacity = device.as_deref().map_or(0, StaticMeshInstances::capacity);
    let cell = stream.static_mesh_batch_cell_meters;
    let bytes = stream.static_mesh_batch_gpu_bytes;
    let task = IoTaskPool::get().spawn(async move {
        // Warm against the configured ceiling. Live page reservations can be
        // smaller, so the current stock proof still has to cover every writer.
        let batch_ordinals = |records: &[Placement]| {
            let (_, world) = source.source();
            BatchPlan::build(
                records,
                world,
                &slots,
                source.space().bounds.min,
                cell,
                capacity,
                bytes,
            )
            .into_ordinals()
        };
        let grid = TileGrid::new(
            direction,
            settings.texel_meters,
            128,
            u64::from(settings.tile_links.get()),
        )
        .map_err(|_| ArenaError::Capacity)?;
        build_caster_upload(
            source.clone(),
            Arc::new(grid),
            3,
            ArenaLimits {
                body_bytes: u64::from(settings.gpu_bytes.get()),
                packet_bytes: u64::from(settings.packet_bytes.get()),
                tile_links: u64::from(settings.tile_links.get()),
            },
            variants,
            opaque.map(|receiver| OpaqueCasters {
                mesh_ids: &mesh_ids,
                pages: receiver
                    .replacement_pages
                    .map(|bounds| [bounds.min, bounds.max]),
                batch_ordinals: &batch_ordinals,
            }),
            masked.as_deref(),
            &worker_cancel,
        )
    });
    build.job = Some(Job {
        scene: wanted,
        projected_rays: rays.map(f32::to_bits),
        cancel,
        task,
    });
}

#[derive(Resource)]
struct Upload {
    settings: CookedShadowUpload,
    wanted: Option<Scene>,
    pending: Option<ArenaUploader>,
    resident: Option<CasterArena>,
    retiring: Option<Retired>,
    current_rays: Option<[u32; 3]>,
    projected_rays: Option<[u32; 3]>,
    reported_coverage: Option<bool>,
    eye: Option<Entity>,
    sun: Option<Entity>,
    submission: u64,
    producer: Option<PackedTileProducer>,
    attempted_raster: bool,
}

/// Opt-in sparse depth replay can borrow the same complete, published arena.
pub(super) fn mask_fixture_arena(world: &World) -> Option<&CasterArena> {
    world.get_resource::<Upload>()?.resident.as_ref()
}

struct Retired {
    _pending: Option<ArenaUploader>,
    _resident: Option<CasterArena>,
    _producer: Option<PackedTileProducer>,
    ready: Arc<AtomicBool>,
}

fn extract(
    build: Extract<Res<Build>>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    mut upload: ResMut<Upload>,
) {
    if upload
        .retiring
        .as_ref()
        .is_some_and(|entry| entry.ready.load(Ordering::Acquire))
    {
        upload.retiring = None;
    }
    if upload.wanted != build.wanted {
        if upload.pending.is_some() || upload.resident.is_some() {
            let ready = Arc::new(AtomicBool::new(false));
            let done = ready.clone();
            upload.retiring = Some(Retired {
                _pending: upload.pending.take(),
                _resident: upload.resident.take(),
                _producer: upload.producer.take(),
                ready,
            });
            queue.on_submitted_work_done(move || {
                done.store(true, Ordering::Release);
            });
        }
        upload.wanted = build.wanted.clone();
        upload.projected_rays = None;
        upload.reported_coverage = None;
        upload.attempted_raster = false;
    }
    upload.eye = build.eye;
    upload.sun = build.sun;
    upload.submission = upload
        .submission
        .checked_add(1)
        .expect("shadow submission serial");
    upload.current_rays = build.current_rays.map(|rays| rays.map(f32::to_bits));
    if upload.retiring.is_some() || upload.pending.is_some() || upload.resident.is_some() {
        return;
    }
    let Some((scene, projected_rays, result)) =
        build.ready.lock().expect("cooked sun warm result").take()
    else {
        return;
    };
    if upload.wanted.as_ref() != Some(&scene) {
        return;
    }
    let started = Instant::now();
    upload.pending = ArenaUploader::new(&device, result);
    upload.projected_rays = Some(projected_rays);
    info!(
        accepted = upload.pending.is_some(),
        create_us = started.elapsed().as_micros() as u64,
        "cooked sun candidate GPU allocations"
    );
}

fn issue(queue: Res<RenderQueue>, mut upload: ResMut<Upload>) {
    let settings = upload.settings;
    if upload.resident.is_some() {
        let coverage_current =
            upload.projected_rays.is_some() && upload.current_rays == upload.projected_rays;
        if upload.reported_coverage != Some(coverage_current) {
            upload.reported_coverage = Some(coverage_current);
            info!(
                coverage_current,
                "cooked sun grid coverage for the resident geometry"
            );
        }
        return;
    }
    let Some(pending) = &mut upload.pending else {
        return;
    };
    if pending.is_ready() {
        upload.resident = upload.pending.take().and_then(ArenaUploader::publish);
        if let Some(arena) = &upload.resident {
            info!(
                gpu_bytes = arena.body_bytes,
                pages = arena.pages.len(),
                meshes = arena.meshes.len(),
                alpha_textures = arena.alpha.len(),
                provenance_bytes = arena.provenance_bytes,
                "cooked sun caster GPU arena current"
            );
        }
        return;
    }
    let start = Instant::now();
    let deadline = start + Duration::from_micros(u64::from(settings.upload_budget_us.get()));
    let write_bound = Duration::from_micros(u64::from(settings.upload_write_bound_us.get()));
    let progress = pending.issue(
        &queue,
        WriteBudget {
            deadline,
            max_write_bytes: settings.upload_write_bytes.get() as usize,
            max_write_cpu: write_bound,
            in_flight_bytes: settings.upload_in_flight_bytes.get() as usize,
        },
    );
    if progress.submitted_bytes != 0 {
        debug!(
            bytes = progress.submitted_bytes,
            in_flight_bytes = progress.in_flight_bytes,
            max_write_us = progress.max_write_cpu.as_micros() as u64,
            elapsed_us = start.elapsed().as_micros() as u64,
            "cooked sun caster upload"
        );
    }
    if progress.max_write_cpu > write_bound {
        warn!(
            actual_us = progress.max_write_cpu.as_micros() as u64,
            bound_us = settings.upload_write_bound_us.get(),
            "cooked sun upload calibration exceeded"
        );
    }
}

fn acknowledge(queue: Res<RenderQueue>, mut upload: ResMut<Upload>) {
    if let Some(pending) = &mut upload.pending {
        pending.after_submit(&queue);
    }
    if upload
        .settings
        .raster
        .and_then(|raster| raster.receiver)
        .is_some()
    {
        let submission = upload.submission;
        if let Some(producer) = &mut upload.producer {
            producer.acknowledge_reader(submission);
        }
    }
}

fn private_raster(
    eye: ViewQuery<&ExtractedView>,
    frame: Res<FrameCount>,
    raw: Option<Res<RawGpuPassSpans>>,
    queue: Res<RenderQueue>,
    device: Res<RenderDevice>,
    mut upload: ResMut<Upload>,
    mut shared: Option<ResMut<SharedUpdates>>,
    calibration: Option<Res<TileEnvelopeCalibration>>,
    mut ctx: RenderContext,
) {
    let view = eye.into_inner();
    let lane = upload.as_mut();
    if lane.eye != Some(view.retained_view_entity.main_entity.id())
        || view.retained_view_entity.auxiliary_entity.is_some()
        || lane.current_rays.is_none()
        || lane.current_rays != lane.projected_rays
    {
        return;
    }
    prepare_producer(lane, &device, &queue);
    if let (Some(producer), Some(arena)) = (&mut lane.producer, &lane.resident) {
        let capture = raw.map(|_| TileCapture {
            app_frame: frame.0,
            camera: view.retained_view_entity.main_entity.id().to_bits(),
        });
        let grant = shared
            .as_deref()
            .map(|updates| (updates.frame(), updates.tile_grant()));
        let charged = producer.raster(
            &mut ctx,
            arena,
            lane.submission,
            capture,
            grant,
            calibration.as_deref(),
        );
        if let Some(updates) = shared.as_deref_mut() {
            updates.charge_tiles(charged);
        }
    }
}

fn preview_tiles(
    sorted: Res<SortedCameras>,
    views: Query<(&ExtractedView, &ExtractedCamera)>,
    windows: Query<(&MainEntity, &ExtractedWindow)>,
    queue: Res<RenderQueue>,
    device: Res<RenderDevice>,
    mut upload: ResMut<Upload>,
    mut shared: ResMut<SharedUpdates>,
    calibration: Option<Res<TileEnvelopeCalibration>>,
) {
    let lane = upload.as_mut();
    let frame = shared.frame();
    let renders_eye = lane.eye.is_some()
        && sorted.0.iter().any(|sorted| {
            let Ok((view, camera)) = views.get(sorted.entity) else {
                return false;
            };
            lane.eye == Some(view.retained_view_entity.main_entity.id())
                && view.retained_view_entity.auxiliary_entity.is_none()
                && camera.schedule == Core3d.intern()
                && match camera.target.as_ref() {
                    Some(NormalizedRenderTarget::Window(window)) => {
                        windows.iter().any(|(entity, window_state)| {
                            entity.id() == window.entity()
                                && window_state.physical_width > 0
                                && window_state.physical_height > 0
                        })
                    }
                    _ => true,
                }
        });
    if !renders_eye || lane.current_rays.is_none() || lane.current_rays != lane.projected_rays {
        if let (Some(producer), Some(arena)) = (&mut lane.producer, &lane.resident) {
            producer.maintain(arena, Some(frame));
        }
        return;
    }
    prepare_producer(lane, &device, &queue);
    let floors = calibration
        .as_deref()
        .map(TileEnvelopeCalibration::floors)
        .unwrap_or_default();
    if let (Some(producer), Some(arena)) = (&mut lane.producer, &lane.resident)
        && let Some((tile, minimum)) =
            producer.preview(&device, arena, frame, shared.tile_grant(), floors)
    {
        shared.offer_tile(producer.identity().0, [tile.x, tile.y], minimum);
    }
}

fn prepare_producer(lane: &mut Upload, device: &RenderDevice, queue: &RenderQueue) {
    let (Some(policy), Some(arena)) = (lane.settings.raster, lane.resident.as_mut()) else {
        return;
    };
    if !lane.attempted_raster {
        lane.attempted_raster = true;
        let started = Instant::now();
        lane.producer = PackedTileProducer::new(
            device,
            queue,
            arena,
            policy,
            u64::from(lane.settings.gpu_bytes.get()),
            lane.submission,
        );
        info!(
            prepared = lane.producer.is_some(),
            prepare_us = started.elapsed().as_micros() as u64,
            "cooked sun private raster preparation"
        );
    }
}
