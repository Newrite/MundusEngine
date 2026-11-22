//! Render a private crop of stock prepared shadow draws in an independent headless fixture.

use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    core_pipeline::Core3d,
    pbr::{PbrPlugin, prepare_lights},
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin,
        extract_resource::ExtractResourcePlugin,
        settings::{Backends, WgpuSettings},
        view::prepare_view_uniforms,
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use std::{
    error::Error,
    fs::OpenOptions,
    path::PathBuf,
    time::{Duration, Instant},
};

#[path = "../src/rtgi/raster_binding.rs"]
mod raster_binding;
#[path = "tile_stage/readback.rs"]
mod readback;
#[path = "tile_stage/render.rs"]
mod render;
#[path = "tile_stage/scene.rs"]
mod scene;
#[cfg_attr(not(test), allow(dead_code))]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
#[path = "../src/render/shadow_lod/tile_crop.rs"]
mod tile_crop;
#[cfg_attr(not(test), allow(dead_code))]
#[path = "../src/render/shadow_lod/tile_pages.rs"]
mod tile_pages;

const STOCK_SIDE: u32 = 256;
const TILE_SIDE: u32 = 128;
const TILE_BYTES: u64 = (TILE_SIDE as u64) * (TILE_SIDE as u64) * 4;

#[derive(Resource, Clone)]
struct Settings {
    output: PathBuf,
    upper_bound: Duration,
    revoke: bool,
    started: Instant,
}

fn main() -> Result<AppExit, Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = args.next().ok_or("expected a new JSON report path")?.into();
    let upper_bound = args
        .next()
        .ok_or("expected the estimated GPU upper bound in microseconds")?;
    let micros: u64 = upper_bound.to_str().ok_or("invalid GPU bound")?.parse()?;
    if !(1..=6000).contains(&micros) {
        return Err("fixture GPU bound must be within 1–6000 microseconds".into());
    }
    let revoke = match args.next() {
        None => false,
        Some(value) if value == "--revoke-before-ack" && args.next().is_none() => true,
        _ => return Err("expected only --revoke-before-ack".into()),
    };
    let settings = Settings {
        output,
        upper_bound: Duration::from_micros(micros),
        revoke,
        started: Instant::now(),
    };
    let completion = render::ReportSlot::default();
    let plugins = DefaultPlugins
        .set(PbrPlugin {
            use_gpu_instance_buffer_builder: false,
            ..default()
        })
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: WgpuSettings {
                backends: Some(Backends::VULKAN),
                features: wgpu::Features::TIMESTAMP_QUERY,
                ..default()
            }
            .into(),
            synchronous_pipeline_compilation: true,
            ..default()
        })
        .disable::<WinitPlugin>();
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    let mut app = App::new();
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
    ))
    .add_plugins(ExtractResourcePlugin::<scene::Sources>::default())
    .insert_resource(settings.clone())
    .insert_resource(completion.clone())
    .insert_resource(bevy::light::DirectionalLightShadowMap {
        size: STOCK_SIDE as usize,
    })
    .add_systems(Startup, scene::setup)
    .add_systems(Update, finish);
    app.sub_app_mut(RenderApp)
        .insert_resource(settings)
        .insert_resource(completion)
        .init_resource::<render::Staging>()
        .add_systems(
            Render,
            render::prepare_crop
                .after(prepare_lights)
                .before(prepare_view_uniforms),
        )
        .add_systems(
            Core3d,
            render::probe
                .after(bevy::pbr::per_view_shadow_pass::<{ bevy::pbr::LATE_SHADOW_PASS }>)
                .before(bevy::core_pipeline::Core3dSystems::MainPass),
        );
    Ok(app.run())
}

fn finish(
    settings: Res<Settings>,
    report: Res<render::ReportSlot>,
    mut exit: MessageWriter<AppExit>,
) {
    if let Some(result) = report.take() {
        let write = || -> Result<bool, Box<dyn Error>> {
            let result = result?;
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&settings.output)?;
            serde_json::to_writer_pretty(file, &result)?;
            Ok(result.accepted)
        };
        match write() {
            Ok(true) => {
                exit.write(AppExit::Success);
            }
            Ok(false) => {
                error!("tile staging fixture did not pass its readback controls");
                exit.write(AppExit::error());
            }
            Err(error) => {
                error!("tile staging fixture failed: {error}");
                exit.write(AppExit::error());
            }
        }
    } else if settings.started.elapsed() >= Duration::from_secs(45) {
        error!("tile staging fixture timed out waiting for the prepared shadow draws or readback");
        exit.write(AppExit::error());
    }
}
