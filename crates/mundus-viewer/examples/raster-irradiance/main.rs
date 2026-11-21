//! Raster integration fixture: hardware rays write the 3D texture sampled by stock forward PBR.

#[cfg(feature = "dlaa")]
#[path = "../../src/dlaa.rs"]
mod dlaa;
mod field;

use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{Exposure, Hdr, RenderTarget, visibility::RenderLayers},
    light::{GlobalAmbientLight, IrradianceVolume},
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
use field::Field;
use image::GenericImageView;
use std::{
    error::Error,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

const WIDTH: u32 = 480;
const HEIGHT: u32 = 360;
const USAGE: &str = "usage: raster-irradiance NEW_OUTPUT_DIR [--dlaa]";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
enum Stage {
    #[default]
    Lit,
    OtherOwner,
    Stale,
    Replaced,
    DirectOff,
}

#[derive(Resource)]
struct Proof {
    #[cfg(feature = "dlaa")]
    dlaa: bool,
    directory: PathBuf,
    start: Instant,
    stage: Stage,
    frames: u32,
    requested: bool,
    pixels: [Option<[f64; 3]>; 2],
}

#[derive(Resource)]
struct Fixture {
    volume: Entity,
    targets: [Handle<Image>; 2],
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let directory: PathBuf = args.next().ok_or(USAGE)?.into();
    let enable_dlaa = match args.next() {
        None => false,
        Some(flag) if flag == "--dlaa" && args.next().is_none() => true,
        _ => return Err(USAGE.into()),
    };
    if enable_dlaa && !cfg!(feature = "dlaa") {
        return Err("--dlaa requires --features dlaa".into());
    }
    fs::create_dir(&directory)?;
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
    let mut app = App::new();
    #[cfg(feature = "dlaa")]
    let plugins = if enable_dlaa {
        app.insert_resource(dlaa::project_id());
        plugins
    } else {
        plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>()
    };
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
    ))
    .add_plugins(bevy::render::diagnostic::RenderDiagnosticsPlugin)
    .insert_resource(Proof {
        #[cfg(feature = "dlaa")]
        dlaa: enable_dlaa,
        directory,
        start: Instant::now(),
        stage: Stage::Lit,
        frames: 0,
        requested: false,
        pixels: [None; 2],
    })
    .insert_resource(ClearColor(Color::BLACK))
    .insert_resource(GlobalAmbientLight::NONE)
    .add_systems(Startup, setup)
    .add_systems(Update, capture);
    field::install(&mut app);
    #[cfg(feature = "dlaa")]
    if enable_dlaa {
        dlaa::observe_resolution::<bevy::anti_alias::dlss::DlssSuperResolutionFeature>(&mut app);
    }
    Ok(app.run())
}

fn probe(field: &Field) -> IrradianceVolume {
    IrradianceVolume {
        voxels: field.atlas.clone(),
        intensity: 1.,
        ..default()
    }
}

fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut images: ResMut<Assets<Image>>,
    device: Res<bevy::render::renderer::RenderDevice>,
    #[cfg(feature = "dlaa")] proof: Res<Proof>,
    #[cfg(feature = "dlaa")] ngx: Option<Res<bevy::anti_alias::dlss::DlssSuperResolutionSupported>>,
    mut exit: MessageWriter<AppExit>,
) {
    if !device
        .features()
        .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
    {
        error!("The raster integration fixture requires Vulkan hardware ray queries");
        exit.write(AppExit::error());
        return;
    }
    #[cfg(feature = "dlaa")]
    if proof.dlaa && ngx.is_none() {
        error!("This test requested native DLAA but NGX Super Resolution is unavailable");
        exit.write(AppExit::error());
        return;
    }
    let atlas = Field::new(&mut images);
    let volume = commands
        .spawn((
            Transform::from_scale(Vec3::new(3., 3., 0.4)),
            RenderLayers::layer(0),
        ))
        .id();
    let mesh = meshes.add(Cuboid::new(2., 2., 0.05));
    let material = materials.add(StandardMaterial {
        base_color: Color::linear_rgb(0.65, 0.65, 0.65),
        perceptual_roughness: 1.,
        reflectance: 0.,
        ..default()
    });
    let targets = std::array::from_fn(|layer| {
        let target = images.add(Image::new_target_texture(
            WIDTH,
            HEIGHT,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
        ));
        let camera = commands
            .spawn((
                Camera3d::default(),
                Camera {
                    order: layer as isize,
                    ..default()
                },
                RenderTarget::Image(target.clone().into()),
                Transform::from_xyz(0., 0., 3.),
                Msaa::Off,
                Tonemapping::None,
                DebandDither::Disabled,
                Exposure { ev100: 0. },
                RenderLayers::layer(layer),
                Hdr,
            ))
            .id();
        #[cfg(feature = "dlaa")]
        if proof.dlaa && layer == 0 {
            commands.entity(camera).insert(dlaa::native::<
                bevy::anti_alias::dlss::DlssSuperResolutionFeature,
            >());
        }
        #[cfg(not(feature = "dlaa"))]
        let _ = camera;
        commands.spawn((
            Mesh3d(mesh.clone()),
            MeshMaterial3d(material.clone()),
            Transform::from_xyz(0., 0., -0.025),
            RenderLayers::layer(layer),
        ));
        target
    });
    commands.spawn((
        DirectionalLight {
            color: Color::linear_rgb(0., 0., 1.),
            illuminance: 1.0,
            ..default()
        },
        Transform::IDENTITY,
        RenderLayers::from_layers(&[0, 1]),
    ));
    commands.insert_resource(atlas);
    commands.insert_resource(Fixture { volume, targets });
}

fn capture(
    mut commands: Commands,
    fixture: Option<Res<Fixture>>,
    field: Option<ResMut<Field>>,
    mut proof: ResMut<Proof>,
    mut sun: Query<&mut DirectionalLight>,
    diagnostics: Res<bevy::diagnostic::DiagnosticsStore>,
    mut exit: MessageWriter<AppExit>,
) {
    if proof.start.elapsed() > Duration::from_secs(60) {
        error!("raster irradiance capture timed out in {:?}", proof.stage);
        exit.write(AppExit::error());
        return;
    }
    let (Some(fixture), Some(mut field)) = (fixture, field) else {
        return;
    };
    if !field.ready() {
        return;
    }
    if proof.frames == 0 && matches!(proof.stage, Stage::Lit | Stage::Replaced) {
        commands.entity(fixture.volume).insert(probe(&field));
    }
    if let [Some(layer0), Some(layer1)] = proof.pixels {
        println!(
            "{:?} layer0={layer0:?} layer1={layer1:?} (mean sRGB8)",
            proof.stage
        );
        let (owner, other) = if proof.stage == Stage::Lit {
            (layer0, layer1)
        } else {
            (layer1, layer0)
        };
        let red = match proof.stage {
            Stage::Lit | Stage::OtherOwner => owner[0] > other[0] + 20.,
            _ => owner[0] < 3.,
        };
        let direct = match proof.stage {
            Stage::DirectOff => owner[2] < 3. && other[2] < 3.,
            _ => owner[2] > 12. && other[2] > 12. && (owner[2] - other[2]).abs() < 3.,
        };
        if !red || !direct || other[0] >= 3. {
            error!("forward raster readback failed in {:?}", proof.stage);
            exit.write(AppExit::error());
            return;
        }
        proof.stage = match proof.stage {
            Stage::Lit => {
                // Symmetric positive control: the same cached atlas must also
                // light a non-default layer without leaking back to layer zero.
                commands
                    .entity(fixture.volume)
                    .insert(RenderLayers::layer(1));
                Stage::OtherOwner
            }
            Stage::OtherOwner => {
                // The GPU atlas stays lit. Withdraw the stale owner from PBR
                // immediately, before the replacement has been traced.
                commands.entity(fixture.volume).remove::<IrradianceVolume>();
                Stage::Stale
            }
            Stage::Stale => {
                field.generation += 1;
                field.emitter_present = false;
                Stage::Replaced
            }
            Stage::Replaced => {
                for mut light in &mut sun {
                    light.illuminance = 0.;
                }
                Stage::DirectOff
            }
            Stage::DirectOff => {
                exit.write(AppExit::Success);
                return;
            }
        };
        proof.pixels = [None; 2];
        proof.requested = false;
        proof.frames = 0;
        return;
    }
    if proof.requested {
        return;
    }
    let atlas_timer = if field.emitter_present {
        "render/probe_atlas_lit/elapsed_gpu"
    } else {
        "render/probe_atlas_empty/elapsed_gpu"
    };
    let gpu_ms = |path| {
        diagnostics
            .get(&bevy::diagnostic::DiagnosticPath::const_new(path))?
            .value()
    };
    let (Some(atlas_ms), Some(build_ms), Some(opaque_ms)) = (
        gpu_ms(atlas_timer),
        gpu_ms("render/probe_scene_build/elapsed_gpu"),
        gpu_ms("render/main_opaque_pass_3d/elapsed_gpu"),
    ) else {
        return;
    };
    if proof.frames == 0 {
        info!(
            "latest GPU witnesses {:?}: scene build {build_ms} ms, trace {atlas_ms} ms, opaque {opaque_ms} ms",
            proof.stage
        );
    }
    #[cfg(feature = "dlaa")]
    if proof.dlaa {
        let Some(ms) = dlaa::gpu_pass_ms(&diagnostics, "/dlss_super_resolution/elapsed_gpu") else {
            return;
        };
        if proof.frames == 0 {
            info!("native DLAA pass recorded in {:?}: {ms} ms", proof.stage);
        }
    }
    proof.frames += 1;
    if proof.frames < 16 {
        return;
    }
    proof.requested = true;
    for (layer, target) in fixture.targets.iter().enumerate() {
        commands.spawn(Screenshot::image(target.clone())).observe(
            move |mut event: On<ScreenshotCaptured>,
                  mut proof: ResMut<Proof>,
                  mut exit: MessageWriter<AppExit>| {
                let result = (|| -> Result<[f64; 3], Box<dyn Error>> {
                    let img = std::mem::take(&mut event.image)
                        .try_into_dynamic()?
                        .to_rgb8();
                    if img.dimensions() != (WIDTH, HEIGHT) {
                        return Err("wrong raster size".into());
                    }
                    img.save(
                        proof
                            .directory
                            .join(format!("{:?}-layer{layer}.png", proof.stage)),
                    )?;
                    let mut means = [0.; 3];
                    for (_, _, pixel) in img.view(WIDTH / 2 - 16, HEIGHT / 2 - 16, 32, 32).pixels()
                    {
                        for (sum, value) in means.iter_mut().zip(pixel.0) {
                            *sum += f64::from(value) / 1024.;
                        }
                    }
                    Ok(means)
                })();
                match result {
                    Ok(means) => proof.pixels[layer] = Some(means),
                    Err(error) => {
                        error!("raster screenshot failed: {error}");
                        exit.write(AppExit::error());
                    }
                }
            },
        );
    }
}
