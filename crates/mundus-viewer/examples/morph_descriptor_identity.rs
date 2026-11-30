//! Native storage-backed morph arrival, visibility, pose, depth and motion check.
//!
//! The fixture drives real color, depth and motion-vector GPU readbacks for:
//!
//! - a morphed subject whose mesh arrives late (whole-mesh hold),
//! - an ordinary mesh without morph targets, which must stay eligible while the
//!   morph path is pending (the non-morph control),
//! - previous-weight history cases: a live animated history, a forced
//!   `u32::MAX` previous offset, an offset at the end of the previous storage,
//!   and an offset whose remaining span is too short for the second weight.
//!
//! There is no mode argument: the same binary is run against the unfixed and the
//! fixed renderer. The unfixed renderer publishes a `MeshInputUniform` carrying
//! `u32::MAX` before the descriptor exists, so the arrival cases fail there.
//!
//! Pose oracle: morph target 0 has zero displacement and morph target 1 moves
//! every vertex by `+2` local units on X per unit weight. The camera is
//! orthographic over 8 world units, so one world unit is `0.25` in NDC and the
//! motion vector is `0.25 * Δweight` on X. Subject pixels sit at the unmorphed,
//! half-morphed and fully-morphed centers, so the lit pixel names the pose.
//!
//! `HAS_PREVIOUS_MORPH` is a pipeline key, not a runtime branch. When the
//! previous frame has no morph storage for the subject — as after the hidden
//! stage — the prepass uses the *unmorphed* vertex for the previous pose, which
//! is a different contract from the forced-offset cases (where the runtime
//! guard falls back to the current weight). The fixture records the observed
//! variant on the reveal frame (see `first_reveal`) instead of imposing either.

use bevy::{
    app::PluginsState,
    camera::{RenderTarget, ScalingMode, visibility::NoFrustumCulling},
    core_pipeline::{
        prepass::{DepthPrepass, MotionVectorPrepass, ViewPrepassTextures},
        schedule::camera_driver,
    },
    diagnostic::FrameCount,
    mesh::morph::{MeshMorphWeights, MorphAttributes},
    pbr::{
        MeshInputUniform, MeshUniform, MorphIndices, MorphUniforms, RenderMeshInstances,
        prepare_morph_descriptors, write_morph_buffers,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        batching::gpu_preprocessing::BatchedInstanceBuffers,
        mesh::{RenderMesh, allocator::MeshAllocator},
        pipelined_rendering::PipelinedRenderingPlugin,
        render_asset::RenderAssets,
        renderer::{
            RenderAdapterInfo, RenderContext, RenderDevice, RenderGraph, RenderGraphSystems,
        },
        settings::WgpuSettings,
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, Tonemapping},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde_json::json;
use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
    time::Duration,
};

const SIDE: u32 = 64;
/// Human/control sample row and the three subject pose columns.
const SUBJECT_ROW: i32 = 32;
const SUBJECT_COLUMNS: [i32; 4] = [24, 32, 40, 56];
const CONTROL_PIXEL: [i32; 2] = [24, 44];
const SAMPLE_SLOTS: u64 = 11;
const SAMPLE_BYTES: u64 = SAMPLE_SLOTS * 16;
/// Updates the fixture allows for autonomous arrival after the asset is published.
const RECOVERY_WINDOW: u32 = 8;

const SUBJECT_X: f32 = -1.;
const CONTROL_Y: f32 = -1.5;
/// Local X displacement per unit weight of morph target 1.
const MORPH_PER_WEIGHT: f32 = 2.;
/// One world unit in normalised device coordinates for the 8-unit orthographic view.
const NDC_PER_WORLD_UNIT: f32 = 0.25;
/// Previous-offset edits the fixture applies to the subject's descriptor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryEdit {
    None = 0,
    /// `u32::MAX`, the missing-history marker.
    Maximum = 1,
    /// The end of the previous weight storage: a valid `u32` but no room.
    AtEnd = 2,
    /// One before the end: index 0 is in bounds, index 1 is outside the span.
    ShortSpan = 3,
}

impl HistoryEdit {
    fn from_bits(bits: u8) -> Self {
        match bits {
            1 => Self::Maximum,
            2 => Self::AtEnd,
            3 => Self::ShortSpan,
            _ => Self::None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Maximum => "previous_offset_maximum",
            Self::AtEnd => "previous_offset_at_length",
            Self::ShortSpan => "previous_offset_short_span",
        }
    }
}

type Mailbox = Arc<Mutex<Option<Result<Sample, String>>>>;

#[derive(Resource)]
struct Probe {
    eye: Entity,
    subject: Entity,
    mesh: AssetId<Mesh>,
    target: AssetId<Image>,
    take: AtomicBool,
    history_edit: AtomicU8,
    expected_weight: AtomicU32,
    /// Observation of the weight buffer as written for the current frame.
    write_report: Arc<Mutex<Option<String>>>,
    result: Mailbox,
}

#[derive(Debug)]
struct Sample {
    frame: u32,
    mesh_ready: bool,
    targets_ready: bool,
    descriptor: Option<u32>,
    input: Option<(u32, u32)>,
    previous_offset: Option<u32>,
    previous_storage: Option<u32>,
    color: [f32; 4],
    motion: [[f32; 2]; 4],
    depth: [f32; 4],
    expected_depth: f32,
    control_color: f32,
    control_motion: [f32; 2],
    control_depth: f32,
    expected_control_depth: f32,
    descriptor_fields: Option<[u32; 5]>,
    current_weights: Vec<f32>,
    previous_weights: Vec<f32>,
    morph_target_range: Option<[u32; 2]>,
    /// GPU-visible descriptor/weight storage: [descriptor_len, weights_len,
    /// current_offset, previous_offset, targets_offset, vertex_count,
    /// weight_count, weights[0..4]].
    gpu_storage: [f32; 11],
    capture_weight_buffer: Option<String>,
    /// RenderMesh::has_morph_targets(), the bit that adds the MORPH_TARGETS shader def.
    mesh_pipeline_has_morph: Option<bool>,
    gpu_targets: Option<[f32; 6]>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let backend = match (args.next().as_deref(), args.next()) {
        (Some("dx12"), None) => wgpu::Backends::DX12,
        (Some("vulkan"), None) => wgpu::Backends::VULKAN,
        _ => return Err("usage: morph_descriptor_identity dx12|vulkan".into()),
    };
    let mut settings = WgpuSettings {
        backends: Some(backend),
        ..default()
    };
    settings
        .instance_flags
        .insert(wgpu::InstanceFlags::VALIDATION);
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
    )
    .insert_resource(ClearColor(Color::BLACK));
    let (eye, target) = camera(app.world_mut());
    let delayed = app.world().resource::<Assets<Mesh>>().reserve_handle();
    let subject = morph_actor(app.world_mut(), delayed.clone(), 0., [0., 2.]);
    let ready = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(rectangle());
    plain_actor(app.world_mut(), ready);
    let result = Mailbox::default();
    let write_report = Arc::new(Mutex::new(None));
    app.sub_app_mut(RenderApp)
        .insert_resource(Probe {
            eye,
            subject,
            mesh: delayed.id(),
            target,
            take: AtomicBool::new(false),
            history_edit: AtomicU8::new(HistoryEdit::None as u8),
            expected_weight: AtomicU32::new(0f32.to_bits()),
            write_report: write_report.clone(),
            result: result.clone(),
        })
        .add_systems(
            Render,
            observe_weight_write
                .in_set(RenderSystems::PrepareResourcesFlush)
                .after(write_morph_buffers),
        )
        .add_systems(
            Render,
            edit_history_offset
                .in_set(RenderSystems::PrepareMeshes)
                .after(prepare_morph_descriptors)
                .before(write_morph_buffers),
        )
        .add_systems(
            RenderGraph,
            capture
                .in_set(RenderGraphSystems::Render)
                .after(camera_driver)
                .before(RenderGraphSystems::Submit),
        );
    while app.plugins_state() == PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
    for _ in 0..4 {
        app.update();
    }
    let render = app.sub_app(RenderApp).world();
    let adapter = render.resource::<RenderAdapterInfo>();
    println!("adapter={} backend={:?}", adapter.name, adapter.backend);
    if !matches!(
        render.resource::<MorphIndices>(),
        MorphIndices::Storage { .. }
    ) || !matches!(
        render.resource::<RenderMeshInstances>(),
        RenderMeshInstances::GpuBuilding(_)
    ) {
        return Err("fixture requires GPU-built instances and storage-backed morphs".into());
    }

    let mut passed = true;
    let mut reports: Vec<serde_json::Value> = Vec::new();
    macro_rules! record {
        ($name:expr, $sample:expr, $ok:expr $(,)?) => {{
            let sample: &Sample = $sample;
            let ok: bool = $ok;
            passed &= ok;
            reports.push(json!({
                "case": $name, "frame": sample.frame, "mesh_ready": sample.mesh_ready,
                "written_weight_buffer": format!("{:?}", write_report.lock().unwrap().clone()),
                "morph_allocation_ready": sample.targets_ready, "descriptor": sample.descriptor,
                "input_slot_and_descriptor": sample.input,
                "previous_offset": sample.previous_offset,
                "previous_storage_len": sample.previous_storage,
                "color_at_rest_half_full": sample.color,
                "motion_at_rest_half_full": sample.motion,
                "depth_at_rest_half_full": sample.depth,
                "expected_depth": sample.expected_depth,
                "control_color": sample.control_color,
                "control_motion": sample.control_motion,
                "control_depth": sample.control_depth,
                "expected_control_depth": sample.expected_control_depth,
                "descriptor_fields": sample.descriptor_fields,
                "current_weights": sample.current_weights,
                "previous_weights": sample.previous_weights,
                "morph_target_range": sample.morph_target_range,
                "gpu_storage": sample.gpu_storage, "mesh_pipeline_has_morph": sample.mesh_pipeline_has_morph, "gpu_targets": sample.gpu_targets, "capture_weight_buffer": sample.capture_weight_buffer,
                "passed": ok,
            }));
        }};
    }

    // 1. The whole mesh is withheld; the subject must not publish anything and
    //    the ordinary non-morph actor must still render.
    let pending = sample(&mut app, &result, HistoryEdit::None, 2.)?;
    record!(
        "missing_mesh",
        &pending,
        !pending.mesh_ready
            && !pending.targets_ready
            && pending.descriptor.is_none()
            && pending.input.is_none()
            && dark(&pending)
            && control_lit(&pending),
    );

    // 2. The asset arrives. No entity change happens between the withheld frame
    //    and this one, so recovery must be autonomous. The fixture observes a
    //    bounded window: while the descriptor or its allocation is pending the
    //    subject must publish nothing, and the first published frame must
    //    already be correct. Publishing `u32::MAX` and waiting for an unrelated
    //    later change is the defect this oracle rejects.
    app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .insert(delayed.id(), rectangle())?;
    let mut window: Vec<(Sample, bool)> = Vec::new();
    let mut ready_at = None;
    for elapsed in 1..=RECOVERY_WINDOW {
        let sample = sample(&mut app, &result, HistoryEdit::None, 2.)?;
        let ready = ready_pose(&sample, 2., 3) && motion_x(&sample, 3, 0.);
        window.push((sample, ready));
        if ready {
            ready_at = Some(elapsed as usize);
            break;
        }
    }
    // Nothing may be published before the descriptor exists, so every frame
    // ahead of the ready frame has to be an untouched, dark instance.
    let ready_index = ready_at.unwrap_or(window.len() + 1);
    let waiting_clean = window
        .iter()
        .take(ready_index.saturating_sub(1))
        .all(|(sample, _)| sample.input.is_none() && sample.descriptor.is_none() && dark(sample));
    let first_ready_ok = ready_at.is_some() && waiting_clean;
    passed &= first_ready_ok;
    reports.push(json!({
        "case": "first_ready",
        "frames_until_ready": ready_at,
        "recovery_window": RECOVERY_WINDOW,
        "waiting_frames_published_nothing": waiting_clean,
        "window": window.iter().map(|(sample, ready)| json!({
            "frame": sample.frame,
            "mesh_ready": sample.mesh_ready,
            "morph_allocation_ready": sample.targets_ready,
            "descriptor": sample.descriptor,
            "input_slot_and_descriptor": sample.input,
            "color_at_rest_half_full": sample.color,
            "motion_at_rest_half_full": sample.motion,
            "passed": ready,
        })).collect::<Vec<_>>(),
        "passed": first_ready_ok,
    }));
    let settled = sample(&mut app, &result, HistoryEdit::None, 2.)?;
    record!(
        "settled",
        &settled,
        ready_pose(&settled, 2., 3) && motion_x(&settled, 3, 0.),
    );

    // Deliberately re-extract an existing input after the descriptor exists so a
    // later history guard remains observable even when arrival already failed.
    set_weight(&mut app, subject, 2.);
    app.world_mut()
        .get_mut::<Transform>(subject)
        .expect("subject transform")
        .translation
        .z += 0.05;
    sample(&mut app, &result, HistoryEdit::None, 2.)?;
    set_weight(&mut app, subject, 0.);
    sample(&mut app, &result, HistoryEdit::None, 0.)?;
    set_weight(&mut app, subject, 0.5);
    let animated = sample(&mut app, &result, HistoryEdit::None, 0.5)?;
    record!(
        "valid_history",
        &animated,
        ready_pose(&animated, 0.5, 1) && motion_x(&animated, 1, 0.125),
    );

    // 3. Forced previous offsets. Each pair first settles a zero-weight frame so
    //    the previous storage exists, then publishes a full-weight frame with the
    //    described previous offset.
    for edit in [
        HistoryEdit::Maximum,
        HistoryEdit::AtEnd,
        HistoryEdit::ShortSpan,
    ] {
        set_weight(&mut app, subject, 0.);
        sample(&mut app, &result, HistoryEdit::None, 0.)?;
        set_weight(&mut app, subject, 1.);
        let forced = sample(&mut app, &result, edit, 1.)?;
        let offset_ok = match edit {
            HistoryEdit::Maximum => forced.previous_offset == Some(u32::MAX),
            HistoryEdit::AtEnd => {
                forced.previous_offset == forced.previous_storage
                    && forced.previous_storage.is_some_and(|len| len > 0)
            }
            HistoryEdit::ShortSpan => forced
                .previous_offset
                .zip(forced.previous_storage)
                .is_some_and(|(offset, len)| offset + 1 == len && len > 1),
            HistoryEdit::None => false,
        };
        record!(
            edit.name(),
            &forced,
            offset_ok && ready_pose(&forced, 1., 2) && motion_x(&forced, 2, 0.),
        );
    }

    // 4. Visibility lifecycle. The subject is hidden, then revealed without any
    //    other change; the previous morph storage is gone, so the prepass uses the
    //    unmorphed previous pose.
    *app.world_mut()
        .get_mut::<Visibility>(subject)
        .expect("subject visibility") = Visibility::Hidden;
    let hidden = sample(&mut app, &result, HistoryEdit::None, 1.)?;
    record!(
        "hidden",
        &hidden,
        hidden.input.is_none()
            && hidden.descriptor.is_none()
            && dark(&hidden)
            && control_lit(&hidden),
    );
    *app.world_mut()
        .get_mut::<Visibility>(subject)
        .expect("subject visibility") = Visibility::Visible;
    let shown = sample(&mut app, &result, HistoryEdit::None, 1.)?;
    // Recorded natural variant: on the reveal frame the previous weight storage
    // is empty (the subject was not extracted while hidden) and the prepass still
    // runs the previous-weight path, so the runtime guard falls back to the
    // current weight and the reported morph motion is zero. The alternative
    // contract — a pipeline without HAS_PREVIOUS_MORPH, whose previous pose would
    // be the unmorphed vertex at the same transform and therefore `0.25 * weight`
    // of motion — is *not* what this frame does; the fixture records the observed
    // zero rather than redefining that policy.
    record!(
        "first_reveal",
        &shown,
        ready_pose(&shown, 1., 2) && motion_x(&shown, 2, 0.),
    );
    let shown_settled = sample(&mut app, &result, HistoryEdit::None, 1.)?;
    record!(
        "reveal_settled",
        &shown_settled,
        ready_pose(&shown_settled, 1., 2) && motion_x(&shown_settled, 2, 0.),
    );

    println!(
        "{}",
        json!({
            "cases": reports,
            "morph_motion_per_weight": MORPH_PER_WEIGHT * NDC_PER_WORLD_UNIT / 2.,
            "first_reveal_motion_contract": "guarded previous-weight path reports zero morph motion on the reveal frame",
            "failed": !passed,
        })
    );
    if !passed {
        return Err(
            "morph descriptor, pose, depth or motion witness disagreed with the oracle".into(),
        );
    }
    Ok(())
}

fn camera(world: &mut World) -> (Entity, AssetId<Image>) {
    let target = world
        .resource_mut::<Assets<Image>>()
        .add(Image::new_target_texture(
            SIDE,
            SIDE,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
        ));
    let id = target.id();
    let eye = world
        .spawn((
            Camera3d::default(),
            DepthPrepass,
            MotionVectorPrepass,
            Msaa::Off,
            Tonemapping::None,
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::Fixed {
                    width: 8.,
                    height: 8.,
                },
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_xyz(0., 0., 5.),
            RenderTarget::Image(target.into()),
        ))
        .id();
    (eye, id)
}

/// Two morph targets: 0 is a no-op, 1 moves every vertex `+2` on X per unit weight.
fn rectangle() -> Mesh {
    let mut mesh = Mesh::from(Rectangle::new(0.7, 0.7));
    let vertices = mesh.count_vertices();
    let mut targets = Vec::with_capacity(vertices * 2);
    targets.extend(std::iter::repeat_n(
        MorphAttributes::new(Vec3::ZERO, Vec3::ZERO, Vec3::ZERO),
        vertices,
    ));
    targets.extend(std::iter::repeat_n(
        MorphAttributes::new(Vec3::new(MORPH_PER_WEIGHT, 0., 0.), Vec3::ZERO, Vec3::ZERO),
        vertices,
    ));
    mesh.set_morph_targets(targets);
    mesh
}

fn material(world: &mut World) -> Handle<StandardMaterial> {
    world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            base_color: Color::srgb(1., 0., 0.),
            unlit: true,
            cull_mode: None,
            ..default()
        })
}

fn morph_actor(world: &mut World, mesh: Handle<Mesh>, y: f32, weights: [f32; 2]) -> Entity {
    let material = material(world);
    world
        .spawn((
            Mesh3d(mesh),
            MeshMaterial3d(material),
            Transform::from_xyz(SUBJECT_X, y, 0.),
            Visibility::Visible,
            NoFrustumCulling,
            MeshMorphWeights::Value {
                weights: weights.to_vec(),
            },
        ))
        .id()
}

fn plain_actor(world: &mut World, mesh: Handle<Mesh>) -> Entity {
    let material = material(world);
    world
        .spawn((
            Mesh3d(mesh),
            MeshMaterial3d(material),
            Transform::from_xyz(SUBJECT_X, CONTROL_Y, 0.),
            Visibility::Visible,
            NoFrustumCulling,
        ))
        .id()
}

/// Sets morph target 1's weight, leaving the no-op target 0 at zero.
fn set_weight(app: &mut App, actor: Entity, weight: f32) {
    let mut weights = app
        .world_mut()
        .get_mut::<MeshMorphWeights>(actor)
        .expect("morph weights");
    let MeshMorphWeights::Value { weights } = &mut *weights else {
        unreachable!()
    };
    weights[1] = weight;
}

fn sample(
    app: &mut App,
    result: &Mailbox,
    edit: HistoryEdit,
    expected_weight: f32,
) -> Result<Sample, Box<dyn Error>> {
    {
        let probe = app
            .sub_app_mut(RenderApp)
            .world_mut()
            .resource_mut::<Probe>();
        probe.take.store(true, Ordering::Relaxed);
        probe.history_edit.store(edit as u8, Ordering::Relaxed);
        probe
            .expected_weight
            .store(expected_weight.to_bits(), Ordering::Relaxed);
    }
    app.update();
    app.sub_app(RenderApp)
        .world()
        .resource::<RenderDevice>()
        .wgpu_device()
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(10)),
        })?;
    let sample = result
        .lock()
        .unwrap()
        .take()
        .ok_or("no submitted morph readback")?;
    Ok(sample.map_err(|error| -> Box<dyn Error> { error.into() })?)
}

/// Records the weight buffer the frame just wrote, for diagnosing whether the
/// GPU readback observes the same buffer.
fn observe_weight_write(probe: Res<Probe>, uniforms: Res<MorphUniforms>) {
    let buffer = uniforms.current_buffer.buffer();
    let len = uniforms.current_buffer.len();
    let values = (0..len.min(4) as u32)
        .filter_map(|index| uniforms.current_buffer.get(index).copied())
        .collect::<Vec<f32>>();
    *probe.write_report.lock().unwrap() = Some(format!(
        "id={:?} size={:?} len={} values={:?}",
        buffer.map(|buffer| buffer.id()),
        buffer.map(|buffer| buffer.size()),
        len,
        values,
    ));
}

/// Rewrites the subject's previous-weight offset for one frame.
fn edit_history_offset(
    probe: Res<Probe>,
    indices: Res<MorphIndices>,
    mut uniforms: ResMut<MorphUniforms>,
) {
    let edit = HistoryEdit::from_bits(probe.history_edit.load(Ordering::Relaxed));
    if edit == HistoryEdit::None {
        return;
    }
    // `arrayLength` on the bound previous-weights storage, which is the buffer's
    // capacity rather than the logical weight count.
    let storage = uniforms
        .prev_buffer
        .buffer()
        .map(|buffer| (buffer.size() / size_of::<f32>() as u64) as u32);
    let descriptor = *indices
        .morph_descriptor_index(probe.subject.into())
        .expect("history probe descriptor");
    let values = uniforms
        .descriptors_buffer
        .as_mut()
        .expect("storage morph descriptors");
    let mut value = *values.get(descriptor).expect("subject descriptor");
    assert_ne!(
        value.prev_weights_offset,
        u32::MAX,
        "history flag must be active before it is edited"
    );
    value.prev_weights_offset = match edit {
        HistoryEdit::Maximum => u32::MAX,
        HistoryEdit::AtEnd => storage.expect("previous weight storage"),
        HistoryEdit::ShortSpan => storage.expect("previous weight storage").saturating_sub(1),
        HistoryEdit::None => value.prev_weights_offset,
    };
    values.set(descriptor, value);
}

fn dark(sample: &Sample) -> bool {
    sample.color.iter().all(|red| *red <= 0.5)
        && sample
            .depth
            .iter()
            .all(|depth| *depth <= 0.0 || *depth >= 1.0)
}

fn control_lit(sample: &Sample) -> bool {
    sample.control_color > 0.5
        && (sample.control_depth.is_finite() && sample.control_depth > 0.)
        && (sample.control_motion[0].abs() < 0.004 && sample.control_motion[1].abs() < 0.004)
}

/// The column (in pixels) that a subject morphed by `weight` covers.
fn column_for(weight: f32) -> i32 {
    let world_x = SUBJECT_X + MORPH_PER_WEIGHT * weight;
    (((world_x + 4.) / 8.) * SIDE as f32).round() as i32
}

/// The pose oracle: correct descriptor/input identity, the expected lit pixel,
/// and a depth that matches the projection-derived value for that pose.
fn ready_pose(sample: &Sample, weight: f32, location: usize) -> bool {
    let lit_expected: [bool; 4] = std::array::from_fn(|i| i == location);
    let mut lit = [false; 4];
    for (i, red) in sample.color.iter().enumerate() {
        lit[i] = *red > 0.5;
    }
    let depth_ok = sample.depth[location] > 0.
        && (sample.depth[location] - sample.expected_depth).abs() < 0.002;
    sample.mesh_ready
        && sample.targets_ready
        && sample
            .descriptor
            .is_some_and(|descriptor| sample.input.is_some_and(|(_, input)| input == descriptor))
        && lit == lit_expected
        && depth_ok
        && control_lit(sample)
        // The sampled pixel must actually be the one this pose covers.
        && column_for(weight) == SUBJECT_COLUMNS[location]
}

fn motion_x(sample: &Sample, location: usize, expected: f32) -> bool {
    (sample.motion[location][0] - expected).abs() < 0.004
        && sample.motion[location][1].abs() < 0.004
}

fn capture(
    world: &World,
    probe: Res<Probe>,
    views: Query<(&ExtractedView, &ViewPrepassTextures)>,
    mut context: RenderContext,
    mut pipeline: Local<Option<wgpu::ComputePipeline>>,
) {
    if !probe.take.swap(false, Ordering::Relaxed) {
        return;
    }
    let expected_weight = f32::from_bits(probe.expected_weight.load(Ordering::Relaxed));
    let mut encode = || -> Option<()> {
        let (view, prepass) = views
            .iter()
            .find(|(view, _)| view.retained_view_entity.main_entity.id() == probe.eye)?;
        let color = &world
            .resource::<RenderAssets<GpuImage>>()
            .get(probe.target)?
            .texture_view;
        let motion = prepass.motion_vectors_view()?;
        let depth = prepass.depth_only_view()?;
        let clip_from_world = view.clip_from_view * view.world_from_view.to_matrix().inverse();
        let expected_depth = clip_from_world
            .project_point3(Vec3::new(
                SUBJECT_X + MORPH_PER_WEIGHT * expected_weight,
                0.,
                0.,
            ))
            .z;
        let expected_control_depth = clip_from_world
            .project_point3(Vec3::new(SUBJECT_X, CONTROL_Y, 0.))
            .z;
        let entity = MainEntity::from(probe.subject);
        let descriptor = world
            .resource::<MorphIndices>()
            .morph_descriptor_index(entity)
            .map(|index| *index);
        let uniforms = world.resource::<MorphUniforms>();
        let previous_offset = descriptor.and_then(|index| {
            Some(
                uniforms
                    .descriptors_buffer
                    .as_ref()?
                    .get(index)?
                    .prev_weights_offset,
            )
        });
        let previous_storage = uniforms
            .prev_buffer
            .buffer()
            .map(|buffer| (buffer.size() / size_of::<f32>() as u64) as u32);
        let input = world
            .resource::<RenderMeshInstances>()
            .render_mesh_queue_data(entity)
            .and_then(|queue| {
                let slot = queue.current_uniform_index.0;
                let buffers =
                    world.resource::<BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>();
                let input = buffers.current_input_buffer.get(slot)?;
                Some((slot, input.morph_descriptor_index))
            });
        let mut sample = Sample {
            frame: world.resource::<FrameCount>().0,
            mesh_ready: world
                .resource::<RenderAssets<RenderMesh>>()
                .get(probe.mesh)
                .is_some(),
            targets_ready: world
                .resource::<MeshAllocator>()
                .mesh_morph_target_slice(&probe.mesh)
                .is_some(),
            descriptor,
            input,
            previous_offset,
            previous_storage,
            color: [0.; 4],
            motion: [[0.; 2]; 4],
            depth: [0.; 4],
            expected_depth,
            control_color: 0.,
            control_motion: [0.; 2],
            control_depth: 0.,
            expected_control_depth,
            descriptor_fields: descriptor
                .and_then(|index| uniforms.descriptors_buffer.as_ref()?.get(index).copied())
                .map(|value| {
                    [
                        value.current_weights_offset,
                        value.prev_weights_offset,
                        value.targets_offset,
                        value.vertex_count,
                        value.weight_count,
                    ]
                }),
            current_weights: (0..uniforms.current_buffer.len().min(8) as u32)
                .filter_map(|index| uniforms.current_buffer.get(index).copied())
                .collect(),
            previous_weights: (0..uniforms.prev_buffer.len().min(8) as u32)
                .filter_map(|index| uniforms.prev_buffer.get(index).copied())
                .collect(),
            morph_target_range: world
                .resource::<MeshAllocator>()
                .mesh_morph_target_slice(&probe.mesh)
                .map(|slice| [slice.range.start, slice.range.end]),
            gpu_storage: [0.; 11],
            gpu_targets: None,
            mesh_pipeline_has_morph: world
                .resource::<RenderAssets<RenderMesh>>()
                .get(probe.mesh)
                .map(RenderMesh::has_morph_targets),
            capture_weight_buffer: uniforms
                .current_buffer
                .buffer()
                .map(|buffer| format!("{:?}/{}", buffer.id(), buffer.size())),
        };
        let device = context.render_device().wgpu_device();
        // A small zero buffer stands in until the subject mesh is allocated.
        let empty_targets = context
            .render_device()
            .create_buffer(&wgpu::BufferDescriptor {
                label: Some("empty morph targets"),
                size: 48,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            });
        let morph_targets_buffer = world
            .resource::<MeshAllocator>()
            .mesh_morph_target_slice(&probe.mesh)
            .map(|slice| slice.buffer)
            .unwrap_or(&empty_targets);
        let pipeline = pipeline.get_or_insert_with(|| make_pipeline(device));
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("morph color, motion and depth samples"),
            size: SAMPLE_BYTES,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("morph readback"),
            size: SAMPLE_BYTES,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("morph capture"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(color),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(motion),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(depth),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: output.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: uniforms.descriptors_buffer.as_ref()?.buffer()?,
                        offset: 0,
                        size: None,
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: uniforms.current_buffer.buffer()?,
                        offset: 0,
                        size: None,
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: morph_targets_buffer,
                        offset: 0,
                        size: None,
                    }),
                },
            ],
        });
        let encoder = context.command_encoder();
        {
            let mut pass = encoder.begin_compute_pass(&default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, SAMPLE_BYTES);
        let result = probe.result.clone();
        let source = readback.clone();
        encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |status| {
            let read = || {
                status.map_err(|err| err.to_string())?;
                let bytes = source
                    .slice(..)
                    .get_mapped_range()
                    .map_err(|err| err.to_string())?;
                let slots = bytes
                    .chunks_exact(16)
                    .map(|pixel| {
                        std::array::from_fn(|index| {
                            f32::from_le_bytes(
                                pixel[index * 4..(index + 1) * 4].try_into().unwrap(),
                            )
                        })
                    })
                    .collect::<Vec<[f32; 4]>>();
                for i in 0..4 {
                    sample.color[i] = slots[i][0];
                    sample.motion[i] = [slots[i][1], slots[i][2]];
                    sample.depth[i] = slots[5][i];
                }
                sample.control_color = slots[4][0];
                sample.control_motion = [slots[4][1], slots[4][2]];
                sample.control_depth = slots[4][3];
                sample.gpu_storage[0..4].copy_from_slice(&slots[6]);
                sample.gpu_storage[4..7].copy_from_slice(&slots[7][0..3]);
                sample.gpu_storage[7] = slots[7][3];
                sample.gpu_storage[8..11].copy_from_slice(&slots[8][0..3]);
                if slots.len() > 10 {
                    let mut targets = [0f32; 6];
                    targets[0..3].copy_from_slice(&slots[9][0..3]);
                    targets[3..6].copy_from_slice(&slots[10][0..3]);
                    sample.gpu_targets = Some(targets);
                }
                drop(bytes);
                source.unmap();
                Ok(sample)
            };
            *result.lock().unwrap() = Some(read());
        });
        Some(())
    };
    if encode().is_none() {
        *probe.result.lock().unwrap() = Some(Err(
            "camera color, motion or depth target unavailable".into(),
        ));
    }
}

fn make_pipeline(device: &wgpu::Device) -> wgpu::ComputePipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("observe the stock morph pose, motion and depth"),
        source: wgpu::ShaderSource::Wgsl(
            format!(
                r#"
@group(0) @binding(0) var color: texture_2d<f32>;
@group(0) @binding(1) var motion: texture_2d<f32>;
@group(0) @binding(2) var plane: texture_depth_2d;
@group(0) @binding(3) var<storage, read_write> samples: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> descriptors: array<MorphDescriptorStorage>;
@group(0) @binding(5) var<storage, read> weights: array<f32>;
@group(0) @binding(6) var<storage, read> targets: array<MorphAttributesStorage>;
struct MorphAttributesStorage {{
    position: vec3<f32>,
    normal: vec3<f32>,
    tangent: vec3<f32>,
}};
struct MorphDescriptorStorage {{
    current_weights_offset: u32,
    previous_weights_offset: u32,
    targets_offset: u32,
    vertex_count: u32,
    weight_count: u32,
}};

@compute @workgroup_size(6)
fn main(@builtin(local_invocation_id) id: vec3<u32>) {{
    let columns = array<i32, 4>({c0}, {c1}, {c2}, {c3});
    let row = {row};
    let control = vec2<i32>({cx}, {cy});
    if (id.x < 4u) {{
        let pixel = vec2<i32>(columns[id.x], row);
        samples[id.x] = vec4(textureLoad(color, pixel, 0).r,
                             textureLoad(motion, pixel, 0).rg, 0.0);
    }} else if (id.x == 4u) {{
        samples[4] = vec4(textureLoad(color, control, 0).r,
                          textureLoad(motion, control, 0).rg,
                          textureLoad(plane, control, 0));
    }} else if (id.x == 5u) {{
        samples[5] = vec4(textureLoad(plane, vec2<i32>(columns[0], row), 0),
                          textureLoad(plane, vec2<i32>(columns[1], row), 0),
                          textureLoad(plane, vec2<i32>(columns[2], row), 0),
                          textureLoad(plane, vec2<i32>(columns[3], row), 0));
        samples[6] = vec4<f32>(f32(arrayLength(&descriptors)), f32(arrayLength(&weights)), 0.0, 0.0);
        samples[7] = vec4<f32>(0.0);
        samples[8] = vec4<f32>(0.0);
        if (arrayLength(&descriptors) > 0u) {{
            samples[6].z = f32(descriptors[0u].current_weights_offset);
            samples[6].w = f32(descriptors[0u].previous_weights_offset);
        }}
        if (arrayLength(&targets) > 5u) {{
            samples[9] = vec4<f32>(targets[4u].position, targets[4u].normal.x);
            samples[10] = vec4<f32>(targets[5u].position, targets[5u].tangent.x);
        }}
        if (arrayLength(&descriptors) > 1u) {{            let descriptor = descriptors[1u];
            samples[8].z = f32(descriptor.current_weights_offset);
            samples[8].w = f32(descriptor.previous_weights_offset);
            samples[7] = vec4<f32>(f32(descriptor.targets_offset), f32(descriptor.vertex_count),
                                   f32(descriptor.weight_count), weights[0u]);
            if (arrayLength(&weights) > 1u) {{
                samples[8] = vec4<f32>(weights[1u], 0.0, 0.0, 0.0);
            }}
        }}
    }}
}}
"#,
                c0 = SUBJECT_COLUMNS[0],
                c1 = SUBJECT_COLUMNS[1],
                c2 = SUBJECT_COLUMNS[2],
                c3 = SUBJECT_COLUMNS[3],
                row = SUBJECT_ROW,
                cx = CONTROL_PIXEL[0],
                cy = CONTROL_PIXEL[1],
            )
            .into(),
        ),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("sample morph color, motion and depth"),
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: default(),
        cache: None,
    })
}
