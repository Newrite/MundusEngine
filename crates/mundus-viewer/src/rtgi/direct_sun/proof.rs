//! Native packed-room proof using the actual main-eye depth and linear HDR target.
use super::{DirectSunSegments, FrameOwner, Settings, cost};
use crate::{SceneIndex, stream::PlacementIdentity};
use bevy::ecs::{entity::ContainsEntity, system::SystemParam};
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
use bevy::{
    light::IrradianceVolume,
    pbr::{MeshPipelineKey, MeshViewBindGroup, RenderViewLightProbes, ViewKeyCache},
    render::{render_asset::RenderAssets, texture::GpuImage},
};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) const ROUTE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Resource, ExtractResource)]
#[extract_app(RenderApp)]
pub(super) enum Phase {
    #[default]
    Shadowed,
    Held,
    SourceChanged,
    Drain,
}

/// State of the single GI volume in this packed fixture, sampled on the HDR encoder's view.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum Gi {
    Unconfirmed,
    Withdrawn,
    Active {
        job: u64,
        probe: u64,
        texture: u32,
        view: u32,
        bytes: u64,
        group: u32,
        slot: usize,
        intensity: f32,
    },
}
#[derive(SystemParam)]
struct GiInputs<'w> {
    publication: Res<'w, crate::rtgi::Published>,
    images: Res<'w, RenderAssets<GpuImage>>,
    keys: Res<'w, ViewKeyCache>,
}
impl GiInputs<'_> {
    fn sample(
        &self,
        eye: Entity,
        view: &ExtractedView,
        probes: Option<&RenderViewLightProbes<IrradianceVolume>>,
        group: Option<&MeshViewBindGroup>,
    ) -> Gi {
        let Some((job, entity, atlas)) = self.publication.diagnostic_volume(eye) else {
            return if self.publication.volume.is_none()
                && group.is_some()
                && probes.is_none_or(|p| {
                    p.main_entity_to_render_light_probe_index.is_empty()
                        && p.binding_index_to_textures.is_empty()
                }) {
                Gi::Withdrawn
            } else {
                Gi::Unconfirmed
            };
        };
        let (Some(volume), Some(probes), Some(group)) =
            (self.publication.volume.as_ref(), probes, group)
        else {
            return Gi::Unconfirmed;
        };
        let Some(active) = probes.active_coverage_probe(entity.into(), atlas) else {
            return Gi::Unconfirmed;
        };
        if probes.binding_index_to_textures.as_slice() != [atlas]
            || probes.main_entity_to_render_light_probe_index.len() != 1
            || !volume.physical.matches(self.images.get(atlas))
            || !self
                .keys
                .get(&view.retained_view_entity)
                .is_some_and(|key| key.contains(MeshPipelineKey::IRRADIANCE_VOLUME))
        {
            return Gi::Unconfirmed;
        }
        let physical = volume.physical.receipt(job);
        Gi::Active {
            job,
            probe: entity.to_bits(),
            texture: physical.texture,
            view: physical.view,
            bytes: physical.bytes,
            group: std::num::NonZeroU32::from(group.binding_array.id()).get(),
            slot: active.binding,
            intensity: active.intensity,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    phase: Phase,
    rect: [u32; 4],
    depth: [u32; 2],
    hdr: [f32; 2],
    generation: Option<u64>,
    serial: Option<u64>,
    settled: bool,
    has_output: bool,
    gi: Option<Gi>,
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
    hold: Option<Instant>,
    direct: bool,
}

pub(crate) fn install(
    app: &mut App,
    dir: PathBuf,
    measure: bool,
    headless: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let direct = app
        .sub_app(RenderApp)
        .world()
        .contains_resource::<Settings>();
    if app.world().resource::<SceneIndex>().0.id != "rt-sun-segments"
        || !app.world().contains_resource::<crate::rtgi::Runtime>()
        || (!measure && !direct)
    {
        return Err(
            "RT sun proof requires the packed rt-sun-segments fixture with GI and the selected arm"
                .into(),
        );
    }
    std::fs::create_dir(&dir)?;
    if measure {
        cost::install(app, &dir, headless)?;
    }
    let evidence = Evidence::default();
    app.insert_resource(evidence.clone())
        .init_resource::<Phase>()
        .add_plugins(ExtractResourcePlugin::<Phase>::default())
        .insert_resource(Route {
            dir,
            started: Instant::now(),
            before: None,
            hold: None,
            direct,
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
    view: ViewQuery<(
        Option<&DirectSunSegments>,
        &ExtractedView,
        &ViewTarget,
        Option<&RenderViewLightProbes<IrradianceVolume>>,
        Option<&MeshViewBindGroup>,
    )>,
    gi_inputs: GiInputs,
    owner: Option<Res<FrameOwner>>,
    config: Option<Res<Settings>>,
    mut frame: Option<ResMut<cost::Frame>>,
    mut last_read: Local<Option<(Phase, Instant)>>,
    device: Res<RenderDevice>,
    evidence: Res<Evidence>,
    phase: Res<Phase>,
) {
    let (result, view, target, probes, group) = view.into_inner();
    let tex = target.main_texture();
    if frame.is_some()
        && matches!(*phase, Phase::Held | Phase::SourceChanged)
        && last_read.is_some_and(|(previous, at)| {
            previous == *phase && at.elapsed() < Duration::from_millis(250)
        })
    {
        return;
    }
    if *phase == Phase::Drain
        || frame
            .as_ref()
            .and_then(|f| f.eye)
            .or_else(|| owner.as_ref().and_then(|o| o.1))
            != Some(view.retained_view_entity.main_entity.id())
        || tex.format() != wgpu::TextureFormat::Rgba16Float
        || !tex.usage().contains(wgpu::TextureUsages::COPY_SRC)
        || tex.width() != 320
        || tex.height() != 180
        || view.viewport != UVec4::new(0, 0, 320, 180)
        || config.as_ref().is_some_and(|s| s.region_pixels != [96, 16])
        || (config.is_some() && result.is_none())
        || evidence.sample.lock().unwrap().is_some()
        || evidence.busy.swap(true, Ordering::AcqRel)
    {
        return;
    }
    *last_read = Some((*phase, Instant::now()));
    let gi = frame.as_deref_mut().map(|frame| {
        let state = gi_inputs.sample(
            view.retained_view_entity.main_entity.id(),
            view,
            probes,
            group,
        );
        frame.proof_read = true;
        frame.hdr_gi = Some(state);
        state
    });
    let buffer = device.wgpu_device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("RT sun pixel and HDR proof"),
        size: 520,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let encoder = ctx.command_encoder();
    if let Some(result) = result {
        encoder.copy_buffer_to_buffer(&result.0, 0, &buffer, 0, 16);
    }
    for (i, [x, y]) in [CENTER, CLEAR].into_iter().enumerate() {
        let offset = 32 + 4 * u64::from((y - 82) * 96 + x - 112);
        if let Some(result) = result {
            encoder.copy_buffer_to_buffer(&result.0, offset, &buffer, 16 + 4 * i as u64, 4);
        }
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
    let generation = if let Some(owner) = owner {
        owner.0.as_ref().map(|f| f.generation)
    } else {
        frame.as_ref().and_then(|f| f.current)
    };
    let serial = frame.as_ref().map(|f| f.serial);
    let settled = frame.as_ref().is_none_or(|f| f.settled);
    let has_output = result.is_some();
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
                serial,
                settled,
                has_output,
                gi,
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
    cost: Option<Res<cost::Witness>>,
    draws: Query<(Entity, &PlacementIdentity)>,
    mut exit: MessageWriter<AppExit>,
) {
    if let Some(reason) = cost.as_ref().and_then(|witness| witness.failure()) {
        error!("RT sun cost: {reason}");
        exit.write(AppExit::error());
        return;
    }
    if route.started.elapsed() > ROUTE_TIMEOUT {
        error!("RT sun route timed out at {:?}", *phase);
        exit.write(AppExit::error());
        return;
    }
    if *phase == Phase::Drain {
        match cost.as_ref().unwrap().finish() {
            Ok(true) => {
                exit.write(AppExit::Success);
            }
            Ok(false) => {}
            Err(e) => {
                error!("RT sun cost log: {e}");
                exit.write(AppExit::error());
            }
        }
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
        Phase::Shadowed | Phase::Held => {
            if !s.settled || s.generation.is_none() || (route.direct && s.rect != [112, 82, 96, 16])
            {
                return;
            }
            if cost.is_some()
                && !matches!(s.gi, Some(Gi::Active{job, intensity:0.0, ..}) if Some(job)==s.generation)
            {
                return;
            }
            let [shadow, clear] = s.depth;
            if route.direct
                && (!s.has_output
                    || shadow >> 31 != 1
                    || (shadow & 0x7fffffff) == 0
                    || clear == 0
                    || clear >> 31 != 0)
            {
                error!("Expected a hardware blocker and clear control: {s:?}");
                exit.write(AppExit::error());
                return;
            }
            let valid = if route.direct {
                s.hdr[0] < s.hdr[1] * 0.8
            } else {
                !s.has_output && (s.hdr[0] - s.hdr[1]).abs() <= 0.1 * s.hdr[1]
            };
            if s.hdr[1] <= 0. || !valid {
                error!("RT blocker did not reach linear HDR: {s:?}");
                exit.write(AppExit::error());
                return;
            }
            if cost.is_some() {
                let started = route.hold.get_or_insert_with(Instant::now);
                if started.elapsed() < Duration::from_secs(3) {
                    *phase = Phase::Held;
                    return;
                }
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
            route.hold = None;
            *phase = Phase::SourceChanged;
        }
        Phase::SourceChanged => {
            let before = route.before.unwrap();
            let single_arm_failure = cost.is_none()
                && (s.hdr[0] <= before.hdr[0] + 0.15 * before.hdr[1]
                    || (s.hdr[1] - before.hdr[1]).abs() > 0.1 * before.hdr[1]);
            if s.rect != [0; 4] || s.has_output != route.direct || single_arm_failure {
                error!(
                    "Stale RT sun or incorrect stock fallback after caster mutation: {before:?} -> {s:?}"
                );
                exit.write(AppExit::error());
                return;
            }
            if cost.is_some() && !matches!(s.gi, Some(Gi::Withdrawn)) {
                return;
            }
            if cost.is_some()
                && route.hold.get_or_insert_with(Instant::now).elapsed()
                    < Duration::from_millis(500)
            {
                return;
            }
            let receipt = serde_json::json!({"certified_generation":before.generation,"direct_enabled":route.direct,"held_serial":before.serial,"stale_serial":s.serial,"held_gi":before.gi,"stale_gi":s.gi,"rect":before.rect,"depth_and_visibility":before.depth,
            "shadowed_and_clear_hdr":before.hdr,"after_caster_change_rect":s.rect,"fallback_hdr":s.hdr});
            match std::fs::write(
                route.dir.join("receiver.json"),
                serde_json::to_vec_pretty(&receipt).unwrap(),
            ) {
                Ok(()) => {
                    info!("RT sun source withdrawal and stock fallback {s:?}");
                    if cost.is_some() {
                        *phase = Phase::Drain;
                    } else {
                        exit.write(AppExit::Success);
                    }
                }
                Err(error) => {
                    error!("RT sun proof write failed: {error}");
                    exit.write(AppExit::error());
                }
            }
        }
        Phase::Drain => unreachable!(),
    }
}
