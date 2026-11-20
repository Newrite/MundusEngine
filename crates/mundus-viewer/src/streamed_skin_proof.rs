use std::{
    any::TypeId,
    collections::BTreeSet,
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use bevy::{
    camera::{CameraUpdateSystems, visibility::VisibleEntities},
    core_pipeline::core_3d::Opaque3d,
    diagnostic::FrameCount,
    light::NotShadowCaster,
    mesh::skinning::SkinnedMesh,
    pbr::{RenderMeshInstances, Shadow, SkinUniforms, skins_use_uniform_buffers},
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, Render, RenderApp, RenderSystems,
        render_phase::{BinnedPhaseItem, BinnedRenderPhase, ViewBinnedRenderPhases},
        renderer::RenderDevice,
        sync_world::MainEntity,
        view::{
            RetainedViewEntity,
            screenshot::{Capturing, Screenshot, ScreenshotCaptured},
        },
    },
    transform::TransformSystems,
    window::PrimaryWindow,
};
use mundus_world::Pose;
use serde::Serialize;

use crate::{
    Pilot, SceneIndex,
    environment::EnvironmentControls,
    geometry::MeshStream,
    pose,
    render::MainEye,
    skin::SkinClock,
    stream::{PlacementIdentity, Stream},
    terrain::TerrainStream,
    texture::TextureStream,
};

const NAMES: [&str; 2] = ["wind-branch-east", "wind-branch-west"];
const EYE: Vec3 = Vec3::new(0., 4., 11.3);
const TARGET: Vec3 = Vec3::new(0., 1.2, 4.5);
// The proof derives this f32 duration from the pinned original V7 rig wire.
// It records expected wrapped time from the active runtime phase and fixed clock.
const FIXTURE_CLIP_DURATION_SECONDS: f64 = 3.8_f32 as f64;

const TIMEOUT: Duration = Duration::from_secs(75);
const CAPTURE_TIMEOUT: u32 = 240;
const SETTLE: u8 = 14;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Capture,
    Lifecycle,
}

#[derive(Clone, Copy)]
enum Step {
    A,
    B,
    ShadowOff,
    Initial,
    Evicted,
    Reloaded,
}

impl Step {
    fn label(self) -> &'static str {
        match self {
            Self::A => "pose-a",
            Self::B => "pose-b",
            Self::ShadowOff => "pose-b-no-branch-shadows",
            Self::Initial => "courtyard-initial",
            Self::Evicted => "courtyard-evicted",
            Self::Reloaded => "courtyard-reloaded",
        }
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::A => Some(Self::B),
            Self::B => Some(Self::ShadowOff),
            Self::Initial => Some(Self::Evicted),
            Self::Evicted => Some(Self::Reloaded),
            Self::ShadowOff | Self::Reloaded => None,
        }
    }
}

#[derive(Resource)]
struct Proof {
    mode: Mode,
    step: Option<Step>,
    out: PathBuf,
    started: Instant,
    settled: u8,
    pending: Option<Snapshot>,
    attempts: u8,
    results: Vec<Observation>,
    original_entities: Vec<Entity>,
    frozen_camera: Pose,
    viewport: Option<[u32; 2]>,
}

#[derive(Clone)]
struct Snapshot {
    ticket: Arc<Ticket>,
    step: Step,
    mode: Mode,
    issued_frame: u32,
    resolution: [u32; 2],
    camera: Entity,
    camera_pose: Pose,
    models: Vec<Model>,
    main_visible_ids: Vec<String>,
    resident_rooms: Vec<String>,
    space: String,
    crossings: u32,
    skin_clock_seconds: f64,
    water_clock_seconds: Option<f32>,
    courtyard_skin_reservation_bytes: Option<u64>,
    skin_budget_bytes: u64,
    retiring_skin_bytes: u128,
}

#[derive(Default)]
struct Ticket {
    capture_frame: OnceLock<u32>,
    observation: OnceLock<Observation>,
    image: Mutex<Option<Image>>,
}

#[derive(Clone)]
struct Model {
    name: String,
    entity: Entity,
    joints: Vec<Entity>,
    mesh: AssetId<Mesh>,
    inverse_bind_asset_id: String,
    phase_seconds: f64,
    clip_time: f32,
}

#[derive(Clone, Copy, Default, Serialize)]
struct BufferHigh {
    staging_bytes: u64,
    current_gpu_bytes: u64,
    previous_gpu_bytes: u64,
    largest_gpu_buffer_bytes: u64,
}

#[derive(Clone, Serialize)]
struct Observation {
    checkpoint: &'static str,
    phase: &'static str,
    frame: u32,
    capture_frame: Option<u32>,
    resolution: [u32; 2],
    camera: Pose,
    skins: Vec<SkinObservation>,
    space: String,
    crossings: u32,
    resident_rooms: Vec<String>,
    courtyard_skin_reservation_bytes: Option<u64>,
    skin_budget_bytes: u64,
    retiring_skin_bytes: u128,
    skin_clock_seconds: f64,
    water_clock_seconds: Option<f32>,
    resident_skin_count: usize,
    registered_skin_count: usize,
    main_visible_ids: Vec<String>,
    main_opaque_queued_ids: BTreeSet<String>,
    main_opaque_occupied_bins: usize,
    directional_shadow_cascades: Vec<PhaseObservation>,
    staging_bytes: u64,
    current_gpu_bytes: u64,
    previous_gpu_bytes: u64,
    storage_binding_limit_bytes: u64,
    prepared_high_water: BufferHigh,
}

#[derive(Clone, Serialize)]
struct SkinObservation {
    placement_id: String,
    entity: u64,
    joint_entities: Vec<u64>,
    mesh_asset_id: String,
    inverse_bind_asset_id: String,
    offset_joints: u32,
    phase_seconds: f64,
    clip_time: f32,
    world_joint_matrix_columns: Vec<[f32; 16]>,
}

#[derive(Clone, Default, Serialize)]
struct PhaseObservation {
    queued_ids: BTreeSet<String>,
    occupied_bins: usize,
}

#[derive(Resource, Default)]
struct RenderProbe {
    request: Option<Snapshot>,
    high: BufferHigh,
}

pub(super) fn install(app: &mut App) -> io::Result<()> {
    let Some(out) = std::env::var_os("MUNDUS_STREAMED_SKIN_PROOF") else {
        return Ok(());
    };
    let out = PathBuf::from(out);
    if !out.is_absolute() || !out.is_dir() || out.join("checkpoint-observations.json").exists() {
        return Err(io::Error::other(
            "proof needs a fresh absolute output directory",
        ));
    }
    let route = app.world().contains_resource::<crate::route::Route>();
    let mode = match std::env::var("MUNDUS_STREAMED_SKIN_PROOF_MODE")
        .ok()
        .as_deref()
    {
        Some("capture") if !route => Mode::Capture,
        Some("lifecycle") if route => Mode::Lifecycle,
        _ => {
            return Err(io::Error::other(
                "capture needs ordinary viewer; lifecycle needs --route",
            ));
        }
    };
    if app.world().resource::<SceneIndex>().0.id != "portal-lab" {
        return Err(io::Error::other(
            "short proof requires the private Portal Lab fixture",
        ));
    }
    let frozen_camera = pose(Transform::from_translation(EYE).looking_at(TARGET, Vec3::Y));
    if mode == Mode::Capture {
        let mut pilot = app.world_mut().resource_mut::<Pilot>();
        pilot.pose = frozen_camera;
        pilot.open = false;
        app.world_mut()
            .resource_mut::<EnvironmentControls>()
            .scripted_seconds = Some(0.);
    }
    let step = if mode == Mode::Capture {
        Step::A
    } else {
        Step::Initial
    };
    app.insert_resource(SkinClock(if mode == Mode::Capture { 0. } else { 1. }))
        .insert_resource(Proof {
            mode,
            step: Some(step),
            out,
            started: Instant::now(),
            settled: 0,
            pending: None,
            attempts: 0,
            results: Vec::new(),
            original_entities: Vec::new(),
            frozen_camera,
            viewport: None,
        })
        .add_systems(
            PostUpdate,
            drive
                .after(TransformSystems::Propagate)
                .after(CameraUpdateSystems),
        );
    app.sub_app_mut(RenderApp)
        .init_resource::<RenderProbe>()
        .add_systems(ExtractSchedule, transfer)
        .add_systems(
            Render,
            prepared
                .after(RenderSystems::PrepareBindGroups)
                .before(RenderSystems::Render),
        );
    Ok(())
}

fn fail(proof: &mut Proof, exit: &mut MessageWriter<AppExit>, reason: &str) {
    eprintln!("STREAMED_SKIN_PROOF_FAILED {reason}");
    proof.step = None;
    proof.pending = None;
    exit.write(AppExit::error());
}

#[expect(
    clippy::too_many_arguments,
    reason = "The proof observes independent native resources"
)]
fn drive(
    mut proof: ResMut<Proof>,
    mut clock: ResMut<SkinClock>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    index: Res<SceneIndex>,
    meshes: Res<MeshStream>,
    textures: Res<TextureStream>,
    terrain: Res<TerrainStream>,
    env: Res<EnvironmentControls>,
    frame: Res<FrameCount>,
    window: Query<&Window, With<PrimaryWindow>>,
    camera: Query<(Entity, &Camera, &VisibleEntities), With<MainEye>>,
    models: Query<(
        Entity,
        &PlacementIdentity,
        &SkinnedMesh,
        &Mesh3d,
        Has<NotShadowCaster>,
    )>,
    entities: Query<Entity>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(step) = proof.step else { return };
    if proof.started.elapsed() > TIMEOUT {
        fail(
            &mut proof,
            &mut exit,
            &format!("deadline in {}", step.label()),
        );
        return;
    }
    let (Ok(window), Ok((camera, camera_state, camera_visible))) =
        (window.single(), camera.single())
    else {
        return;
    };
    let size = window.physical_size().to_array();
    if proof.viewport.is_some_and(|old| old != size) {
        fail(&mut proof, &mut exit, "native viewport changed");
        return;
    }
    if proof.mode == Mode::Capture
        && (pilot.pose != proof.frozen_camera || pilot.open || env.scripted_seconds != Some(0.))
    {
        fail(
            &mut proof,
            &mut exit,
            "capture camera, portal, or water clock changed",
        );
        return;
    }
    if camera_state
        .physical_viewport_size()
        .map(|extent| extent.to_array())
        != Some(size)
    {
        return;
    }
    if let Some(request) = proof.pending.clone() {
        let too_old = frame.0.wrapping_sub(request.issued_frame) > CAPTURE_TIMEOUT;
        let image_available = request.ticket.image.lock().is_ok_and(|img| img.is_some());
        if proof.mode == Mode::Capture && !image_available && !too_old {
            return;
        }
        if request.ticket.observation.get().is_none() {
            if !too_old {
                return;
            }
            proof.pending = None;
            if proof.attempts >= 3 {
                fail(
                    &mut proof,
                    &mut exit,
                    &format!("no prepared render acknowledgment for {}", step.label()),
                );
            }
            return;
        }
        if proof.mode == Mode::Capture {
            let Some(image) = request
                .ticket
                .image
                .lock()
                .ok()
                .and_then(|mut img| img.take())
            else {
                if too_old {
                    fail(&mut proof, &mut exit, "screenshot readback timed out");
                }
                return;
            };
            let file = proof.out.join(format!("{}.png", step.label()));
            if let Err(error) = save_png(image, &file, size) {
                fail(&mut proof, &mut exit, &error.to_string());
                return;
            }
        }
        let observation = request
            .ticket
            .observation
            .get()
            .expect("prepared receipt")
            .clone();
        advance(
            &mut proof,
            observation,
            &mut clock,
            &mut commands,
            &mut exit,
        );
        return;
    }

    let (reservation, budget, retiring) = stream.short_proof_skin_lease("courtyard");
    let room_ready = stream.ready("courtyard") && pilot.space == "courtyard";
    let active = match step {
        Step::A | Step::B | Step::ShadowOff => {
            room_ready && textures.settled() && meshes.settled() && terrain.settled()
        }
        Step::Initial => room_ready && pilot.crossings == 0,
        Step::Evicted => {
            pilot.space == "observatory"
                && reservation.is_none()
                && retiring == 0
                && proof
                    .original_entities
                    .iter()
                    .all(|&old| entities.get(old).is_err())
        }
        Step::Reloaded => room_ready && pilot.crossings == 2,
    };
    if !active {
        proof.settled = 0;
        return;
    }
    let wait = if proof.mode == Mode::Capture {
        SETTLE
    } else {
        2
    };
    if proof.settled < wait {
        proof.settled += 1;
        return;
    }

    let mut selected = Vec::new();
    let mut visible = Vec::new();
    if !matches!(step, Step::Evicted) {
        let Some(slot) = index.2.meshes.get("wind-bent-branch") else {
            return;
        };
        let Some(skin) = meshes.selected_skin(*slot) else {
            return;
        };
        let seen = camera_visible.get(TypeId::of::<Mesh3d>());
        for (entity, identity, rig, mesh, no_shadow) in &models {
            if identity.space.as_ref() != "courtyard"
                || !NAMES.contains(&identity.record.id.as_str())
            {
                continue;
            }
            if (proof.mode == Mode::Capture && no_shadow != matches!(step, Step::ShadowOff))
                || rig.joints.len() != 5
            {
                return;
            }
            let name = identity.record.id.clone();
            if seen.contains(&entity) {
                visible.push(name.clone());
            }
            let phase_seconds = skin.rig.phase_seconds("courtyard", &name);
            selected.push(Model {
                name,
                entity,
                joints: rig.joints.clone(),
                mesh: mesh.id(),
                inverse_bind_asset_id: format!("{:?}", rig.inverse_bindposes.id()),
                phase_seconds,
                clip_time: (clock.0.rem_euclid(FIXTURE_CLIP_DURATION_SECONDS)
                    + phase_seconds.rem_euclid(FIXTURE_CLIP_DURATION_SECONDS))
                .rem_euclid(FIXTURE_CLIP_DURATION_SECONDS) as f32,
            });
        }
        if selected.len() != 2 {
            return;
        }
    }
    selected.sort_by(|a, b| a.name.cmp(&b.name));
    visible.sort();
    if proof.mode == Mode::Capture && visible.len() != 2 {
        return;
    }
    proof.viewport = Some(size);
    let ticket = Arc::new(Ticket::default());
    if proof.mode == Mode::Capture {
        let mut capture = commands.spawn(Screenshot::primary_window());
        let mark = ticket.clone();
        capture.observe(move |_: On<Add<Capturing>>, frame: Res<FrameCount>| {
            let _ = mark.capture_frame.set(frame.0);
        });
        let receive = ticket.clone();
        capture.observe(move |mut e: On<ScreenshotCaptured>| {
            if let Ok(mut image) = receive.image.lock() {
                *image = Some(std::mem::take(&mut e.image));
            }
        });
    }
    proof.attempts += 1;
    proof.pending = Some(Snapshot {
        ticket,
        step,
        mode: proof.mode,
        issued_frame: frame.0,
        resolution: size,
        camera,
        camera_pose: pilot.pose,
        models: selected,
        main_visible_ids: visible,
        space: pilot.space.clone(),
        resident_rooms: stream.resident_names().map(str::to_owned).collect(),
        crossings: pilot.crossings,
        skin_clock_seconds: clock.0,
        water_clock_seconds: env.scripted_seconds,
        courtyard_skin_reservation_bytes: reservation,
        skin_budget_bytes: budget,
        retiring_skin_bytes: retiring,
    });
}

fn advance(
    proof: &mut Proof,
    observation: Observation,
    clock: &mut SkinClock,
    commands: &mut Commands,
    exit: &mut MessageWriter<AppExit>,
) {
    let Some(step) = proof.step else { return };
    println!(
        "STREAMED_SKIN_PROOF_CHECKPOINT {} frame={} registered={}",
        observation.checkpoint, observation.frame, observation.registered_skin_count
    );
    if matches!(step, Step::Initial) {
        if let Some(request) = &proof.pending {
            proof.original_entities = request
                .models
                .iter()
                .flat_map(|m| std::iter::once(m.entity).chain(m.joints.iter().copied()))
                .collect();
        }
    }
    if matches!(step, Step::B) {
        if let Some(request) = &proof.pending {
            for model in &request.models {
                commands.entity(model.entity).insert(NotShadowCaster);
            }
        }
    }
    if matches!(step, Step::A) {
        clock.0 = 1.;
    }
    proof.pending = None;
    proof.results.push(observation);
    proof.attempts = 0;
    proof.settled = 0;
    proof.step = step.next();
    if proof.step.is_none() {
        let path = proof.out.join("checkpoint-observations.json");
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let mut file = BufWriter::new(File::create_new(path)?);
            serde_json::to_writer_pretty(&mut file, &proof.results)?;
            file.flush()?;
            Ok(())
        })();
        if let Err(err) = result {
            fail(proof, exit, &err.to_string());
        } else if proof.mode == Mode::Capture {
            exit.write(AppExit::Success);
        }
    }
}

fn save_png(
    image: Image,
    path: &std::path::Path,
    size: [u32; 2],
) -> Result<(), Box<dyn std::error::Error>> {
    let rgb = image.try_into_dynamic()?.to_rgb8();
    if [rgb.width(), rgb.height()] != size || !crate::route::contains_pixel_variation(rgb.as_raw())
    {
        return Err("invalid native framebuffer".into());
    }
    let mut file = BufWriter::new(File::create_new(path)?);
    rgb.write_to(&mut file, image::ImageFormat::Png)?;
    file.flush()?;
    Ok(())
}

fn transfer(main: Res<MainWorld>, mut render: ResMut<RenderProbe>) {
    render.request = main.resource::<Proof>().pending.clone();
}

fn membership<B: BinnedPhaseItem>(
    phase: &BinnedRenderPhase<B>,
    model: &[Model],
) -> PhaseObservation {
    let mut proof = PhaseObservation::default();
    for items in phase.batchable_meshes.values() {
        let mut hit = false;
        for m in model
            .iter()
            .filter(|m| items.entities().contains_key(&MainEntity::from(m.entity)))
        {
            proof.queued_ids.insert(m.name.clone());
            hit = true;
        }
        if hit {
            proof.occupied_bins += 1;
        }
    }
    for items in phase.unbatchable_meshes.values() {
        let mut hit = false;
        for m in model
            .iter()
            .filter(|m| items.entities.contains_key(&MainEntity::from(m.entity)))
        {
            proof.queued_ids.insert(m.name.clone());
            hit = true;
        }
        if hit {
            proof.occupied_bins += 1;
        }
    }
    proof
}

#[expect(
    clippy::too_many_arguments,
    reason = "Prepared skin/queue evidence comes from distinct render resources"
)]
fn prepared(
    mut render: ResMut<RenderProbe>,
    frame: Res<FrameCount>,
    device: Res<RenderDevice>,
    skins: Res<SkinUniforms>,
    meshes: Res<RenderMeshInstances>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
    shadows: Res<ViewBinnedRenderPhases<Shadow>>,
) {
    let staging = skins.current_staging_buffer.len() as u64 * 64;
    let current = skins.current_buffer.size();
    let previous = skins.prev_buffer.size();
    render.high.staging_bytes = render.high.staging_bytes.max(staging);
    render.high.current_gpu_bytes = render.high.current_gpu_bytes.max(current);
    render.high.previous_gpu_bytes = render.high.previous_gpu_bytes.max(previous);
    render.high.largest_gpu_buffer_bytes = render
        .high
        .largest_gpu_buffer_bytes
        .max(current.max(previous));
    let Some(req) = render.request.as_ref() else {
        return;
    };
    if req.ticket.observation.get().is_some() {
        return;
    }
    let capture_frame = req.ticket.capture_frame.get().copied();
    if req.mode == Mode::Capture && capture_frame != Some(frame.0) {
        return;
    }
    let limits = device.limits();
    let limit = u64::from(limits.max_storage_buffer_binding_size);
    if skins_use_uniform_buffers(&limits)
        || staging > current
        || current > limit
        || previous > limit
    {
        return;
    }
    let count = skins.all_skins().count();
    if count != req.models.len() {
        return;
    }
    let mut records = Vec::new();
    for m in &req.models {
        let e = MainEntity::from(m.entity);
        if meshes.mesh_asset_id(e) != Some(m.mesh) {
            return;
        }
        let Some(offset) = skins.skin_index(e) else {
            return;
        };
        let start = offset as usize;
        let Some(matrices) = skins.current_staging_buffer.get(start..start + 5) else {
            return;
        };
        records.push(SkinObservation {
            placement_id: m.name.clone(),
            entity: m.entity.to_bits(),
            joint_entities: m.joints.iter().map(|e| e.to_bits()).collect(),
            mesh_asset_id: format!("{:?}", m.mesh),
            inverse_bind_asset_id: m.inverse_bind_asset_id.clone(),
            offset_joints: offset,
            phase_seconds: m.phase_seconds,
            clip_time: m.clip_time,
            world_joint_matrix_columns: matrices.iter().map(Mat4::to_cols_array).collect(),
        });
    }
    let cam = MainEntity::from(req.camera);
    let view = RetainedViewEntity::new(cam, None, 0);
    let main = opaque
        .0
        .get(&view)
        .map_or_else(PhaseObservation::default, |phase| {
            membership(phase, &req.models)
        });
    let cascades: Vec<_> = shadows
        .0
        .iter()
        .filter(|(view, _)| view.auxiliary_entity == Some(cam))
        .map(|(_, phase)| membership(phase, &req.models))
        .filter(|p| p.occupied_bins > 0)
        .collect();
    if req.mode == Mode::Capture {
        let members: BTreeSet<_> = cascades.iter().flat_map(|p| p.queued_ids.iter()).collect();
        let expected = if matches!(req.step, Step::ShadowOff) {
            0
        } else {
            2
        };
        if main.queued_ids.len() != 2 || members.len() != expected {
            return;
        }
    }
    let _ = req.ticket.observation.set(Observation {
        checkpoint: req.step.label(),
        phase: "prepared_render",
        frame: frame.0,
        capture_frame,
        resolution: req.resolution,
        camera: req.camera_pose,
        skins: records,
        space: req.space.clone(),
        crossings: req.crossings,
        resident_rooms: req.resident_rooms.clone(),
        courtyard_skin_reservation_bytes: req.courtyard_skin_reservation_bytes,
        skin_budget_bytes: req.skin_budget_bytes,
        retiring_skin_bytes: req.retiring_skin_bytes,
        skin_clock_seconds: req.skin_clock_seconds,
        water_clock_seconds: req.water_clock_seconds,
        resident_skin_count: req.models.len(),
        registered_skin_count: count,
        main_visible_ids: req.main_visible_ids.clone(),
        main_opaque_queued_ids: main.queued_ids,
        main_opaque_occupied_bins: main.occupied_bins,
        directional_shadow_cascades: cascades,
        staging_bytes: staging,
        current_gpu_bytes: current,
        previous_gpu_bytes: previous,
        storage_binding_limit_bytes: limit,
        prepared_high_water: render.high,
    });
}
