//! Windowless native reference for an emissive indirect bounce reconstructed at native resolution.

#[path = "../src/dlaa.rs"]
mod dlaa;
#[path = "../src/spawn_capture/gpu_timing.rs"]
mod gpu_timing;

use bevy::{
    anti_alias::dlss::{DlssRayReconstructionFeature, DlssRayReconstructionSupported},
    app::{AppExit, ScheduleRunnerPlugin},
    camera::{CameraMainTextureUsages, Exposure, RenderTarget},
    diagnostic::DiagnosticsStore,
    pbr::PbrPlugin,
    prelude::*,
    render::{
        diagnostic::RenderDiagnosticsPlugin,
        render_resource::{TextureFormat, TextureUsages},
        renderer::RenderDevice,
        view::screenshot::{Screenshot, ScreenshotCaptured},
    },
    solari::prelude::*,
    window::ExitCondition,
    winit::WinitPlugin,
};
use image::GenericImageView;
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const WIDTH: u32 = 480;
const HEIGHT: u32 = 360;
const CASES: [&str; 3] = ["bounce", "dim", "no-reflector"];

#[derive(Resource)]
struct Capture {
    output: PathBuf,
    case: String,
    start: Instant,
    frames: u32,
    target: Option<Handle<Image>>,
    pending: bool,
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let Some(directory) = args.first() else {
        return Err("usage: rtgi-reference OUTPUT_DIR".into());
    };
    let directory = Path::new(directory);
    match args.as_slice() {
        [_] => {
            // Separate NGX contexts and world caches keep illumination history out of the controls.
            fs::create_dir(directory)?;
            for case in CASES {
                let status = Command::new(std::env::current_exe()?)
                    .arg(directory)
                    .arg(case)
                    .status()?;
                if !status.success() {
                    return Err(format!("reference case {case} exited with {status}").into());
                }
            }
            let mut means = Vec::new();
            for case in CASES {
                let image = image::open(directory.join(format!("{case}.png")))?.to_rgb8();
                if image.dimensions() != (WIDTH, HEIGHT) {
                    return Err(format!("{case}: unexpected output dimensions").into());
                }
                // Only the front face of the receiver covers this fixed central region.
                let mut channels = [0.0_f64; 3];
                for (_, _, pixel) in image.view(WIDTH / 2 - 32, HEIGHT / 2 - 32, 64, 64).pixels() {
                    for (sum, sample) in channels.iter_mut().zip(pixel.0) {
                        *sum += f64::from(sample) / (64.0 * 64.0);
                    }
                }
                println!("{case}: mean sRGB8 {channels:?}");
                means.push(channels);
            }
            let red = means[0][0];
            if red < means[1][0] + 8. || red < means[2][0] + 8. || red < means[0][2] + 8. {
                return Err(
                    "receiver failed the offscreen colored indirect-bounce controls".into(),
                );
            }
            Ok(AppExit::Success)
        }
        [_, case] if case.to_str().is_some_and(|s| CASES.contains(&s)) => {
            Ok(run_case(directory, case.to_string_lossy().into_owned()))
        }
        _ => Err("usage: rtgi-reference OUTPUT_DIR".into()),
    }
}

fn run_case(directory: &Path, case: String) -> AppExit {
    let mut app = App::new();
    app.insert_resource(dlaa::project_id())
        .insert_resource(Capture {
            output: directory.join(format!("{case}.png")),
            case,
            start: Instant::now(),
            frames: 0,
            target: None,
            pending: false,
        })
        .insert_resource(ClearColor(Color::BLACK))
        .add_plugins(
            DefaultPlugins
                .set(WindowPlugin {
                    primary_window: None,
                    exit_condition: ExitCondition::DontExit,
                    ..default()
                })
                .set(PbrPlugin {
                    add_default_deferred_lighting_plugin: false,
                    ..default()
                })
                .disable::<WinitPlugin>(),
        )
        .add_plugins((
            SolariPlugins,
            RenderDiagnosticsPlugin,
            ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
        ))
        .add_systems(Startup, setup)
        .add_systems(Update, capture);
    dlaa::observe_resolution::<DlssRayReconstructionFeature>(&mut app);
    app.run()
}

fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut images: ResMut<Assets<Image>>,
    mut capture: ResMut<Capture>,
    supported: Option<Res<DlssRayReconstructionSupported>>,
    device: Res<RenderDevice>,
    mut exit: MessageWriter<AppExit>,
) {
    if supported.is_none()
        || !device
            .features()
            .contains(SolariPlugins::required_wgpu_features())
    {
        error!(
            "Native reference requires working NVIDIA NGX Ray Reconstruction and Solari ray tracing"
        );
        exit.write(AppExit::error());
        return;
    }
    let target = images.add(Image::new_target_texture(
        WIDTH,
        HEIGHT,
        TextureFormat::Rgba8UnormSrgb,
        None,
    ));
    capture.target = Some(target.clone());
    commands.spawn((
        Camera3d::default(),
        RenderTarget::Image(target.into()),
        Transform::from_xyz(0., 0., 3.),
        Exposure { ev100: 0. },
        Msaa::Off,
        CameraMainTextureUsages::default().with(TextureUsages::STORAGE_BINDING),
        SolariLighting::default(),
        dlaa::native::<DlssRayReconstructionFeature>(),
    ));
    let mesh = meshes.add(
        Cuboid::default()
            .mesh()
            .build()
            .with_generated_tangents()
            .expect("cube UVs have tangents"),
    );
    let diffuse = materials.add(StandardMaterial {
        base_color: Color::linear_rgb(0.8, 0.8, 0.8),
        perceptual_roughness: 1.0,
        reflectance: 0.0,
        ..default()
    });
    commands.spawn((
        Mesh3d(mesh.clone()),
        RaytracingMesh3d(mesh.clone()),
        MeshMaterial3d(diffuse.clone()),
        Transform::from_xyz(0., 0., -0.05).with_scale(Vec3::new(2.4, 2.1, 0.1)),
    ));
    // The emitter and reflector exist only in the ray scene. The entire emitter
    // is behind the receiver's +Z face. Direct irradiance on that face is zero.
    if capture.case != "no-reflector" {
        commands.spawn((
            RaytracingMesh3d(mesh.clone()),
            MeshMaterial3d(diffuse),
            Transform::from_xyz(3.6, 0., 0.5).with_scale(Vec3::new(0.15, 5., 5.)),
        ));
    }
    // A tiny nonzero control retains the same light entry and shader path.
    let power = if capture.case == "dim" { 0.0001 } else { 200. };
    commands.spawn((
        RaytracingMesh3d(mesh),
        MeshMaterial3d(materials.add(StandardMaterial {
            emissive: LinearRgba::rgb(power, power * 0.04, power * 0.005),
            ..default()
        })),
        Transform::from_xyz(3., 0., -1.).with_scale(Vec3::new(0.15, 2., 0.8)),
    ));
}

fn capture(
    mut commands: Commands,
    diagnostics: Res<DiagnosticsStore>,
    mut capture: ResMut<Capture>,
    mut exit: MessageWriter<AppExit>,
) {
    if capture.start.elapsed() > Duration::from_secs(120) {
        error!("Timed out waiting for native Solari, NGX reconstruction, or screenshot readback");
        exit.write(AppExit::error());
        return;
    }
    // A render request or allocated context alone does not prove either pass ran.
    let (Some(lighting_ms), Some(rr_ms)) = (
        gpu_timing::gpu_pass_ms(&diagnostics, "/solari_lighting/lighting/elapsed_gpu"),
        gpu_timing::gpu_pass_ms(&diagnostics, "/dlss_ray_reconstruction/elapsed_gpu"),
    ) else {
        return;
    };
    if capture.pending {
        return;
    }
    capture.frames += 1;
    if capture.frames < 96 {
        return;
    }
    let Some(target) = capture.target.clone() else {
        return;
    };
    info!(
        "reference {} Solari lighting={lighting_ms}ms NGX RR={rr_ms}ms",
        capture.case
    );
    capture.pending = true;
    commands.spawn(Screenshot::image(target)).observe(save);
}

fn save(
    mut event: On<ScreenshotCaptured>,
    capture: Res<Capture>,
    mut exit: MessageWriter<AppExit>,
) {
    let result = std::mem::take(&mut event.image)
        .try_into_dynamic()
        .map_err(|e| e.to_string())
        .and_then(|image| image.save(&capture.output).map_err(|e| e.to_string()));
    match result {
        Ok(()) => {
            exit.write(AppExit::Success);
        }
        Err(error) => {
            error!("reference screenshot failed: {error}");
            exit.write(AppExit::error());
        }
    }
}
