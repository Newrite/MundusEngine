//! Shared memory policy for resources owned by the streaming and render allocators.

mod ledger;
#[cfg(not(target_arch = "wasm32"))]
mod platform;

use bevy::{
    prelude::*,
    render::renderer::{RenderAdapter, RenderDevice},
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use ledger::Pool;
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
    pool: Pool,
}

impl Memory {
    fn new(settings: Settings) -> Self {
        Self {
            settings,
            sample: None,
            pool: Pool::new(cap(settings, settings.fallback_streaming_bytes.get())),
        }
    }
}

#[derive(Default)]
pub(crate) struct Sampler {
    job: Option<Task<Sample>>,
    committed: u64,
    next: Option<Instant>,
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
        memory.pool.set_limit(cap(
            memory.settings,
            memory.settings.fallback_streaming_bytes.get(),
        ));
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
        let committed = sampler.committed.min(memory.pool.committed());
        let limit = streaming_limit(sample, memory.settings, committed);
        let previous = memory.pool.limit();
        memory.pool.set_limit(limit);
        if first || previous.saturating_sub(limit) > 64 << 20 {
            info!(
                ?sample,
                limit,
                reserved = memory.pool.reserved(),
                "streaming memory budget"
            );
        } else {
            trace!(?sample, "memory sample");
        }
    }
    let now = Instant::now();
    if sampler.job.is_none() && sampler.next.is_none_or(|deadline| now >= deadline) {
        let adapter = adapter.clone();
        sampler.committed = memory.pool.committed();
        sampler.job = Some(IoTaskPool::get().spawn(async move { sample(&adapter) }));
        sampler.next = now.checked_add(Duration::from_millis(memory.settings.sample_ms.get()));
    }
}

fn streaming_limit(sample: Sample, settings: Settings, committed: u64) -> u64 {
    let native = sample
        .local
        .map_or(settings.fallback_streaming_bytes.get(), |segment| {
            let target = segment.budget.saturating_sub(settings.gpu_headroom_bytes);
            if target >= segment.usage {
                committed.saturating_add(target - segment.usage)
            } else {
                committed.saturating_sub(segment.usage - target)
            }
        });
    let limit = if let Some(available) = sample.host_available.filter(|_| sample.unified) {
        let host_limit = if available >= settings.host_headroom_bytes {
            committed.saturating_add(available - settings.host_headroom_bytes)
        } else {
            committed.saturating_sub(settings.host_headroom_bytes - available)
        };
        native.min(host_limit)
    } else {
        native
    };
    cap(settings, limit)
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
        assert_eq!(streaming_limit(sample, settings, 60), 100);
        sample.local.as_mut().unwrap().budget = 130;
        assert_eq!(streaming_limit(sample, settings, 60), 30);
        sample.local.as_mut().unwrap().budget = 10;
        assert_eq!(streaming_limit(sample, settings, 60), 0);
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
        assert_eq!(streaming_limit(sample, settings, 35), 65);
        sample.unified = false;
        assert_eq!(streaming_limit(sample, settings, 35), 200);
        let capped = Settings {
            streaming_limit_bytes: NonZeroU64::new(40),
            ..settings
        };
        assert_eq!(streaming_limit(sample, capped, 35), 40);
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
