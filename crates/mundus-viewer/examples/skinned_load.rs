//! Headless, native-storage skeletal instancing workload with original procedural branches.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    asset::RenderAssetUsages,
    camera::{RenderTarget, ScalingMode, primitives::Aabb},
    core_pipeline::core_3d::Opaque3d,
    diagnostic::DiagnosticsStore,
    light::{CascadeShadowConfigBuilder, DirectionalLightShadowMap, NotShadowCaster},
    mesh::{
        Indices, PrimitiveTopology, VertexAttributeValues,
        skinning::{SkinnedMesh, SkinnedMeshInverseBindposes},
    },
    pbr::{
        PbrPlugin, RenderMeshInstances, Shadow, SkinUniforms, SkipUnusedSkinnedMeshBindGroups,
        skins_use_uniform_buffers,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        batching::gpu_preprocessing::{GpuPreprocessingMode, GpuPreprocessingSupport},
        diagnostic::RenderDiagnosticsPlugin,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{PipelineCache, TextureFormat, TextureUsages},
        renderer::{RenderAdapterInfo, RenderDevice},
        sync_world::MainEntity,
        view::{
            NoIndirectDrawing, RetainedViewEntity, Tonemapping,
            screenshot::{Screenshot, ScreenshotCaptured},
        },
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde::Serialize;
use std::{
    collections::HashSet,
    env,
    error::Error,
    f32::consts::TAU,
    fs::{self, File},
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 960;
const JOINT_Y: [f32; 4] = [0.0, 0.56, 1.14, 1.70];
const WARM_FRAMES: u32 = 24;
const SETTLED_PROBES: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(150);

#[derive(Resource)]
struct Config {
    rigs: u32,
    frames: u32,
    directory: PathBuf,
    cpu_preprocess: bool,
}

impl Config {
    fn parse() -> Result<Self, Box<dyn Error>> {
        let mut args = env::args_os().skip(1);
        let usage = "usage: skinned_load RIGS FRAMES FRESH_OUTPUT [--cpu-preprocess]";
        let rigs: u32 = args.next().ok_or(usage)?.to_str().ok_or(usage)?.parse()?;
        let frames: u32 = args.next().ok_or(usage)?.to_str().ok_or(usage)?.parse()?;
        let directory = PathBuf::from(args.next().ok_or(usage)?);
        let cpu_preprocess = match args.next() {
            None => false,
            Some(arg) if arg == "--cpu-preprocess" => true,
            Some(_) => return Err(usage.into()),
        };
        if rigs == 0 || frames < 32 || args.next().is_some() {
            return Err(format!("{usage}; RIGS must be positive and FRAMES at least 32").into());
        }
        Ok(Self {
            rigs,
            frames,
            directory,
            cpu_preprocess,
        })
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let config = Config::parse()?;
    fs::create_dir(&config.directory)?;
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
            .set(PbrPlugin {
                use_gpu_instance_buffer_builder: !config.cpu_preprocess,
                ..default()
            })
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: ExitCondition::DontExit,
                ..default()
            })
            .disable::<WinitPlugin>(),
    );
    if !app.is_plugin_added::<RenderDiagnosticsPlugin>() {
        app.add_plugins(RenderDiagnosticsPlugin);
    }

    let cpu = config.cpu_preprocess;
    app.insert_resource(config)
        .insert_resource(ClearColor(Color::srgb(0.18, 0.22, 0.25)))
        .insert_resource(DirectionalLightShadowMap { size: 2048 })
        .add_plugins(ScheduleRunnerPlugin::run_loop(Duration::ZERO))
        .add_systems(Startup, setup)
        .add_systems(Update, (advance, animate).chain());

    let render = app.sub_app_mut(RenderApp);
    render
        .insert_resource(SkipUnusedSkinnedMeshBindGroups)
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            verify_prepared
                .after(RenderSystems::PrepareBindGroups)
                .before(RenderSystems::Render),
        );
    if cpu {
        render.add_systems(
            RenderStartup,
            force_cpu.after(bevy::render::init_gpu_resource::<GpuPreprocessingSupport>),
        );
    }
    let result = app.run();
    if result.is_success() {
        Ok(())
    } else {
        Err("skinned load proof failed".into())
    }
}

fn force_cpu(mut support: ResMut<GpuPreprocessingSupport>) {
    support.max_supported_mode = GpuPreprocessingMode::None;
}

#[derive(Default)]
struct BranchMesh {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    colors: Vec<[f32; 4]>,
    joints: Vec<[u16; 4]>,
}

impl BranchMesh {
    fn triangle(&mut self, points: [Vec3; 3], bones: [u16; 3], color: [f32; 4]) {
        let normal = (points[1] - points[0])
            .cross(points[2] - points[0])
            .normalize();
        for (point, bone) in points.into_iter().zip(bones) {
            self.positions.push(point.to_array());
            self.normals.push(normal.to_array());
            self.colors.push(color);
            self.joints.push([bone, 0, 0, 0]);
        }
    }

    fn finish(self) -> Mesh {
        let vertices = self.positions.len();
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::default(),
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, self.positions)
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, self.normals)
        .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, self.colors)
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_JOINT_INDEX,
            VertexAttributeValues::Uint16x4(self.joints),
        )
        .with_inserted_attribute(
            Mesh::ATTRIBUTE_JOINT_WEIGHT,
            vec![[1.0, 0.0, 0.0, 0.0]; vertices],
        )
        .with_inserted_indices(Indices::U16((0..vertices as u16).collect()))
    }
}

fn branch_mesh() -> Mesh {
    let mut branch = BranchMesh::default();
    let rings = [0.0, 0.56, 1.14, 1.70, 2.25];
    let radii = [0.11, 0.095, 0.065, 0.042, 0.013];
    let trunk = [0.19, 0.105, 0.051, 1.0];
    for segment in 0..rings.len() - 1 {
        let lower = segment as u16;
        let upper = (segment + 1).min(JOINT_Y.len() - 1) as u16;
        for side in 0..5 {
            let ring = |height: usize, side: i32| {
                let angle = side as f32 * TAU / 5.0;
                Vec3::new(
                    radii[height] * angle.cos(),
                    rings[height],
                    radii[height] * angle.sin(),
                )
            };
            let a = ring(segment, side);
            let b = ring(segment + 1, side);
            let c = ring(segment + 1, side + 1);
            let d = ring(segment, side + 1);
            branch.triangle([a, b, c], [lower, upper, upper], trunk);
            branch.triangle([a, c, d], [lower, upper, lower], trunk);
        }
    }
    for bone in 1..JOINT_Y.len() {
        let leaf_height = JOINT_Y[bone] + 0.19;
        let length = [0.0, 0.52, 0.66, 0.49][bone];
        for leaf in 0..3 {
            let angle = leaf as f32 * TAU / 3.0 + bone as f32 * 0.87;
            let radial = Vec3::new(angle.cos(), 0.0, angle.sin());
            let tangent = Vec3::Y.cross(radial);
            let root = Vec3::Y * leaf_height;
            let tip = root + radial * length + Vec3::Y * 0.32;
            let mid = root + radial * (length * 0.42) + Vec3::Y * 0.17;
            let center = mid + Vec3::Y * 0.11;
            let left = mid - tangent * 0.18;
            let right = mid + tangent * 0.18;
            let dark = [0.075, 0.37 + 0.04 * bone as f32, 0.12, 1.0];
            let light = [0.12, 0.51 + 0.04 * bone as f32, 0.17, 1.0];
            let bones = [bone as u16; 3];
            branch.triangle([root, left, center], bones, dark);
            branch.triangle([left, tip, center], bones, dark);
            branch.triangle([root, center, right], bones, light);
            branch.triangle([right, center, tip], bones, light);
        }
    }
    branch.finish()
}

#[derive(Component)]
struct WindJoint {
    phase: f32,
    joint: usize,
}

fn bend(phase: f32, joint: usize, tick: u32) -> Quat {
    let time = tick as f32 / 60.0;
    let q = phase + time * 2.9 + joint as f32 * 0.61;
    let amplitude = [0.0, 0.37, 0.49, 0.69][joint];
    Quat::from_rotation_z(amplitude * q.sin())
        * Quat::from_rotation_x(amplitude * 0.58 * (q + 0.76).sin())
}

fn grid_position(index: u32, columns: u32) -> Vec3 {
    let x = index % columns;
    let z = index / columns;
    Vec3::new(
        (x as f32 - (columns - 1) as f32 * 0.5) * 2.15,
        0.0,
        (z as f32 - (columns - 1) as f32 * 0.5) * 2.15,
    )
}

#[derive(Clone)]
struct Scene {
    models: Vec<Entity>,
    camera: Entity,
    light: Entity,
    mesh: AssetId<Mesh>,
    target: Handle<Image>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Warm,
    Measure,
    PoseA,
    PoseB,
    NoShadow,
}

impl Stage {
    fn image(self) -> &'static str {
        match self {
            Self::PoseA => "pose-a.png",
            Self::PoseB => "pose-b.png",
            Self::NoShadow => "pose-b-no-shadow.png",
            _ => unreachable!("only proof stages produce images"),
        }
    }

    fn shadows(self) -> bool {
        self != Self::NoShadow
    }
}

#[derive(Resource)]
struct Run {
    scene: Arc<Scene>,
    shared: Arc<Mutex<Probe>>,
    stage: Stage,
    age: u32,
    tick: u32,
    frame: u32,
    previous_animation: Duration,
    previous_update: Instant,
    deadline: Instant,
    samples: Vec<Sample>,
    main_gpu: Vec<f64>,
    shadow_gpu: Vec<f64>,
    main_gpu_seen: Option<Instant>,
    shadow_gpu_seen: Option<Instant>,
    proofs: Vec<RenderProof>,
    images: Vec<Vec<u8>>,
    capture: Option<Result<Vec<u8>, String>>,
    pending: bool,
}

#[derive(Default)]
struct Probe {
    stage: Option<Stage>,
    streak: u32,
    proof: Option<RenderProof>,
    failure: Option<String>,
}

#[derive(Serialize, Clone)]
struct ViewProof {
    branch_instances: usize,
    direct_branch_batches: usize,
}

#[derive(Serialize, Clone)]
struct RenderProof {
    stage: String,
    animation_tick: u32,
    adapter: String,
    backend: String,
    gpu_instance_preprocessing: bool,
    direct_drawing: bool,
    unique_live_skin_offsets: usize,
    staging_bytes: u64,
    current_buffer_bytes: u64,
    previous_buffer_bytes: u64,
    max_storage_binding_bytes: u64,
    distinct_rotation_signatures: usize,
    main: ViewProof,
    cascades: Vec<ViewProof>,
}

#[derive(Serialize)]
struct Sample {
    frame: u32,
    animation_tick: u32,
    update_interval_ms: f64,
    previous_animation_system_ms: f64,
}

fn skin_capacity(rigs: u32) -> u64 {
    let initial = 256 * 64;
    let required = u64::from(rigs) * JOINT_Y.len() as u64 * 64 + initial;
    let mut capacity = initial;
    // Account for Bevy's 1.5× buffer growth, not only the occupied bytes.
    while capacity < required {
        capacity = (capacity + capacity / 2).next_multiple_of(4);
    }
    capacity
}

fn setup(
    mut commands: Commands,
    config: Res<Config>,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapterInfo>,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut bindposes: ResMut<Assets<SkinnedMeshInverseBindposes>>,
    mut exit: MessageWriter<AppExit>,
) {
    let buffer_bytes = skin_capacity(config.rigs);
    let limits = device.limits();
    let pass_timestamps = wgpu::Features::TIMESTAMP_QUERY
        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES
        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
    if adapter.backend != wgpu::Backend::Vulkan || !device.features().contains(pass_timestamps) {
        error!("the workload requires Vulkan and encoder/pass timestamp support");
        exit.write(AppExit::error());
        return;
    }
    if skins_use_uniform_buffers(&limits)
        || buffer_bytes > u64::from(limits.max_storage_buffer_binding_size)
        || buffer_bytes > limits.max_buffer_size
    {
        error!("the requested scene does not fit the adapter's storage skinning limits");
        exit.write(AppExit::error());
        return;
    }

    let columns = f64::from(config.rigs).sqrt().ceil() as u32;
    let span = (columns.saturating_sub(1) as f32 * 2.15 + 10.0).max(12.0);
    let mut image = Image::new_target_texture(WIDTH, HEIGHT, TextureFormat::Rgba8UnormSrgb, None);
    image.texture_descriptor.usage |= TextureUsages::COPY_SRC;
    let target = images.add(image);
    let camera = commands
        .spawn((
            Camera3d::default(),
            Camera::default(),
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: span,
                },
                far: span * 4.0,
                ..OrthographicProjection::default_3d()
            }),
            RenderTarget::Image(target.clone().into()),
            Transform::from_translation(Vec3::new(span * 0.18, span * 1.10, span * 0.96))
                .looking_at(Vec3::new(0.0, 1.0, 0.0), Vec3::Y),
            Msaa::Off,
            Tonemapping::None,
            NoIndirectDrawing,
        ))
        .id();
    let light = commands
        .spawn((
            DirectionalLight {
                illuminance: 7000.0,
                shadow_maps_enabled: true,
                ..default()
            },
            Transform::from_xyz(-10.0, 14.0, 10.0).looking_at(Vec3::ZERO, Vec3::Y),
            CascadeShadowConfigBuilder {
                num_cascades: 1,
                maximum_distance: (span * 3.0).max(40.0),
                ..default()
            }
            .build(),
        ))
        .id();

    commands.spawn((
        Mesh3d(meshes.add(Plane3d::default().mesh().size(span * 2.0, span * 2.0))),
        MeshMaterial3d(materials.add(StandardMaterial {
            base_color: Color::srgb(0.48, 0.43, 0.36),
            perceptual_roughness: 1.0,
            ..default()
        })),
        NotShadowCaster,
    ));
    let branch = meshes.add(branch_mesh());
    let material = materials.add(StandardMaterial {
        perceptual_roughness: 0.9,
        cull_mode: None,
        ..default()
    });
    let inverse_bindposes = bindposes.add(
        JOINT_Y
            .map(|y| Mat4::from_translation(-Vec3::Y * y))
            .to_vec(),
    );
    let mut models = Vec::with_capacity(config.rigs as usize);
    for index in 0..config.rigs {
        let position = grid_position(index, columns);
        let phase = index as f32 * TAU / config.rigs as f32;
        let root = commands.spawn(Transform::from_translation(position)).id();
        let mut joints = vec![root];
        for joint in 1..JOINT_Y.len() {
            let node = commands
                .spawn((
                    Transform::from_xyz(0.0, JOINT_Y[joint] - JOINT_Y[joint - 1], 0.0),
                    WindJoint { phase, joint },
                    ChildOf(joints[joint - 1]),
                ))
                .id();
            joints.push(node);
        }
        models.push(
            commands
                .spawn((
                    Mesh3d(branch.clone()),
                    MeshMaterial3d(material.clone()),
                    SkinnedMesh {
                        inverse_bindposes: inverse_bindposes.clone(),
                        joints,
                    },
                    Transform::from_translation(position),
                    Aabb::from_min_max(Vec3::new(-2.7, -0.7, -2.7), Vec3::new(2.7, 3.0, 2.7)),
                ))
                .id(),
        );
    }

    let now = Instant::now();
    commands.insert_resource(Run {
        scene: Arc::new(Scene {
            models,
            camera,
            light,
            mesh: branch.id(),
            target,
        }),
        shared: Arc::default(),
        stage: Stage::Warm,
        age: 0,
        tick: 0,
        frame: 0,
        previous_animation: Duration::ZERO,
        previous_update: now,
        deadline: now + TIMEOUT,
        samples: Vec::new(),
        main_gpu: Vec::new(),
        shadow_gpu: Vec::new(),
        main_gpu_seen: None,
        shadow_gpu_seen: None,
        proofs: Vec::new(),
        images: Vec::new(),
        capture: None,
        pending: false,
    });
}

#[derive(Resource)]
struct ExtractedProbe {
    scene: Arc<Scene>,
    shared: Arc<Mutex<Probe>>,
    stage: Stage,
    tick: u32,
    cpu_preprocess: bool,
}

fn extract(mut commands: Commands, run: Extract<Option<Res<Run>>>, config: Extract<Res<Config>>) {
    let Some(run) = run.as_ref().filter(|run| run.stage != Stage::Measure) else {
        commands.remove_resource::<ExtractedProbe>();
        return;
    };
    commands.insert_resource(ExtractedProbe {
        scene: run.scene.clone(),
        shared: run.shared.clone(),
        stage: run.stage,
        tick: run.tick,
        cpu_preprocess: config.cpu_preprocess,
    });
}

fn verify_prepared(
    probe: Option<Res<ExtractedProbe>>,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapterInfo>,
    instances: Res<RenderMeshInstances>,
    skins: Res<SkinUniforms>,
    main_phases: Res<ViewBinnedRenderPhases<Opaque3d>>,
    shadow_phases: Res<ViewBinnedRenderPhases<Shadow>>,
    pipelines: Res<PipelineCache>,
) {
    let Some(probe) = probe else { return };
    let publish = |result: Result<RenderProof, String>| {
        let mut ack = probe.shared.lock().expect("proof mailbox");
        if ack.stage != Some(probe.stage) {
            ack.streak = 0;
            ack.stage = Some(probe.stage);
        }
        match result {
            Ok(result) => {
                ack.streak += 1;
                ack.proof = Some(result);
                ack.failure = None;
            }
            Err(reason) => {
                ack.streak = 0;
                ack.proof = None;
                ack.failure = Some(reason);
            }
        }
    };

    let result = (|| {
        let scene = &probe.scene;
        let gpu = matches!(&*instances, RenderMeshInstances::GpuBuilding(_));
        if adapter.backend != wgpu::Backend::Vulkan || gpu == probe.cpu_preprocess {
            return Err(format!(
                "unexpected adapter backend or instance builder: {:?}, gpu={gpu}",
                adapter.backend
            ));
        }
        let limits = device.limits();
        let max_storage = u64::from(limits.max_storage_buffer_binding_size);
        let current = skins.current_buffer.size();
        let previous = skins.prev_buffer.size();
        if skins_use_uniform_buffers(&limits) || current > max_storage || previous > max_storage {
            return Err(
                "global storage skinning buffers are unsupported or exceed binding limits"
                    .to_owned(),
            );
        }

        let staged = &skins.current_staging_buffer;
        let mut offsets = HashSet::with_capacity(scene.models.len());
        let mut rotations = HashSet::with_capacity(scene.models.len());
        let expected_entities: HashSet<_> =
            scene.models.iter().copied().map(MainEntity::from).collect();
        for model in &scene.models {
            let owner = MainEntity::from(*model);
            if instances.mesh_asset_id(owner) != Some(scene.mesh) {
                return Err("branch is missing its shared native render mesh".to_owned());
            }
            let Some(offset) = skins.skin_index(owner) else {
                return Err("branch skin not yet registered".to_owned());
            };
            let start = offset as usize;
            if start % JOINT_Y.len() != 0
                || start + JOINT_Y.len() > staged.len()
                || !offsets.insert(offset)
            {
                return Err("misaligned, out-of-bounds or duplicate shared joint range".to_owned());
            }
            let matrix = staged[start + 1];
            rotations.insert([
                matrix.x_axis.y.to_bits(),
                matrix.x_axis.z.to_bits(),
                matrix.y_axis.x.to_bits(),
                matrix.y_axis.z.to_bits(),
                matrix.z_axis.x.to_bits(),
                matrix.z_axis.y.to_bits(),
            ]);
        }
        if skins.all_skins().count() != scene.models.len() || rotations.len() != scene.models.len()
        {
            return Err(format!(
                "registered skins or distinct articulated pose count differs: {} vs {}",
                rotations.len(),
                scene.models.len()
            ));
        }

        let camera = RetainedViewEntity::new(scene.camera.into(), None, 0);
        let Some(phase) = main_phases.0.get(&camera) else {
            return Err("main Opaque3d phase is unavailable".to_owned());
        };
        if !phase.multidrawable_meshes.is_empty()
            || phase
                .unbatchable_meshes
                .keys()
                .any(|(_, bin)| bin.asset_id == scene.mesh.untyped())
        {
            return Err("branch used unexpected indirect or unbatchable path".to_owned());
        }
        let mut main = ViewProof {
            branch_instances: 0,
            direct_branch_batches: 0,
        };
        let mut batched_entities = HashSet::with_capacity(scene.models.len());
        for ((set, bin), data) in &phase.batchable_meshes {
            if bin.asset_id == scene.mesh.untyped() && !data.is_empty() {
                if pipelines.get_render_pipeline(set.pipeline).is_none() {
                    return Err("main branch pipeline is not ready".to_owned());
                }
                main.branch_instances += data.entities().len();
                main.direct_branch_batches += 1;
                batched_entities.extend(data.entities().keys().copied());
            }
        }
        if main.branch_instances != scene.models.len()
            || main.direct_branch_batches != 1
            || batched_entities != expected_entities
        {
            return Err(format!(
                "expected one prepared main batch for {} rigs, got {} in {}",
                scene.models.len(),
                main.branch_instances,
                main.direct_branch_batches
            ));
        }

        let mut cascades = Vec::new();
        for (view, phase) in &shadow_phases.0 {
            if view.main_entity != MainEntity::from(scene.light)
                || view.auxiliary_entity != Some(MainEntity::from(scene.camera))
            {
                continue;
            }
            if !phase.multidrawable_meshes.is_empty()
                || phase
                    .unbatchable_meshes
                    .keys()
                    .any(|(_, bin)| bin.asset_id == scene.mesh.untyped())
            {
                return Err("shadow branch used unexpected indirect or unbatchable path".to_owned());
            }
            let mut cascade = ViewProof {
                branch_instances: 0,
                direct_branch_batches: 0,
            };
            for ((set, bin), data) in &phase.batchable_meshes {
                if bin.asset_id == scene.mesh.untyped() && !data.is_empty() {
                    if pipelines.get_render_pipeline(set.pipeline).is_none() {
                        return Err("shadow branch pipeline is not ready".to_owned());
                    }
                    cascade.branch_instances += data.entities().len();
                    cascade.direct_branch_batches += 1;
                    if !data
                        .entities()
                        .keys()
                        .all(|id| expected_entities.contains(id))
                    {
                        return Err(
                            "shadow cascade contains an unexpected branch instance".to_owned()
                        );
                    }
                }
            }
            if cascade.branch_instances > 0 {
                cascades.push(cascade);
            }
        }
        if probe.stage.shadows() && (cascades.len() != 1 || cascades[0].direct_branch_batches != 1)
        {
            return Err(
                "expected one prepared branch batch in the directional shadow cascade".to_owned(),
            );
        }
        if !probe.stage.shadows() && !cascades.is_empty() {
            return Err("shadow caster work survived the shadow-off control".to_owned());
        }
        Ok(RenderProof {
            stage: format!("{:?}", probe.stage),
            animation_tick: probe.tick,
            adapter: adapter.name.clone(),
            backend: format!("{:?}", adapter.backend),
            gpu_instance_preprocessing: gpu,
            direct_drawing: true,
            unique_live_skin_offsets: offsets.len(),
            staging_bytes: staged.len() as u64 * 64,
            current_buffer_bytes: current,
            previous_buffer_bytes: previous,
            max_storage_binding_bytes: max_storage,
            distinct_rotation_signatures: rotations.len(),
            main,
            cascades,
        })
    })();
    publish(result);
}

fn animate(run: Option<ResMut<Run>>, mut joints: Query<(&WindJoint, &mut Transform)>) {
    let Some(mut run) = run else { return };
    if !matches!(run.stage, Stage::Warm | Stage::Measure) && run.age > 0 {
        return;
    }
    let started = Instant::now();
    for (joint, mut transform) in &mut joints {
        transform.rotation = bend(joint.phase, joint.joint, run.tick);
    }
    run.previous_animation = started.elapsed();
}

fn collect_pass(store: &DiagnosticsStore, name: &str, seen: &mut Option<Instant>) -> Option<f64> {
    let measurement = store
        .iter()
        .filter(|diagnostic| {
            let path = diagnostic.path().as_str();
            path.ends_with("/elapsed_gpu") && path.split('/').any(|component| component == name)
        })
        .filter_map(|diagnostic| diagnostic.measurement())
        .max_by_key(|measurement| measurement.time)?;
    if seen.is_some_and(|last| measurement.time <= last) {
        return None;
    }
    *seen = Some(measurement.time);
    (measurement.value.is_finite() && measurement.value > 0.0).then_some(measurement.value)
}

fn advance(
    mut commands: Commands,
    run: Option<ResMut<Run>>,
    config: Res<Config>,
    diagnostics: Res<DiagnosticsStore>,
    mut lights: Query<&mut DirectionalLight>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(mut run) = run else { return };
    let now = Instant::now();
    if now >= run.deadline {
        let proof = run.shared.lock().expect("proof mailbox");
        error!(
            "skin load timed out at {:?}: {:?}",
            run.stage, proof.failure
        );
        exit.write(AppExit::error());
        return;
    }
    let interval = now.saturating_duration_since(run.previous_update);
    run.previous_update = now;
    run.frame += 1;
    if run.stage == Stage::Warm {
        run.age += 1;
        run.tick += 1;
        if run.age >= WARM_FRAMES && settled(&run).is_some() {
            run.stage = Stage::Measure;
            // Ignore already-published asynchronous diagnostics from warmup.
            let _ = collect_pass(&diagnostics, "main_opaque_pass_3d", &mut run.main_gpu_seen);
            let _ = collect_pass(
                &diagnostics,
                "per_view_shadow_pass",
                &mut run.shadow_gpu_seen,
            );
        }
        return;
    }
    if run.stage == Stage::Measure {
        let row = Sample {
            frame: run.frame - 1,
            animation_tick: run.tick,
            update_interval_ms: interval.as_secs_f64() * 1000.0,
            previous_animation_system_ms: run.previous_animation.as_secs_f64() * 1000.0,
        };
        run.samples.push(row);
        if let Some(value) =
            collect_pass(&diagnostics, "main_opaque_pass_3d", &mut run.main_gpu_seen)
        {
            run.main_gpu.push(value);
        }
        if let Some(value) = collect_pass(
            &diagnostics,
            "per_view_shadow_pass",
            &mut run.shadow_gpu_seen,
        ) {
            run.shadow_gpu.push(value);
        }
        run.tick += 1;
        if run.samples.len() >= config.frames as usize {
            run.stage = Stage::PoseA;
            run.tick = 7;
            run.age = 0;
        }
        return;
    }

    if let Some(result) = run.capture.take() {
        let Ok(bytes) = result else {
            error!("skin proof image readback failed: {result:?}");
            exit.write(AppExit::error());
            return;
        };
        run.images.push(bytes);
        run.pending = false;
        match run.stage {
            Stage::PoseA => {
                run.stage = Stage::PoseB;
                run.tick = 52;
                run.age = 0;
            }
            Stage::PoseB => {
                run.stage = Stage::NoShadow;
                run.age = 0;
                if let Ok(mut light) = lights.get_mut(run.scene.light) {
                    light.shadow_maps_enabled = false;
                } else {
                    error!("scope light disappeared before shadow control");
                    exit.write(AppExit::error());
                }
            }
            Stage::NoShadow => match publish_result(&config, &run) {
                Ok(()) => {
                    exit.write(AppExit::Success);
                }
                Err(reason) => {
                    error!("skin load verification: {reason}");
                    exit.write(AppExit::error());
                }
            },
            _ => unreachable!("capture only exists in proof stages"),
        }
        return;
    }

    run.age += 1;
    if run.pending {
        return;
    }
    let Some(proof) = settled(&run) else { return };
    if proof.animation_tick != run.tick {
        return;
    }
    let stage = run.stage;
    let destination = config.directory.join(stage.image());
    commands
        .spawn(Screenshot::image(run.scene.target.clone()))
        .observe(move |event: On<ScreenshotCaptured>, mut run: ResMut<Run>| {
            if run.stage != stage || !run.pending {
                return;
            }
            let result = (|| {
                let rgb = event.image.clone().try_into_dynamic()?.into_rgb8();
                if rgb.dimensions() != (WIDTH, HEIGHT) {
                    return Err("readback dimensions differ".into());
                }
                rgb.save(&destination)?;
                Ok::<_, Box<dyn Error>>(rgb.into_raw())
            })()
            .map_err(|error| error.to_string());
            run.capture = Some(result);
        });
    run.proofs.push(proof);
    run.pending = true;
}

fn settled(run: &Run) -> Option<RenderProof> {
    let ack = run.shared.lock().expect("proof mailbox");
    (ack.stage == Some(run.stage) && ack.streak >= SETTLED_PROBES)
        .then(|| ack.proof.clone())
        .flatten()
}

fn distribution(values: impl IntoIterator<Item = f64>) -> serde_json::Value {
    let mut data = values.into_iter().collect::<Vec<_>>();
    if data.is_empty() {
        return serde_json::Value::Null;
    }
    data.sort_unstable_by(f64::total_cmp);
    let percentile = |p: usize| data[(p * data.len()).div_ceil(100) - 1];
    serde_json::json!({
        "n": data.len(), "p50": percentile(50), "p95": percentile(95),
        "p99": percentile(99), "max": data[data.len() - 1],
    })
}

fn green(pixel: &[u8]) -> bool {
    u16::from(pixel[1]) * 10 >= u16::from(pixel[0]) * 12 + 30
        && u16::from(pixel[1]) * 10 >= u16::from(pixel[2]) * 12 + 30
}

fn publish_result(config: &Config, run: &Run) -> Result<(), Box<dyn Error>> {
    let mut csv = BufWriter::new(File::create(config.directory.join("frames.csv"))?);
    writeln!(
        csv,
        "app_frame,animation_tick,update_interval_ms,animation_system_ms"
    )?;
    for row in &run.samples {
        writeln!(
            csv,
            "{},{},{:.6},{:.6}",
            row.frame, row.animation_tick, row.update_interval_ms, row.previous_animation_system_ms
        )?;
    }
    csv.flush()?;
    let [a, b, unshadowed] = run.images.as_slice() else {
        return Err("expected three readbacks".into());
    };
    let silhouette_delta = a
        .chunks_exact(3)
        .zip(b.chunks_exact(3))
        .filter(|(a, b)| green(a) != green(b))
        .count();
    let ground_shadow_delta = b
        .chunks_exact(3)
        .zip(unshadowed.chunks_exact(3))
        .filter(|(a, b)| {
            !green(a) && !green(b) && a.iter().zip(b.iter()).any(|(a, b)| a.abs_diff(*b) >= 8)
        })
        .count();
    let shadow_samples = run.shadow_gpu.len();
    let main_samples = run.main_gpu.len();
    let passed = silhouette_delta >= 8
        && ground_shadow_delta >= 8
        && shadow_samples > 0
        && main_samples > 0
        && run.samples.len() == config.frames as usize;
    let report = serde_json::json!({
        "passed": passed, "rigs": config.rigs, "joint_entities": u64::from(config.rigs) * JOINT_Y.len() as u64,
        "dimensions": [WIDTH, HEIGHT], "requested_preprocess": if config.cpu_preprocess { "cpu" } else { "gpu" },
        "render_proofs": run.proofs, "branch_silhouette_changed_pixels": silhouette_delta,
        "non_green_pixels_changed_when_shadows_disabled": ground_shadow_delta,
        "cpu_app_update_interval_ms": distribution(run.samples.iter().map(|row| row.update_interval_ms)),
        "cpu_animation_system_ms": distribution(run.samples.iter().map(|row| row.previous_animation_system_ms)),
        "async_gpu_main_opaque_ms": distribution(run.main_gpu.iter().copied()),
        "async_gpu_per_view_shadow_ms": distribution(run.shadow_gpu.iter().copied()),
        "async_gpu_main_opaque_samples_ms": run.main_gpu,
        "async_gpu_per_view_shadow_samples_ms": run.shadow_gpu,
        "coverage": "Direct Bevy binned batch and settled readback proof. GPU pass samples arrive asynchronously and are not paired to CPU rows.",
    });
    serde_json::to_writer_pretty(File::create(config.directory.join("report.json"))?, &report)?;
    if passed {
        Ok(())
    } else {
        Err("readback deformation, shadow or GPU timing proof failed".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_has_bounded_weighted_vertices_and_distinct_pose_phases() {
        let mesh = branch_mesh();
        let Some(VertexAttributeValues::Uint16x4(indices)) =
            mesh.attribute(Mesh::ATTRIBUTE_JOINT_INDEX)
        else {
            panic!("the branch must expose GPU skin joint indices");
        };
        assert!(
            indices
                .iter()
                .all(|vertex| vertex[0] < JOINT_Y.len() as u16)
        );
        assert_eq!(
            indices
                .iter()
                .map(|vertex| vertex[0])
                .collect::<HashSet<_>>()
                .len(),
            JOINT_Y.len()
        );

        let signatures = (0..5000)
            .map(|index| {
                bend(index as f32 * TAU / 5000.0, 1, 7)
                    .to_array()
                    .map(f32::to_bits)
            })
            .collect::<HashSet<_>>();
        assert_eq!(signatures.len(), 5000);
        assert_ne!(bend(0.35, 2, 7), bend(0.35, 2, 52));
    }
}
