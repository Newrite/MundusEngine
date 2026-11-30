//! Observes ordinary local-shadow GPU preprocessing as a light leaves and re-enters the eye.
//!
//! The example audits the bin-unpacking jobs and bind groups that the stock GPU
//! preprocessing path keeps per (view, phase), every frame, for two lights: the
//! focus light that leaves and re-enters, and an unaffected control light that
//! keeps drawing throughout.
//!
//! Modes:
//!
//! - `baseline`: no injected reset. Records orphaned jobs/bind groups as the
//!   reproduction evidence, then quarantines them before graph execution so the
//!   run cannot dispatch invalid work.
//! - `candidate`: injects `reset_jobs`/`reset_groups` in the example only. Used
//!   against the unfixed renderer to show that a paired reset is sufficient.
//! - `fixed`: no injected reset. The production implementation must supply
//!   cleanliness on its own.
//!
//! `NoIndirectDrawing` is applied only to the main camera here, which is the
//! ordinary viewer's policy. Point and spot shadow roots still run GPU
//! preprocessing, so `direct-camera` is not a direct-shadow control; it checks
//! that shadow preprocessing work stays active while the eye is direct.
//!
//! The physical oracle is retained: the unaffected light keeps drawing, the
//! sampled depth is the current frame's, positive depths match the
//! projection-derived value within 0.002, and re-entry moves the focus light's
//! Z so a depth image from the earlier stage cannot satisfy it.

use bevy::{
    app::PluginsState,
    camera::{RenderTarget, ScalingMode},
    core_pipeline::schedule::{RootNonCameraView, camera_driver},
    diagnostic::FrameCount,
    ecs::system::RunSystemOnce,
    light::{DirectionalLightShadowMap, PointLightShadowMap},
    pbr::{
        BinUnpackingBindGroups, ExtractedPointLight, LightEntity, MeshInputUniform, MeshUniform,
        Shadow, ShadowView, SkipGpuPreprocess, UniformAllocationBindGroups,
        prepare_preprocess_bind_groups,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        batching::gpu_preprocessing::{
            BatchedInstanceBuffers, PreprocessWorkItem, PreprocessWorkItemBuffers,
            SceneUnpackingBuffers, SceneUnpackingBuffersKey, SceneUnpackingJob,
            clear_scene_unpacking_buffers,
        },
        pipelined_rendering::PipelinedRenderingPlugin,
        render_phase::ViewBinnedRenderPhases,
        render_resource::Buffer,
        renderer::{
            RenderAdapterInfo, RenderContext, RenderDevice, RenderGraph, RenderGraphSystems,
        },
        settings::WgpuSettings,
        texture::DepthStencilViews,
        view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde::Serialize;
use serde_json::json;
use std::{
    any::TypeId,
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

const SIDE: u32 = 64;
const LIGHT_X: [f32; 2] = [-2., 2.];
const NEAR: f32 = 0.1;
/// Frames of per-frame audit retained, covering every stage's transition.
const HISTORY: usize = 48;
/// Settled updates before a stage is sampled.
const WARMUP: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Baseline,
    Candidate,
    Fixed,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
            Self::Fixed => "fixed",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum LightKind {
    Point,
    Spot,
}

impl LightKind {
    fn name(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::Spot => "spot",
        }
    }
}

#[derive(Resource)]
struct Probe {
    lights: [Entity; 2],
    kind: LightKind,
    /// Face used for physical depth readback. The audit covers every face.
    depth_face: Arc<AtomicU32>,
    mode: Mode,
    capture: AtomicBool,
    depth: DepthMailbox,
    state: Arc<Mutex<ProbeState>>,
}

type DepthMailbox = Arc<Mutex<[Option<Depth>; 2]>>;

#[derive(Default)]
struct ProbeState {
    frames: VecDeque<FrameRecord>,
    /// Nonempty orphan group observations removed before graph execution.
    quarantined_group_observations: usize,
    orphan_group_observations: usize,
}

#[derive(Clone)]
struct FrameRecord {
    frame: u32,
    faces: Vec<FaceAudit>,
    depth: [Option<Depth>; 2],
    /// Diagnostic dump of every retained scene key: `[is_shadow_phase,
    /// main_entity bits, subview_index, indexed_jobs, non_indexed_jobs]`.
    scene_dump: Vec<[u64; 5]>,
}

#[derive(Clone, Serialize)]
struct FaceAudit {
    slot: usize,
    light: u64,
    face: u32,
    view_entity: Option<u64>,
    is_shadow_phase: bool,
    light_extracted: bool,
    phase_present: bool,
    root_scheduled: bool,
    /// This phase can publish current work. A live face may have no casters.
    expects_work: bool,
    /// Whether this (view, shadow phase) key exists in the scene unpacking map.
    scene_key_present: bool,
    /// Whether this view has preprocessing work-item buffers for the shadow phase.
    work_items_present: bool,
    work_items_indirect: Option<bool>,
    metadata_len: [usize; 2],
    jobs: Vec<JobAudit>,
    unpack_groups: Vec<u32>,
    allocation_groups: Vec<u32>,
    /// Nonempty jobs or groups for a view that expects no work this frame.
    orphan_jobs: bool,
    orphan_groups: bool,
    /// Every job's metadata index resolves in the current metadata arrays.
    metadata_in_range: bool,
    /// Job metadata indices and bind-group metadata indices agree one-for-one.
    jobs_match_groups: bool,
    metadata_indices_unique: bool,
    #[serde(skip)]
    key: SceneUnpackingBuffersKey,
}

#[derive(Clone, Serialize)]
struct JobAudit {
    indexed: bool,
    unpack_index: u32,
    allocate_index: u32,
    /// Destination work-item interval the current metadata describes.
    metadata_work_items: Option<[u64; 2]>,
    allocation_metadata_bin_count: Option<u32>,
    /// Bounds only: the range fits this view's work-item buffer. Ranges that
    /// fit say nothing about which view the metadata belongs to.
    range_within_work_buffer: bool,
    bin_count: u32,
    instance_count: u32,
    work_items_logical: Option<usize>,
    work_items_physical: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Depth {
    frame: u32,
    view: u64,
    pixel: [[u32; 2]; 2],
    measured: [f32; 2],
    expected: [f32; 2],
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let usage = "usage: shadow_view_reentry dx12|vulkan|metal baseline|candidate|fixed [point|spot] [indirect-camera|direct-camera]";
    let [backend, mode, controls @ ..] = args.as_slice() else {
        return Err(usage.into());
    };
    let backend = match backend.as_str() {
        "dx12" => wgpu::Backends::DX12,
        "vulkan" => wgpu::Backends::VULKAN,
        "metal" => wgpu::Backends::METAL,
        _ => return Err(usage.into()),
    };
    let mode = match mode.as_str() {
        "baseline" => Mode::Baseline,
        "candidate" => Mode::Candidate,
        "fixed" => Mode::Fixed,
        _ => return Err(usage.into()),
    };
    let (kind, direct_camera) = match controls
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["point"] | ["point", "indirect-camera"] => (LightKind::Point, false),
        ["spot"] | ["spot", "indirect-camera"] => (LightKind::Spot, false),
        ["point", "direct-camera"] => (LightKind::Point, true),
        ["spot", "direct-camera"] => (LightKind::Spot, true),
        _ => return Err(usage.into()),
    };
    let mut settings = WgpuSettings {
        backends: Some(backend),
        ..default()
    };
    settings.instance_flags |=
        wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL;
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: ExitCondition::DontExit,
                ..default()
            })
            .set(RenderPlugin {
                render_creation: settings.into(),
                synchronous_pipeline_compilation: true,
                ..default()
            })
            .disable::<WinitPlugin>()
            .disable::<PipelinedRenderingPlugin>(),
    );
    app.insert_resource(PointLightShadowMap {
        size: SIDE as usize,
    });
    app.insert_resource(DirectionalLightShadowMap {
        size: SIDE as usize,
    });
    let lights = setup(app.world_mut(), kind, direct_camera);
    let depth_face = Arc::new(AtomicU32::new(u32::MAX));
    let depth = DepthMailbox::default();
    let state = Arc::new(Mutex::new(ProbeState::default()));
    let render = app.sub_app_mut(RenderApp);
    render
        .insert_resource(Probe {
            lights,
            kind,
            depth_face: depth_face.clone(),
            mode,
            capture: AtomicBool::new(false),
            depth: depth.clone(),
            state: state.clone(),
        })
        .init_resource::<FrameCount>()
        .add_systems(
            Render,
            audit_jobs
                .in_set(RenderSystems::PrepareBindGroups)
                .after(prepare_preprocess_bind_groups),
        )
        .add_systems(
            RenderGraph,
            capture_depth
                .in_set(RenderGraphSystems::Render)
                .after(camera_driver)
                .before(RenderGraphSystems::Submit),
        );
    if mode == Mode::Candidate {
        render.add_systems(
            Render,
            (
                reset_jobs
                    .in_set(RenderSystems::PrepareResources)
                    .before(clear_scene_unpacking_buffers),
                reset_groups
                    .in_set(RenderSystems::PrepareBindGroups)
                    .before(prepare_preprocess_bind_groups),
            ),
        );
    }
    while app.plugins_state() == PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
    // Select the depth face from real renderer work before any lifecycle change.
    for _ in 0..WARMUP {
        app.update();
    }
    let depth_face = depth_face.load(Ordering::Relaxed);
    if depth_face == u32::MAX {
        return Err("no shadow face produced preprocessing jobs for the focus light".into());
    }
    let mut last_frame = state
        .lock()
        .unwrap()
        .frames
        .back()
        .map_or(0, |record| record.frame);
    let render = app.sub_app(RenderApp).world();
    let info = render.resource::<RenderAdapterInfo>();
    println!(
        "{}",
        json!({
            "mode": mode.name(), "light_kind": kind.name(), "direct_camera": direct_camera,
            "backend": format!("{:?}", info.backend), "adapter": info.name,
            "vendor": info.vendor, "device": info.device, "driver": info.driver,
            "driver_info": info.driver_info,
            "depth_shadow_subview": depth_face,
            "orphan_guard": match mode {
                Mode::Baseline => "nonempty orphan groups are audited then quarantined before the graph",
                _ => "no quarantine is applied; any orphan key fails the stage",
            },
            "direct_camera_scope": "NoIndirectDrawing covers the main camera only; local shadow views keep GPU preprocessing",
            "shadow_map_size": SIDE,
        })
    );

    let mut failures: Vec<String> = Vec::new();
    let recycled_metadata = check_recycled_metadata(render, lights, depth_face, mode)?;
    if !recycled_metadata.passed {
        failures
            .push("recycled metadata: stale job lifetime did not match the selected arm".into());
    }
    let mut orphan_observations = 0usize;
    let mut orphan_keys = HashSet::new();
    let mut first_focus_view = None;
    let mut staging = Vec::new();

    for (stage_name, present, z) in [
        ("initial", true, 3.0f32),
        ("departed", false, 3.0),
        ("returned", true, 3.4),
    ] {
        {
            let mut transform = app
                .world_mut()
                .get_mut::<Transform>(lights[0])
                .expect("focus light transform");
            transform.translation.x = if present { LIGHT_X[0] } else { -200. };
            transform.translation.z = z;
        }
        for _ in 0..WARMUP {
            app.update();
        }
        app.sub_app(RenderApp)
            .world()
            .resource::<Probe>()
            .capture
            .store(true, Ordering::Relaxed);
        app.update();
        let render = app.sub_app(RenderApp).world();
        render
            .resource::<RenderDevice>()
            .wgpu_device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(10)),
            })?;
        let sampled = std::mem::take(&mut *depth.lock().unwrap());

        // Attach this frame's depth samples to the frame the audit recorded.
        let mut state = state.lock().unwrap();
        if let Some(record) = state.frames.back_mut() {
            for (slot, sample) in sampled.iter().enumerate() {
                if sample.as_ref().is_some_and(|d| d.frame == record.frame) {
                    record.depth[slot] = *sample;
                }
            }
        }
        let frames = state
            .frames
            .iter()
            .filter(|record| record.frame > last_frame)
            .cloned()
            .collect::<Vec<_>>();
        if let Some(max) = frames.iter().map(|record| record.frame).max() {
            last_frame = max;
        }

        if stage_name == "initial" {
            first_focus_view = frames
                .first()
                .and_then(|record| depth_audit(record, 0, depth_face))
                .and_then(|face| face.view_entity);
        }

        // The baseline arm succeeds when it reproduces the stale lifetime.
        let strict = mode != Mode::Baseline;
        let mut stage_failures = Vec::new();
        for record in &frames {
            for face in &record.faces {
                if face.orphan_jobs || face.orphan_groups {
                    orphan_observations += 1;
                    orphan_keys.insert(face.key);
                    if strict {
                        stage_failures.push(format!(
                            "frame {}: {} face {} kept {} jobs / {} unpack groups / {} allocation groups with no current work",
                            record.frame,
                            if face.slot == 0 { "focus" } else { "control" },
                            face.face,
                            face.jobs.len(),
                            face.unpack_groups.len(),
                            face.allocation_groups.len(),
                        ));
                    }
                } else if face.expects_work && face.has_work() {
                    stage_failures.extend(check_resumed(
                        &format!(
                            "frame {}: light {} face {}",
                            record.frame, face.light, face.face
                        ),
                        Some(face),
                        strict,
                    ));
                }
            }
        }

        let sampled_record = frames.last();

        // The unaffected light must keep publishing current work every frame.
        for record in &frames {
            let Some(face) = depth_audit(record, 1, depth_face) else {
                stage_failures.push(format!("frame {}: control face missing", record.frame));
                continue;
            };
            if !active(face, strict) {
                stage_failures.push(format!(
                    "frame {}: unaffected light lost current preprocessing work (jobs={}, groups={}, in_range={}, match={})",
                    record.frame,
                    face.jobs.len(),
                    face.unpack_groups.len(),
                    face.metadata_in_range,
                    face.jobs_match_groups,
                ));
            }
        }

        let mut resumed_record = None;
        match stage_name {
            "initial" => {
                for record in &frames {
                    if !depth_audit(record, 0, depth_face).is_some_and(|face| face.expects_work) {
                        stage_failures
                            .push(format!("frame {}: focus light not extracted", record.frame));
                    }
                }
                if let Some(record) = sampled_record {
                    stage_failures.extend(check_active(
                        "initial focus",
                        depth_audit(record, 0, depth_face),
                        &record.depth[0],
                        strict,
                    ));
                    stage_failures.extend(check_active(
                        "initial control",
                        depth_audit(record, 1, depth_face),
                        &record.depth[1],
                        strict,
                    ));
                }
            }
            "departed" => {
                // The last frame of the stage must show the retired lifecycle.
                if let Some(record) = frames.last() {
                    if let Some(face) = depth_audit(record, 0, depth_face) {
                        if record
                            .faces
                            .iter()
                            .any(|face| face.slot == 0 && face.expects_work)
                        {
                            stage_failures.push(
                                "focus light still has an eligible face after departure".into(),
                            );
                        }
                        match kind {
                            LightKind::Point => {
                                if face.view_entity.is_none()
                                    || face.view_entity != first_focus_view
                                {
                                    stage_failures.push(
                                        "point light: retained root entity changed on departure"
                                            .into(),
                                    );
                                }
                            }
                            LightKind::Spot => {
                                if face.view_entity.is_some() {
                                    stage_failures
                                        .push("spot light: root view survived departure".into());
                                }
                            }
                        }
                    } else {
                        stage_failures.push("focus face unavailable after departure".into());
                    }
                    // The retired light must not leave covered depth behind. A
                    // cleared or absent shadow image is fine; a surface is not.
                    if let Some(depth) = &record.depth[0]
                        && depth
                            .measured
                            .iter()
                            .any(|sample| *sample > 0.001 && *sample < 0.999)
                    {
                        stage_failures.push(
                            "departed focus light still produced covered shadow depth".into(),
                        );
                    }
                    stage_failures.extend(check_active(
                        "departed control",
                        depth_audit(record, 1, depth_face),
                        &record.depth[1],
                        strict,
                    ));
                }
            }
            "returned" => {
                resumed_record = frames.iter().find(|record| {
                    depth_audit(record, 0, depth_face).is_some_and(|face| face.expects_work)
                });
                if let Some(record) = resumed_record {
                    // Depth is read on a later frame.
                    let face = depth_audit(record, 0, depth_face);
                    if strict {
                        stage_failures.extend(check_resumed("resumed focus", face, strict));
                    }
                    let reused = face
                        .and_then(|face| face.view_entity)
                        .zip(first_focus_view)
                        .map(|(current, first)| current == first);
                    if reused != Some(matches!(kind, LightKind::Point)) {
                        stage_failures.push(format!(
                            "{} light: unexpected root entity lifetime on return",
                            kind.name()
                        ));
                    }
                } else {
                    stage_failures.push("focus light never re-entered during the stage".into());
                }
                if let Some(record) = sampled_record {
                    stage_failures.extend(check_active(
                        "returned focus",
                        depth_audit(record, 0, depth_face),
                        &record.depth[0],
                        strict,
                    ));
                    stage_failures.extend(check_active(
                        "returned control",
                        depth_audit(record, 1, depth_face),
                        &record.depth[1],
                        strict,
                    ));
                }
            }
            _ => {}
        }

        let mut stage_report = json!({
            "stage": stage_name,
            "frames_audited": frames.len(),
            "first_frame": frames.first().map(|r| r.frame),
            "last_frame": frames.last().map(|r| r.frame),
            "resumed_frame": resumed_record.map(|r| r.frame),
            "resumed_faces": resumed_record.map(|r| &r.faces),
            "sampled_frame": sampled_record.map(|r| r.frame),
            "focus_view_entity": sampled_record.and_then(|r| depth_audit(r, 0, depth_face)).and_then(|f| f.view_entity),
            "first_focus_view_entity": first_focus_view,
            "reused_focus_view_entity": sampled_record
                .and_then(|record| depth_audit(record, 0, depth_face))
                .and_then(|face| face.view_entity)
                .zip(first_focus_view)
                .map(|(current, first)| current == first),
            "faces": sampled_record.map(|r| r.faces.clone()),
            "depth": sampled_record.map(|r| r.depth),
            "scene_dump": sampled_record.map(|r| r.scene_dump.clone()),
            "passed": stage_failures.is_empty(),
        });
        stage_report["failures"] = json!(stage_failures);
        staging.push(stage_report);
        failures.extend(
            stage_failures
                .into_iter()
                .map(|f| format!("{stage_name}: {f}")),
        );
    }

    let state = state.lock().unwrap();
    let quarantined = state.quarantined_group_observations;
    let orphan_groups = state.orphan_group_observations;
    if mode == Mode::Baseline && orphan_groups != quarantined {
        failures.push("baseline: an observed orphan group escaped quarantine".into());
    }
    if mode != Mode::Baseline && orphan_groups != 0 {
        failures.push(format!(
            "{orphan_groups} nonempty orphan group observations required quarantine"
        ));
    }
    if mode == Mode::Baseline && orphan_observations == 0 {
        failures.push(
            "baseline: no orphaned jobs or bind groups were observed, so the reproduction oracle did not fire"
                .into(),
        );
    }
    println!(
        "{}",
        json!({
            "stages": staging,
            "recycled_metadata": recycled_metadata,
            "quarantined_orphan_group_observations": quarantined,
            "orphan_group_observations": orphan_groups,
            "orphan_key_observations": orphan_observations,
            "distinct_orphan_keys": orphan_keys.len(),
            "failures": failures,
        })
    );
    if !failures.is_empty() {
        return Err(
            "shadow visibility lifecycle or preprocessing ownership did not match the selected arm"
                .into(),
        );
    }
    Ok(())
}

fn depth_audit(record: &FrameRecord, slot: usize, depth_face: u32) -> Option<&FaceAudit> {
    record.faces.iter().find(|face| {
        face.slot == slot
            && face.face == depth_face
            && face.is_shadow_phase
            && face.key.view.auxiliary_entity.is_none()
    })
}

impl FaceAudit {
    fn has_work(&self) -> bool {
        !self.jobs.is_empty()
            || !self.unpack_groups.is_empty()
            || !self.allocation_groups.is_empty()
    }
}

/// A view has current preprocessing work when its jobs and groups agree, its
/// metadata resolves, and the output fits both the logical and GPU buffers.
fn active(face: &FaceAudit, strict: bool) -> bool {
    face.expects_work
        && !face.jobs.is_empty()
        && !face.unpack_groups.is_empty()
        && !face.allocation_groups.is_empty()
        && face.metadata_in_range
        && face.jobs_match_groups
        && face.jobs.iter().all(|job| {
            job.range_within_work_buffer && job.allocation_metadata_bin_count == Some(job.bin_count)
        })
        && (!strict || face.metadata_indices_unique)
}

/// Work-only check for a frame that has no depth readback, such as the first
/// frame a retired view becomes eligible again.
fn check_resumed(label: &str, face: Option<&FaceAudit>, strict: bool) -> Vec<String> {
    let Some(face) = face else {
        return vec![format!("{label}: audited face missing")];
    };
    if !active(face, strict) {
        return vec![format!(
            "{label}: work is not current (expects_work={}, jobs={}, unpack_groups={}, allocation_groups={}, in_range={}, match={}, output_in_bounds={}, unique_indices={})",
            face.expects_work,
            face.jobs.len(),
            face.unpack_groups.len(),
            face.allocation_groups.len(),
            face.metadata_in_range,
            face.jobs_match_groups,
            face.jobs.iter().all(|job| job.range_within_work_buffer),
            face.metadata_indices_unique,
        )];
    }
    Vec::new()
}

fn check_active(
    label: &str,
    face: Option<&FaceAudit>,
    depth: &Option<Depth>,
    strict: bool,
) -> Vec<String> {
    let mut failures = check_resumed(label, face, strict);
    let Some(face) = face else {
        return failures;
    };
    match depth {
        None => failures.push(format!("{label}: no depth readback for the sampled frame")),
        Some(depth) => {
            if Some(depth.view) != face.view_entity {
                failures.push(format!(
                    "{label}: depth came from view {:?}, audited view {:?}",
                    depth.view, face.view_entity
                ));
            }
            for i in 0..2 {
                let (got, want) = (depth.measured[i], depth.expected[i]);
                if !(got > 0. && (got - want).abs() < 0.002) {
                    failures.push(format!(
                        "{label}: depth sample {i} = {got} does not match the projection-derived {want}"
                    ));
                }
            }
        }
    }
    failures
}

fn centers(light: usize) -> [Vec3; 2] {
    [
        Vec3::new(LIGHT_X[light] - 0.52, 0., 0.),
        Vec3::new(LIGHT_X[light] + 0.52, 0., 0.8),
    ]
}

fn setup(world: &mut World, kind: LightKind, direct_camera: bool) -> [Entity; 2] {
    let image = world
        .resource_mut::<Assets<Image>>()
        .add(Image::new_target_texture(
            SIDE,
            SIDE,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
        ));
    let mut camera = world.spawn((
        Camera3d::default(),
        Msaa::Off,
        RenderTarget::Image(image.into()),
        Projection::Orthographic(OrthographicProjection {
            scaling_mode: ScalingMode::FixedVertical {
                viewport_height: 8.,
            },
            ..OrthographicProjection::default_3d()
        }),
        Transform::from_xyz(0., 0., 8.),
    ));
    if direct_camera {
        camera.insert(NoIndirectDrawing);
    }
    let material = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            cull_mode: None,
            ..default()
        });
    std::array::from_fn(|light| {
        for point in centers(light) {
            // Separate assets exercise the stock multibin path.
            let mesh = world
                .resource_mut::<Assets<Mesh>>()
                .add(Rectangle::new(0.7, 0.9));
            world.spawn((
                Mesh3d(mesh),
                MeshMaterial3d(material.clone()),
                Transform::from_translation(point),
            ));
        }
        let mut entity = world.spawn(Transform::from_xyz(LIGHT_X[light], 0., 3.));
        match kind {
            LightKind::Point => {
                entity.insert(PointLight {
                    shadow_maps_enabled: true,
                    range: 4.1,
                    shadow_depth_bias: 0.,
                    shadow_normal_bias: 0.,
                    shadow_map_near_z: NEAR,
                    ..default()
                });
            }
            LightKind::Spot => {
                entity.insert(SpotLight {
                    shadow_maps_enabled: true,
                    range: 4.1,
                    outer_angle: 0.65,
                    shadow_depth_bias: 0.,
                    shadow_normal_bias: 0.,
                    shadow_map_near_z: NEAR,
                    ..default()
                });
            }
        }
        entity.id()
    })
}

fn reset_jobs(mut scene: ResMut<SceneUnpackingBuffers>) {
    for buffers in scene.view_phase_buffers.values_mut() {
        buffers.indexed_unpacking_jobs.clear();
        buffers.non_indexed_unpacking_jobs.clear();
    }
}

fn reset_groups(
    mut bins: ResMut<BinUnpackingBindGroups>,
    mut uniforms: ResMut<UniformAllocationBindGroups>,
) {
    bins.clear();
    uniforms.clear();
}

#[derive(Serialize)]
struct RecycledMetadataAudit {
    stale_view: u64,
    replacement_view: u64,
    stale_source_buffer: String,
    replacement_source_buffer: String,
    unpack_index: u32,
    allocation_index: u32,
    replacement_work_items: [u64; 2],
    instance_count: u32,
    bin_count: u32,
    stale_job_retained: bool,
    passed: bool,
}

/// Reuse the old metadata indices with compatible work published under a
/// different view key. Use jobs and metadata made by the native fixture, then
/// exercise the real frame reset in an isolated World with no GPU dispatch.
fn check_recycled_metadata(
    render: &World,
    lights: [Entity; 2],
    face: u32,
    mode: Mode,
) -> Result<RecycledMetadataAudit, Box<dyn Error>> {
    let source = render.resource::<SceneUnpackingBuffers>();
    let [stale_key, replacement_key] = lights.map(|light| SceneUnpackingBuffersKey {
        phase: TypeId::of::<Shadow>(),
        view: RetainedViewEntity::new(light.into(), None, face),
    });
    let indexed_jobs = |key| {
        source
            .view_phase_buffers
            .get(&key)
            .map(|buffers| buffers.indexed_unpacking_jobs.as_slice())
            .unwrap_or_default()
    };
    let stale_jobs = indexed_jobs(stale_key);
    let replacement_jobs = indexed_jobs(replacement_key);
    let (stale, replacement) = stale_jobs
        .iter()
        .find_map(|stale| {
            replacement_jobs
                .iter()
                .find(|replacement| {
                    stale.mesh_instance_count == replacement.mesh_instance_count
                        && stale.bin_count == replacement.bin_count
                        && stale.render_binned_mesh_instance_buffer.id()
                            != replacement.render_binned_mesh_instance_buffer.id()
                })
                .map(|replacement| (stale, replacement))
        })
        .ok_or("recycled metadata: fixture did not produce two distinct same-count jobs")?;

    let unpack_index = stale.bin_unpacking_metadata_index.get();
    let allocation_index = stale.uniform_allocation_metadata_index.get();
    let original_unpack = *source
        .bin_unpacking_metadata
        .get(unpack_index)
        .ok_or("recycled metadata: original unpacking slot missing")?;
    let original_allocation = *source
        .uniform_allocation_metadata
        .get(allocation_index)
        .ok_or("recycled metadata: original allocation slot missing")?;
    let replacement_unpack = *source
        .bin_unpacking_metadata
        .get(replacement.bin_unpacking_metadata_index.get())
        .ok_or("recycled metadata: replacement unpacking slot missing")?;
    let replacement_allocation = *source
        .uniform_allocation_metadata
        .get(replacement.uniform_allocation_metadata_index.get())
        .ok_or("recycled metadata: replacement allocation slot missing")?;
    let stale_source_buffer = stale.render_binned_mesh_instance_buffer.id();
    let replacement_source_buffer = replacement.render_binned_mesh_instance_buffer.id();

    let with_reused_indices = |job: &SceneUnpackingJob| SceneUnpackingJob {
        render_binned_mesh_instance_buffer: job.render_binned_mesh_instance_buffer.clone(),
        bin_metadata_buffer: job.bin_metadata_buffer.clone(),
        fan_buffer: job.fan_buffer.clone(),
        bin_index_to_bin_metadata_index_buffer: job.bin_index_to_bin_metadata_index_buffer.clone(),
        bin_unpacking_metadata_index: stale.bin_unpacking_metadata_index,
        uniform_allocation_metadata_index: stale.uniform_allocation_metadata_index,
        mesh_instance_count: job.mesh_instance_count,
        bin_count: job.bin_count,
    };

    let populate_prefix = |scene: &mut SceneUnpackingBuffers| -> Result<(), Box<dyn Error>> {
        for index in 0..unpack_index {
            scene.bin_unpacking_metadata.push(
                *source
                    .bin_unpacking_metadata
                    .get(index)
                    .ok_or("recycled metadata: unpacking prefix missing")?,
            );
        }
        for index in 0..allocation_index {
            scene.uniform_allocation_metadata.push(
                *source
                    .uniform_allocation_metadata
                    .get(index)
                    .ok_or("recycled metadata: allocation prefix missing")?,
            );
        }
        Ok(())
    };
    let mut scene = SceneUnpackingBuffers::default();
    populate_prefix(&mut scene)?;
    scene.bin_unpacking_metadata.push(original_unpack);
    scene.uniform_allocation_metadata.push(original_allocation);
    scene
        .view_phase_buffers
        .entry(stale_key)
        .or_default()
        .indexed_unpacking_jobs
        .push(with_reused_indices(stale));

    let mut isolated = World::new();
    isolated.insert_resource(scene);
    if mode == Mode::Candidate {
        isolated
            .run_system_once(reset_jobs)
            .map_err(|error| format!("recycled metadata: fixture reset failed: {error:?}"))?;
    }
    isolated
        .run_system_once(clear_scene_unpacking_buffers)
        .map_err(|error| format!("recycled metadata: scene reset failed: {error:?}"))?;
    let mut scene = isolated.resource_mut::<SceneUnpackingBuffers>();

    populate_prefix(&mut scene)?;
    if scene.bin_unpacking_metadata.push(replacement_unpack) != unpack_index as usize
        || scene
            .uniform_allocation_metadata
            .push(replacement_allocation)
            != allocation_index as usize
    {
        return Err(
            "recycled metadata: frame reset did not release the original metadata slots".into(),
        );
    }
    scene
        .view_phase_buffers
        .entry(replacement_key)
        .or_default()
        .indexed_unpacking_jobs
        .push(with_reused_indices(replacement));

    let stale_job_retained = scene
        .view_phase_buffers
        .get(&stale_key)
        .is_some_and(|buffers| !buffers.indexed_unpacking_jobs.is_empty());
    let range = replacement_unpack.work_item_range();
    let compatible = range.end - range.start == u64::from(stale.mesh_instance_count)
        && replacement_allocation.bin_count == stale.bin_count;
    Ok(RecycledMetadataAudit {
        stale_view: stale_key.view.main_entity.id().to_bits(),
        replacement_view: replacement_key.view.main_entity.id().to_bits(),
        stale_source_buffer: format!("{stale_source_buffer:?}"),
        replacement_source_buffer: format!("{replacement_source_buffer:?}"),
        unpack_index,
        allocation_index,
        replacement_work_items: [range.start, range.end],
        instance_count: stale.mesh_instance_count,
        bin_count: stale.bin_count,
        stale_job_retained,
        passed: compatible && stale_job_retained == (mode == Mode::Baseline),
    })
}

fn audit_jobs(world: &mut World) {
    let (lights, kind, depth_face, mode, state) = {
        let probe = world.resource::<Probe>();
        (
            probe.lights,
            probe.kind,
            probe.depth_face.clone(),
            probe.mode,
            probe.state.clone(),
        )
    };
    let frame = world.resource::<FrameCount>().0;
    let shadow = TypeId::of::<Shadow>();
    let scene = world.resource::<SceneUnpackingBuffers>();

    if depth_face.load(Ordering::Relaxed) == u32::MAX
        && let Some(face) = scene
            .view_phase_buffers
            .iter()
            .filter(|(key, _)| key.phase == shadow && key.view.main_entity.id() == lights[0])
            .filter(|(_, buffers)| {
                !buffers.indexed_unpacking_jobs.is_empty()
                    || !buffers.non_indexed_unpacking_jobs.is_empty()
            })
            .max_by_key(|(key, buffers)| {
                (
                    buffers.indexed_unpacking_jobs.len() + buffers.non_indexed_unpacking_jobs.len(),
                    std::cmp::Reverse(key.view.subview_index),
                )
            })
            .map(|(key, _)| key.view.subview_index)
    {
        depth_face.store(face, Ordering::Relaxed);
    }

    // Seed every cubemap face even when no work was ever published or the root
    // has retired. The union also covers any keys still held only by a map.
    let face_count = match kind {
        LightKind::Point => 6,
        LightKind::Spot => 1,
    };
    let mut keys = HashSet::new();
    for light in lights {
        for face in 0..face_count {
            keys.insert(SceneUnpackingBuffersKey {
                phase: shadow,
                view: RetainedViewEntity::new(light.into(), None, face),
            });
        }
    }
    for key in scene
        .view_phase_buffers
        .keys()
        .chain(world.resource::<BinUnpackingBindGroups>().keys())
        .chain(world.resource::<UniformAllocationBindGroups>().keys())
        .filter(|key| lights.contains(&key.view.main_entity.id()))
    {
        keys.insert(*key);
    }

    // Metadata arrays are frame-wide, so also look for aliases outside the
    // fixture lights (for example in the eye's preprocessing jobs).
    let mut unpack_owners = HashMap::<u32, usize>::new();
    let mut allocation_owners = HashMap::<u32, usize>::new();
    for buffers in scene.view_phase_buffers.values() {
        for job in buffers
            .indexed_unpacking_jobs
            .iter()
            .chain(&buffers.non_indexed_unpacking_jobs)
        {
            *unpack_owners
                .entry(job.bin_unpacking_metadata_index.get())
                .or_default() += 1;
            *allocation_owners
                .entry(job.uniform_allocation_metadata_index.get())
                .or_default() += 1;
        }
    }

    let mut located = HashMap::new();
    let mut query = world.query::<(
        Entity,
        &ExtractedView,
        &LightEntity,
        Has<RootNonCameraView>,
        Has<SkipGpuPreprocess>,
    )>();
    for (entity, view, light, root, skip) in query.iter(world) {
        let light_entity = match light {
            LightEntity::Point { light_entity, .. } | LightEntity::Spot { light_entity } => {
                *light_entity
            }
            LightEntity::Directional { .. } => continue,
        };
        let view = view.retained_view_entity;
        if lights.contains(&view.main_entity.id()) {
            keys.insert(SceneUnpackingBuffersKey {
                phase: shadow,
                view,
            });
            located.insert(view, (entity, root && !skip, light_entity));
        }
    }

    let mut faces = Vec::new();
    for key in keys {
        let slot = lights
            .iter()
            .position(|&light| light == key.view.main_entity.id())
            .expect("key belongs to a fixture light");
        let mut face = inspect_face(world, slot, key, located.get(&key.view).copied());
        face.metadata_indices_unique = face.jobs.iter().all(|job| {
            unpack_owners[&job.unpack_index] == 1 && allocation_owners[&job.allocate_index] == 1
        });
        faces.push(face);
    }
    faces.sort_unstable_by_key(|face| (face.slot, face.face, face.key.phase, face.view_entity));

    let mut guarded = state.lock().unwrap();
    for face in faces.iter().filter(|face| face.orphan_groups) {
        guarded.orphan_group_observations += 1;
        if mode == Mode::Baseline {
            world
                .resource_mut::<BinUnpackingBindGroups>()
                .remove(&face.key);
            world
                .resource_mut::<UniformAllocationBindGroups>()
                .remove(&face.key);
            guarded.quarantined_group_observations += 1;
        }
    }
    let scene_dump = world
        .resource::<SceneUnpackingBuffers>()
        .view_phase_buffers
        .iter()
        .map(|(key, buffers)| {
            [
                u64::from(key.phase == shadow),
                key.view.main_entity.id().to_bits(),
                u64::from(key.view.subview_index),
                buffers.indexed_unpacking_jobs.len() as u64,
                buffers.non_indexed_unpacking_jobs.len() as u64,
            ]
        })
        .collect();
    guarded.frames.push_back(FrameRecord {
        frame,
        faces,
        depth: [None; 2],
        scene_dump,
    });
    while guarded.frames.len() > HISTORY {
        guarded.frames.pop_front();
    }
}

fn inspect_face(
    world: &World,
    slot: usize,
    key: SceneUnpackingBuffersKey,
    site: Option<(Entity, bool, Entity)>,
) -> FaceAudit {
    let scene = world.resource::<SceneUnpackingBuffers>();
    let active_buffers = world.resource::<BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>();
    let phases = world.resource::<ViewBinnedRenderPhases<Shadow>>();
    let is_shadow_phase = key.phase == TypeId::of::<Shadow>();
    let phase_present = is_shadow_phase && phases.get(&key.view).is_some();
    let light_extracted = site
        .map(|(_, _, light)| world.get::<ExtractedPointLight>(light).is_some())
        .unwrap_or(false);
    let root_scheduled = site.map(|(_, root, _)| root).unwrap_or(false);
    let expects_work = light_extracted && root_scheduled && phase_present;
    let (indexed_work_items, nonindexed_work_items) = active_buffers
        .phase_instance_buffers
        .get(&key.phase)
        .and_then(|buffers| buffers.work_item_buffers.get(&key.view))
        .and_then(|buffers| match buffers {
            PreprocessWorkItemBuffers::Indirect {
                indexed,
                non_indexed,
                ..
            } => Some((
                buffer_record(indexed.buffer(), indexed.len()),
                buffer_record(non_indexed.buffer(), non_indexed.len()),
            )),
            PreprocessWorkItemBuffers::Direct(_) => None,
        })
        .unwrap_or_default();

    let mut jobs = Vec::new();
    let scene_buffers = scene.view_phase_buffers.get(&key);
    if let Some(buffers) = scene_buffers {
        for (source, indexed, work_items) in [
            (&buffers.indexed_unpacking_jobs, true, &indexed_work_items),
            (
                &buffers.non_indexed_unpacking_jobs,
                false,
                &nonindexed_work_items,
            ),
        ] {
            for job in source {
                let unpack_index = job.bin_unpacking_metadata_index.get();
                let allocate_index = job.uniform_allocation_metadata_index.get();
                let metadata_range = scene
                    .bin_unpacking_metadata
                    .get(unpack_index)
                    .map(|metadata| metadata.work_item_range());
                jobs.push(JobAudit {
                    indexed,
                    unpack_index,
                    allocate_index,
                    metadata_work_items: metadata_range
                        .as_ref()
                        .map(|range| [range.start, range.end]),
                    allocation_metadata_bin_count: scene
                        .uniform_allocation_metadata
                        .get(allocate_index)
                        .map(|metadata| metadata.bin_count),
                    range_within_work_buffer: metadata_range
                        .as_ref()
                        .zip(work_items.as_ref())
                        .is_some_and(|(range, (logical, physical))| {
                            range.end <= *logical as u64
                                && range.end <= *physical
                                && range.end - range.start == u64::from(job.mesh_instance_count)
                        }),
                    bin_count: job.bin_count,
                    instance_count: job.mesh_instance_count,
                    work_items_logical: work_items.as_ref().map(|(logical, _)| *logical),
                    work_items_physical: work_items.as_ref().map(|(_, physical)| *physical),
                });
            }
        }
    }

    let unpack_groups = world
        .resource::<BinUnpackingBindGroups>()
        .get(&key)
        .into_iter()
        .flat_map(|entry| entry.iter())
        .map(|group| (group.metadata_index.get(), group.mesh_instance_count))
        .collect::<Vec<_>>();
    let allocation_groups = world
        .resource::<UniformAllocationBindGroups>()
        .get(&key)
        .into_iter()
        .flat_map(|entry| entry.iter())
        .map(|group| (group.metadata_index.get(), group.bin_count))
        .collect::<Vec<_>>();

    let mut job_unpack = jobs
        .iter()
        .map(|job| (job.unpack_index, job.instance_count))
        .collect::<Vec<_>>();
    let mut job_allocate = jobs
        .iter()
        .map(|job| (job.allocate_index, job.bin_count))
        .collect::<Vec<_>>();
    job_unpack.sort_unstable();
    job_allocate.sort_unstable();
    let mut group_unpack = unpack_groups.clone();
    let mut group_allocate = allocation_groups.clone();
    group_unpack.sort_unstable();
    group_allocate.sort_unstable();

    let metadata_in_range = jobs.iter().all(|job| {
        job.metadata_work_items.is_some() && job.allocation_metadata_bin_count.is_some()
    });
    FaceAudit {
        slot,
        light: key.view.main_entity.id().to_bits(),
        face: key.view.subview_index,
        view_entity: site.map(|(entity, ..)| entity.to_bits()),
        is_shadow_phase,
        light_extracted,
        phase_present,
        root_scheduled,
        expects_work,
        scene_key_present: scene_buffers.is_some(),
        work_items_present: active_buffers
            .phase_instance_buffers
            .get(&key.phase)
            .is_some_and(|buffers| buffers.work_item_buffers.contains_key(&key.view)),
        work_items_indirect: active_buffers
            .phase_instance_buffers
            .get(&key.phase)
            .and_then(|buffers| buffers.work_item_buffers.get(&key.view))
            .map(|buffers| matches!(buffers, PreprocessWorkItemBuffers::Indirect { .. })),
        metadata_len: [
            scene.bin_unpacking_metadata.len(),
            scene.uniform_allocation_metadata.len(),
        ],
        orphan_jobs: !expects_work && !jobs.is_empty(),
        orphan_groups: !expects_work
            && (!unpack_groups.is_empty() || !allocation_groups.is_empty()),
        metadata_in_range,
        jobs_match_groups: job_unpack == group_unpack && job_allocate == group_allocate,
        metadata_indices_unique: false,
        jobs,
        unpack_groups: unpack_groups.into_iter().map(|(index, _)| index).collect(),
        allocation_groups: allocation_groups
            .into_iter()
            .map(|(index, _)| index)
            .collect(),
        key,
    }
}

fn buffer_record(buffer: Option<&Buffer>, logical: usize) -> Option<(usize, u64)> {
    buffer.map(|buffer| {
        (
            logical,
            buffer.size() / size_of::<PreprocessWorkItem>() as u64,
        )
    })
}

fn capture_depth(
    probe: Res<Probe>,
    frame: Res<FrameCount>,
    views: Query<(Entity, &ExtractedView, &ShadowView)>,
    phases: Res<ViewBinnedRenderPhases<Shadow>>,
    mut context: RenderContext,
) {
    if !probe.capture.swap(false, Ordering::Relaxed) {
        return;
    }
    let selected = probe.depth_face.load(Ordering::Relaxed);
    if selected == u32::MAX {
        return;
    }
    for (entity, view, shadow) in &views {
        let RetainedViewEntity {
            main_entity,
            subview_index,
            ..
        } = view.retained_view_entity;
        if subview_index != selected || phases.get(&view.retained_view_entity).is_none() {
            continue;
        }
        let Some(light) = probe.lights.iter().position(|id| main_entity.id() == *id) else {
            continue;
        };
        let DepthStencilViews::DepthOnly { depth_view } =
            &shadow.depth_attachment.depth_stencil_views
        else {
            continue;
        };
        let clip_from_world = view.clip_from_view * view.world_from_view.to_matrix().inverse();
        let ndc = centers(light).map(|point| clip_from_world.project_point3(point));
        let pixel = ndc.map(|p| {
            ((Vec2::new(p.x, -p.y) * 0.5 + Vec2::splat(0.5)) * SIDE as f32)
                .as_uvec2()
                .to_array()
        });
        let sample = Depth {
            frame: frame.0,
            view: entity.to_bits(),
            pixel,
            measured: [0.; 2],
            expected: ndc.map(|p| p.z),
        };
        encode_depth(&mut context, depth_view, sample, light, probe.depth.clone());
    }
}

fn encode_depth(
    context: &mut RenderContext,
    depth: &wgpu::TextureView,
    mut sample: Depth,
    light: usize,
    mailbox: DepthMailbox,
) {
    let device = context.render_device().wgpu_device();
    let [[x0, y0], [x1, y1]] = sample.pixel;
    let code = format!(
        "
        @group(0) @binding(0) var plane: texture_depth_2d;
        @group(0) @binding(1) var<storage, read_write> result: array<f32>;
        @compute @workgroup_size(1)
        fn sample_shadow() {{
            result[0] = textureLoad(plane, vec2<i32>({x0}, {y0}), 0);
            result[1] = textureLoad(plane, vec2<i32>({x1}, {y1}), 0);
        }}"
    );
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("point shadow depth samples"),
        source: wgpu::ShaderSource::Wgsl(code.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("point shadow depth samples"),
        module: &module,
        entry_point: Some("sample_shadow"),
        layout: None,
        compilation_options: default(),
        cache: None,
    });
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("point shadow depth readback"),
            size: 8,
            usage,
            mapped_at_creation: false,
        })
    };
    let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let mapped = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("point shadow depth inputs"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(depth),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &mapped, 0, 8);
    let source = mapped.clone();
    encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |status| {
        status.expect("map point shadow depth samples");
        let data = source.slice(..).get_mapped_range().unwrap();
        sample.measured =
            std::array::from_fn(|i| f32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap()));
        drop(data);
        source.unmap();
        mailbox.lock().unwrap()[light] = Some(sample);
    });
}
