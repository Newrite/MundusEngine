//! Shared memory policy for resources owned by the streaming and render allocators.

mod ledger;
#[cfg(not(target_arch = "wasm32"))]
mod platform;
#[cfg(not(target_arch = "wasm32"))]
mod pressure_route;
pub(crate) mod staging;

use bevy::{
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp, mesh::allocator::MeshAllocator,
        renderer::{RenderAdapter, RenderDevice},
        slab_allocator::SlabMemoryUsage,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
pub(crate) use ledger::{Account, Consumer, Lease};
use ledger::{NativeSampleBasis, Pool, PoolSnapshot};
use serde::Deserialize;
use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub fallback_streaming_bytes: NonZeroU64,
    pub fallback_host_bytes: NonZeroU64,
    pub streaming_limit_bytes: Option<NonZeroU64>,
    pub host_limit_bytes: Option<NonZeroU64>,
    pub gpu_headroom_bytes: u64,
    pub host_headroom_bytes: u64,
    pub sample_ms: NonZeroU64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fallback_streaming_bytes: NonZeroU64::new(512 << 20).unwrap(),
            fallback_host_bytes: NonZeroU64::new(512 << 20).unwrap(),
            streaming_limit_bytes: None,
            host_limit_bytes: None,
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

#[derive(Clone, Copy, Default)]
struct SampleBasis {
    gpu: u64,
    host: u64,
}

impl SampleBasis {
    fn surviving(start: NativeSampleBasis, current: NativeSampleBasis) -> Self {
        let remaining = |start: u64, current: u64, released_at_start: u128, released_now: u128| {
            // Only credit reservations present throughout the observation.
            // New work can restore the same total after older backing is freed.
            let released = released_now.saturating_sub(released_at_start);
            let surviving = u128::from(start).saturating_sub(released) as u64;
            surviving.min(current)
        };
        Self {
            gpu: remaining(
                start.gpu_committed,
                current.gpu_committed,
                start.gpu_released,
                current.gpu_released,
            ),
            host: remaining(
                start.host_committed,
                current.host_committed,
                start.host_released,
                current.host_released,
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct StreamingLimits {
    gpu: u64,
    gpu_transition: u64,
    host: u64,
    unified: Option<(u64, u64)>,
}

#[derive(Resource)]
pub(crate) struct Memory {
    settings: Settings,
    sample: Option<Sample>,
    sample_committed: SampleBasis,
    pool: Pool,
    slab_probe: Option<MeshSlabProbe>,
}

struct MeshSlabProbe {
    pressure_route: bool,
    /// Captured on the first render extraction after dispatching the native sample.
    snapshot: Option<SlabMemoryUsage>,
}

impl Memory {
    fn new(settings: Settings) -> Self {
        let memory = Self {
            settings,
            sample: None,
            sample_committed: SampleBasis::default(),
            pool: Pool::new(cap(settings, settings.fallback_streaming_bytes.get())),
            slab_probe: None,
        };
        memory.apply_limits();
        memory
    }

    fn apply_limits(&self) {
        let limits = streaming_limits(self.sample, self.settings, self.sample_committed);
        self.pool.set_memory_limits(
            limits.gpu,
            limits.gpu_transition,
            limits.host,
            limits.unified,
        );
    }

    fn snapshot(&self) -> PoolSnapshot {
        self.pool.snapshot()
    }
}

#[derive(Default)]
pub(crate) struct Sampler {
    job: Option<Task<Sample>>,
    start_basis: NativeSampleBasis,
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

pub(crate) fn install_mesh_slab_probe(app: &mut App) {
    #[cfg(not(target_arch = "wasm32"))]
    let pressure_route = app.world().contains_resource::<pressure_route::PressureRoute>();
    #[cfg(target_arch = "wasm32")]
    let pressure_route = false;
    if pressure_route || bevy::log::tracing::enabled!(bevy::log::Level::TRACE) {
        app.world_mut().resource_mut::<Memory>().slab_probe = Some(MeshSlabProbe {
            pressure_route,
            snapshot: None,
        });
        app.sub_app_mut(RenderApp)
            .add_systems(ExtractSchedule, observe_mesh_slabs);
    }
}

fn observe_mesh_slabs(mut world: ResMut<MainWorld>, allocator: Res<MeshAllocator>) {
    if let Some(probe) = &mut world.resource_mut::<Memory>().slab_probe {
        probe
            .snapshot
            .get_or_insert_with(|| allocator.memory_usage());
    }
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
    app.world()
        .resource::<Memory>()
        .pool
        .observe_host_activity();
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
            let (snapshot, host) = memory.pool.snapshots();
            let readiness = pressure_route::Readiness {
                world_ready: ready,
                mode,
                room: &pilot.space,
                translation: pilot.pose.translation,
                rotation: pilot.pose.rotation,
            };
            if let Some(status) = route.step(
                Instant::now(),
                readiness,
                snapshot,
                host,
                |gpu_limit, host_limit| {
                    memory.settings.streaming_limit_bytes = gpu_limit;
                    memory.settings.host_limit_bytes = host_limit;
                    memory.apply_limits();
                    memory.pool.snapshots()
                },
            ) {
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
        memory.sample_committed =
            SampleBasis::surviving(sampler.start_basis, memory.pool.native_sample_basis());
        let previous = memory.pool.limit();
        memory.apply_limits();
        let limit = memory.pool.limit();
        let mesh_slabs = memory.slab_probe.as_ref().and_then(|probe| probe.snapshot);
        let pressure_route = memory
            .slab_probe
            .as_ref()
            .is_some_and(|probe| probe.pressure_route);
        if first || pressure_route || previous.saturating_sub(limit) > 64 << 20 {
            info!(
                ?sample,
                limit,
                reserved = memory.pool.reserved(),
                host = ?memory.pool.host_snapshot(),
                snapshot = ?memory.snapshot(),
                ?mesh_slabs,
                "streaming memory budget"
            );
        } else {
            trace!(?sample, snapshot = ?memory.snapshot(), host = ?memory.pool.host_snapshot(), ?mesh_slabs, "memory sample");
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
        if let Some(probe) = &mut memory.slab_probe {
            probe.snapshot = None;
        }
        sampler.start_basis = memory.pool.native_sample_basis();
        sampler.job = Some(IoTaskPool::get().spawn(async move { sample(&adapter) }));
        sampler.last_started = Some(now);
    }
}

fn streaming_limits(
    sample: Option<Sample>,
    settings: Settings,
    basis: SampleBasis,
) -> StreamingLimits {
    let gpu_fallback = settings.fallback_streaming_bytes.get();
    let host_fallback = settings.fallback_host_bytes.get();
    let gpu_remaining = |headroom: u64| {
        sample
            .and_then(|sample| sample.local)
            .map_or(gpu_fallback, |segment| {
                let target = segment.budget.saturating_sub(headroom);
                if target >= segment.usage {
                    basis.gpu.saturating_add(target - segment.usage)
                } else {
                    basis.gpu.saturating_sub(segment.usage - target)
                }
            })
    };
    let host_available = sample.and_then(|sample| sample.host_available);
    let host = host_available.map_or(host_fallback, |available| {
        available
            .saturating_add(basis.host)
            .saturating_sub(settings.host_headroom_bytes)
    });
    // For a unified adapter the worker's host data, queue staging and GPU
    // allocations all consume the same physical RAM. Use one additional bound
    // covering both domains, with only observed committed bytes added back.
    let unified = match sample {
        Some(sample) if !sample.unified => None,
        Some(_) => Some(
            host_available.map_or((host_fallback, host_fallback), |available| {
                let shared = available
                    .saturating_add(basis.host)
                    .saturating_add(basis.gpu);
                (
                    shared.saturating_sub(settings.host_headroom_bytes),
                    shared.saturating_sub(settings.host_headroom_bytes.div_ceil(2)),
                )
            }),
        ),
        // Until the adapter has reported, keep the same conservative combined
        // limit rather than assuming a second independent memory pool.
        None => Some((host_fallback, host_fallback)),
    };
    StreamingLimits {
        gpu: cap(settings, gpu_remaining(settings.gpu_headroom_bytes)),
        gpu_transition: gpu_remaining(settings.gpu_headroom_bytes.div_ceil(2)),
        host: settings
            .host_limit_bytes
            .map_or(host, |cap| host.min(cap.get())),
        unified,
    }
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
    fn equal_totals_do_not_credit_allocations_replaced_during_a_sample() {
        let before = NativeSampleBasis {
            gpu_committed: 80,
            host_committed: 30,
            gpu_released: 0,
            host_released: 0,
        };
        let after = NativeSampleBasis {
            gpu_released: 80,
            host_released: 10,
            ..before
        };
        let credited = SampleBasis::surviving(before, after);
        assert_eq!((credited.gpu, credited.host), (0, 20));
    }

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
        let basis = SampleBasis { gpu: 60, host: 0 };
        let gpu = |sample| {
            let limits = streaming_limits(Some(sample), settings, basis);
            (limits.gpu, limits.gpu_transition)
        };
        assert_eq!(gpu(sample), (100, 110));
        sample.local.as_mut().unwrap().budget = 130;
        assert_eq!(gpu(sample), (30, 40));
        sample.local.as_mut().unwrap().budget = 10;
        assert_eq!(gpu(sample), (0, 0));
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
        let basis = SampleBasis { gpu: 35, host: 5 };
        let limits = streaming_limits(Some(sample), settings, basis);
        assert_eq!(limits.host, 35);
        assert_eq!(limits.unified, Some((70, 95)));
        sample.unified = false;
        let limits = streaming_limits(Some(sample), settings, basis);
        assert_eq!(limits.host, 35);
        assert_eq!(limits.unified, None);
        assert_eq!(limits.gpu, 200);
        let capped = Settings {
            streaming_limit_bytes: NonZeroU64::new(40),
            ..settings
        };
        let limits = streaming_limits(Some(sample), capped, basis);
        assert_eq!((limits.gpu, limits.gpu_transition), (40, 200));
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
