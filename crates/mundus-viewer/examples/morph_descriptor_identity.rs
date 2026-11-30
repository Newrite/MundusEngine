//! Native storage-backed morph arrival, visibility, pose, depth and motion check.
//!
//! The fixture drives real color, depth and motion-vector GPU readbacks for:
//!
//! - a morphed subject whose mesh arrives late (whole-mesh hold),
//! - an ordinary mesh without morph targets or a storage morph descriptor,
//! - live animated history, three forced invalid previous offsets, hiding and
//!   reentry.
//!
//! The direct camera uses GPU-built instances. Run the same fixture source
//! against the baseline and fixed renderers.
//!
//! Target 0 is stationary and target 1 moves each vertex +2 local units on X
//! per unit weight. The orthographic view maps that displacement to 0.25 units
//! of screen-space motion per unit of weight change. The reveal oracle uses the
//! selected prepass shader definitions and the actual previous-weight offset.
//! The separate storage probe observes backing buffers at the subject's indices.

use bevy::{
    app::PluginsState,
    camera::{RenderTarget, ScalingMode, visibility::NoFrustumCulling},
    core_pipeline::{
        prepass::{DepthPrepass, MotionVectorPrepass, Opaque3dPrepass, ViewPrepassTextures},
        schedule::camera_driver,
    },
    diagnostic::FrameCount,
    mesh::morph::{MeshMorphWeights, MorphAttributes},
    pbr::{
        GpuMorphDescriptor, MeshInputUniform, MeshUniform, MorphIndices, MorphUniforms,
        RenderMeshInstanceFlags, RenderMeshInstances, prepare_morph_descriptors,
        write_morph_buffers,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        batching::gpu_preprocessing::BatchedInstanceBuffers,
        mesh::{RenderMesh, allocator::MeshAllocator},
        pipelined_rendering::PipelinedRenderingPlugin,
        render_asset::RenderAssets,
        render_phase::{PhaseItemExtraIndex, ViewBinnedRenderPhases},
        render_resource::PipelineCache,
        renderer::{
            RenderAdapterInfo, RenderContext, RenderDevice, RenderGraph, RenderGraphSystems,
        },
        settings::WgpuSettings,
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, NoIndirectDrawing, Tonemapping},
    },
    shader::ShaderDefVal,
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde_json::json;
use std::{
    convert::Infallible,
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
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
const DEPTH_TOLERANCE: f32 = 0.000002;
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
    control: Entity,
    control_mesh: AssetId<Mesh>,
    target: AssetId<Image>,
    history_edit: AtomicU8,
    sample_positions: Mutex<Option<[Vec3; 2]>>,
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
    previous_weight: Option<f32>,
    instance_flags: Option<u32>,
    instance_has_previous_morph: Option<bool>,
    previous_input_index: Option<u32>,
    prepass: Option<PrepassVariant>,
    direct_eye: bool,
    color: [f32; 4],
    motion: [[f32; 2]; 4],
    depth: [f32; 4],
    expected_depth: f32,
    control_color: f32,
    control_motion: [f32; 2],
    control_depth: f32,
    expected_control_depth: f32,
    descriptor_fields: Option<[u32; 5]>,
    morph_target_range: Option<[u32; 2]>,
    subject_has_morph_targets: Option<bool>,
    control_has_morph_targets: Option<bool>,
    control_descriptor: Option<u32>,
    control_input: Option<u32>,
    gpu_descriptor: Option<[u32; 5]>,
    gpu_weights: Option<[f32; 2]>,
    gpu_target_positions: Option<[[f32; 3]; 2]>,
}

#[derive(Debug)]
struct PrepassVariant {
    pipeline: String,
    direct_draw: bool,
    morph_targets: bool,
    has_previous_morph: bool,
    motion_vectors: bool,
    uniform_weights: bool,
}

impl Sample {
    fn report(&self, passed: bool) -> serde_json::Value {
        json!({
            "frame": self.frame, "mesh_ready": self.mesh_ready,
            "direct_eye": self.direct_eye,
            "morph_allocation_ready": self.targets_ready, "descriptor": self.descriptor,
            "input_slot_and_descriptor": self.input,
            "instance_flags": self.instance_flags,
            "instance_has_previous_morph": self.instance_has_previous_morph,
            "previous_input_index": self.previous_input_index,
            "previous_offset": self.previous_offset,
            "previous_storage_len": self.previous_storage,
            "previous_weight": self.previous_weight,
            "prepass": self.prepass.as_ref().map(|variant| json!({
                "pipeline": variant.pipeline,
                "direct_draw": variant.direct_draw,
                "MORPH_TARGETS": variant.morph_targets,
                "HAS_PREVIOUS_MORPH": variant.has_previous_morph,
                "MOTION_VECTOR_PREPASS": variant.motion_vectors,
                "SKINS_USE_UNIFORM_BUFFERS": variant.uniform_weights,
            })),
            "color_at_rest_half_full_double": self.color,
            "motion_at_rest_half_full_double": self.motion,
            "depth_at_rest_half_full_double": self.depth,
            "expected_depth": self.expected_depth,
            "subject_has_morph_targets": self.subject_has_morph_targets,
            "control_has_morph_targets": self.control_has_morph_targets,
            "control_descriptor": self.control_descriptor,
            "control_input_descriptor": self.control_input,
            "control_color": self.control_color,
            "control_motion": self.control_motion,
            "control_depth": self.control_depth,
            "expected_control_depth": self.expected_control_depth,
            "descriptor_fields": self.descriptor_fields,
            "morph_target_range": self.morph_target_range,
            "storage_probe_descriptor_fields": self.gpu_descriptor,
            "storage_probe_current_weights": self.gpu_weights,
            "storage_probe_target_positions_at_vertex_zero": self.gpu_target_positions,
            "passed": passed,
        })
    }

    fn has_previous_morph_variant(&self) -> bool {
        self.prepass
            .as_ref()
            .is_some_and(|variant| variant.has_previous_morph)
    }

    fn expected_reveal_motion(&self, current_weight: f32) -> Option<f32> {
        let variant = self.prepass.as_ref()?;
        let previous_weight = if !variant.has_previous_morph {
            0.
        } else {
            // The storage shader uses the current weight if the previous
            // allocation cannot address the displaced target's weight (index 1).
            let offset = self.previous_offset?;
            let storage = self.previous_storage?;
            if offset >= storage || storage - offset <= 1 {
                current_weight
            } else {
                self.previous_weight?
            }
        };
        Some((current_weight - previous_weight) * MORPH_PER_WEIGHT * NDC_PER_WORLD_UNIT / 2.)
    }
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
        .add(Mesh::from(Rectangle::new(0.7, 0.7)));
    let control_mesh = ready.id();
    let control = plain_actor(app.world_mut(), ready);
    let result = Mailbox::default();
    app.sub_app_mut(RenderApp)
        .insert_resource(Probe {
            eye,
            subject,
            mesh: delayed.id(),
            control,
            control_mesh,
            target,
            history_edit: AtomicU8::new(HistoryEdit::None as u8),
            sample_positions: Mutex::new(None),
            result: result.clone(),
        })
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
            let mut report = sample.report(ok);
            report["case"] = json!($name);
            reports.push(report);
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
        .all(|(sample, _)| {
            sample.input.is_none()
                && sample.descriptor.is_none()
                && dark(sample)
                && control_lit(sample)
        });
    let first_ready_ok = ready_at.is_some() && waiting_clean;
    passed &= first_ready_ok;
    reports.push(json!({
        "case": "first_ready",
        "frames_until_ready": ready_at,
        "recovery_window": RECOVERY_WINDOW,
        "waiting_frames_published_nothing": waiting_clean,
        "window": window.iter().map(|(sample, ready)| sample.report(*ready)).collect::<Vec<_>>(),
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
        ready_pose(&animated, 0.5, 1)
            && animated.instance_has_previous_morph == Some(true)
            && animated.has_previous_morph_variant()
            && animated.previous_weight == Some(0.)
            && motion_x(&animated, 1, 0.125),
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
            offset_ok
                && ready_pose(&forced, 1., 2)
                && forced.instance_has_previous_morph == Some(true)
                && forced.has_previous_morph_variant()
                && motion_x(&forced, 2, 0.),
        );
    }

    // 4. Hide the subject, then reveal it without any other entity change.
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
    let reveal_motion = shown.expected_reveal_motion(1.);
    record!(
        "first_reveal",
        &shown,
        ready_pose(&shown, 1., 2)
            && shown.instance_has_previous_morph == Some(false)
            && shown.previous_offset == Some(u32::MAX)
            && reveal_motion.is_some_and(|expected| motion_x(&shown, 2, expected)),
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
            "first_reveal_expected_motion_x": reveal_motion,
            "instance_preparation": "gpu_building",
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
            NoIndirectDrawing,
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
    let probe = app.sub_app(RenderApp).world().resource::<Probe>();
    let subject_from_local = app.world().get::<Transform>(probe.subject).unwrap();
    let control_from_local = app.world().get::<Transform>(probe.control).unwrap();
    *probe.sample_positions.lock().unwrap() = Some([
        subject_from_local.transform_point(Vec3::new(MORPH_PER_WEIGHT * expected_weight, 0., 0.)),
        control_from_local.transform_point(Vec3::ZERO),
    ]);
    probe.history_edit.store(edit as u8, Ordering::Relaxed);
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
    sample.direct_eye
        && sample.control_has_morph_targets == Some(false)
        && sample.control_descriptor.is_none()
        && sample.control_input == Some(u32::MAX)
        && sample.control_color > 0.5
        && sample.control_depth > 0.
        && (sample.control_depth - sample.expected_control_depth).abs() < DEPTH_TOLERANCE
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
        && (sample.depth[location] - sample.expected_depth).abs() < DEPTH_TOLERANCE;
    sample.mesh_ready
        && sample.targets_ready
        && sample.subject_has_morph_targets == Some(true)
        && sample.prepass.as_ref().is_some_and(|variant| {
            variant.direct_draw && variant.morph_targets && variant.motion_vectors && !variant.uniform_weights
        })
        && sample.descriptor_fields.is_some()
        && sample.gpu_descriptor == sample.descriptor_fields
        && sample.gpu_weights == Some([0., weight])
        && sample.gpu_target_positions == Some([[0.; 3], [MORPH_PER_WEIGHT, 0., 0.]])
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
    views: Query<(&ExtractedView, &ViewPrepassTextures, Has<NoIndirectDrawing>)>,
    mut context: RenderContext,
    mut pipeline: Local<Option<wgpu::ComputePipeline>>,
) {
    let Some([subject_position, control_position]) = probe.sample_positions.lock().unwrap().take()
    else {
        return;
    };
    let mut encode = || -> Option<()> {
        let (view, prepass, direct_eye) = views
            .iter()
            .find(|(view, _, _)| view.retained_view_entity.main_entity.id() == probe.eye)?;
        let color = &world
            .resource::<RenderAssets<GpuImage>>()
            .get(probe.target)?
            .texture_view;
        let motion = prepass.motion_vectors_view()?;
        let depth = prepass.depth_only_view()?;
        let clip_from_world = view.clip_from_view * view.world_from_view.to_matrix().inverse();
        let entity = MainEntity::from(probe.subject);
        let control = MainEntity::from(probe.control);
        let indices = world.resource::<MorphIndices>();
        let descriptor = indices.morph_descriptor_index(entity).map(|index| *index);
        let uniforms = world.resource::<MorphUniforms>();
        let descriptors = uniforms.descriptors_buffer.as_ref()?;
        let descriptor_value = descriptor.and_then(|index| descriptors.get(index));
        let previous_offset = descriptor_value.map(|value| value.prev_weights_offset);
        let previous_storage = uniforms
            .prev_buffer
            .buffer()
            .map(|buffer| (buffer.size() / size_of::<f32>() as u64) as u32);
        let previous_weight = previous_offset
            .and_then(|offset| offset.checked_add(1))
            .and_then(|index| uniforms.prev_buffer.get(index))
            .copied();

        let instances = world.resource::<RenderMeshInstances>();
        let buffers = world.resource::<BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>();
        let queue = instances.render_mesh_queue_data(entity);
        let input = queue.as_ref().and_then(|queue| {
            let slot = queue.current_uniform_index.0;
            Some((slot, buffers.current_input_buffer.get(slot)?))
        });
        let flags = queue.map(|queue| queue.flags());
        let control_input = instances.render_mesh_queue_data(control).and_then(|queue| {
            buffers
                .current_input_buffer
                .get(queue.current_uniform_index.0)
        });
        let meshes = world.resource::<RenderAssets<RenderMesh>>();
        let target_slice = world
            .resource::<MeshAllocator>()
            .mesh_morph_target_slice(&probe.mesh);
        let mut sample = Sample {
            frame: world.resource::<FrameCount>().0,
            mesh_ready: meshes.get(probe.mesh).is_some(),
            targets_ready: target_slice.is_some(),
            descriptor,
            input: input.map(|(slot, input)| (slot, input.morph_descriptor_index)),
            instance_flags: flags.map(|flags| flags.bits()),
            instance_has_previous_morph: flags
                .map(|flags| flags.contains(RenderMeshInstanceFlags::HAS_PREVIOUS_MORPH)),
            previous_input_index: input.map(|(_, input)| input.previous_input_index),
            prepass: selected_prepass(world, view, entity),
            direct_eye,
            previous_offset,
            previous_storage,
            previous_weight,
            color: [0.; 4],
            motion: [[0.; 2]; 4],
            depth: [0.; 4],
            expected_depth: clip_from_world.project_point3(subject_position).z,
            control_color: 0.,
            control_motion: [0.; 2],
            control_depth: 0.,
            expected_control_depth: clip_from_world.project_point3(control_position).z,
            descriptor_fields: descriptor_value.map(descriptor_fields),
            morph_target_range: target_slice
                .as_ref()
                .map(|slice| [slice.range.start, slice.range.end]),
            subject_has_morph_targets: meshes.get(probe.mesh).map(RenderMesh::has_morph_targets),
            control_has_morph_targets: meshes
                .get(probe.control_mesh)
                .map(RenderMesh::has_morph_targets),
            control_descriptor: indices.morph_descriptor_index(control).map(|index| *index),
            control_input: control_input.map(|input| input.morph_descriptor_index),
            gpu_descriptor: None,
            gpu_weights: None,
            gpu_target_positions: None,
        };
        let device = context.render_device().wgpu_device();
        // Keep the storage bindings valid before the subject has a target slab.
        // The probe will not read this placeholder.
        let empty_targets = target_slice.is_none().then(|| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("empty morph targets"),
                size: size_of::<MorphAttributes>() as u64,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
        });
        let morph_targets_buffer: &wgpu::Buffer = match &target_slice {
            Some(slice) => slice.buffer,
            None => empty_targets.as_ref()?,
        };
        let [start, end] = sample.morph_target_range.unwrap_or_default();
        let probe_parameters = [
            descriptor.unwrap_or(u32::MAX),
            start,
            end,
            uniforms.current_buffer.len() as u32,
        ]
        .map(u32::to_le_bytes);
        let probe_parameters =
            context
                .render_device()
                .create_buffer_with_data(&wgpu::util::BufferInitDescriptor {
                    label: Some("subject morph descriptor and allocation range"),
                    contents: probe_parameters.as_flattened(),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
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
                        buffer: descriptors.buffer()?,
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
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: probe_parameters.as_entire_binding(),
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
                            u32::from_le_bytes(
                                pixel[index * 4..(index + 1) * 4].try_into().unwrap(),
                            )
                        })
                    })
                    .collect::<Vec<[u32; 4]>>();
                let as_float = |slot: usize| slots[slot].map(f32::from_bits);
                for i in 0..4 {
                    let [color, motion_x, motion_y, _] = as_float(i);
                    sample.color[i] = color;
                    sample.motion[i] = [motion_x, motion_y];
                    sample.depth[i] = as_float(5)[i];
                }
                let [color, motion_x, motion_y, depth] = as_float(4);
                sample.control_color = color;
                sample.control_motion = [motion_x, motion_y];
                sample.control_depth = depth;
                let [weight_count, descriptor_read, weights_read, targets_read] = slots[7];
                if descriptor_read != 0 {
                    let [current, previous, targets, vertex_count] = slots[6];
                    sample.gpu_descriptor =
                        Some([current, previous, targets, vertex_count, weight_count]);
                }
                if weights_read != 0 {
                    let [weight_0, weight_1, ..] = as_float(8);
                    sample.gpu_weights = Some([weight_0, weight_1]);
                }
                if targets_read != 0 {
                    sample.gpu_target_positions = Some([
                        as_float(9)[..3].try_into().unwrap(),
                        as_float(10)[..3].try_into().unwrap(),
                    ]);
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

fn descriptor_fields(value: &GpuMorphDescriptor) -> [u32; 5] {
    [
        value.current_weights_offset,
        value.prev_weights_offset,
        value.targets_offset,
        value.vertex_count,
        value.weight_count,
    ]
}

fn selected_prepass(
    world: &World,
    view: &ExtractedView,
    entity: MainEntity,
) -> Option<PrepassVariant> {
    let phase = world
        .resource::<ViewBinnedRenderPhases<Opaque3dPrepass>>()
        .get(&view.retained_view_entity)?;
    // The subject has its own mesh asset and is the representative of its bin.
    // Read the prepared item so retained direct bins report the pipeline that
    // will draw, even when its specialization flags differ from today's flags.
    let mut draw = None;
    phase
        .visit_prepared::<Infallible>(world, |item, _| {
            if item.representative_entity.1 != entity {
                return Ok(true);
            }
            draw = Some((
                item.batch_set_key.pipeline,
                matches!(item.extra_index, PhaseItemExtraIndex::None),
            ));
            Ok(false)
        })
        .unwrap();
    let (pipeline, direct_draw) = draw?;
    let cache = world.resource::<PipelineCache>();
    cache.get_render_pipeline(pipeline)?;
    let descriptor = cache.get_render_pipeline_descriptor(pipeline);
    let has_def = |name: &str| {
        descriptor
            .vertex
            .shader_defs
            .iter()
            .any(|def| matches!(def, ShaderDefVal::Bool(key, true) if key.as_ref() == name))
    };
    Some(PrepassVariant {
        pipeline: format!("{pipeline:?}"),
        direct_draw,
        morph_targets: has_def("MORPH_TARGETS"),
        has_previous_morph: has_def("HAS_PREVIOUS_MORPH"),
        motion_vectors: has_def("MOTION_VECTOR_PREPASS"),
        uniform_weights: has_def("SKINS_USE_UNIFORM_BUFFERS"),
    })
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
@group(0) @binding(3) var<storage, read_write> samples: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read> descriptors: array<MorphDescriptor>;
@group(0) @binding(5) var<storage, read> weights: array<f32>;
@group(0) @binding(6) var<storage, read> targets: array<MorphAttributes>;
@group(0) @binding(7) var<uniform> probe: Probe;

struct Probe {{
    descriptor_index: u32,
    target_start: u32,
    target_end: u32,
    weight_len: u32,
}};

// Layouts from bevy_pbr's render/mesh_types.wesl.
struct MorphAttributes {{
    position: vec3<f32>,
    pad_a: f32,
    normal: vec3<f32>,
    pad_b: f32,
    tangent: vec3<f32>,
    pad_c: f32,
}};
struct MorphDescriptor {{
    current_weights_offset: u32,
    prev_weights_offset: u32,
    targets_offset: u32,
    vertex_count: u32,
    weight_count: u32,
}};

fn sample_storage() {{
    if (probe.descriptor_index >= arrayLength(&descriptors)) {{
        return;
    }}
    let descriptor = descriptors[probe.descriptor_index];
    samples[6] = vec4(descriptor.current_weights_offset, descriptor.prev_weights_offset,
                      descriptor.targets_offset, descriptor.vertex_count);
    samples[7] = vec4(descriptor.weight_count, 1u, 0u, 0u);

    let weight_end = min(probe.weight_len, arrayLength(&weights));
    let offset = descriptor.current_weights_offset;
    if (descriptor.weight_count == 2u && offset < weight_end && weight_end - offset >= 2u) {{
        samples[8] = bitcast<vec4<u32>>(vec4(weights[offset], weights[offset + 1u], 0.0, 0.0));
        samples[7].z = 1u;
    }}

    let start = descriptor.targets_offset;
    let end = min(probe.target_end, arrayLength(&targets));
    if (start == probe.target_start && start < end && descriptor.vertex_count > 0u &&
        descriptor.weight_count == 2u && descriptor.vertex_count <= (end - start) / 2u) {{
        // Vertex zero of the stationary target and of the displaced target.
        samples[9] = bitcast<vec4<u32>>(vec4(targets[start].position, 0.0));
        samples[10] = bitcast<vec4<u32>>(vec4(targets[start + descriptor.vertex_count].position, 0.0));
        samples[7].w = 1u;
    }}
}}

@compute @workgroup_size(6)
fn main(@builtin(local_invocation_id) id: vec3<u32>) {{
    let columns = array<i32, 4>({c0}, {c1}, {c2}, {c3});
    let row = {row};
    let control = vec2<i32>({cx}, {cy});
    if (id.x < 4u) {{
        let pixel = vec2<i32>(columns[id.x], row);
        samples[id.x] = bitcast<vec4<u32>>(vec4(textureLoad(color, pixel, 0).r,
                                             textureLoad(motion, pixel, 0).rg, 0.0));
    }} else if (id.x == 4u) {{
        samples[4] = bitcast<vec4<u32>>(vec4(textureLoad(color, control, 0).r,
                                          textureLoad(motion, control, 0).rg,
                                          textureLoad(plane, control, 0)));
    }} else if (id.x == 5u) {{
        samples[5] = bitcast<vec4<u32>>(vec4(textureLoad(plane, vec2<i32>(columns[0], row), 0),
                                          textureLoad(plane, vec2<i32>(columns[1], row), 0),
                                          textureLoad(plane, vec2<i32>(columns[2], row), 0),
                                          textureLoad(plane, vec2<i32>(columns[3], row), 0)));
        sample_storage();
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
