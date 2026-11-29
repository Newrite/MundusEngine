//! Opt-in prewarm of the active exterior's fixed cooked caster buffers.

use super::{
    super::Surface,
    tile_arena::{ArenaError, ArenaLimits, CasterArenaUpload, build_caster_upload},
    tile_atlas_gpu::TileCapture,
    tile_coverage::TileGrid,
    tile_export::{Export, OfflineExport},
    tile_producer::PackedTileProducer,
    tile_transfer::WriteBudget,
    tile_upload::{ArenaUploader, CasterArena},
};
use crate::{
    Pilot,
    config::{CookedShadowReceiver, CookedShadowUpload},
    frame_budget::StreamingPhase,
    memory::{Account, BackingKind, Consumer, Lease, Memory},
    stream::Stream,
};
use bevy::{
    app::SubApp,
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    pbr::ExtractedDirectionalLight,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        diagnostic::RawGpuPassSpans,
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        sync_world::MainEntity,
        view::ExtractedView,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_world::PlacementPages;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "tile_runtime_early.rs"]
mod early;
#[path = "tile_runtime_optics.rs"]
mod optics;

pub(super) fn install(app: &mut App, settings: CookedShadowUpload) {
    install_lane(app, settings, false);
    if let Some(receiver) = settings.raster.and_then(|raster| raster.receiver) {
        if receiver.early_complete_c3 {
            install_early_receiver(app, settings, receiver, false);
        } else {
            optics::install(app.sub_app_mut(RenderApp), receiver);
        }
    }
}

pub(super) fn install_selected(
    app: &mut App,
    mut settings: CookedShadowUpload,
    target: crate::config::SelectedOpaqueC3,
    restored: bool,
) {
    let receiver = settings
        .raster
        .and_then(|r| r.receiver)
        .expect("validated early receiver");
    let mut legacy = settings;
    legacy.gpu_bytes = std::num::NonZeroU32::new(settings.gpu_bytes.get() - target.gpu_bytes.get())
        .expect("validated selected partition");
    settings.gpu_bytes = target.gpu_bytes;
    crate::geometry::shadow::enable_cooked_bounds(app);
    install_lane(app, settings, true);
    install_early_receiver(app, legacy, receiver, restored);
    early::install_selected(app.sub_app_mut(RenderApp), target);
}

fn install_lane(app: &mut App, settings: CookedShadowUpload, selected: bool) {
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Shadow, BackingKind::Dedicated);
    app.insert_resource(Build::new(settings, selected))
        .add_systems(Update, prepare_scene);
    app.sub_app_mut(RenderApp)
        .insert_resource(Upload {
            settings,
            phase: StreamingPhase::Gameplay,
            selected,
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
            admission: ArenaAdmission {
                account,
                retry_bytes: None,
            },
            arena_lease: None,
            reset_selected: false,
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
        app.sub_app_mut(RenderApp)
            .add_systems(Core3d, private_raster.before(Core3dSystems::MainPass));
    }
}

pub(super) fn install_restored_receiver(app: &mut App, settings: CookedShadowUpload) {
    if let Some(receiver) = settings.raster.and_then(|raster| raster.receiver)
        && receiver.early_complete_c3
    {
        install_early_receiver(app, settings, receiver, true);
    }
}

pub(super) fn install_shadow_tail_requests(render: &mut SubApp) {
    early::install_shadow_tail_requests(render);
}

fn install_early_receiver(
    app: &mut App,
    settings: CookedShadowUpload,
    receiver: CookedShadowReceiver,
    restored: bool,
) {
    app.insert_resource(crate::stream::PackedShadowProofBudget::new(u64::from(
        settings.packet_bytes.get(),
    )));
    crate::geometry::install_authored_mesh_tracking(app);
    early::install(app.sub_app_mut(RenderApp), settings, receiver, restored);
}

#[derive(Clone)]
struct Scene {
    room: Entity,
    placements: Arc<PlacementPages>,
}

impl PartialEq for Scene {
    fn eq(&self, other: &Self) -> bool {
        self.room == other.room && Arc::ptr_eq(&self.placements, &other.placements)
    }
}

#[derive(Resource)]
struct Build {
    selected: bool,
    settings: CookedShadowUpload,
    wanted: Option<Scene>,
    attempted: Option<Scene>,
    retry: AtomicBool,
    job: Option<Job>,
    ready: Mutex<Option<(Scene, [u32; 3], CasterArenaUpload)>>,
    current_rays: Option<[f32; 3]>,
    eye: Option<Entity>,
    sun: Option<Entity>,
    last_rejection: Option<&'static str>,
}

impl Build {
    fn new(settings: CookedShadowUpload, selected: bool) -> Self {
        Self {
            settings,
            selected,
            wanted: None,
            attempted: None,
            retry: AtomicBool::new(false),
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
    editor: Option<Res<crate::editor::Editor>>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    transforms: Query<&GlobalTransform>,
    offline: Option<Res<OfflineExport>>,
    mut build: ResMut<Build>,
) {
    build.eye = surface.map(|surface| surface.main_camera);
    let sun = stream.exterior_sun(&pilot.space);
    build.sun = sun;
    let selected = (|| -> Result<Scene, &'static str> {
        if editor.is_some()
            && build
                .settings
                .raster
                .and_then(|raster| raster.receiver)
                .is_some_and(|receiver| receiver.early_complete_c3)
        {
            return Err("the complete authored C3 atlas is unavailable in an editing session");
        }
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
        let scene = Scene {
            room,
            placements: placements.clone(),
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
                Err(error) => {
                    warn!(reason = ?error, "cooked sun arena preparation rejected");
                    if let Some(offline) = &offline {
                        offline.fail(format!(
                            "offline caster arena preparation rejected: {error:?}"
                        ));
                    }
                }
            }
        }
    }
    if build.selected {
        return;
    }
    let Some(wanted) = build.wanted.clone() else {
        return;
    };
    if build.retry.swap(false, Ordering::AcqRel) {
        build.attempted = None;
    }
    if build.attempted.as_ref() == Some(&wanted) {
        return;
    }
    let Some(rays) = build.current_rays else {
        return;
    };
    let settings = build.settings;
    build.attempted = Some(wanted.clone());
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let source = wanted.placements.clone();
    let direction = rays.map(f64::from);
    let variants = super::depth_probe::arena_mesh_variants();
    let task = IoTaskPool::get().spawn(async move {
        let grid = TileGrid::new(
            direction,
            settings.texel_meters,
            128,
            u64::from(settings.tile_links.get()),
        )
        .map_err(|_| ArenaError::Capacity)?;
        build_caster_upload(
            source,
            Arc::new(grid),
            3,
            ArenaLimits {
                body_bytes: u64::from(settings.gpu_bytes.get()),
                packet_bytes: u64::from(settings.packet_bytes.get()),
                tile_links: u64::from(settings.tile_links.get()),
            },
            variants,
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
    selected: bool,
    settings: CookedShadowUpload,
    phase: StreamingPhase,
    wanted: Option<Scene>,
    pending: Option<ArenaUploader>,
    resident: Option<CasterArena>,
    retiring: Option<Arc<AtomicBool>>,
    current_rays: Option<[u32; 3]>,
    projected_rays: Option<[u32; 3]>,
    reported_coverage: Option<bool>,
    eye: Option<Entity>,
    sun: Option<Entity>,
    submission: u64,
    producer: Option<PackedTileProducer>,
    attempted_raster: bool,
    admission: ArenaAdmission,
    arena_lease: Option<ArenaBacking>,
    reset_selected: bool,
}

struct ArenaAdmission {
    account: Account,
    retry_bytes: Option<u64>,
}

impl ArenaAdmission {
    fn reserve(&mut self, bytes: u64) -> Option<Lease> {
        let grant = self
            .account
            .allows_growth()
            .then(|| self.account.reserve(bytes))
            .flatten();
        self.retry_bytes = grant.is_none().then_some(bytes);
        grant
    }

    // A denied plan can contain tens of megabytes of host-side packed bodies.
    // Drop it, and do not repack the same source until the known backing fits.
    fn can_retry(&self, bytes: u64) -> bool {
        self.account.allows_growth() && self.account.free() >= bytes
    }
}

impl Upload {
    /// The plan charges exactly one physical group of transforms, bounds, mesh
    /// buffers and alpha mip chains. Both whole-scene and selected writers use it.
    fn admit_arena(
        &mut self,
        device: &RenderDevice,
        queue: &RenderQueue,
        plan: CasterArenaUpload,
    ) -> bool {
        if self.arena_lease.is_some() {
            return false;
        }
        let bytes = plan.body_bytes;
        let Some(mut lease) = self.admission.reserve(bytes) else {
            return false;
        };
        let Some(uploader) = ArenaUploader::new(device, plan) else {
            return false;
        };
        lease.confirm_upload(0, 0);
        self.arena_lease = Some(ArenaBacking {
            bytes,
            lease,
            queue: queue.clone(),
        });
        self.pending = Some(uploader);
        info!(target: "mundus_shadow_residency", event = "confirm", selected = self.selected, bytes, "live caster arena");
        true
    }

    fn retire(&mut self) {
        if let Some(ArenaBacking {
            bytes,
            mut lease,
            queue,
        }) = self.arena_lease.take()
        {
            let retired = Retired {
                pending: self.pending.take(),
                resident: self.resident.take(),
                producer: self.producer.take(),
            };
            let ready = Arc::new(AtomicBool::new(false));
            self.retiring = Some(ready.clone());
            lease.retire();
            let selected = self.selected;
            info!(target: "mundus_shadow_residency", event = "retire", selected, bytes, "live caster arena");
            queue.on_submitted_work_done(move || {
                retired.release();
                drop(lease);
                info!(target: "mundus_shadow_residency", event = "release", selected, bytes, "live caster arena");
                ready.store(true, Ordering::Release);
            });
        }
        self.projected_rays = None;
        self.attempted_raster = false;
    }
}

/// Opt-in sparse depth replay can borrow the same complete, published arena.
pub(super) fn mask_fixture_arena(world: &World) -> Option<&CasterArena> {
    world
        .get_resource::<Upload>()?
        .resident
        .as_ref()
        .filter(|arena| arena.selected.is_none())
}

struct ArenaBacking {
    bytes: u64,
    lease: Lease,
    queue: RenderQueue,
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.retire();
    }
}

struct Retired {
    pending: Option<ArenaUploader>,
    resident: Option<CasterArena>,
    producer: Option<PackedTileProducer>,
}

impl Retired {
    fn release(self) {
        // An opt-in probe can cache a bind group beyond the source generation.
        // Pending upload descriptors were never exposed to readers.
        if let Some(arena) = &self.resident {
            arena.affines.destroy();
            arena.bounds.destroy();
            for mesh in arena.meshes.values() {
                mesh.vertex.destroy();
                mesh.index.destroy();
            }
            for slot in arena.alpha.keys() {
                if let Some(texture) = arena.alpha_texture(*slot) {
                    texture.destroy();
                }
            }
        }
        drop((self.producer, self.pending, self.resident));
    }
}

fn extract(
    build: Extract<Res<Build>>,
    offline: Extract<Option<Res<OfflineExport>>>,
    phase: Extract<Option<Res<StreamingPhase>>>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    mut upload: ResMut<Upload>,
) {
    upload.phase = phase.as_deref().copied().unwrap_or_default();
    if upload
        .retiring
        .as_ref()
        .is_some_and(|entry| entry.load(Ordering::Acquire))
    {
        upload.retiring = None;
    }
    if upload.wanted != build.wanted {
        upload.retire();
        upload.admission.retry_bytes = None;
        upload.wanted = build.wanted.clone();
        upload.projected_rays = None;
        upload.reported_coverage = None;
        upload.attempted_raster = false;
    }
    if let Some(backing) = upload.arena_lease.as_ref()
        && upload.admission.account.pressure() != 0
    {
        let bytes = backing.bytes;
        upload.retire();
        upload.admission.retry_bytes = Some(bytes);
        if let Some(offline) = offline.as_ref() {
            offline.fail("shared memory pressure withdrew the offline caster arena".to_owned());
        }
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
    if let Some(bytes) = upload.admission.retry_bytes {
        if !upload.admission.can_retry(bytes) {
            return;
        }
        upload.admission.retry_bytes = None;
        if upload.selected {
            upload.reset_selected = true;
        } else {
            build.retry.store(true, Ordering::Release);
        }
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
    let admitted = upload.admit_arena(&device, &queue, result);
    if !admitted && let Some(offline) = offline.as_ref() {
        offline
            .fail("offline caster arena device or shared memory admission was rejected".to_owned());
    }
    upload.projected_rays = Some(projected_rays);
    info!(
        accepted = upload.pending.is_some(),
        create_us = started.elapsed().as_micros() as u64,
        "cooked sun candidate GPU allocations"
    );
}

fn issue(queue: Res<RenderQueue>, mut upload: ResMut<Upload>) {
    let settings = upload.settings;
    let phase = upload.phase;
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
    let deadline = (!phase.is_initial_loading())
        .then(|| start + Duration::from_micros(u64::from(settings.upload_budget_us.get())));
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
    mut export: Option<ResMut<Export>>,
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
    let (Some(policy), Some(arena)) = (lane.settings.raster, lane.resident.as_mut()) else {
        return;
    };
    if !lane.attempted_raster {
        lane.attempted_raster = true;
        let started = Instant::now();
        let layers = export.as_ref().and_then(|export| export.resident_layers());
        let readback = export.as_ref().map_or(0, |export| export.readback_bytes());
        let resolve = if lane.selected {
            policy.receiver.map_or(0, |r| {
                super::tile_restore::early_receiver_buffer_bytes(r.table_bytes.get())
            })
        } else {
            0
        };
        lane.producer = u64::from(lane.settings.gpu_bytes.get())
            .checked_sub(readback)
            .and_then(|available| available.checked_sub(resolve))
            .and_then(|available| {
                PackedTileProducer::new(
                    &device,
                    &queue,
                    arena,
                    policy,
                    available,
                    lane.submission,
                    layers,
                )
            });
        if lane.producer.is_none()
            && let Some(export) = &mut export
        {
            export.raster_admission_failed();
        }
        info!(
            prepared = lane.producer.is_some(),
            prepare_us = started.elapsed().as_micros() as u64,
            "cooked sun private raster preparation"
        );
    }
    if let Some(producer) = &mut lane.producer {
        let capture = raw.map(|_| TileCapture {
            app_frame: frame.0,
            camera: view.retained_view_entity.main_entity.id().to_bits(),
        });
        producer.raster(&mut ctx, arena, lane.submission, capture);
    }
}

pub(super) fn install_export(render: &mut SubApp) {
    render.add_systems(
        Core3d,
        export_completed
            .after(private_raster)
            .before(Core3dSystems::MainPass),
    );
}

fn export_completed(
    eye: ViewQuery<&ExtractedView>,
    mut upload: ResMut<Upload>,
    mut export: ResMut<Export>,
    lights: Query<(&MainEntity, &ExtractedDirectionalLight)>,
    mut ctx: RenderContext,
) {
    let view = eye.into_inner();
    if upload.eye != Some(view.retained_view_entity.main_entity.id())
        || view.retained_view_entity.auxiliary_entity.is_some()
    {
        return;
    }
    let light = lights.iter().find_map(|(entity, light)| {
        let rays = (light.transform.rotation() * Vec3::NEG_Z)
            .to_array()
            .map(f32::to_bits);
        (upload.sun == Some(entity.id())
            && light.shadow_maps_enabled
            && upload.projected_rays == Some(rays))
        .then_some(light)
    });
    let upload = &mut *upload;
    if let (Some(producer), Some(arena), Some(light)) =
        (&mut upload.producer, &upload.resident, light)
    {
        export.step(&mut ctx, producer, arena, light);
    } else {
        export.stale();
    }
}

#[cfg(test)]
mod arena_admission_tests {
    use super::*;

    #[test]
    fn denied_arena_waits_for_incumbent_fence_before_retrying() {
        let mut app = App::new();
        let (other, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                streaming_limit_bytes: std::num::NonZeroU64::new(100),
                ..default()
            },
        );
        let account = app
            .world()
            .resource::<Memory>()
            .account(Consumer::Shadow, BackingKind::Dedicated);
        let mut admission = ArenaAdmission {
            account,
            retry_bytes: None,
        };
        let mut incumbent = other.reserve(70).unwrap();
        incumbent.confirm_upload(0, 0);
        assert!(admission.reserve(40).is_none());
        let required = admission.retry_bytes.unwrap();
        assert_eq!(required, 40);
        assert!(!admission.can_retry(required));
        incumbent.retire();
        assert!(!admission.can_retry(required));
        drop(incumbent);
        assert!(admission.can_retry(required));
        let mut arena = admission.reserve(required).unwrap();
        assert_eq!(other.free(), 60);
        arena.confirm_upload(0, 0);
        arena.retire();
        assert_eq!(other.free(), 60);
        drop(arena);
        assert_eq!(other.free(), 100);
    }
}
