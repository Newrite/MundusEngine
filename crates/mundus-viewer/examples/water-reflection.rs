//! Headless one-plane water SSR fixture. Write image pairs to a new directory.
use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{Exposure, Hdr, RenderTarget, Viewport, visibility::RenderLayers},
    core_pipeline::prepass::DepthPrepass,
    light::{EnvironmentMapLight, GlobalAmbientLight},
    pbr::{OpaqueSnapshot, OpaqueSnapshotPlugin},
    prelude::*,
    render::{
        RenderPlugin,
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
    time::{Duration, Instant},
};

#[derive(Resource)]
struct Proof {
    dir: PathBuf,
    start: Instant,
    stage: usize,
    frames: u32,
    pending: bool,
    means: [Option<[f32; 3]>; 2],
    baseline: [f32; 3],
    reflected: [f32; 3],
}

#[derive(Resource)]
struct Scene {
    cameras: [Entity; 2],
    targets: [Handle<Image>; 2],
    wall: Entity,
    occluder: Entity,
    water: Handle<StandardWaterMaterial>,
}

const STAGES: [&str; 8] = [
    "ibl",
    "hit",
    "occluded",
    "cut",
    "offscreen",
    "viewport-oblique",
    "resize",
    "rough",
];
const SIZE: (u32, u32) = (512, 384);

fn main() -> AppExit {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("usage: water-reflection NEW_OUTPUT_DIRECTORY"),
    );
    std::fs::create_dir(&dir).expect("create new output directory");
    App::new()
        .add_plugins((
            DefaultPlugins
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
                .disable::<WinitPlugin>(),
            ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
            WaterMaterialPlugin,
            OpaqueSnapshotPlugin,
        ))
        .insert_resource(Proof {
            dir,
            start: Instant::now(),
            stage: 0,
            frames: 0,
            pending: false,
            means: [None; 2],
            baseline: [0.; 3],
            reflected: [0.; 3],
        })
        .insert_resource(ClearColor(Color::BLACK))
        .insert_resource(GlobalAmbientLight::NONE)
        .add_systems(Startup, setup)
        .add_systems(Update, capture)
        .run()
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
        let mut entity = commands.spawn((
            camera,
            Camera {
                order: i as isize,
                ..default()
            },
            Transform::from_xyz(0., 2., 6.).looking_at(Vec3::ZERO, Vec3::Y),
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
        if i == 0 {
            entity.insert(OpaqueSnapshot { space_revision: 1 });
        }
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
        MeshMaterial3d(black),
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
            MeshMaterial3d(red),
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
            MeshMaterial3d(green),
            Transform::from_xyz(0., 2., -4.4),
            Visibility::Hidden,
            RenderLayers::layer(0),
        ))
        .id();
    commands.insert_resource(Scene {
        cameras,
        targets,
        wall,
        occluder,
        water,
    });
}

fn capture(
    mut commands: Commands,
    scene: Res<Scene>,
    mut proof: ResMut<Proof>,
    mut waters: ResMut<Assets<StandardWaterMaterial>>,
    mut images: ResMut<Assets<Image>>,
    mut cameras: Query<&mut Camera>,
    mut exit: MessageWriter<AppExit>,
) {
    if proof.start.elapsed() > Duration::from_secs(120) {
        error!("water capture timed out during {}", STAGES[proof.stage]);
        exit.write(AppExit::error());
        return;
    }
    if let [Some(main), Some(other)] = proof.means {
        println!(
            "{} main {main:?} other {other:?} (water ROI mean sRGB8)",
            STAGES[proof.stage]
        );
        let close =
            |a: [f32; 3], b: [f32; 3]| a.into_iter().zip(b).all(|(x, y)| (x - y).abs() < 3.);
        let passed = match proof.stage {
            0 => {
                proof.baseline = main;
                main[2] > 12. && close(main, other)
            }
            1 => {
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
            _ => unreachable!(),
        };
        if !passed {
            error!("failed {} control", STAGES[proof.stage]);
            exit.write(AppExit::error());
            return;
        }
        proof.stage += 1;
        match proof.stage {
            1 => {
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
            _ => {
                exit.write(AppExit::Success);
                return;
            }
        }
        proof.means = [None; 2];
        proof.frames = 0;
        proof.pending = false;
        // Request the cut image in the same command batch as its owner change.
        if proof.stage != 3 {
            return;
        }
    }
    proof.frames += 1;
    if proof.pending || (proof.stage != 3 && proof.frames < 12) {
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
                let resized = eye == 0 && proof.stage >= 6;
                assert_eq!(img.dimensions(), if resized { (640, 480) } else { SIZE });
                img.save(proof.dir.join(format!("{}-{eye}.png", STAGES[proof.stage])))
                    .expect("save capture");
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
