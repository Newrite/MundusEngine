//! Shared memory policy for resources owned by the streaming and render allocators.

mod ledger;
#[cfg(not(target_arch = "wasm32"))]
mod platform;
#[cfg(not(target_arch = "wasm32"))]
mod pressure_route;

use bevy::{
    prelude::*,
    render::renderer::{RenderAdapter, RenderDevice},
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use ledger::Pool;
use ledger::PoolSnapshot;
pub(crate) use ledger::{Account, Consumer, Lease};
use serde::Deserialize;
use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub fallback_streaming_bytes: NonZeroU64,
    pub streaming_limit_bytes: Option<NonZeroU64>,
    pub gpu_headroom_bytes: u64,
    pub host_headroom_bytes: u64,
    pub sample_ms: NonZeroU64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fallback_streaming_bytes: NonZeroU64::new(512 << 20).unwrap(),
            streaming_limit_bytes: None,
            gpu_headroom_bytes: 128 << 20,
            host_headroom_bytes: 512 << 20,
            sample_ms: NonZeroU64::new(1000).unwrap(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Segment {
    budget: u64,
    usage: u64,
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    local: Option<Segment>,
    host_available: Option<u64>,
    unified: bool,
}

#[derive(Resource)]
pub(crate) struct Memory {
    settings: Settings,
    sample: Option<Sample>,
    sample_committed: u64,
    pool: Pool,
}

impl Memory {
    fn new(settings: Settings) -> Self {
        let memory = Self {
            settings,
            sample: None,
            sample_committed: 0,
            pool: Pool::new(cap(settings, settings.fallback_streaming_bytes.get())),
        };
        memory.apply_limits();
        memory
    }

    fn apply_limits(&self) {
        let (target, hard_limit) = self.sample.map_or_else(
            || {
                let fallback = self.settings.fallback_streaming_bytes.get();
                (cap(self.settings, fallback), fallback)
            },
            |sample| streaming_limits(sample, self.settings, self.sample_committed),
        );
        self.pool.set_limits(target, hard_limit);
    }

    fn snapshot(&self) -> PoolSnapshot {
        self.pool.snapshot()
    }
}

#[derive(Default)]
pub(crate) struct Sampler {
    job: Option<Task<Sample>>,
    committed: u64,
    last_started: Option<Instant>,
}

pub(crate) fn install(app: &mut App, settings: Settings) -> (Account, Account) {
    let memory = Memory::new(settings);
    let accounts = (
        memory.pool.account(Consumer::Texture),
        memory.pool.account(Consumer::Mesh),
    );
    app.insert_resource(memory);
    accounts
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn install_pressure_route(
    app: &mut App,
    editor: bool,
    other_route: bool,
) -> Result<(), String> {
    let Some(route) = pressure_route::PressureRoute::from_env()? else {
        return Ok(());
    };
    if other_route {
        return Err("the memory pressure route requires an ordinary game or editor launch".into());
    }
    let mode = if editor { "editor" } else { "game" };
    app.insert_resource(route).add_systems(
        Update,
        (move |mut route: ResMut<pressure_route::PressureRoute>,
               mut memory: ResMut<Memory>,
               pilot: Res<crate::Pilot>,
               stream: Res<crate::stream::Stream>,
               cameras: Query<&Camera, With<crate::render::MainEye>>,
               mut exit: MessageWriter<AppExit>| {
            let ready = stream.ready(&pilot.space)
                && memory.sample.is_some()
                && cameras.iter().any(|camera| camera.is_active);
            let snapshot = memory.snapshot();
            let readiness = pressure_route::Readiness {
                world_ready: ready,
                mode,
                room: &pilot.space,
                translation: pilot.pose.translation,
                rotation: pilot.pose.rotation,
            };
            if let Some(status) = route.step(Instant::now(), readiness, snapshot, |limit| {
                memory.settings.streaming_limit_bytes = limit;
                memory.apply_limits();
                memory.snapshot()
            }) {
                exit.write(status);
            }
        })
        .after(crate::terrain::update),
    );
    Ok(())
}

pub(crate) fn update(
    mut memory: ResMut<Memory>,
    mut sampler: Local<Sampler>,
    adapter: Option<Res<RenderAdapter>>,
    device: Option<Res<RenderDevice>>,
) {
    let (Some(adapter), Some(device)) = (adapter, device) else {
        return;
    };
    if adapter.is_changed() || device.is_changed() {
        *sampler = Sampler::default();
        memory.sample = None;
        memory.apply_limits();
        let info = adapter.get_info();
        let adapter_limit = adapter.limits();
        let device_limit = device.limits();
        info!(name = %info.name, backend = ?info.backend, device_type = ?info.device_type,
            adapter_layers = adapter_limit.max_texture_array_layers,
            device_layers = device_limit.max_texture_array_layers,
            adapter_max_buffer = adapter_limit.max_buffer_size,
            device_max_buffer = device_limit.max_buffer_size,
            "memory adapter selected");
    }
    if let Some(sample) = sampler
        .job
        .as_mut()
        .and_then(|job| block_on(poll_once(job)))
    {
        sampler.job = None;
        let first = memory.sample.is_none();
        memory.sample = Some(sample);
        memory.sample_committed = sampler.committed.min(memory.pool.committed());
        let previous = memory.pool.limit();
        memory.apply_limits();
        let limit = memory.pool.limit();
        if first || previous.saturating_sub(limit) > 64 << 20 {
            info!(
                ?sample,
                limit,
                reserved = memory.pool.reserved(),
                "streaming memory budget"
            );
        } else {
            trace!(?sample, snapshot = ?memory.snapshot(), "memory sample");
        }
    }
    let now = Instant::now();
    let interval = Duration::from_millis(memory.settings.sample_ms.get());
    if sampler.job.is_none()
        && sampler
            .last_started
            .is_none_or(|start| now.duration_since(start) >= interval)
    {
        let adapter = adapter.clone();
        sampler.committed = memory.pool.committed();
        sampler.job = Some(IoTaskPool::get().spawn(async move { sample(&adapter) }));
        sampler.last_started = Some(now);
    }
}

fn streaming_limits(sample: Sample, settings: Settings, committed: u64) -> (u64, u64) {
    let bytes = |budget: u64, usage: u64, headroom: u64| {
        let target = budget.saturating_sub(headroom);
        if target >= usage {
            committed.saturating_add(target - usage)
        } else {
            committed.saturating_sub(usage - target)
        }
    };
    let available = |gpu_headroom: u64, host_headroom: u64| {
        let native = sample
            .local
            .map_or(settings.fallback_streaming_bytes.get(), |segment| {
                bytes(segment.budget, segment.usage, gpu_headroom)
            });
        if let Some(available) = sample.host_available.filter(|_| sample.unified) {
            native.min(
                committed
                    .saturating_add(available)
                    .saturating_sub(host_headroom),
            )
        } else {
            native
        }
    };
    let target = available(settings.gpu_headroom_bytes, settings.host_headroom_bytes);
    // The overlap for a net-saving replacement may consume part of the normal
    // safety margin. Keep separate headroom even during that transition.
    let hard_limit = available(
        settings.gpu_headroom_bytes.div_ceil(2),
        settings.host_headroom_bytes.div_ceil(2),
    );
    (cap(settings, target), hard_limit)
}

fn cap(settings: Settings, bytes: u64) -> u64 {
    settings
        .streaming_limit_bytes
        .map_or(bytes, |limit| bytes.min(limit.get()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_budget_includes_the_other_render_allocations_without_charging_twice() {
        let settings = Settings {
            gpu_headroom_bytes: 20,
            ..Settings::default()
        };
        let mut sample = Sample {
            local: Some(Segment {
                budget: 200,
                usage: 140,
            }),
            host_available: None,
            unified: false,
        };
        assert_eq!(streaming_limits(sample, settings, 60), (100, 110));
        sample.local.as_mut().unwrap().budget = 130;
        assert_eq!(streaming_limits(sample, settings, 60), (30, 40));
        sample.local.as_mut().unwrap().budget = 10;
        assert_eq!(streaming_limits(sample, settings, 60), (0, 0));
    }

    #[test]
    fn shared_physical_ram_can_limit_an_integrated_adapter() {
        let settings = Settings {
            host_headroom_bytes: 50,
            fallback_streaming_bytes: NonZeroU64::new(200).unwrap(),
            ..Settings::default()
        };
        let mut sample = Sample {
            local: None,
            host_available: Some(80),
            unified: true,
        };
        assert_eq!(streaming_limits(sample, settings, 35), (65, 90));
        sample.unified = false;
        assert_eq!(streaming_limits(sample, settings, 35), (200, 200));
        let capped = Settings {
            streaming_limit_bytes: NonZeroU64::new(40),
            ..settings
        };
        assert_eq!(streaming_limits(sample, capped, 35), (40, 200));
    }
}

#[cfg(not(target_arch = "wasm32"))]
use platform::sample;

#[cfg(target_arch = "wasm32")]
fn sample(adapter: &RenderAdapter) -> Sample {
    Sample {
        local: None,
        host_available: None,
        unified: adapter.get_info().device_type == wgpu::DeviceType::IntegratedGpu,
    }
}
