//! Native storage-backed morph arrival, visibility, pose, depth and motion check.
//!
//! The fixture drives real color, depth and motion-vector GPU readbacks for:
//!
//! - a morphed subject whose mesh arrives late (whole-mesh hold),
//! - an ordinary mesh without morph targets or a storage morph descriptor,
//! - live animated history, three forced invalid previous offsets, hiding and
//!   reentry,
//! - replacement of a published morph mesh while its successor is withheld.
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
        core_3d::Opaque3d,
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
    ops::Range,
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
const SAMPLE_SLOTS: u64 = 16;
const SAMPLE_BYTES: u64 = SAMPLE_SLOTS * 16;
const DEPTH_TOLERANCE: f32 = 0.000002;
/// Updates the fixture allows for autonomous arrival after the asset is published.
const RECOVERY_WINDOW: u32 = 8;
const REPLACEMENT_PENDING_FRAMES: usize = 3;
const B_MORPH_PER_WEIGHT: f32 = 4.;
const A_WEIGHTS: [f32; 2] = [0., 1.];
const NARROW_CONTROL: [f32; 2] = [0.125, 0.];
const WIDE_CONTROL: [f32; 4] = [0.125, 0., 0.625, 0.5];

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
    replacement: bool,
    sample_request: Mutex<Option<SampleRequest>>,
    result: Mailbox,
}

struct SampleRequest {
    positions: [Vec3; 2],
    main_mesh: AssetId<Mesh>,
    subject_visible: bool,
}

#[derive(Debug)]
struct PackedWeights {
    current: Range<u32>,
    previous_start: Option<u32>,
    values: Vec<f32>,
}

#[derive(Debug)]
struct DrawObservation {
    mesh: AssetId<Mesh>,
    instances: Range<u32>,
}

#[derive(Debug, Default)]
struct StorageRead {
    descriptor: Option<[u32; 5]>,
    current: Option<Vec<f32>>,
    previous: Option<Vec<f32>>,
}

#[derive(Debug)]
struct ReplacementObservation {
    main_mesh: AssetId<Mesh>,
    subject_visible: bool,
    render_mesh: Option<AssetId<Mesh>>,
    renderer_pending: Option<bool>,
    subject_opaque: Option<DrawObservation>,
    control_opaque: Option<DrawObservation>,
    control_prepass: Option<PrepassVariant>,
    owned_subject: Option<PackedWeights>,
    owned_control: Option<PackedWeights>,
    drawn_subject: StorageRead,
    drawn_control: StorageRead,
    buffer_ids: [Option<String>; 4],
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
    replacement: Option<ReplacementObservation>,
}

#[derive(Debug)]
struct PrepassVariant {
    pipeline: String,
    draw: DrawObservation,
    direct_draw: bool,
    morph_targets: bool,
    has_previous_morph: bool,
    motion_vectors: bool,
    uniform_weights: bool,
}

impl DrawObservation {
    fn report(&self) -> serde_json::Value {
        json!({
            "mesh": format!("{:?}", self.mesh),
            "output_instance_range": [self.instances.start, self.instances.end],
        })
    }

    fn matches(&self, mesh: AssetId<Mesh>) -> bool {
        self.mesh == mesh && self.instances.len() == 1
    }
}

impl PackedWeights {
    fn report(&self) -> serde_json::Value {
        json!({
            "current_range": [self.current.start, self.current.end],
            "current_values": self.values,
            "previous_start": self.previous_start,
        })
    }
}

impl StorageRead {
    fn report(&self) -> serde_json::Value {
        let span = |offset: u32, values: &[f32]| [offset, offset + values.len() as u32];
        json!({
            "descriptor_fields": self.descriptor,
            "current_range": self.descriptor.zip(self.current.as_deref())
                .map(|(fields, weights)| span(fields[0], weights)),
            "current_values": self.current,
            "previous_range": self.descriptor.zip(self.previous.as_deref())
                .map(|(fields, weights)| span(fields[1], weights)),
            "previous_values": self.previous,
        })
    }

    fn matches_packed(&self, owned: Option<&PackedWeights>, expected: &[f32]) -> bool {
        self.descriptor.zip(owned).is_some_and(|(fields, owned)| {
            fields[0] == owned.current.start
                && fields[4] as usize == expected.len()
                && owned.values == expected
                && self.current.as_deref() == Some(expected)
        })
    }
}

impl ReplacementObservation {
    fn report(&self) -> serde_json::Value {
        json!({
            "main_mesh": format!("{:?}", self.main_mesh),
            "subject_visible": self.subject_visible,
            "render_mesh": self.render_mesh.map(|mesh| format!("{mesh:?}")),
            "native_morph_publication_pending": self.renderer_pending,
            "subject_prepared_opaque": self.subject_opaque.as_ref().map(DrawObservation::report),
            "control_prepared_opaque": self.control_opaque.as_ref().map(DrawObservation::report),
            "control_prepared_prepass": self.control_prepass.as_ref().map(|variant| {
                json!({
                    "draw": variant.draw.report(),
                    "direct_draw": variant.direct_draw,
                    "HAS_PREVIOUS_MORPH": variant.has_previous_morph,
                    "MORPH_TARGETS": variant.morph_targets,
                    "MOTION_VECTOR_PREPASS": variant.motion_vectors,
                    "SKINS_USE_UNIFORM_BUFFERS": variant.uniform_weights,
                })
            }),
            "owned_subject_weights": self.owned_subject.as_ref().map(PackedWeights::report),
            "owned_control_weights": self.owned_control.as_ref().map(PackedWeights::report),
            "subject_input_descriptor_storage": self.drawn_subject.report(),
            "control_input_descriptor_storage": self.drawn_control.report(),
            "renderer_buffer_ids": {
                "descriptors": self.buffer_ids[0],
                "current_weights": self.buffer_ids[1],
                "previous_weights": self.buffer_ids[2],
                "subject_mesh_targets": self.buffer_ids[3],
            },
        })
    }
}

impl Sample {
    fn replacement(&self) -> &ReplacementObservation {
        self.replacement.as_ref().expect("replacement observation")
    }

    fn replacement_history(&self) -> Option<(&'static str, f32)> {
        let variant = self.prepass.as_ref()?;
        if !variant.has_previous_morph {
            return Some(("unmorphed_previous_vertex", 0.));
        }
        let storage = &self.replacement().drawn_subject;
        let offset = storage.descriptor?[1];
        let capacity = self.previous_storage?;
        if offset >= capacity || capacity - offset <= 1 {
            return Some((
                "current_weight_fallback",
                *storage.current.as_ref()?.get(1)?,
            ));
        }
        Some((
            "previous_weight_buffer",
            *storage.previous.as_ref()?.get(1)?,
        ))
    }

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
                "draw": variant.draw.report(),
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
            "replacement": self.replacement.as_ref().map(ReplacementObservation::report),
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
    let (backend, replacement) = match (args.next().as_deref(), args.next().as_deref(), args.next())
    {
        (Some("dx12"), None, None) => (wgpu::Backends::DX12, false),
        (Some("vulkan"), None, None) => (wgpu::Backends::VULKAN, false),
        (Some("vulkan"), Some("replacement"), None) => (wgpu::Backends::VULKAN, true),
        _ => {
            return Err(
                "usage: morph_descriptor_identity dx12|vulkan [replacement (Vulkan)]".into(),
            );
        }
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
    while app.plugins_state() == PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();

    if replacement {
        return mesh_replacement(&mut app);
    }

    let (eye, target) = camera(app.world_mut());
    let delayed = app.world().resource::<Assets<Mesh>>().reserve_handle();
    let subject = morph_actor(app.world_mut(), delayed.clone(), 0., [0., 2.]);
    let ready = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::from(Rectangle::new(0.7, 0.7)));
    let control_mesh = ready.id();
    let control = plain_actor(app.world_mut(), ready);
    let probe = Probe {
        eye,
        subject,
        mesh: delayed.id(),
        control,
        control_mesh,
        target,
        history_edit: AtomicU8::new(HistoryEdit::None as u8),
        replacement: false,
        sample_request: Mutex::new(None),
        result: Mailbox::default(),
    };
    let result = install_probe(&mut app, probe);
    for _ in 0..4 {
        app.update();
    }
    check_adapter(&app)?;

    existing_cases(&mut app, &result, delayed, subject)
}

fn install_probe(app: &mut App, probe: Probe) -> Mailbox {
    let result = probe.result.clone();
    app.sub_app_mut(RenderApp)
        .insert_resource(probe)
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
    result
}

fn check_adapter(app: &App) -> Result<(), Box<dyn Error>> {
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

    Ok(())
}

fn existing_cases(
    app: &mut App,
    result: &Mailbox,
    delayed: Handle<Mesh>,
    subject: Entity,
) -> Result<(), Box<dyn Error>> {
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
    let pending = sample(app, result, HistoryEdit::None, 2.)?;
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
        let sample = sample(app, result, HistoryEdit::None, 2.)?;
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
    let settled = sample(app, result, HistoryEdit::None, 2.)?;
    record!(
        "settled",
        &settled,
        ready_pose(&settled, 2., 3) && motion_x(&settled, 3, 0.),
    );

    // Deliberately re-extract an existing input after the descriptor exists so a
    // later history guard remains observable even when arrival already failed.
    set_weight(app, subject, 2.);
    app.world_mut()
        .get_mut::<Transform>(subject)
        .expect("subject transform")
        .translation
        .z += 0.05;
    sample(app, result, HistoryEdit::None, 2.)?;
    set_weight(app, subject, 0.);
    sample(app, result, HistoryEdit::None, 0.)?;
    set_weight(app, subject, 0.5);
    let animated = sample(app, result, HistoryEdit::None, 0.5)?;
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
        set_weight(app, subject, 0.);
        sample(app, result, HistoryEdit::None, 0.)?;
        set_weight(app, subject, 1.);
        let forced = sample(app, result, edit, 1.)?;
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
    let hidden = sample(app, result, HistoryEdit::None, 1.)?;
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
    let shown = sample(app, result, HistoryEdit::None, 1.)?;
    let reveal_motion = shown.expected_reveal_motion(1.);
    record!(
        "first_reveal",
        &shown,
        ready_pose(&shown, 1., 2)
            && shown.instance_has_previous_morph == Some(false)
            && shown.previous_offset == Some(u32::MAX)
            && reveal_motion.is_some_and(|expected| motion_x(&shown, 2, expected)),
    );
    let shown_settled = sample(app, result, HistoryEdit::None, 1.)?;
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

fn mesh_replacement(app: &mut App) -> Result<(), Box<dyn Error>> {
    let (eye, target) = camera(app.world_mut());
    let a = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(rectangle());
    let b = app.world().resource::<Assets<Mesh>>().reserve_handle();
    let control_mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(morph_rectangle(0.7, [0.; 4]));
    let shared_material = material(app.world_mut());
    // Give the control the first row in the actors' shared archetype. The
    // pending oracle still requires measured range ownership before passing.
    let control = spawn_morph_actor(
        app.world_mut(),
        control_mesh.clone(),
        shared_material.clone(),
        CONTROL_Y,
        NARROW_CONTROL,
    );
    for _ in 0..4 {
        app.update();
    }
    check_adapter(app)?;
    let render = app.sub_app(RenderApp).world();
    if render
        .resource::<RenderAssets<RenderMesh>>()
        .get(a.id())
        .is_none()
        || render
            .resource::<MeshAllocator>()
            .mesh_morph_target_slice(&a.id())
            .is_none()
    {
        return Err("mesh A was not prepared before subject spawn".into());
    }
    let subject = spawn_morph_actor(app.world_mut(), a.clone(), shared_material, 0., [0., 0.]);
    // Warm up both inputs and refresh them after descriptor allocation so the
    // historical initial-publication failure cannot contaminate the transition.
    // The subject's transform, visibility, material and weights stay fixed
    // from the last A sample through the whole pending and recovery window.
    for _ in 0..4 {
        app.update();
    }
    for actor in [subject, control] {
        app.world_mut()
            .get_mut::<Transform>(actor)
            .expect("morph actor transform")
            .translation
            .z += 0.05;
    }
    let result = install_probe(
        app,
        Probe {
            eye,
            subject,
            mesh: a.id(),
            control,
            control_mesh: control_mesh.id(),
            target,
            history_edit: AtomicU8::new(HistoryEdit::None as u8),
            replacement: true,
            sample_request: Mutex::new(None),
            result: Mailbox::default(),
        },
    );
    let mut reports = Vec::new();
    let at_rest = sample(app, &result, HistoryEdit::None, 0.)?;
    let rest_ok = at_rest.replacement().main_mesh == a.id()
        && replacement_pose(&at_rest, a.id(), [0., 0.], MORPH_PER_WEIGHT, 0)
        && motion_x(&at_rest, 0, 0.)
        && replacement_control(&at_rest, control_mesh.id(), &NARROW_CONTROL);
    reports.push(replacement_report("a_initial_rest", &at_rest, rest_ok));
    set_weight(app, subject, A_WEIGHTS[1]);
    let animated = sample(app, &result, HistoryEdit::None, A_WEIGHTS[1])?;
    let animated_ok = replacement_pose(&animated, a.id(), A_WEIGHTS, MORPH_PER_WEIGHT, 2)
        && replacement_control(&animated, control_mesh.id(), &NARROW_CONTROL)
        && animated.replacement_history() == Some(("previous_weight_buffer", 0.))
        && motion_x(&animated, 2, 0.25);
    reports.push(replacement_report(
        "a_valid_animation",
        &animated,
        animated_ok,
    ));
    let settled = sample(app, &result, HistoryEdit::None, A_WEIGHTS[1])?;
    let settled_ok = replacement_pose(&settled, a.id(), A_WEIGHTS, MORPH_PER_WEIGHT, 2)
        && replacement_control(&settled, control_mesh.id(), &NARROW_CONTROL)
        && settled.replacement_history() == Some(("previous_weight_buffer", 1.))
        && motion_x(&settled, 2, 0.);
    reports.push(replacement_report("a_settled", &settled, settled_ok));
    if !(rest_ok && animated_ok && settled_ok) {
        return finish_replacement(subject, a.id(), b.id(), control_mesh.id(), reports, false);
    }
    let old_range = settled
        .replacement()
        .owned_subject
        .as_ref()
        .unwrap()
        .current
        .clone();

    // This is the only subject mutation during the transition. B's strong
    // handle has been reserved but its mesh and morph slab are absent.
    *app.world_mut().get_mut::<Mesh3d>(subject).unwrap() = Mesh3d(b.clone());
    let mut control_weights = app
        .world_mut()
        .get_mut::<MeshMorphWeights>(control)
        .unwrap();
    *control_weights = MeshMorphWeights::Value {
        weights: WIDE_CONTROL.to_vec(),
    };
    let mut passed = true;
    let mut preceding = settled;
    for _ in 0..REPLACEMENT_PENDING_FRAMES {
        let pending = sample(app, &result, HistoryEdit::None, A_WEIGHTS[1])?;
        let observed = pending.replacement();
        let repacked = observed
            .owned_subject
            .as_ref()
            .zip(observed.owned_control.as_ref())
            .is_some_and(|(subject, control)| {
                let control_start = control.current.start;
                let contained =
                    control_start <= old_range.start && old_range.end <= control.current.end;
                subject.current.start != old_range.start
                    && subject.current.start >= control.current.end
                    && subject.values == A_WEIGHTS
                    && contained
                    && control.values[(old_range.start - control_start) as usize
                        ..(old_range.end - control_start) as usize]
                        == WIDE_CONTROL[2..]
            });
        let previous_owned = previous_owners_match(&preceding, &pending);
        let withheld =
            observed.subject_opaque.is_none() && pending.prepass.is_none() && dark(&pending);
        let coherent_a = replacement_pose(&pending, a.id(), A_WEIGHTS, MORPH_PER_WEIGHT, 2)
            && pending.replacement_history() == Some(("previous_weight_buffer", 1.))
            && motion_x(&pending, 2, 0.);
        let ok = observed.main_mesh == b.id()
            && observed.subject_visible
            && observed.renderer_pending != Some(false)
            && !pending.mesh_ready
            && !pending.targets_ready
            && repacked
            && previous_owned
            && replacement_control(&pending, control_mesh.id(), &WIDE_CONTROL)
            && (withheld || coherent_a);
        let mut report = replacement_report("b_withheld", &pending, ok);
        report["old_a_weight_range_now_owned_by_control"] = json!(repacked);
        report["previous_offset_tracks_rotation"] = json!(previous_owned);
        report["previous_packed_owners"] = previous_owners_report(&preceding);
        report["policy"] = json!(if withheld {
            "subject_withheld"
        } else if coherent_a {
            "coherent_a"
        } else {
            "incoherent"
        });
        reports.push(report);
        passed &= ok;
        preceding = pending;
    }

    app.world_mut()
        .resource_mut::<Assets<Mesh>>()
        .insert(b.id(), morph_rectangle(0.5, [0., B_MORPH_PER_WEIGHT]))?;
    let mut first_b = false;
    for _ in 0..RECOVERY_WINDOW {
        let ready = sample(app, &result, HistoryEdit::None, 2.)?;
        let draw = ready.replacement().subject_opaque.is_some() || ready.prepass.is_some();
        let presented_b = ready.replacement().render_mesh == Some(b.id()) && draw;
        let visible_ok = ready.replacement().main_mesh == b.id()
            && ready.replacement().subject_visible
            && replacement_control(&ready, control_mesh.id(), &WIDE_CONTROL);
        let ok = visible_ok
            && if presented_b {
                replacement_b(&ready, b.id()) && replacement_motion(&ready, 3, B_MORPH_PER_WEIGHT)
            } else {
                (!draw && dark(&ready))
                    || (replacement_pose(&ready, a.id(), A_WEIGHTS, MORPH_PER_WEIGHT, 2)
                        && replacement_motion(&ready, 2, MORPH_PER_WEIGHT))
            };
        let mut report = replacement_report(
            if presented_b {
                "b_first_draw"
            } else {
                "b_recovery_wait"
            },
            &ready,
            ok,
        );
        report["previous_packed_owners"] = previous_owners_report(&preceding);
        reports.push(report);
        passed &= ok;
        preceding = ready;
        if presented_b {
            first_b = true;
            break;
        }
    }
    if first_b {
        let stable = sample(app, &result, HistoryEdit::None, 2.)?;
        let ok = replacement_b(&stable, b.id())
            && replacement_control(&stable, control_mesh.id(), &WIDE_CONTROL)
            && stable.replacement_history() == Some(("previous_weight_buffer", 1.))
            && motion_x(&stable, 3, 0.);
        let mut report = replacement_report("b_stable", &stable, ok);
        report["previous_packed_owners"] = previous_owners_report(&preceding);
        reports.push(report);
        passed &= ok;
    } else {
        reports.push(json!({ "case": "b_recovery_timeout", "passed": false }));
    }

    finish_replacement(
        subject,
        a.id(),
        b.id(),
        control_mesh.id(),
        reports,
        passed && first_b,
    )
}

fn previous_owners_match(preceding: &Sample, current: &Sample) -> bool {
    let before = preceding.replacement();
    let after = current.replacement();
    let matches = |owner: Option<&PackedWeights>, next: Option<&PackedWeights>| {
        owner
            .zip(next)
            .is_some_and(|(owner, next)| next.previous_start == Some(owner.current.start))
    };
    matches(before.owned_subject.as_ref(), after.owned_subject.as_ref())
        && matches(before.owned_control.as_ref(), after.owned_control.as_ref())
}

fn previous_owners_report(preceding: &Sample) -> serde_json::Value {
    let observed = preceding.replacement();
    let owner = |weights: Option<&PackedWeights>| {
        weights.map(|weights| {
            json!({
                "range": [weights.current.start, weights.current.end],
                "values": weights.values,
            })
        })
    };
    json!({
        "source_frame": preceding.frame,
        "subject": owner(observed.owned_subject.as_ref()),
        "control": owner(observed.owned_control.as_ref()),
    })
}

fn replacement_report(case: &str, sample: &Sample, passed: bool) -> serde_json::Value {
    let mut report = sample.report(passed);
    report["case"] = json!(case);
    report["selected_morph_history"] = json!(sample.replacement_history());
    report
}

fn finish_replacement(
    subject: Entity,
    a: AssetId<Mesh>,
    b: AssetId<Mesh>,
    control: AssetId<Mesh>,
    reports: Vec<serde_json::Value>,
    passed: bool,
) -> Result<(), Box<dyn Error>> {
    println!(
        "{}",
        json!({
            "case": "mesh_replacement",
            "subject": format!("{subject:?}"),
            "mesh_a": format!("{a:?}"),
            "mesh_b": format!("{b:?}"),
            "control_mesh": format!("{control:?}"),
            "pending_frame_count": REPLACEMENT_PENDING_FRAMES,
            "recovery_window": RECOVERY_WINDOW,
            "subject_columns_rest_wrong_a_b": SUBJECT_COLUMNS,
            "storage_probe": "Reads the direct MeshInputUniform descriptor index from each row, then the same current and previous weight and descriptor buffers used by the draws. Targets come from the published mesh's MeshAllocator slab. Prepared output ranges and physical color, depth and motion are from the same camera submission.",
            "cases": reports,
            "failed": !passed,
        })
    );
    if !passed {
        return Err("morph mesh replacement witness disagreed with the oracle".into());
    }
    Ok(())
}

fn replacement_pose(
    sample: &Sample,
    mesh: AssetId<Mesh>,
    weights: [f32; 2],
    displacement: f32,
    location: usize,
) -> bool {
    let observed = sample.replacement();
    let lit_expected = std::array::from_fn(|i| i == location);
    let target_layout = sample
        .morph_target_range
        .zip(observed.drawn_subject.descriptor)
        .is_some_and(|([start, end], fields)| {
            fields[2] == start && fields[3] * fields[4] == end - start
        });
    observed.subject_visible
        && sample.direct_eye
        && observed.render_mesh == Some(mesh)
        && observed
            .subject_opaque
            .as_ref()
            .is_some_and(|draw| draw.matches(mesh))
        && sample
            .prepass
            .as_ref()
            .is_some_and(|variant| storage_prepass(variant, mesh))
        && sample
            .descriptor
            .is_some_and(|descriptor| sample.input.is_some_and(|(_, index)| index == descriptor))
        && observed.drawn_subject.descriptor == sample.descriptor_fields
        && observed
            .drawn_subject
            .matches_packed(observed.owned_subject.as_ref(), &weights)
        && target_layout
        && sample.gpu_target_positions == Some([[0.; 3], [displacement, 0., 0.]])
        && sample.color.map(|color| color > 0.5) == lit_expected
        && sample.depth.iter().zip(lit_expected).all(|(&depth, lit)| {
            if lit {
                depth > 0. && (depth - sample.expected_depth).abs() < DEPTH_TOLERANCE
            } else {
                depth <= 0. || depth >= 1.
            }
        })
}

fn replacement_b(sample: &Sample, mesh: AssetId<Mesh>) -> bool {
    let observed = sample.replacement();
    observed.main_mesh == mesh
        && observed.renderer_pending != Some(true)
        && sample.mesh_ready
        && sample.targets_ready
        && replacement_pose(sample, mesh, A_WEIGHTS, B_MORPH_PER_WEIGHT, 3)
}

fn replacement_motion(sample: &Sample, location: usize, displacement: f32) -> bool {
    let observed = sample.replacement();
    sample.replacement_history().is_some_and(|(mode, weight)| {
        let legal_history = match mode {
            "previous_weight_buffer" => {
                let own_previous = observed
                    .owned_subject
                    .as_ref()
                    .and_then(|owned| owned.previous_start);
                let read_previous = observed.drawn_subject.descriptor.map(|fields| fields[1]);
                own_previous == read_previous && weight == A_WEIGHTS[1]
            }
            _ => true,
        };
        legal_history
            && motion_x(
                sample,
                location,
                (A_WEIGHTS[1] - weight) * displacement * NDC_PER_WORLD_UNIT / 2.,
            )
    })
}

fn storage_prepass(variant: &PrepassVariant, mesh: AssetId<Mesh>) -> bool {
    variant.draw.matches(mesh)
        && variant.direct_draw
        && variant.morph_targets
        && variant.motion_vectors
        && !variant.uniform_weights
}

fn replacement_control(sample: &Sample, mesh: AssetId<Mesh>, weights: &[f32]) -> bool {
    let observed = sample.replacement();
    control_pixel(sample)
        && sample.control_has_morph_targets == Some(true)
        && observed
            .control_opaque
            .as_ref()
            .is_some_and(|draw| draw.matches(mesh))
        && observed
            .control_prepass
            .as_ref()
            .is_some_and(|variant| storage_prepass(variant, mesh))
        && sample.control_descriptor.is_some()
        && sample.control_input == sample.control_descriptor
        && observed
            .drawn_control
            .matches_packed(observed.owned_control.as_ref(), weights)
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
    morph_rectangle(0.7, [0., MORPH_PER_WEIGHT])
}

fn morph_rectangle(width: f32, displacements: impl IntoIterator<Item = f32>) -> Mesh {
    let mut mesh = Mesh::from(Rectangle::new(width, 0.7));
    let vertices = mesh.count_vertices();
    let targets = displacements
        .into_iter()
        .flat_map(|x| {
            let attributes = MorphAttributes::new(Vec3::new(x, 0., 0.), Vec3::ZERO, Vec3::ZERO);
            std::iter::repeat_n(attributes, vertices)
        })
        .collect();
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
    spawn_morph_actor(world, mesh, material, y, weights)
}

fn spawn_morph_actor(
    world: &mut World,
    mesh: Handle<Mesh>,
    material: Handle<StandardMaterial>,
    y: f32,
    weights: [f32; 2],
) -> Entity {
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
    *probe.sample_request.lock().unwrap() = Some(SampleRequest {
        positions: [
            subject_from_local.transform_point(Vec3::new(
                MORPH_PER_WEIGHT * expected_weight,
                0.,
                0.,
            )),
            control_from_local.transform_point(Vec3::ZERO),
        ],
        main_mesh: app.world().get::<Mesh3d>(probe.subject).unwrap().id(),
        subject_visible: *app.world().get::<Visibility>(probe.subject).unwrap()
            == Visibility::Visible,
    });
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
    sample.control_has_morph_targets == Some(false)
        && sample.control_descriptor.is_none()
        && sample.control_input == Some(u32::MAX)
        && control_pixel(sample)
}

fn control_pixel(sample: &Sample) -> bool {
    sample.direct_eye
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
    let Some(request) = probe.sample_request.lock().unwrap().take() else {
        return;
    };
    let [subject_position, control_position] = request.positions;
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
        let allocator = world.resource::<MeshAllocator>();
        let render_mesh = instances.mesh_asset_id(entity);
        let requested_mesh = if probe.replacement {
            request.main_mesh
        } else {
            probe.mesh
        };
        let draw_mesh = render_mesh.unwrap_or(requested_mesh);
        let target_slice = allocator.mesh_morph_target_slice(&draw_mesh);
        let target_ready = allocator.mesh_morph_target_slice(&requested_mesh).is_some();
        let storage_descriptor = if probe.replacement {
            input.map(|(_, input)| input.morph_descriptor_index)
        } else {
            descriptor
        };
        let control_storage_descriptor = probe
            .replacement
            .then(|| control_input.map(|input| input.morph_descriptor_index))
            .flatten();
        let replacement = probe.replacement.then(|| ReplacementObservation {
            main_mesh: requested_mesh,
            subject_visible: request.subject_visible,
            render_mesh,
            renderer_pending: indices.morph_publication_pending(entity),
            subject_opaque: selected_opaque(world, view, entity),
            control_opaque: selected_opaque(world, view, control),
            control_prepass: selected_prepass(world, view, control),
            owned_subject: packed_weights(indices, uniforms, entity),
            owned_control: packed_weights(indices, uniforms, control),
            drawn_subject: StorageRead::default(),
            drawn_control: StorageRead::default(),
            buffer_ids: [
                descriptors
                    .buffer()
                    .map(|buffer| format!("{:?}", buffer.id())),
                uniforms
                    .current_buffer
                    .buffer()
                    .map(|buffer| format!("{:?}", buffer.id())),
                uniforms
                    .prev_buffer
                    .buffer()
                    .map(|buffer| format!("{:?}", buffer.id())),
                target_slice
                    .as_ref()
                    .map(|slice| format!("{:?}", slice.buffer.id())),
            ],
        });
        let mut sample = Sample {
            frame: world.resource::<FrameCount>().0,
            mesh_ready: meshes.get(requested_mesh).is_some(),
            targets_ready: target_ready,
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
            subject_has_morph_targets: meshes
                .get(requested_mesh)
                .map(RenderMesh::has_morph_targets),
            control_has_morph_targets: meshes
                .get(probe.control_mesh)
                .map(RenderMesh::has_morph_targets),
            control_descriptor: indices.morph_descriptor_index(control).map(|index| *index),
            control_input: control_input.map(|input| input.morph_descriptor_index),
            gpu_descriptor: None,
            gpu_weights: None,
            gpu_target_positions: None,
            replacement,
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
            storage_descriptor.unwrap_or(u32::MAX),
            start,
            end,
            uniforms.current_buffer.len() as u32,
            control_storage_descriptor.unwrap_or(u32::MAX),
            previous_storage.unwrap_or_default(),
            0,
            0,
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
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: uniforms.prev_buffer.buffer()?,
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
                let subject_storage = storage_read(&slots, 6);
                sample.gpu_descriptor = subject_storage.descriptor;
                sample.gpu_weights = subject_storage
                    .current
                    .as_deref()
                    .and_then(|weights| weights.try_into().ok());
                if slots[7][3] & 2 != 0 {
                    sample.gpu_target_positions = Some([
                        as_float(14)[..3].try_into().unwrap(),
                        as_float(15)[..3].try_into().unwrap(),
                    ]);
                }
                if let Some(replacement) = &mut sample.replacement {
                    replacement.drawn_subject = subject_storage;
                    replacement.drawn_control = storage_read(&slots, 10);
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

fn storage_read(slots: &[[u32; 4]], start: usize) -> StorageRead {
    let [weight_count, current_count, previous_count, flags] = slots[start + 1];
    let [current, previous, targets, vertex_count] = slots[start];
    let weights = |slot: usize, count: u32| {
        (count != 0).then(|| {
            slots[slot][..count as usize]
                .iter()
                .copied()
                .map(f32::from_bits)
                .collect()
        })
    };
    StorageRead {
        descriptor: (flags & 1 != 0).then_some([
            current,
            previous,
            targets,
            vertex_count,
            weight_count,
        ]),
        current: weights(start + 2, current_count),
        previous: weights(start + 3, previous_count),
    }
}

fn packed_weights(
    indices: &MorphIndices,
    uniforms: &MorphUniforms,
    entity: MainEntity,
) -> Option<PackedWeights> {
    let (current, previous_start) = indices.morph_weight_ranges(entity)?;
    let values = current
        .clone()
        .map(|index| uniforms.current_buffer.get(index).copied())
        .collect::<Option<_>>()?;
    Some(PackedWeights {
        current,
        previous_start,
        values,
    })
}

fn selected_opaque(
    world: &World,
    view: &ExtractedView,
    entity: MainEntity,
) -> Option<DrawObservation> {
    let phase = world
        .resource::<ViewBinnedRenderPhases<Opaque3d>>()
        .get(&view.retained_view_entity)?;
    let cache = world.resource::<PipelineCache>();
    let mut draw = None;
    phase
        .visit_prepared::<Infallible>(world, |item, _| {
            if item.representative_entity.1 != entity
                || cache
                    .get_render_pipeline(item.batch_set_key.pipeline)
                    .is_none()
            {
                return Ok(true);
            }
            draw = Some(DrawObservation {
                mesh: item.bin_key.asset_id.typed(),
                instances: item.batch_range,
            });
            Ok(false)
        })
        .unwrap();
    draw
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
                DrawObservation {
                    mesh: item.bin_key.asset_id.typed(),
                    instances: item.batch_range,
                },
            ));
            Ok(false)
        })
        .unwrap();
    let (pipeline, direct_draw, draw) = draw?;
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
        draw,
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
@group(0) @binding(8) var<storage, read> previous_weights: array<f32>;

struct Probe {{
    descriptor_index: u32,
    target_start: u32,
    target_end: u32,
    weight_len: u32,
    control_descriptor_index: u32,
    previous_weight_len: u32,
    pad_a: u32,
    pad_b: u32,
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

fn sample_storage(descriptor_index: u32, slot: u32) {{
    if (descriptor_index >= arrayLength(&descriptors)) {{
        return;
    }}
    let descriptor = descriptors[descriptor_index];
    samples[slot] = vec4(descriptor.current_weights_offset, descriptor.prev_weights_offset,
                        descriptor.targets_offset, descriptor.vertex_count);
    let current_end = min(probe.weight_len, arrayLength(&weights));
    let previous_end = min(probe.previous_weight_len, arrayLength(&previous_weights));
    let count = min(descriptor.weight_count, 4u);
    let offset = descriptor.current_weights_offset;
    let prev_offset = descriptor.prev_weights_offset;
    let current_count = min(count, current_end - min(offset, current_end));
    let previous_count = min(count, previous_end - min(prev_offset, previous_end));
    for (var i = 0u; i < current_count; i++) {{
        samples[slot + 2u][i] = bitcast<u32>(weights[offset + i]);
    }}
    for (var i = 0u; i < previous_count; i++) {{
        samples[slot + 3u][i] = bitcast<u32>(previous_weights[prev_offset + i]);
    }}
    samples[slot + 1u] = vec4(descriptor.weight_count, current_count, previous_count, 1u);
}}

fn sample_targets() {{
    if (probe.descriptor_index >= arrayLength(&descriptors)) {{
        return;
    }}
    let descriptor = descriptors[probe.descriptor_index];
    let start = descriptor.targets_offset;
    let end = min(probe.target_end, arrayLength(&targets));
    if (start == probe.target_start && start < end && descriptor.vertex_count > 0u &&
        descriptor.weight_count == 2u && descriptor.vertex_count <= (end - start) / 2u) {{
        // Vertex zero of the stationary target and of the displaced target.
        samples[14] = bitcast<vec4<u32>>(vec4(targets[start].position, 0.0));
        samples[15] = bitcast<vec4<u32>>(vec4(targets[start + descriptor.vertex_count].position, 0.0));
        samples[7].w |= 2u;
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
        sample_storage(probe.descriptor_index, 6u);
        sample_storage(probe.control_descriptor_index, 10u);
        sample_targets();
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
