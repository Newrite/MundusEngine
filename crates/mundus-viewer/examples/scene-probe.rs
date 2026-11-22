//! Native headless control. Two private +X captures distinguish the nearest red
//! occluder from the green wall behind it. A glossy receiver uses the filtered
//! cube, with a blue sky frame between revisions as a negative control.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    asset::RenderAssetUsages,
    camera::{Exposure, Hdr, RenderTarget, visibility::RenderLayers},
    light::{EnvironmentMapLight, GeneratedEnvironmentMapLight, GlobalAmbientLight, LightProbe},
    pbr::{SceneCubeCapturePlugin, SceneCubeEye, SceneCubeFace, SceneCubeGeneration},
    prelude::*,
    render::{
        RenderPlugin,
        render_resource::*,
        settings::{Backends, WgpuSettings},
        view::{
            NoIndirectDrawing, Tonemapping,
            screenshot::{Screenshot, ScreenshotCaptured},
        },
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const SIDE: u32 = 32;
#[derive(Resource)]
struct Proof {
    out: PathBuf,
    started: Instant,
    phase: Phase,
    generation: u8,
    frames: u8,
    pending: bool,
    result: Option<[u8; 3]>,
}
enum Phase {
    Start,
    Faces(Entity, Handle<Image>, SceneCubeGeneration, u8),
    Filter(Entity, SceneCubeGeneration),
    Observe(Option<Entity>),
}
#[derive(Resource)]
struct Scene {
    eye: Entity,
    target: Handle<Image>,
    occluder: Entity,
}

fn main() -> AppExit {
    let out = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("scene-probe NEW_OUTPUT_DIRECTORY"),
    );
    std::fs::create_dir(&out).expect("create output directory");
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
    App::new()
        .add_plugins((
            plugins,
            ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
            SceneCubeCapturePlugin,
        ))
        .insert_resource(Proof {
            out,
            started: Instant::now(),
            phase: Phase::Observe(None),
            generation: 0,
            frames: 0,
            pending: false,
            result: None,
        })
        .insert_resource(ClearColor(Color::BLACK))
        .insert_resource(GlobalAmbientLight::NONE)
        .add_systems(Startup, setup)
        .add_systems(Update, drive)
        .run()
}

fn flat_cube(images: &mut Assets<Image>, color: [u8; 4]) -> Handle<Image> {
    let mut i = Image::new_fill(
        Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 6,
        },
        TextureDimension::D2,
        &color,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::all(),
    );
    i.texture_view_descriptor = Some(TextureViewDescriptor {
        dimension: Some(TextureViewDimension::Cube),
        ..default()
    });
    images.add(i)
}

fn setup(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    let target = images.add(Image::new_target_texture(
        128,
        128,
        TextureFormat::Rgba8UnormSrgb,
        None,
    ));
    let eye = commands
        .spawn((
            Camera3d::default(),
            Transform::from_xyz(5., 0., 0.).looking_at(Vec3::ZERO, Vec3::Y),
            Hdr,
            Msaa::Off,
            Tonemapping::None,
            Exposure {
                ev100: -1.2_f32.log2(),
            },
            NoIndirectDrawing,
            RenderTarget::Image(target.clone().into()),
            RenderLayers::layer(0),
            EnvironmentMapLight {
                diffuse_map: flat_cube(&mut images, [0, 0, 0, 255]),
                specular_map: flat_cube(&mut images, [0, 0, 255, 255]),
                intensity: 1.,
                ..default()
            },
        ))
        .id();
    commands.spawn((
        Mesh3d(meshes.add(Sphere::new(1.))),
        MeshMaterial3d(materials.add(StandardMaterial {
            metallic: 1.,
            perceptual_roughness: 0.18,
            base_color: Color::WHITE,
            ..default()
        })),
        RenderLayers::layer(0),
    ));
    let mut panel = |x: f32, width: f32, color: Color| {
        commands
            .spawn((
                Mesh3d(meshes.add(Cuboid::new(0.15, width, width))),
                Transform::from_xyz(x, 0., 0.),
                RenderLayers::layer(1),
                MeshMaterial3d(materials.add(StandardMaterial {
                    unlit: true,
                    base_color: color,
                    ..default()
                })),
            ))
            .id()
    };
    panel(4., 9., Color::linear_rgb(0., 1., 0.));
    let occluder = panel(2., 3.8, Color::linear_rgb(1., 0., 0.));
    commands.insert_resource(Scene {
        eye,
        target,
        occluder,
    });
}

fn drive(
    mut commands: Commands,
    mut proof: ResMut<Proof>,
    scene: Res<Scene>,
    mut images: ResMut<Assets<Image>>,
    maps: Query<&EnvironmentMapLight, With<GeneratedEnvironmentMapLight>>,
    mut exit: MessageWriter<AppExit>,
) {
    if proof.started.elapsed() > Duration::from_secs(120) {
        panic!(
            "scene probe control timeout in generation {}",
            proof.generation
        );
    }
    let g = proof.generation;
    match &mut proof.phase {
        Phase::Start => {
            let generation =
                SceneCubeGeneration::allocate(&mut images, SIDE, Vec3::ZERO, 0.1).unwrap();
            let target = images.add(Image::new_target_texture(
                SIDE,
                SIDE,
                TextureFormat::Rgba16Float,
                None,
            ));
            let face = SceneCubeFace {
                generation: generation.clone(),
                face: 0,
                needs_sky: false,
                target: target.id(),
            };
            let camera = commands
                .spawn((
                    Camera3d::default(),
                    Camera {
                        order: -1,
                        ..default()
                    },
                    Hdr,
                    Msaa::Off,
                    Tonemapping::None,
                    NoIndirectDrawing,
                    Exposure {
                        ev100: -1.2_f32.log2(),
                    },
                    Projection::Perspective(generation.projection()),
                    RenderTarget::Image(target.clone().into()),
                    RenderLayers::layer(1),
                    face.pose().unwrap(),
                    face,
                ))
                .id();
            proof.phase = Phase::Faces(camera, target, generation, 0);
        }
        Phase::Faces(camera, target, generation, index) => {
            if generation.faces_complete() & (1 << *index) == 0 {
                return;
            }
            if *index < 5 {
                *index += 1;
                let face = SceneCubeFace {
                    generation: generation.clone(),
                    face: *index,
                    needs_sky: false,
                    target: target.id(),
                };
                commands
                    .entity(*camera)
                    .insert((face.pose().unwrap(), face));
            } else {
                commands.entity(*camera).despawn();
                let filter = commands
                    .spawn((
                        generation.clone(),
                        GeneratedEnvironmentMapLight {
                            environment_map: generation.source().clone(),
                            intensity: 1.,
                            ..default()
                        },
                    ))
                    .id();
                proof.phase = Phase::Filter(filter, generation.clone());
            }
        }
        Phase::Filter(filter, generation) => {
            if !generation.published() {
                return;
            }
            assert_eq!(generation.faces_complete(), 63);
            let map = maps.get(*filter).expect("published environment outputs");
            let probe = commands
                .spawn((
                    LightProbe::default(),
                    map.clone(),
                    SceneCubeEye(scene.eye),
                    Transform::from_scale(Vec3::splat(20.)),
                    RenderLayers::layer(0),
                ))
                .id();
            commands.entity(*filter).despawn();
            proof.phase = Phase::Observe(Some(probe));
            proof.frames = 0;
        }
        Phase::Observe(probe) => {
            let probe = *probe;
            if let Some(rgb) = proof.result.take() {
                let expected = if probe.is_none() { 2 } else { g as usize };
                let other = rgb[(expected + 1) % 3].max(rgb[(expected + 2) % 3]);
                assert!(
                    rgb[expected] > 30 && rgb[expected].saturating_sub(other) > 20,
                    "generation {g}, local={}, RGB {rgb:?}",
                    probe.is_some()
                );
                println!("generation {g} local={} center={rgb:?}", probe.is_some());
                if let Some(p) = probe {
                    if g == 1 {
                        exit.write(AppExit::Success);
                        return;
                    }
                    commands.entity(p).despawn();
                    commands.entity(scene.occluder).insert(Visibility::Hidden);
                    proof.generation = 1;
                    proof.phase = Phase::Observe(None);
                } else {
                    proof.phase = Phase::Start;
                }
                proof.frames = 0;
                return;
            }
            if proof.pending {
                return;
            }
            proof.frames += 1;
            if proof.frames < 12 {
                return;
            }
            proof.pending = true;
            let name = if probe.is_some() { "local" } else { "sky" };
            commands
                .spawn(Screenshot::image(scene.target.clone()))
                .observe(
                    move |mut event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                        let image = std::mem::take(&mut event.image)
                            .try_into_dynamic()
                            .unwrap()
                            .to_rgb8();
                        image
                            .save(proof.out.join(format!("{g}-{name}.png")))
                            .unwrap();
                        let mut rgb = [0u32; 3];
                        for y in 61..67 {
                            for x in 61..67 {
                                for (sum, c) in rgb.iter_mut().zip(image.get_pixel(x, y).0) {
                                    *sum += u32::from(c);
                                }
                            }
                        }
                        proof.result = Some(rgb.map(|sum| (sum / 36) as u8));
                        proof.pending = false;
                    },
                );
        }
    }
}
