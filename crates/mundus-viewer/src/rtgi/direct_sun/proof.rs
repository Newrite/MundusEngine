//! Native packed-room proof using the actual main-eye depth and linear HDR target.
use super::{DirectSunSegments, FrameOwner, Settings};
use crate::{SceneIndex, stream::PlacementIdentity};
use bevy::ecs::entity::ContainsEntity;
use bevy::{
    app::AppExit,
    core_pipeline::schedule::{Core3d, Core3dSystems},
    light::NotShadowCaster,
    prelude::*,
    render::{
        RenderApp,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        renderer::{RenderContext, RenderDevice, ViewQuery},
        view::{ExtractedView, ViewTarget},
    },
};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Resource, ExtractResource)]
#[extract_app(RenderApp)]
enum Phase {
    #[default]
    Shadowed,
    SourceChanged,
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    phase: Phase,
    rect: [u32; 4],
    depth: [u32; 2],
    hdr: [f32; 2],
    generation: Option<u64>,
}

#[derive(Clone, Default, Resource)]
struct Evidence {
    sample: Arc<Mutex<Option<Sample>>>,
    busy: Arc<AtomicBool>,
}

#[derive(Resource)]
struct Route {
    dir: PathBuf,
    started: Instant,
    before: Option<Sample>,
}

pub(crate) fn install(app: &mut App, dir: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    if app.world().resource::<SceneIndex>().0.id != "rt-sun-segments"
        || !app
            .sub_app(RenderApp)
            .world()
            .contains_resource::<Settings>()
    {
        return Err(
            "--ray-sun-route requires the packed rt-sun-segments fixture and direct_sun settings"
                .into(),
        );
    }
    std::fs::create_dir(&dir)?;
    let evidence = Evidence::default();
    app.insert_resource(evidence.clone())
        .init_resource::<Phase>()
        .add_plugins(ExtractResourcePlugin::<Phase>::default())
        .insert_resource(Route {
            dir,
            started: Instant::now(),
            before: None,
        })
        .add_systems(Update, check);
    app.sub_app_mut(RenderApp)
        .insert_resource(evidence)
        .add_systems(
            Core3d,
            read.after(Core3dSystems::MainPass)
                .before(Core3dSystems::EarlyPostProcess),
        );
    Ok(())
}

const CENTER: [u32; 2] = [160, 90];
const CLEAR: [u32; 2] = [200, 90];

fn read(
    mut ctx: RenderContext,
    view: ViewQuery<(&DirectSunSegments, &ExtractedView, &ViewTarget)>,
    owner: Res<FrameOwner>,
    config: Res<Settings>,
    device: Res<RenderDevice>,
    evidence: Res<Evidence>,
    phase: Res<Phase>,
) {
    let (result, view, target) = view.into_inner();
    let tex = target.main_texture();
    if owner.1 != Some(view.retained_view_entity.main_entity.id())
        || tex.format() != wgpu::TextureFormat::Rgba16Float
        || !tex.usage().contains(wgpu::TextureUsages::COPY_SRC)
        || tex.width() != 320
        || tex.height() != 180
        || view.viewport != UVec4::new(0, 0, 320, 180)
        || config.region_pixels != [96, 16]
        || evidence.sample.lock().unwrap().is_some()
        || evidence.busy.swap(true, Ordering::AcqRel)
    {
        return;
    }
    let buffer = device.wgpu_device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("RT sun pixel and HDR proof"),
        size: 520,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let encoder = ctx.command_encoder();
    encoder.copy_buffer_to_buffer(&result.0, 0, &buffer, 0, 16);
    for (i, [x, y]) in [CENTER, CLEAR].into_iter().enumerate() {
        let offset = 32 + 4 * u64::from((y - 82) * 96 + x - 112);
        encoder.copy_buffer_to_buffer(&result.0, offset, &buffer, 16 + 4 * i as u64, 4);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 256 * (i as u64 + 1),
                    bytes_per_row: None,
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
    }
    let evidence = evidence.clone();
    let stage = *phase;
    let generation = owner.0.as_ref().map(|f| f.generation);
    let mapped = buffer.clone();
    encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Read, .., move |status| {
        if status.is_ok()
            && let Ok(range) = mapped.slice(..).get_mapped_range()
        {
            let word = |i: usize| u32::from_le_bytes(range[i..i + 4].try_into().unwrap());
            let channel =
                |i: usize| half_value(u16::from_le_bytes(range[i..i + 2].try_into().unwrap()));
            *evidence.sample.lock().unwrap() = Some(Sample {
                phase: stage,
                rect: [word(0), word(4), word(8), word(12)],
                depth: [word(16), word(20)],
                hdr: [channel(256), channel(512)],
                generation,
            });
            drop(range);
            mapped.unmap();
        }
        evidence.busy.store(false, Ordering::Release);
    });
}
fn half_value(bits: u16) -> f32 {
    let exp = (bits >> 10) & 31;
    if bits & 0x8000 != 0 || exp == 31 {
        return f32::NAN;
    }
    let frac = f32::from(bits & 1023) / 1024.;
    if exp == 0 {
        frac * 2f32.powi(-14)
    } else {
        (1. + frac) * 2f32.powi(i32::from(exp) - 15)
    }
}

fn check(
    mut commands: Commands,
    mut route: ResMut<Route>,
    mut phase: ResMut<Phase>,
    evidence: Res<Evidence>,
    draws: Query<(Entity, &PlacementIdentity)>,
    mut exit: MessageWriter<AppExit>,
) {
    if route.started.elapsed() > Duration::from_secs(90) {
        error!("RT sun route timed out at {:?}", *phase);
        exit.write(AppExit::error());
        return;
    }
    let Some(s) = evidence
        .sample
        .lock()
        .unwrap()
        .take()
        .filter(|s| s.phase == *phase)
    else {
        return;
    };
    if !s.hdr.into_iter().all(|v| v.is_finite() && v >= 0.) {
        error!("Bad RT HDR pixels {s:?}");
        exit.write(AppExit::error());
        return;
    }
    match *phase {
        Phase::Shadowed => {
            if s.rect != [112, 82, 96, 16] {
                return;
            }
            let [shadow, clear] = s.depth;
            if s.generation.is_none()
                || shadow >> 31 != 1
                || (shadow & 0x7fffffff) == 0
                || clear == 0
                || clear >> 31 != 0
            {
                error!("Expected a hardware blocker and clear control: {s:?}");
                exit.write(AppExit::error());
                return;
            }
            if s.hdr[1] <= 0. || s.hdr[0] >= s.hdr[1] * 0.8 {
                error!("RT blocker did not reach linear HDR: {s:?}");
                exit.write(AppExit::error());
                return;
            }
            let mut blockers = draws
                .iter()
                .filter(|(_, id)| id.space.as_ref() == "wall" && id.record.id == "sun-blocker");
            let Some((blocker, _)) = blockers.next() else {
                return;
            };
            if blockers.next().is_some() {
                error!("Ambiguous source blocker");
                exit.write(AppExit::error());
                return;
            }
            info!("RT sun live source {s:?}");
            commands.entity(blocker).insert(NotShadowCaster);
            route.before = Some(s);
            *phase = Phase::SourceChanged;
        }
        Phase::SourceChanged => {
            let before = route.before.unwrap();
            if s.rect != [0; 4]
                || s.hdr[0] <= before.hdr[0] + 0.15 * before.hdr[1]
                || (s.hdr[1] - before.hdr[1]).abs() > 0.1 * before.hdr[1]
            {
                error!(
                    "Stale RT sun or incorrect stock fallback after caster mutation: {before:?} -> {s:?}"
                );
                exit.write(AppExit::error());
                return;
            }
            let receipt = serde_json::json!({"certified_generation":before.generation,"rect":before.rect,"depth_and_visibility":before.depth,
            "shadowed_and_clear_hdr":before.hdr,"after_caster_change_rect":s.rect,"fallback_hdr":s.hdr});
            match std::fs::write(
                route.dir.join("receiver.json"),
                serde_json::to_vec_pretty(&receipt).unwrap(),
            ) {
                Ok(()) => {
                    info!("RT sun source withdrawal and stock fallback {s:?}");
                    exit.write(AppExit::Success);
                }
                Err(error) => {
                    error!("RT sun proof write failed: {error}");
                    exit.write(AppExit::error());
                }
            }
        }
    }
}
