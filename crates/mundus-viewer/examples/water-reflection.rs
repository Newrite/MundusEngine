//! Headless one-plane IBL, SSR and planar comparison. Write image pairs to a new directory.
#[path = "water-reflection/shadow_draw_receipt.rs"]
mod shadow_draw_receipt;
#[path = "water-reflection/transition.rs"]
mod transition;

use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{CameraProjection, Exposure, Hdr, RenderTarget, Viewport, visibility::RenderLayers},
    core_pipeline::{
        prepass::DepthPrepass,
        schedule::{Core3d, Core3dSystems},
    },
    diagnostic::FrameCount,
    ecs::schedule::ScheduleLabel,
    light::{EnvironmentMapLight, GlobalAmbientLight},
    pbr::{
        OpaqueSnapshot, OpaqueSnapshotPlugin, PlanarWaterCapture, PlanarWaterLink,
        PlanarWaterReceiver,
    },
    prelude::*,
    render::{
        RenderApp, RenderPlugin,
        camera::CameraRenderGraph,
        extract_component::{ExtractComponent, ExtractComponentPlugin},
        renderer::ViewQuery,
        settings::{Backends, WgpuSettings},
        view::{
            DebandDither, Tonemapping,
            screenshot::{Screenshot, ScreenshotCaptured},
        },
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use bevy_water::water::material::{StandardWaterMaterial, WaterMaterial, WaterMaterialPlugin};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Resource)]
struct Proof {
    transition: Option<transition::Transition>,
    history: Option<HistoryWitness>,
    shadow_draws: Option<shadow_draw_receipt::Witness>,
    retained: Option<bevy::pbr::PlanarDepthRetention>,
    prior_depth: bevy::pbr::MirrorDepthCounts,
    depth_mesh: Option<Handle<Mesh>>,
    shadow_footprint: bool,
    donor_bounds: bool,
    lit: [f32; 3],
    shadowed: [f32; 3],
    dir: PathBuf,
    start: Instant,
    stage: usize,
    frames: u32,
    pending: bool,
    means: [Option<[f32; 3]>; 2],
    opposite: [[f32; 3]; 2],
    baseline: [f32; 3],
    reflected: [f32; 3],
    planar_red: [f32; 3],
    overlap_screen: [f32; 3],
}

#[derive(Component, Clone, Default, ExtractComponent)]
#[extract_app(RenderApp)]
struct HistoryWitness(Arc<AtomicBool>);

fn observe_history(view: ViewQuery<(&HistoryWitness, &bevy::pbr::SnapshotTexture)>) {
    let (witness, snapshot) = view.into_inner();
    if snapshot.history_pass() == bevy::pbr::SsrHistoryPass::Reprojected {
        witness.0.store(true, Ordering::Release);
    }
}

#[derive(Resource)]
struct Scene {
    cameras: [Entity; 2],
    targets: [Handle<Image>; 2],
    wall: Entity,
    occluder: Entity,
    water: Handle<StandardWaterMaterial>,
    link: PlanarWaterLink,
    marker: Entity,
    blocker: Entity,
    submerged: Entity,
    red: Handle<StandardMaterial>,
    black: Handle<StandardMaterial>,
}

#[derive(Clone, Default, Resource)]
struct ReducedMaps(Arc<Mutex<(usize, usize, bevy::pbr::PlanarDonorReport)>>);

const STAGES: [&str; 44] = [
    "ibl",
    "hit",
    "occluded",
    "cut",
    "offscreen",
    "viewport-oblique",
    "resize",
    "rough",
    "offscreen-ibl",
    "offscreen-ssr",
    "planar-marker",
    "planar-blocker",
    "planar-below-plane",
    "planar-black",
    "planar-skipped",
    "planar-stale",
    "planar-wrong-target",
    "planar-restored",
    "hybrid-offscreen",
    "hybrid-moved",
    "hybrid-skipped-after-motion",
    "hybrid-ssr-hit",
    "hybrid-wrong-pose",
    "hybrid-recovered",
    "two-sources-ssr-reference",
    "two-sources-ssr-priority",
    "mirror-lit-reference",
    "mirror-shadowed-reference",
    "mirror-shadowed-scissor",
    "mirror-lit-scissor",
    "mirror-donor-bounds-shadowed",
    "mirror-donor-bounds-lit",
    "mirror-no-donors",
    "mirror-unknown-donor-shadowed",
    "mirror-private-c2-blocked",
    "mirror-private-c2-new-model-rows",
    "mirror-private-c2-restored-model",
    "mirror-private-c2-mesh-overwrite",
    "mirror-private-c2-restored-mesh",
    "mirror-private-c2-new-source",
    "mirror-private-c2-new-camera",
    "mirror-private-c2-unsupported-alpha",
    "mirror-private-c2-restored-opaque",
    "mirror-private-c2-new-sun",
];
const SIZE: (u32, u32) = (512, 384);
const DONOR: Vec3 = Vec3::new(1.4, 6., -7.);

// Keep the producer, texture and exact reciprocal pairing alive while omitting its render work.
#[derive(Clone, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
struct SkippedMirror;

fn eye_pose() -> Transform {
    Transform::from_xyz(0., 2., 6.).looking_at(Vec3::ZERO, Vec3::Y)
}

fn fixture_projection() -> PerspectiveProjection {
    PerspectiveProjection {
        aspect_ratio: SIZE.0 as f32 / SIZE.1 as f32,
        ..default()
    }
}

fn project(pose: Transform, projection: &PerspectiveProjection, point: Vec3) -> Vec3 {
    let vp = projection.get_clip_from_view() * pose.to_matrix().inverse();
    vp.project_point3(point)
}

fn moving_eye(stage: usize) -> Transform {
    let mut eye = eye_pose();
    if (40..=43).contains(&stage) {
        eye.translation.x = -0.12;
    }
    if stage == 19 {
        eye.translation.x = -0.6;
    }
    if stage == 20 {
        eye.translation.x = -0.9;
    }
    eye
}

fn marker_pixel(eye: Transform) -> UVec2 {
    let mirror = Vec3::new(eye.translation.x, -eye.translation.y, eye.translation.z);
    let water = mirror.lerp(DONOR, -mirror.y / (DONOR.y - mirror.y));
    let ndc = project(eye, &fixture_projection(), water);
    ((ndc.truncate() * Vec2::new(0.5, -0.5) + 0.5) * Vec2::new(SIZE.0 as f32, SIZE.1 as f32))
        .as_uvec2()
}

fn marker_mean(img: &image::RgbImage, pixel: UVec2) -> [f32; 3] {
    let mut rgb = [0.; 3];
    for y in pixel.y - 2..pixel.y + 2 {
        for x in pixel.x - 3..pixel.x + 3 {
            for (out, sample) in rgb.iter_mut().zip(img.get_pixel(x, y).0) {
                *out += f32::from(sample) / 24.;
            }
        }
    }
    rgb
}

fn main() -> AppExit {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("usage: water-reflection NEW_OUTPUT_DIRECTORY"),
    );
    std::fs::create_dir(&dir).expect("create new output directory");
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: WgpuSettings {
                backends: Some(Backends::VULKAN),
                ..default()
            }
            .into(),
            synchronous_pipeline_compilation: true,
            ..default()
        })
        .disable::<WinitPlugin>();
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    let donor_bounds = std::env::args().skip(2).any(|arg| arg == "--donor-bounds");
    let shadow_draws = std::env::args()
        .skip(2)
        .any(|arg| arg == "--shadow-draw-receipt")
        .then(shadow_draw_receipt::Witness::default);
    let retained = std::env::args()
        .skip(2)
        .any(|arg| arg == "--shadow-retention")
        .then(|| bevy::pbr::PlanarDepthRetention::new(64 * 1024 * 1024, 2000, 8));
    let mut app = App::new();
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
        WaterMaterialPlugin,
        OpaqueSnapshotPlugin,
        ExtractComponentPlugin::<HistoryWitness>::default(),
    ));
    let transition = std::env::args()
        .skip(2)
        .any(|arg| arg == "--planar-transition")
        .then(|| transition::install(&mut app));
    let shadow_footprint = transition.is_some()
        || donor_bounds
        || shadow_draws.is_some()
        || retained.is_some()
        || std::env::args()
            .skip(2)
            .any(|arg| arg == "--shadow-footprint");
    app.insert_resource(Proof {
        transition,
        history: std::env::args()
            .skip(2)
            .any(|flag| flag == "--history")
            .then(HistoryWitness::default),
        donor_bounds,
        retained: retained.clone(),
        prior_depth: default(),
        depth_mesh: None,
        shadow_draws: shadow_draws.clone(),
        shadow_footprint,
        lit: [0.; 3],
        shadowed: [0.; 3],
        dir,
        start: Instant::now(),
        stage: 0,
        frames: 0,
        pending: false,
        means: [None; 2],
        opposite: [[0.; 3]; 2],
        baseline: [0.; 3],
        reflected: [0.; 3],
        planar_red: [0.; 3],
        overlap_screen: [0.; 3],
    })
    .insert_resource(ClearColor(Color::BLACK))
    .insert_resource(GlobalAmbientLight::NONE)
    .add_systems(Startup, setup)
    .add_systems(Update, capture);
    let coverage = ReducedMaps::default();
    app.insert_resource(coverage.clone());
    app.sub_app_mut(RenderApp)
        .init_schedule(SkippedMirror)
        .insert_resource(coverage)
        .add_systems(
            Core3d,
            observe_history.in_set(Core3dSystems::EarlyPostProcess),
        )
        .add_systems(
            bevy::render::Render,
            (|maps: Res<bevy::pbr::PlanarShadowFootprints>, witness: Res<ReducedMaps>| {
                *witness.0.lock().unwrap() =
                    (maps.reduced_maps(), maps.no_donor_maps(), maps.donor_report);
            })
            .in_set(bevy::render::RenderSystems::Cleanup),
        );
    if let Some(witness) = shadow_draws {
        shadow_draw_receipt::install(app.sub_app_mut(RenderApp), witness);
    }
    app.run()
}

fn cubemap(images: &mut Assets<Image>, pixel: [u8; 4]) -> Handle<Image> {
    let mut image = Image::new_fill(
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 6,
        },
        wgpu::TextureDimension::D2,
        &pixel,
        wgpu::TextureFormat::Rgba8Unorm,
        bevy::asset::RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_view_descriptor = Some(wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::Cube),
        ..default()
    });
    images.add(image)
}

fn setup(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut waters: ResMut<Assets<StandardWaterMaterial>>,
) {
    let environment = EnvironmentMapLight {
        diffuse_map: cubemap(&mut images, [0, 0, 0, 255]),
        specular_map: cubemap(&mut images, [0, 0, 160, 255]),
        intensity: 2.0,
        ..default()
    };
    let targets = std::array::from_fn(|_| {
        images.add(Image::new_target_texture(
            SIZE.0,
            SIZE.1,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
        ))
    });
    let cameras = std::array::from_fn(|i| {
        let mut camera = Camera3d::default();
        camera.depth_texture_usages.0 |= wgpu::TextureUsages::TEXTURE_BINDING.bits();
        let entity = commands.spawn((
            camera,
            Camera {
                order: i as isize,
                ..default()
            },
            eye_pose(),
            Msaa::Off,
            Hdr,
            DepthPrepass,
            Tonemapping::None,
            DebandDither::Disabled,
            Exposure { ev100: 0. },
            RenderTarget::Image(targets[i].clone().into()),
            RenderLayers::layer(i),
            environment.clone(),
        ));
        entity.id()
    });
    let both = RenderLayers::from_layers(&[0, 1]);
    let water = waters.add(StandardWaterMaterial {
        base: StandardMaterial {
            base_color: Color::WHITE,
            perceptual_roughness: 0.12,
            reflectance: 0.45,
            alpha_mode: AlphaMode::Blend,
            cull_mode: None,
            ..default()
        },
        extension: WaterMaterial {
            clarity: 8.,
            planar_reflections: true,
            deep_color: Color::BLACK,
            shallow_color: Color::BLACK,
            edge_color: Color::BLACK,
            flow: Some(Vec2::ZERO),
            amplitude: 0.,
            wave_time_override: Some(0.),
            ..default()
        },
    });
    commands.spawn((
        Mesh3d(meshes.add(Plane3d::default().mesh().size(20., 18.))),
        MeshMaterial3d(water.clone()),
        both.clone(),
    ));
    let black = materials.add(StandardMaterial {
        base_color: Color::BLACK,
        unlit: true,
        ..default()
    });
    commands.spawn((
        Mesh3d(meshes.add(Cuboid::new(22., 0.2, 24.))),
        MeshMaterial3d(black.clone()),
        Transform::from_xyz(0., -1.2, -1.),
        both,
    ));
    let receiver = meshes.add(Cuboid::new(3., 4., 0.3));
    let red = materials.add(StandardMaterial {
        base_color: Color::linear_rgb(1.0, 0., 0.),
        unlit: true,
        ..default()
    });
    let wall = commands
        .spawn((
            Mesh3d(receiver.clone()),
            MeshMaterial3d(red.clone()),
            Transform::from_xyz(0., 2., -5.),
            RenderLayers::layer(0),
        ))
        .id();
    let green = materials.add(StandardMaterial {
        base_color: Color::linear_rgb(0., 1.0, 0.),
        unlit: true,
        ..default()
    });
    let occluder = commands
        .spawn((
            Mesh3d(receiver),
            MeshMaterial3d(green.clone()),
            Transform::from_xyz(0., 2., -4.4),
            Visibility::Hidden,
            RenderLayers::layer(0),
        ))
        .id();
    // Capture only the certified opaque/mask donors. The water and floor occupy other layers.
    let mirror_target = images.add(Image::new_target_texture(
        SIZE.0 / 2,
        SIZE.1 / 2,
        wgpu::TextureFormat::Rgba16Float,
        None,
    ));
    let (mirror_pose, mirror_projection) =
        bevy_water::horizontal_mirror(eye_pose(), &fixture_projection(), 0.).unwrap();
    let mut capture_camera = Camera3d::default();
    capture_camera.depth_texture_usages.0 |= wgpu::TextureUsages::TEXTURE_BINDING.bits();
    let mirror = commands
        .spawn((
            capture_camera,
            Camera {
                order: -2,
                is_active: false,
                ..default()
            },
            Projection::Perspective(mirror_projection),
            mirror_pose,
            // Match the production mirror before its first retained GPU phase is allocated.
            bevy::render::view::NoIndirectDrawing,
            Hdr,
            Msaa::Off,
            Tonemapping::None,
            DebandDither::Disabled,
            Exposure { ev100: 0. },
            RenderTarget::Image(mirror_target.clone().into()),
            RenderLayers::layer(2),
        ))
        .id();
    let link = PlanarWaterLink {
        eye: cameras[0],
        mirror,
        eye_target: bevy::pbr::WaterEyeTarget::Image(targets[0].id()),
        mirror_target: mirror_target.id(),
        plane_height: 0.,
        revision: 1,
    };
    commands.entity(mirror).insert(PlanarWaterCapture(link));
    let panel = meshes.add(Rectangle::new(1.8, 1.4));
    let mut place = |position, material: Handle<StandardMaterial>, scale| {
        commands
            .spawn((
                Mesh3d(panel.clone()),
                MeshMaterial3d(material),
                Transform::from_translation(position).with_scale(Vec3::splat(scale)),
                Visibility::Hidden,
                RenderLayers::from_layers(&[0, 2]),
            ))
            .id()
    };
    let emitted_red = materials.add(StandardMaterial {
        base_color: Color::BLACK,
        emissive: LinearRgba::new(1., 0., 0., 1.),
        emissive_exposure_weight: 1.,
        ..default()
    });
    let marker = place(DONOR, emitted_red.clone(), 1.);
    let mut masked = materials.get(&green).unwrap().clone();
    masked.alpha_mode = AlphaMode::Mask(0.5);
    let blocker = place(
        mirror_pose.translation.lerp(DONOR, 0.85),
        materials.add(masked),
        1.,
    );
    let submerged = place(mirror_pose.translation.lerp(DONOR, 0.1), green, 0.16);
    commands.entity(submerged).insert(RenderLayers::layer(2));
    commands.insert_resource(Scene {
        cameras,
        targets,
        wall,
        occluder,
        water,
        link,
        marker,
        blocker,
        submerged,
        red: emitted_red,
        black,
    });
}

fn capture(
    mut commands: Commands,
    scene: Res<Scene>,
    mut proof: ResMut<Proof>,
    frame: Res<FrameCount>,
    mut waters: ResMut<Assets<StandardWaterMaterial>>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut meshes: ResMut<Assets<Mesh>>,
    coverage: Res<ReducedMaps>,
    mut cameras: Query<&mut Camera>,
    suns: Query<Entity, With<DirectionalLight>>,
    mut exit: MessageWriter<AppExit>,
) {
    if proof.start.elapsed() > Duration::from_secs(120) {
        error!("water capture timed out during {}", STAGES[proof.stage]);
        exit.write(AppExit::error());
        return;
    }
    if proof.stage == 27
        && proof.frames >= 8
        && let Some(witness) = &proof.shadow_draws
    {
        witness.request(scene.link.mirror, scene.blocker);
        if proof.means.iter().all(Option::is_some) && !witness.verify() {
            return;
        }
    }
    if let [Some(main), Some(other)] = proof.means {
        let transition_active = proof
            .transition
            .as_ref()
            .is_some_and(transition::Transition::active);
        if !transition_active {
            println!(
                "{} main {main:?} other {other:?} (water ROI mean sRGB8)",
                STAGES[proof.stage]
            );
        }
        let (reduced, no_donors, report) = *coverage.0.lock().unwrap();
        if proof.stage >= 30 {
            println!("mirror donor receipt reduced={reduced} no_donors={no_donors} {report:?}");
        }
        let close =
            |a: [f32; 3], b: [f32; 3]| a.into_iter().zip(b).all(|(x, y)| (x - y).abs() < 3.);
        let passed = match proof.stage {
            0 => {
                proof.baseline = main;
                main[2] > 12. && close(main, other)
            }
            1 => {
                if let Some(witness) = &proof.history {
                    assert!(
                        witness.0.load(Ordering::Acquire),
                        "primary eye never encoded SSR reprojection"
                    );
                    println!("primary eye encoded SSR reprojection before the hit readback");
                }
                proof.reflected = main;
                main[0] > proof.baseline[0] + 12.
                    && main[2] < proof.baseline[2] - 5.
                    && close(other, proof.baseline)
            }
            2 => {
                main[1] > proof.baseline[1] + 12.
                    && main[0] < proof.reflected[0] - 8.
                    && close(other, proof.baseline)
            }
            3 | 4 => close(main, proof.baseline) && close(other, proof.baseline),
            5 | 6 => main[0] > proof.baseline[0] + 10. && close(other, proof.baseline),
            7 => close(main, other) && main[2] > 12. && main[0] < 3.,
            21 => main[0] > proof.baseline[0] + 10. && close(other, proof.baseline),
            24 => {
                proof.overlap_screen = main;
                main[1] > other[1] + 12. && main[0] < 3. && main[2] < 3.
            }
            25 => close(main, proof.overlap_screen),
            26 => {
                proof.lit = main;
                reduced == 0 && main[0] > 16. && other[2] > 12.
            }
            27 => {
                proof.shadowed = main;
                reduced == 0 && main[0] + 12. < proof.lit[0] && other[2] > 12.
            }
            28 => reduced > 0 && close(main, proof.shadowed) && other[2] > 12.,
            // A running transition has already passed stage 29. Its invalid-link
            // frame intentionally has no donor footprint or planar binding.
            29 if transition_active => true,
            29 => reduced > 0 && close(main, proof.lit) && other[2] > 12.,
            30 => no_donors > 0 && close(main, proof.shadowed) && other[2] > 12.,
            31 => no_donors > 0 && close(main, proof.lit) && other[2] > 12.,
            32 => no_donors > 0 && no_donors == reduced && close(main, other) && other[2] > 12.,
            33 => no_donors == 0 && close(main, proof.shadowed) && other[2] > 12.,
            34..=43 => {
                let counts = proof.retained.as_ref().unwrap().counts();
                println!("mirror retention stage={} {counts:?}", proof.stage);
                let old = proof.prior_depth;
                proof.prior_depth = counts;
                let expected = if matches!(proof.stage, 35 | 37 | 41 | 43) {
                    proof.lit
                } else {
                    proof.shadowed
                };
                let receipt = if proof.stage == 41 {
                    counts.unsupported > old.unsupported
                } else {
                    counts.captures[0] > old.captures[0]
                        && counts.restores[0] > old.restores[0]
                        && counts.last_restore[0].is_some_and(|(before, after)| before < after)
                };
                receipt && close(main, expected) && other[2] > 12.
            }
            8..=20 | 22..=23 => {
                let side = proof.opposite;
                println!("opposite water ROI main {:?} other {:?}", side[0], side[1]);
                let isolated = close(side[0], side[1]) && side[0][2] > 12. && other[2] > 12.;
                isolated
                    && match proof.stage {
                        10 => {
                            proof.planar_red = main;
                            main[0] > other[0] + 12. && main[1] < 3. && main[2] < other[2] - 5.
                        }
                        12 | 17..=19 | 23 => close(main, proof.planar_red),
                        11 => main[1] > other[1] + 12. && main[0] < 3. && main[2] < other[2] - 5.,
                        13 => main.into_iter().all(|c| c < 3.),
                        _ => close(main, other),
                    }
            }
            _ => unreachable!(),
        };
        if !passed {
            error!("failed {} control", STAGES[proof.stage]);
            exit.write(AppExit::error());
            return;
        }
        if proof.stage == 29 {
            let references = [proof.lit, proof.shadowed, other];
            let output = proof.dir.clone();
            if let Some(transition) = &mut proof.transition {
                match transition.step(frame.0, &scene, references, &output, &mut commands) {
                    Ok(false) => return,
                    Ok(true) => {}
                    Err(err) => {
                        error!("planar transition failed: {err}");
                        exit.write(AppExit::error());
                        return;
                    }
                }
            }
        }
        proof.stage += 1;
        if proof.retained.is_some() && proof.stage == 30 && !proof.donor_bounds {
            proof.stage = 34;
        }
        match proof.stage {
            1 => {
                if let Some(witness) = &proof.history {
                    commands.entity(scene.cameras[0]).insert((
                        witness.clone(),
                        bevy::pbr::SsrHistoryBudget {
                            max_bytes: 8 * 1024 * 1024,
                            max_gpu_us: 1_500,
                            estimated_ns_per_pixel: 4,
                        },
                    ));
                }
                commands
                    .entity(scene.cameras[0])
                    .insert(OpaqueSnapshot { space_revision: 1 });
                waters
                    .get_mut(&scene.water)
                    .expect("water")
                    .extension
                    .screen_reflections = true
            }
            2 => {
                commands.entity(scene.occluder).insert(Visibility::Visible);
            }
            3 => {
                commands
                    .entity(scene.cameras[0])
                    .insert((RenderLayers::layer(1), OpaqueSnapshot { space_revision: 2 }));
            }
            4 => {
                commands.entity(scene.occluder).insert(Visibility::Hidden);
                commands
                    .entity(scene.wall)
                    .insert(Transform::from_xyz(100., 2., -5.));
                commands
                    .entity(scene.cameras[0])
                    .insert((RenderLayers::layer(0), OpaqueSnapshot { space_revision: 3 }));
            }
            5 => {
                commands
                    .entity(scene.wall)
                    .insert(Transform::from_xyz(0., 2., -5.));
                commands
                    .entity(scene.cameras[0])
                    .insert(Projection::Perspective(PerspectiveProjection {
                        near: 0.3,
                        near_clip_plane: Vec3::new(0.06, 0.03, -1.).normalize().extend(-0.3),
                        ..default()
                    }));
                cameras
                    .get_mut(scene.cameras[0])
                    .expect("main eye")
                    .viewport = Some(Viewport {
                    physical_position: UVec2::new(32, 24),
                    physical_size: UVec2::new(448, 336),
                    ..default()
                });
            }
            6 => {
                cameras
                    .get_mut(scene.cameras[0])
                    .expect("main eye")
                    .viewport = None;
                images
                    .get_mut(&scene.targets[0])
                    .expect("main eye target")
                    .resize(wgpu::Extent3d {
                        width: 640,
                        height: 480,
                        depth_or_array_layers: 1,
                    });
            }
            7 => {
                waters
                    .get_mut(&scene.water)
                    .expect("water")
                    .base
                    .perceptual_roughness = 0.5
            }
            8 => {
                let mut water = waters.get_mut(&scene.water).unwrap();
                water.base.perceptual_roughness = 0.12;
                water.extension.screen_reflections = true;
                commands
                    .entity(scene.cameras[0])
                    .remove::<OpaqueSnapshot>()
                    .insert(Projection::Perspective(fixture_projection()));
                images
                    .get_mut(&scene.targets[0])
                    .unwrap()
                    .resize(wgpu::Extent3d {
                        width: SIZE.0,
                        height: SIZE.1,
                        depth_or_array_layers: 1,
                    });
                commands.entity(scene.wall).insert(Visibility::Hidden);
                commands.entity(scene.marker).insert(Visibility::Visible);
            }
            9 => {
                commands
                    .entity(scene.cameras[0])
                    .insert(OpaqueSnapshot { space_revision: 4 });
            }
            10 => {
                commands
                    .entity(scene.cameras[0])
                    .remove::<OpaqueSnapshot>()
                    .insert(PlanarWaterReceiver(scene.link));
                cameras.get_mut(scene.link.mirror).unwrap().is_active = true;
            }
            11 => {
                commands.entity(scene.blocker).insert(Visibility::Visible);
            }
            12 => {
                commands.entity(scene.blocker).insert(Visibility::Hidden);
                commands.entity(scene.submerged).insert(Visibility::Visible);
            }
            13 => {
                commands
                    .entity(scene.marker)
                    .insert(MeshMaterial3d(scene.black.clone()));
            }
            14 => {
                commands
                    .entity(scene.link.mirror)
                    .insert(CameraRenderGraph::new(SkippedMirror));
                commands
                    .entity(scene.marker)
                    .insert(MeshMaterial3d(scene.red.clone()));
            }
            15 => {
                commands
                    .entity(scene.link.mirror)
                    .insert(CameraRenderGraph::new(Core3d));
                commands
                    .entity(scene.link.eye)
                    .insert(PlanarWaterReceiver(PlanarWaterLink {
                        revision: 2,
                        ..scene.link
                    }));
            }
            16 => {
                // The bilateral claim agrees but cites a different live image of identical size.
                let wrong = PlanarWaterLink {
                    eye_target: bevy::pbr::WaterEyeTarget::Image(scene.targets[1].id()),
                    revision: 2,
                    ..scene.link
                };
                commands
                    .entity(scene.link.eye)
                    .insert(PlanarWaterReceiver(wrong));
                commands
                    .entity(scene.link.mirror)
                    .insert(PlanarWaterCapture(wrong));
            }
            17 => {
                commands
                    .entity(scene.link.eye)
                    .insert(PlanarWaterReceiver(PlanarWaterLink {
                        revision: 2,
                        ..scene.link
                    }));
                commands
                    .entity(scene.link.mirror)
                    .insert(Exposure { ev100: 2. });
                commands
                    .entity(scene.link.mirror)
                    .insert(PlanarWaterCapture(PlanarWaterLink {
                        revision: 2,
                        ..scene.link
                    }));
            }
            18 => {
                commands
                    .entity(scene.link.eye)
                    .insert(OpaqueSnapshot { space_revision: 2 });
            }
            19 | 20 => {
                // The observer moves while the subject remains stationary. Sample
                // its newly projected water pixel using the actual producing eye.
                let eye = moving_eye(proof.stage);
                commands.entity(scene.link.eye).insert(eye);
                let (mirror, projection) =
                    bevy_water::horizontal_mirror(eye, &fixture_projection(), 0.).unwrap();
                commands
                    .entity(scene.link.mirror)
                    .insert((mirror, Projection::Perspective(projection)));
                if proof.stage == 20 {
                    commands
                        .entity(scene.link.mirror)
                        .insert(CameraRenderGraph::new(SkippedMirror));
                }
            }
            21 => {
                commands.entity(scene.link.eye).insert(eye_pose());
                commands.entity(scene.wall).insert(Visibility::Visible);
            }
            22 => {
                // The producer executes and owns this frame's target, but its
                // parked pose is incompatible with this eye and plane.
                commands.entity(scene.wall).insert(Visibility::Hidden);
                commands
                    .entity(scene.link.mirror)
                    .insert(CameraRenderGraph::new(Core3d));
            }
            23 => {
                let (mirror, projection) =
                    bevy_water::horizontal_mirror(eye_pose(), &fixture_projection(), 0.).unwrap();
                commands
                    .entity(scene.link.mirror)
                    .insert((mirror, Projection::Perspective(projection)));
            }
            24 => {
                commands
                    .entity(scene.link.eye)
                    .remove::<PlanarWaterReceiver>();
                let (mirror, _) =
                    bevy_water::horizontal_mirror(eye_pose(), &fixture_projection(), 0.).unwrap();
                // A near green wall visible only to the primary eye intersects
                // the reflected ray before the red donor in the mirror.
                let near = mirror.translation.lerp(DONOR, 0.4);
                commands.entity(scene.occluder).insert((
                    Transform::from_translation(near).with_scale(Vec3::new(0.5, 0.45, 1.)),
                    Visibility::Visible,
                ));
            }
            25 => {
                commands
                    .entity(scene.link.eye)
                    .insert(PlanarWaterReceiver(PlanarWaterLink {
                        revision: 2,
                        ..scene.link
                    }));
            }
            26 if proof.shadow_footprint => {
                commands.entity(scene.link.eye).remove::<OpaqueSnapshot>();
                commands.entity(scene.occluder).insert(Visibility::Hidden);
                commands.entity(scene.submerged).insert(Visibility::Hidden);
                let lit = materials.add(StandardMaterial {
                    base_color: Color::linear_rgb(1., 0., 0.),
                    perceptual_roughness: 1.,
                    reflectance: 0.,
                    ..default()
                });
                commands
                    .entity(scene.marker)
                    .insert((MeshMaterial3d(lit), RenderLayers::layer(2)));
                let to_light = Vec3::new(2.5, 0.4, 1.6);
                let mut sun = commands.spawn((
                    DirectionalLight {
                        illuminance: 25.,
                        shadow_maps_enabled: true,
                        shadow_depth_bias: 0.003,
                        ..default()
                    },
                    Transform::IDENTITY.looking_to(-to_light, Vec3::Y),
                    RenderLayers::layer(2),
                ));
                if proof.retained.is_some() {
                    // The offscreen receiver is in C2 at its actual reflected eye depth.
                    sun.insert(bevy::light::CascadeShadowConfig {
                        bounds: vec![1., 4., 25., 100.],
                        overlap_proportion: 0.,
                        minimum_distance: 0.1,
                    });
                }
                // Displace the caster laterally so it only occludes the light, never the mirror ray.
                commands.entity(scene.blocker).insert((
                    Transform::from_translation(DONOR + to_light).with_scale(Vec3::splat(1.55)),
                    RenderLayers::layer(2),
                ));
            }
            27 => {
                commands.entity(scene.blocker).insert(Visibility::Visible);
                if proof.shadow_draws.is_some() {
                    // Keep this real caster queued for the distant cascade receipt.
                    commands
                        .entity(scene.blocker)
                        .insert(bevy::camera::visibility::NoFrustumCulling);
                }
            }
            28 => {
                if proof.shadow_draws.is_some() {
                    commands
                        .entity(scene.blocker)
                        .remove::<bevy::camera::visibility::NoFrustumCulling>();
                }
                commands
                    .entity(scene.link.mirror)
                    .insert(bevy::pbr::PlanarSurfaceShadows);
            }
            29 => {
                commands.entity(scene.blocker).insert(Visibility::Hidden);
            }
            30 if proof.donor_bounds => {
                commands.entity(scene.blocker).insert(Visibility::Visible);
                commands
                    .entity(scene.link.mirror)
                    .insert(bevy::pbr::PlanarDonorBudget {
                        max_cpu_us: 500,
                        sealed_surfaces: false,
                    });
            }
            31 => {
                commands.entity(scene.blocker).insert(Visibility::Hidden);
            }
            32 => {
                commands.entity(scene.marker).insert(Visibility::Hidden);
            }
            33 => {
                commands.entity(scene.marker).insert((
                    Visibility::Visible,
                    bevy::camera::visibility::NoFrustumCulling,
                ));
                commands.entity(scene.blocker).insert(Visibility::Visible);
            }
            34 if proof.retained.is_some() => {
                let retention = proof.retained.as_ref().unwrap().clone();
                proof.prior_depth = retention.counts();
                commands
                    .entity(scene.link.mirror)
                    .remove::<(
                        bevy::pbr::PlanarSurfaceShadows,
                        bevy::pbr::PlanarDonorBudget,
                    )>()
                    .insert(retention);
                commands
                    .entity(scene.marker)
                    .insert(bevy::light::NotShadowCaster);
                let mesh = meshes.add(Rectangle::new(1.8, 1.4));
                proof.depth_mesh = Some(mesh.clone());
                commands.entity(scene.blocker).insert((
                    Mesh3d(mesh),
                    MeshMaterial3d(materials.add(StandardMaterial::default())),
                    bevy::pbr::StaticMeshInstances::new(Arc::from([
                        bevy::math::Affine3A::IDENTITY,
                    ]))
                    .unwrap(),
                    bevy::camera::visibility::NoFrustumCulling,
                    Visibility::Visible,
                ));
            }
            35 | 36 => {
                let offset = if proof.stage == 35 {
                    Vec3::X * 12.
                } else {
                    Vec3::ZERO
                };
                commands.entity(scene.blocker).insert(
                    bevy::pbr::StaticMeshInstances::new(Arc::from([
                        bevy::math::Affine3A::from_translation(offset),
                    ]))
                    .unwrap(),
                );
            }
            37 => {
                meshes
                    .get_mut(proof.depth_mesh.as_ref().unwrap())
                    .unwrap()
                    .translate_by(Vec3::X * 12.);
            }
            38 => {
                meshes
                    .get_mut(proof.depth_mesh.as_ref().unwrap())
                    .unwrap()
                    .translate_by(Vec3::NEG_X * 12.);
            }
            39 => {
                let link = PlanarWaterLink {
                    revision: 3,
                    ..scene.link
                };
                commands
                    .entity(scene.link.mirror)
                    .insert(PlanarWaterCapture(link));
                commands
                    .entity(scene.link.eye)
                    .insert(PlanarWaterReceiver(link));
            }
            40 => {
                let pose = moving_eye(40);
                let (mirror, projection) =
                    bevy_water::horizontal_mirror(pose, &fixture_projection(), 0.).unwrap();
                commands.entity(scene.link.eye).insert(pose);
                commands
                    .entity(scene.link.mirror)
                    .insert((mirror, Projection::Perspective(projection)));
            }
            41 => {
                commands
                    .entity(scene.blocker)
                    .insert(MeshMaterial3d(materials.add(StandardMaterial {
                        base_color: Color::linear_rgba(1., 1., 1., 0.),
                        alpha_mode: AlphaMode::Mask(0.5),
                        ..default()
                    })));
            }
            42 => {
                commands
                    .entity(scene.blocker)
                    .insert(MeshMaterial3d(materials.add(StandardMaterial::default())));
            }
            43 => {
                let sun = suns.single().expect("fixture sun");
                commands
                    .entity(sun)
                    .insert(Transform::IDENTITY.looking_to(-Vec3::new(-2.5, 0.4, 1.6), Vec3::Y));
            }
            _ => {
                exit.write(AppExit::Success);
                return;
            }
        }
        proof.means = [None; 2];
        proof.frames = 0;
        proof.pending = false;
        // Request the cut image in the same command batch as its owner change.
        if !matches!(proof.stage, 3 | 14..=16 | 20) {
            return;
        }
    }
    proof.frames += 1;
    if proof.pending || (!matches!(proof.stage, 3 | 14..=16 | 20) && proof.frames < 12) {
        return;
    }
    proof.pending = true;
    for (eye, target) in scene.targets.iter().enumerate() {
        commands.spawn(Screenshot::image(target.clone())).observe(
            move |mut event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                let img = std::mem::take(&mut event.image)
                    .try_into_dynamic()
                    .expect("sRGB screenshot")
                    .to_rgb8();
                let resized = eye == 0 && (6..8).contains(&proof.stage);
                assert_eq!(img.dimensions(), if resized { (640, 480) } else { SIZE });
                img.save(proof.dir.join(format!("{}-{eye}.png", STAGES[proof.stage])))
                    .expect("save capture");
                if proof.stage >= 8 && proof.stage != 21 {
                    let p = marker_pixel(moving_eye(proof.stage));
                    proof.means[eye] = Some(marker_mean(&img, p));
                    proof.opposite[eye] = marker_mean(&img, UVec2::new(SIZE.0 - 1 - p.x, p.y));
                    return;
                }
                // The water below (0,2,-5) reflects the center of the wall. The
                // viewport stage retains the same center and vertical field of view.
                let mut rgb = [0.; 3];
                let y = if resized {
                    256
                } else if proof.stage == 5 && eye == 0 {
                    203
                } else {
                    205
                };
                let mid = img.width() / 2;
                for yy in y - 4..y + 4 {
                    for x in mid - 8..mid + 8 {
                        for (out, sample) in rgb.iter_mut().zip(img.get_pixel(x, yy).0) {
                            *out += f32::from(sample) / 128.;
                        }
                    }
                }
                proof.means[eye] = Some(rgb);
            },
        );
    }
}

#[test]
fn offscreen_panel_projects_onto_visible_water_with_ordinary_winding_and_above_plane_clip() {
    let eye = eye_pose();
    let projection = fixture_projection();
    let (mirror, clipped) = bevy_water::horizontal_mirror(eye, &projection, 0.).unwrap();
    let mirror_ndc = project(mirror, &clipped, DONOR);
    let water = mirror.translation.lerp(DONOR, 0.25);
    let water_ndc = project(eye, &projection, water);
    assert!(mirror.to_matrix().determinant() > 0.999);
    for x in [-0.9, 0.9] {
        for y in [-0.7, 0.7] {
            let corner = DONOR + Vec3::new(x, y, 0.);
            assert!(project(eye, &projection, corner).y > 1.);
            let ndc = project(mirror, &clipped, corner);
            assert!(ndc.truncate().abs().max_element() < 1. && (0.0..1.0).contains(&ndc.z));
        }
    }
    assert!(water_ndc.x > 0. && water_ndc.truncate().abs().max_element() < 1.);
    assert!(mirror_ndc.x < 0.);
    assert!(
        project(mirror, &clipped, water)
            .truncate()
            .distance(mirror_ndc.truncate())
            < 1e-5
    );
    assert!(project(mirror, &clipped, mirror.translation.lerp(DONOR, 0.1)).z > 1.);
    println!(
        "water pixel {:?}, mirror NDC {mirror_ndc:?}, eye marker NDC {:?}",
        marker_pixel(eye),
        project(eye, &projection, DONOR)
    );
}
