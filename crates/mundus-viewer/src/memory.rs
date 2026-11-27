//! Shared memory policy for resources owned by the streaming and render allocators.

mod ledger;
mod physical;
#[cfg(not(target_arch = "wasm32"))]
mod platform;
#[cfg(not(target_arch = "wasm32"))]
mod pressure_route;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use pressure_route::PressureRoute;
pub(crate) mod staging;

use bevy::{
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp,
        dedicated_memory::{DedicatedGpuBudget, DedicatedGpuLease},
        mesh::allocator::{
            ManagedMeshPriority, ManagedMeshUpload, ManagedMeshUploadBudget, MeshAllocator,
            MeshGrowthReservation,
        },
        renderer::{RenderAdapter, RenderDevice},
        slab_allocator::SlabMemoryUsage,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
pub(crate) use ledger::{Account, BackingKind, Consumer, HostSnapshot, Lease, PoolSnapshot};
use ledger::{MeshGrowth, NativeSampleBasis, Pool};
use physical::{Headroom, NativeLimits, SampleTicket};
use serde::Deserialize;
use std::{
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) fn dedicated_render_budget(account: Account) -> DedicatedGpuBudget {
    let reserve = account.clone();
    DedicatedGpuBudget::new(
        move |bytes| reserve.reserve(bytes).map(|lease| Box::new(lease) as _),
        move || account.pressure(),
    )
}

impl DedicatedGpuLease for Lease {
    fn set_pinned(&mut self, pinned: bool) {
        Lease::set_pinned(self, pinned);
    }

    fn confirm(&mut self) {
        self.confirm_upload(0, 0);
    }

    fn retire(&mut self) {
        Lease::retire(self);
    }
}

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

#[derive(Debug, PartialEq, Eq)]
struct StreamingLimits {
    gpu: u64,
    gpu_transition: u64,
    host: u64,
}

#[derive(Resource)]
pub(crate) struct Memory {
    settings: Settings,
    sample: Option<Sample>,
    sample_committed_host: u64,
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
            sample_committed_host: 0,
            pool: Pool::new(cap(settings, settings.fallback_streaming_bytes.get())),
            slab_probe: None,
        };
        memory.pool.enable_physical(
            settings.fallback_streaming_bytes.get(),
            settings.fallback_host_bytes.get(),
        );
        memory.apply_limits();
        memory
    }

    fn apply_limits(&self) {
        let limits = streaming_limits(self.sample, self.settings, self.sample_committed_host);
        self.pool
            .set_memory_limits(limits.gpu, limits.gpu_transition, limits.host, None);
    }

    fn snapshot(&self) -> PoolSnapshot {
        self.pool.snapshot()
    }

    pub(crate) fn allocation_snapshots(&self) -> (PoolSnapshot, HostSnapshot) {
        self.pool.snapshots()
    }

    pub(crate) fn account(&self, consumer: Consumer, backing: BackingKind) -> Account {
        self.pool.account(consumer, backing)
    }
}

#[derive(Default)]
pub(crate) struct Sampler {
    job: Option<SampleRequest>,
    last_started: Option<Instant>,
}

struct SampleRequest {
    task: Task<Sample>,
    ticket: SampleTicket,
    basis: NativeSampleBasis,
}

pub(crate) fn install(app: &mut App, settings: Settings) -> (Account, Account) {
    let memory = Memory::new(settings);
    let accounts = (
        memory.account(Consumer::Texture, BackingKind::Dedicated),
        memory.account(Consumer::Mesh, BackingKind::AllocatorManaged),
    );
    app.insert_resource(memory);
    accounts
}

pub(crate) fn install_mixed_local_seeds(app: &mut App, policy: crate::config::MixedLocalSeed) {
    use bevy::render::mesh::TrackUploadedPositionBounds;
    use bevy::{
        pbr::MixedLocalShadowSeeds,
        render::{Render, RenderSystems},
    };
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Shadow, BackingKind::Dedicated);
    let budget = dedicated_render_budget(account);
    app.sub_app_mut(RenderApp)
        .insert_resource(TrackUploadedPositionBounds)
        .insert_resource(MixedLocalShadowSeeds::new(
            budget,
            policy.min_static_triangles_per_megapixel,
            policy.update_texels_per_frame,
            policy.update_triangles_per_frame,
        ))
        .add_systems(
            Render,
            (
                MixedLocalShadowSeeds::prepare_pipeline.in_set(RenderSystems::Prepare),
                MixedLocalShadowSeeds::cleanup.in_set(RenderSystems::Cleanup),
            ),
        );
}

pub(crate) fn install_mesh_budget(app: &mut App) {
    let pool = app.world().resource::<Memory>().pool.clone();
    let shadow = pool.account(Consumer::Shadow, BackingKind::Dedicated);
    let reserve = shadow.clone();
    let revision = pool.clone();
    let growth = shadow.clone();
    app.sub_app_mut(RenderApp)
        .insert_resource(bevy::pbr::StockShadowBudget::new(
            DedicatedGpuBudget::new(
                move |bytes| {
                    reserve
                        .reserve_pinned(bytes)
                        .map(|lease| Box::new(lease) as _)
                },
                move || shadow.pressure(),
            ),
            move || revision.physical_revision(),
            move |bytes| growth.set_pinned_growth(bytes),
        ));
    if let Some(mut stream) = app.world_mut().get_resource_mut::<crate::stream::Stream>() {
        let account = pool.account(Consumer::StaticModel, BackingKind::Dedicated);
        let budget = Arc::new(dedicated_render_budget(account.clone()));
        stream.model_page_budget = Some(budget.clone());
        stream.model_page_pool = Some(Arc::new(bevy::pbr::StaticMeshPagePool::new(budget.clone())));
        stream.model_host_account = Some(account);
        app.sub_app_mut(RenderApp)
            .insert_resource(bevy::pbr::StaticGpuSceneBudget(budget.clone()))
            .add_systems(
                bevy::render::Render,
                (move |queue: Res<bevy::render::renderer::RenderQueue>| {
                    budget.fence_retired(&queue)
                })
                .in_set(bevy::render::RenderSystems::Cleanup),
            );
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(ManagedMeshUpload::new(Arc::new(pool)));
    #[cfg(not(target_arch = "wasm32"))]
    let pressure_route = app
        .world()
        .contains_resource::<pressure_route::PressureRoute>();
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

impl ManagedMeshUploadBudget for Pool {
    fn set_coverage_growth_need(&self, need: Option<u64>) {
        self.set_mesh_coverage_growth(need);
    }

    fn revision(&self) -> u64 {
        self.physical_revision()
    }

    fn reserve_growth(
        &self,
        additional_buffer_bytes: u64,
        priority: ManagedMeshPriority,
    ) -> Option<Box<dyn MeshGrowthReservation>> {
        self.reserve_mesh_growth(
            additional_buffer_bytes,
            matches!(priority, ManagedMeshPriority::Coverage),
        )
        .map(|permit| Box::new(permit) as Box<dyn MeshGrowthReservation>)
    }

    fn observe_backing(&self, usage: SlabMemoryUsage) {
        self.observe_mesh_backing(
            usage.current_buffer_bytes,
            usage.resize_source_bytes_in_flight,
            usage.created_buffer_bytes,
        );
    }
}

impl MeshGrowthReservation for MeshGrowth {
    fn commit(self: Box<Self>) {
        MeshGrowth::commit(*self);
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
    flight: bool,
) -> Result<(), String> {
    let Some(route) = pressure_route::PressureRoute::from_env()? else {
        return Ok(());
    };
    if other_route {
        return Err(
            "the memory pressure script requires an ordinary launch or terrain flight".into(),
        );
    }
    app.world()
        .resource::<Memory>()
        .pool
        .observe_host_activity();
    let mut mesh_growth_boot_probe =
        std::env::var("MUNDUS_MEMORY_MESH_GROWTH_BOOT_PROBE").as_deref() == Ok("1");
    if mesh_growth_boot_probe {
        app.world()
            .resource::<Memory>()
            .pool
            .set_test_mesh_growth_limit(Some(0));
        app.add_systems(Startup, || info!("memory mesh growth boot probe armed"));
    }
    let mode = if editor { "editor" } else { "game" };
    let step = (move |mut route: ResMut<PressureRoute>,
                      mut memory: ResMut<Memory>,
                      pilot: Res<crate::Pilot>,
                      stream: Res<crate::stream::Stream>,
                      flight: Option<Res<crate::route::TerrainFlightRoute>>,
                      cameras: Query<&Camera, With<crate::render::MainEye>>,
                      mut exit: MessageWriter<AppExit>| {
        if mesh_growth_boot_probe
            && let Some(additional_buffer_bytes) = memory.pool.test_mesh_growth_denial()
        {
            memory.pool.set_test_mesh_growth_limit(None);
            mesh_growth_boot_probe = false;
            info!(
                additional_buffer_bytes,
                "memory mesh growth boot probe opened"
            );
        }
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
            flight: flight
                .as_deref()
                .map(crate::route::TerrainFlightRoute::pressure_progress),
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
    .after(crate::terrain::update);
    let step = if flight {
        step.after(crate::route::record_terrain_flight)
    } else {
        step
    };
    app.insert_resource(route).add_systems(Update, step);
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
        memory.sample_committed_host = 0;
        let (ticket, _) = memory.pool.start_physical_sample();
        memory.pool.apply_physical_sample(
            ticket,
            NativeLimits::default(),
            NativeSampleBasis::default(),
            Some(memory.settings.fallback_host_bytes.get()),
        );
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
        .and_then(|job| block_on(poll_once(&mut job.task)))
    {
        let request = sampler.job.take().expect("sample request completed");
        let first = memory.sample.is_none();
        memory.sample = Some(sample);
        let native = native_limits(sample, memory.settings);
        let unified_fallback = (sample.unified && native.unified.is_none())
            .then(|| memory.settings.fallback_host_bytes.get());
        memory.sample_committed_host = memory.pool.apply_physical_sample(
            request.ticket,
            native,
            request.basis,
            unified_fallback,
        );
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
                ?native,
                limit,
                reserved = memory.pool.reserved(),
                host = ?memory.pool.host_snapshot(),
                snapshot = ?memory.snapshot(),
                ?mesh_slabs,
                "streaming memory budget"
            );
        } else {
            trace!(?sample, ?native, snapshot = ?memory.snapshot(), host = ?memory.pool.host_snapshot(), ?mesh_slabs, "memory sample");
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
        let (ticket, basis) = memory.pool.start_physical_sample();
        let task = IoTaskPool::get().spawn(async move { sample(&adapter) });
        sampler.job = Some(SampleRequest {
            task,
            ticket,
            basis,
        });
        sampler.last_started = Some(now);
    }
}

fn streaming_limits(
    sample: Option<Sample>,
    settings: Settings,
    committed_host: u64,
) -> StreamingLimits {
    let gpu_fallback = settings.fallback_streaming_bytes.get();
    let host_fallback = settings.fallback_host_bytes.get();
    // Logical slot reuse consumes no descriptor growth. Do not count
    // native pressure a second time as a logical slot limit.
    let gpu = sample
        .and_then(|sample| sample.local)
        .map_or(gpu_fallback, |_| u64::MAX);
    let host_available = sample.and_then(|sample| sample.host_available);
    let host = host_available.map_or(host_fallback, |available| {
        available
            .saturating_add(committed_host)
            .saturating_sub(settings.host_headroom_bytes)
    });
    StreamingLimits {
        gpu: cap(settings, gpu),
        gpu_transition: gpu,
        host: settings
            .host_limit_bytes
            .map_or(host, |cap| host.min(cap.get())),
    }
}

fn native_limits(sample: Sample, settings: Settings) -> NativeLimits {
    let headroom = |free: i128, margin: u64| Headroom {
        target: free - i128::from(margin),
        hard: free - i128::from(margin.div_ceil(2)),
    };
    NativeLimits {
        local: sample.local.map(|segment| {
            headroom(
                i128::from(segment.budget) - i128::from(segment.usage),
                settings.gpu_headroom_bytes,
            )
        }),
        unified: sample
            .host_available
            .filter(|_| sample.unified)
            .map(|available| headroom(i128::from(available), settings.host_headroom_bytes)),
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
    fn driver_headroom_is_signed_and_does_not_clip_logical_slot_reuse() {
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
        let gpu = |sample| native_limits(sample, settings).local.unwrap();
        assert_eq!(
            gpu(sample),
            Headroom {
                target: 40,
                hard: 50
            }
        );
        sample.local.as_mut().unwrap().budget = 130;
        assert_eq!(
            gpu(sample),
            Headroom {
                target: -30,
                hard: -20
            }
        );
        sample.local.as_mut().unwrap().budget = 10;
        assert_eq!(
            gpu(sample),
            Headroom {
                target: -150,
                hard: -140
            }
        );
        let limited = Settings {
            streaming_limit_bytes: NonZeroU64::new(40),
            ..settings
        };
        let limits = streaming_limits(Some(sample), limited, 0);
        assert_eq!((limits.gpu, limits.gpu_transition), (40, u64::MAX));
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
        let limits = streaming_limits(Some(sample), settings, 5);
        assert_eq!(limits.host, 35);
        assert_eq!(
            native_limits(sample, settings).unified,
            Some(Headroom {
                target: 30,
                hard: 55
            })
        );
        sample.unified = false;
        let limits = streaming_limits(Some(sample), settings, 5);
        assert_eq!(limits.host, 35);
        assert_eq!(native_limits(sample, settings).unified, None);
        assert_eq!(limits.gpu, 200);
        let capped = Settings {
            streaming_limit_bytes: NonZeroU64::new(40),
            ..settings
        };
        let limits = streaming_limits(Some(sample), capped, 5);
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
