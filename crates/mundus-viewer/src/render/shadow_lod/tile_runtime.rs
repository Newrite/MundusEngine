//! Opt-in prewarm of the active exterior's fixed cooked caster buffers.

use super::{
    tile_arena::{ArenaError, ArenaLimits, CasterArenaUpload, build_caster_upload},
    tile_coverage::TileGrid,
    tile_upload::{ArenaUploader, CasterArena},
};
use crate::{Pilot, config::CookedShadowUpload, stream::Stream};
use bevy::{
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        renderer::{RenderDevice, RenderQueue},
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

pub(super) fn install(app: &mut App, settings: CookedShadowUpload) {
    app.insert_resource(Build::new(settings))
        .add_systems(Update, prepare_scene);
    app.sub_app_mut(RenderApp)
        .insert_resource(Upload {
            settings,
            wanted: None,
            pending: None,
            resident: None,
            retiring: None,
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
}

#[derive(Clone)]
struct Scene {
    room: Entity,
    rays: [f32; 3],
    placements: Arc<PlacementPages>,
}

impl PartialEq for Scene {
    fn eq(&self, other: &Self) -> bool {
        self.room == other.room
            && self.rays.map(f32::to_bits) == other.rays.map(f32::to_bits)
            && Arc::ptr_eq(&self.placements, &other.placements)
    }
}

#[derive(Resource)]
struct Build {
    settings: CookedShadowUpload,
    wanted: Option<Scene>,
    attempted: Option<Scene>,
    job: Option<Job>,
    ready: Mutex<Option<(Scene, CasterArenaUpload)>>,
    last_rejection: Option<&'static str>,
}

impl Build {
    fn new(settings: CookedShadowUpload) -> Self {
        Self {
            settings,
            wanted: None,
            attempted: None,
            job: None,
            ready: Mutex::new(None),
            last_rejection: None,
        }
    }
}

struct Job {
    scene: Scene,
    cancel: Arc<AtomicBool>,
    task: Task<Result<CasterArenaUpload, ArenaError>>,
}

fn prepare_scene(
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    transforms: Query<&GlobalTransform>,
    mut build: ResMut<Build>,
) {
    let selected = (|| -> Result<Scene, &'static str> {
        let sun = stream.exterior_sun(&pilot.space).ok_or("no exterior sun")?;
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
        let rays = (transforms
            .get(sun)
            .map_err(|_| "sun transform is unprepared")?
            .rotation()
            * Vec3::NEG_Z)
            .to_array();
        Ok(Scene {
            room,
            rays,
            placements: placements.clone(),
        })
    })();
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
                        Some((job.scene, plan));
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
    let settings = build.settings;
    build.attempted = Some(wanted.clone());
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let source = wanted.placements.clone();
    let direction = wanted.rays.map(f64::from);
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
            &worker_cancel,
        )
    });
    build.job = Some(Job {
        scene: wanted,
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
}

struct Retired {
    _pending: Option<ArenaUploader>,
    _resident: Option<CasterArena>,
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
                ready,
            });
            queue.on_submitted_work_done(move || {
                done.store(true, Ordering::Release);
            });
        }
        upload.wanted = build.wanted.clone();
    }
    if upload.retiring.is_some() || upload.pending.is_some() || upload.resident.is_some() {
        return;
    }
    let Some((scene, result)) = build.ready.lock().expect("cooked sun warm result").take() else {
        return;
    };
    if upload.wanted.as_ref() != Some(&scene) {
        return;
    }
    let started = Instant::now();
    upload.pending = ArenaUploader::new(&device, result);
    info!(
        accepted = upload.pending.is_some(),
        create_us = started.elapsed().as_micros() as u64,
        "cooked sun candidate GPU allocations"
    );
}

fn issue(queue: Res<RenderQueue>, mut upload: ResMut<Upload>) {
    let settings = upload.settings;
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
                "cooked sun caster GPU arena current"
            );
        }
        return;
    }
    let start = Instant::now();
    let deadline = start + Duration::from_micros(u64::from(settings.upload_budget_us.get()));
    let bytes = pending.issue(
        &queue,
        settings.upload_bytes_per_frame.get() as usize,
        deadline,
    );
    if bytes != 0 {
        debug!(
            bytes,
            elapsed_us = start.elapsed().as_micros() as u64,
            "cooked sun caster upload"
        );
    }
}

fn acknowledge(queue: Res<RenderQueue>, mut upload: ResMut<Upload>) {
    if let Some(pending) = &mut upload.pending {
        pending.after_submit(&queue);
    }
}
