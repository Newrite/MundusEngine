//! Opt-in terrain-flight CPU timeline and GPU queue timestamps.
use crate::{route::TerrainFlightRoute, rtgi};
use bevy::{
    pbr::{StaticMeshUploadStats, ViewKeyCache},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        render_asset::RenderAssets,
        renderer::{
            PendingCommandBuffers, RenderAdapterInfo, RenderDevice, RenderGraph,
            RenderGraphSystems, RenderQueue,
        },
        texture::GpuImage,
    },
};
use std::{
    fs::File,
    io::{self, BufWriter},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

mod c3_reuse;
mod camera_geometry;
mod terrain_occlusion;
pub(crate) use c3_reuse::install_c3_receivers;
pub(crate) use terrain_occlusion::runtime::install as install_terrain_occlusion;
mod shadows;
mod timeline;
mod writer;
use timeline::{Clock, Frame, GameTimeline, RenderTimeline, Snapshot};
use writer::Job;

const RING_SLOTS: usize = 8;
const SHUTDOWN_POLL_TIMEOUT_MS: u64 = 250;
const FREE: u8 = 0;
const ENCODING: u8 = 1;
const SUBMITTED: u8 = 2;
const MAPPED: u8 = 3;
const MAP_ERROR: u8 = 4;

#[derive(Clone)]
struct Slot {
    status: Arc<AtomicU8>,
    buffer: wgpu::Buffer,
}

struct Queries {
    #[cfg(not(target_arch = "wasm32"))]
    device: wgpu::Device,
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    slots: [Slot; RING_SLOTS],
    active: Option<usize>,
}

#[derive(Resource)]
struct Timing {
    queries: Option<Queries>,
    period_ns: f32,
    device_status: &'static str,
    backend: String,
    timeline: RenderTimeline,
    next_row: Option<u64>,
    extracted: u64,
    submitted: u64,
    writer_full: u64,
    jobs: SyncSender<Job>,
}

impl Timing {
    fn observe_extract(&mut self, row: u64, snapshot: Option<Snapshot>, at: u64) {
        // Even a repeat extraction starts a new RenderApp update. That update
        // cannot consume the row of a previous extraction.
        if let Some(previous) = self.next_row.take() {
            self.skipped(previous, "not_submitted");
        }
        if let Some(frame) = self.timeline.frame.take() {
            self.offer_frame(frame);
        }
        if self.timeline.extract(row, snapshot, at) {
            self.next_row = Some(row);
            self.extracted += 1;
        }
    }

    fn offer_frame(&mut self, frame: Frame) {
        if self.jobs.try_send(Job::Frame(frame)).is_err() {
            self.timeline.dropped();
        }
    }

    fn gpu_request(&mut self, status: &'static str) {
        if let Some(frame) = &mut self.timeline.frame {
            frame.gpu_request = status;
        }
    }

    fn offer(&mut self, job: Job) -> bool {
        if self.jobs.try_send(job).is_err() {
            self.writer_full += 1;
            return false;
        }
        true
    }

    fn skipped(&mut self, row: u64, reason: &'static str) {
        self.offer(Job::Skipped(row, reason, self.period_ns));
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn poll_submitted_at_shutdown<'a>(
    mut slots: impl Iterator<Item = &'a AtomicU8>,
    poll: impl FnOnce(wgpu::PollType) -> Result<wgpu::PollStatus, wgpu::PollError>,
) -> &'static str {
    if !slots.any(|slot| slot.load(Ordering::Acquire) == SUBMITTED) {
        return "not_attempted";
    }
    if thread::panicking() {
        return "skipped_unwinding";
    }
    match poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(std::time::Duration::from_millis(SHUTDOWN_POLL_TIMEOUT_MS)),
    }) {
        Ok(status) if status.wait_finished() => "completed",
        Ok(_) => "incomplete",
        Err(wgpu::PollError::Timeout) => "timeout",
        Err(_) => "poll_error",
    }
}

impl Drop for Timing {
    fn drop(&mut self) {
        if let Some(row) = self.next_row.take() {
            self.skipped(row, "not_submitted");
        }
        // The final render update has returned. Give submitted mappings one
        // bounded wait before the consumer closes its pending rows.
        #[cfg(not(target_arch = "wasm32"))]
        let shutdown_poll = self.queries.as_ref().map_or("not_attempted", |queries| {
            poll_submitted_at_shutdown(
                queries.slots.iter().map(|slot| slot.status.as_ref()),
                |poll| queries.device.poll(poll),
            )
        });
        #[cfg(target_arch = "wasm32")]
        let shutdown_poll = "not_attempted";
        let _ = self.jobs.send(Job::Finish(
            serde_json::json!({
                "scope": "render_graph_queue",
                "ring_slots": RING_SLOTS,
                "device_status": self.device_status,
                "backend": self.backend,
                "period_ns": self.period_ns,
                "extracted": self.extracted,
                "submitted": self.submitted,
                "writer_full": self.writer_full,
                "shutdown_poll": shutdown_poll,
                "shutdown_poll_timeout_ms": SHUTDOWN_POLL_TIMEOUT_MS,
            }),
            self.timeline.finish(),
        ));
    }
}

pub(crate) fn install(
    app: &mut App,
    directory: &Path,
    shadow_diagnostics: bool,
    c3_diagnostics: bool,
    mask_bypass_cascade: Option<u32>,
    camera_geometry_workload: bool,
    terrain_occlusion_witness: bool,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let csv = BufWriter::new(File::create(directory.join("gpu_frame_timing.csv"))?);
    let summary = File::create(directory.join("gpu_frame_timing_summary.json"))?;
    let timeline_csv = BufWriter::new(File::create(directory.join("frame_timeline.csv"))?);
    let uploads = BufWriter::new(File::create(directory.join("static_model_uploads.csv"))?);
    let rtgi_csv = app
        .world()
        .contains_resource::<rtgi::Published>()
        .then(|| File::create(directory.join("rtgi-coverage.csv")).map(BufWriter::new))
        .transpose()?;
    let shadow_csv = shadow_diagnostics
        .then(|| -> io::Result<_> {
            Ok((
                BufWriter::new(File::create(directory.join("shadow-cascade-workload.csv"))?),
                c3_diagnostics
                    .then(|| File::create(directory.join("c3-reuse.csv")).map(BufWriter::new))
                    .transpose()?,
            ))
        })
        .transpose()?;
    let (jobs, receiver) = sync_channel(128);
    let has_filter = app
        .sub_app(RenderApp)
        .world()
        .contains_resource::<terrain_occlusion::runtime::Runtime>();
    let camera_csv = camera_geometry_workload
        .then(|| -> io::Result<_> {
            Ok((
                BufWriter::new(File::create(
                    directory.join("camera-geometry-workload.csv"),
                )?),
                terrain_occlusion_witness
                    .then(|| {
                        File::create(directory.join("terrain-occlusion.jsonl")).map(BufWriter::new)
                    })
                    .transpose()?,
                has_filter
                    .then(|| {
                        File::create(directory.join("terrain-occlusion-cost.csv"))
                            .map(BufWriter::new)
                    })
                    .transpose()?,
            ))
        })
        .transpose()?;
    let writer = thread::Builder::new()
        .name("gpu-timing-writer".into())
        .spawn(move || {
            writer::run(
                receiver,
                csv,
                summary,
                (timeline_csv, uploads, rtgi_csv),
                shadow_csv,
                camera_csv,
            )
        })?;
    let clock = Clock::new();
    let extracted_row = Arc::new(AtomicU64::new(0));
    timeline::install(app, clock, extracted_row.clone(), jobs.clone());
    if camera_geometry_workload {
        camera_geometry::install(app);
    }
    if terrain_occlusion_witness {
        terrain_occlusion::install(app);
    }
    if shadow_diagnostics {
        shadows::install(app, mask_bypass_cascade);
        if c3_diagnostics {
            c3_reuse::install(app);
        }
    }
    app.sub_app_mut(RenderApp)
        .init_resource::<StaticMeshUploadStats>()
        .insert_resource(Timing {
            queries: None,
            period_ns: 0.,
            device_status: "not_initialized",
            backend: String::new(),
            timeline: RenderTimeline::new(clock, extracted_row),
            next_row: None,
            extracted: 0,
            submitted: 0,
            writer_full: 0,
            jobs,
        })
        .add_systems(RenderStartup, initialize)
        .add_systems(ExtractSchedule, extract_row)
        .add_systems(
            Render,
            (
                render_before_extract_commands.before(RenderSystems::ExtractCommands),
                render_after_post_cleanup.after(RenderSystems::PostCleanup),
            ),
        )
        .add_systems(
            RenderGraph,
            (
                begin.before(RenderGraphSystems::Begin),
                end.after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                acknowledge_submission
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
                record_rtgi_coverage
                    .after(RenderGraphSystems::Submit)
                    .after(rtgi::observe_raster_irradiance)
                    .before(RenderGraphSystems::Finish)
                    .run_if(resource_exists::<rtgi::Published>),
            ),
        );
    Ok(writer)
}

fn initialize(
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    adapter: Res<RenderAdapterInfo>,
    mut timing: ResMut<Timing>,
) {
    timing.backend = format!("{:?}", adapter.backend);
    timing.period_ns = queue.get_timestamp_period();
    if !device
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
    {
        timing.device_status = "unsupported_features";
        return;
    }
    if !timing.period_ns.is_finite() || timing.period_ns <= 0. {
        timing.device_status = "invalid_period";
        return;
    }
    let raw = device.wgpu_device();
    let buffer = |label, usage| {
        raw.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: 16,
            usage,
            mapped_at_creation: false,
        })
    };
    // Queue order protects the shared queries and resolve buffer. Only the copied
    // staging buffer can still be owned by a CPU mapping when the next frame begins.
    timing.queries = Some(Queries {
        #[cfg(not(target_arch = "wasm32"))]
        device: raw.clone(),
        set: raw.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("flight graph timestamps"),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        }),
        resolve: buffer(
            "flight timestamps resolve",
            wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        ),
        slots: std::array::from_fn(|_| Slot {
            status: Arc::new(AtomicU8::new(FREE)),
            buffer: buffer(
                "flight timestamp readback",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
        }),
        active: None,
    });
    timing.device_status = "ready";
}

fn extract_row(
    route: Extract<Res<TerrainFlightRoute>>,
    game: Extract<Res<GameTimeline>>,
    mut timing: ResMut<Timing>,
    mut uploads: ResMut<StaticMeshUploadStats>,
) {
    let at = timing.timeline.clock.now();
    timing.observe_extract(route.recorded_rows(), game.snapshot, at);
    if let Some(frame) = &mut timing.timeline.frame {
        frame.first_return = route.first_return_row() == Some(frame.row());
    }
    // A partial or repeated render epoch cannot reuse the preceding prepare.
    uploads.prepare_cpu = None;
}

fn render_before_extract_commands(mut timing: ResMut<Timing>) {
    let at = timing.timeline.clock.now();
    if let Some(frame) = &mut timing.timeline.frame {
        frame.render_before_extract_commands = Some(at);
    }
}

fn render_after_post_cleanup(mut timing: ResMut<Timing>, uploads: Res<StaticMeshUploadStats>) {
    let at = timing.timeline.clock.now();
    if let Some(mut frame) = timing.timeline.frame.take() {
        frame.render_after_post_cleanup = Some(at);
        frame.static_uploads = *uploads;
        timing.offer_frame(frame);
    }
}

fn begin(
    mut timing: ResMut<Timing>,
    device: Res<RenderDevice>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    let Some(row) = timing.next_row.take() else {
        return;
    };
    let at = timing.timeline.clock.now();
    if let Some(frame) = &mut timing.timeline.frame {
        frame.graph_before_begin = Some(at);
    }
    let Some(queries) = &timing.queries else {
        let reason = timing.device_status;
        timing.gpu_request(reason);
        timing.skipped(row, reason);
        return;
    };
    let Some(index) = queries
        .slots
        .iter()
        .position(|s| s.status.load(Ordering::Acquire) == FREE)
    else {
        timing.gpu_request("ring_full");
        timing.skipped(row, "ring_full");
        return;
    };
    let slot = queries.slots[index].clone();
    slot.status.store(ENCODING, Ordering::Release);
    let period = timing.period_ns;
    if !timing.offer(Job::Pending(row, slot.clone(), period)) {
        slot.status.store(FREE, Ordering::Release);
        timing.gpu_request("writer_full");
        return;
    }
    timing.gpu_request("queued");
    let queries = timing.queries.as_mut().unwrap();
    queries.active = Some(index);
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("flight graph begin"),
    });
    encoder.write_timestamp(&queries.set, 0);
    pending.push_encoder(encoder, "flight graph begin");
}

fn end(timing: Res<Timing>, device: Res<RenderDevice>, mut pending: ResMut<PendingCommandBuffers>) {
    let Some(queries) = &timing.queries else {
        return;
    };
    let Some(index) = queries.active else { return };
    let slot = &queries.slots[index];
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("flight graph end"),
    });
    encoder.write_timestamp(&queries.set, 1);
    encoder.resolve_query_set(&queries.set, 0..2, &queries.resolve, 0);
    encoder.copy_buffer_to_buffer(&queries.resolve, 0, &slot.buffer, 0, 16);
    let status = slot.status.clone();
    encoder.map_buffer_on_submit(&slot.buffer, wgpu::MapMode::Read, .., move |result| {
        status.store(
            if result.is_ok() { MAPPED } else { MAP_ERROR },
            Ordering::Release,
        );
    });
    pending.push_encoder(encoder, "flight graph end");
}

fn record_rtgi_coverage(
    mut timing: ResMut<Timing>,
    published: Res<rtgi::Published>,
    views: Query<rtgi::RouteView>,
    keys: Res<ViewKeyCache>,
    images: Res<RenderAssets<GpuImage>>,
) {
    let at = timing.timeline.clock.now();
    if let Some(frame) = &mut timing.timeline.frame
        && frame.graph_before_begin.is_some()
    {
        frame.rtgi = Some((at, published.route_receipt(&views, &keys, &images)));
    }
}

fn acknowledge_submission(mut timing: ResMut<Timing>) {
    let at = timing.timeline.clock.now();
    if let Some(frame) = &mut timing.timeline.frame
        && frame.graph_before_begin.is_some()
    {
        frame.graph_after_submit_set = Some(at);
    }
    let Some(queries) = &mut timing.queries else {
        return;
    };
    let Some(index) = queries.active.take() else {
        return;
    };
    // A callback may already have run during submit and been consumed by the writer.
    let _ = queries.slots[index].status.compare_exchange(
        ENCODING,
        SUBMITTED,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    timing.submitted += 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn shutdown_poll_waits_only_for_submitted_timestamp_slots() {
        let slots = [FREE, ENCODING, MAPPED, MAP_ERROR].map(AtomicU8::new);
        for slots in [&slots[..], &[]] {
            assert_eq!(
                poll_submitted_at_shutdown(slots.iter(), |_| panic!("unexpected device wait")),
                "not_attempted"
            );
        }

        let slots = [ENCODING, SUBMITTED, SUBMITTED].map(AtomicU8::new);
        let outcome = poll_submitted_at_shutdown(slots.iter(), |poll| {
            assert!(matches!(
                poll,
                wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(timeout),
                } if timeout == std::time::Duration::from_millis(250)
            ));
            slots[1].store(MAPPED, Ordering::Release);
            slots[2].store(MAP_ERROR, Ordering::Release);
            Ok(wgpu::PollStatus::QueueEmpty)
        });
        assert_eq!(outcome, "completed");
        assert_eq!(
            slots.map(AtomicU8::into_inner),
            [ENCODING, MAPPED, MAP_ERROR]
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn shutdown_poll_timeout_keeps_the_submitted_slot_pending() {
        let pending = AtomicU8::new(SUBMITTED);
        let outcome = poll_submitted_at_shutdown(std::iter::once(&pending), |_| {
            Err(wgpu::PollError::Timeout)
        });
        assert_eq!(outcome, "timeout");
        assert_eq!(pending.into_inner(), SUBMITTED);
    }

    #[test]
    fn gpu_frame_timing_accounts_for_extracted_rows_without_a_render_or_writer_slot() {
        let (jobs, receiver) = sync_channel(1);
        let clock = Clock::new();
        let mut timing = Timing {
            queries: None,
            period_ns: 0.,
            device_status: "not_initialized",
            backend: String::new(),
            timeline: RenderTimeline::new(clock, Arc::new(AtomicU64::new(0))),
            next_row: None,
            extracted: 0,
            submitted: 0,
            writer_full: 0,
            jobs,
        };
        for row in [0, 1, 1, 2, 3] {
            timing.observe_extract(row, Snapshot::test(row), 40);
        }
        assert_eq!(timing.extracted, 3);
        assert_eq!(timing.writer_full, 1);
        assert!(matches!(
            receiver.recv().unwrap(),
            Job::Skipped(1, "not_submitted", _)
        ));
        // Drop forwards the final extracted row and summary. Drain on a separate thread.
        let consumer = thread::spawn(move || {
            assert!(matches!(
                receiver.recv().unwrap(),
                Job::Skipped(3, "not_submitted", _)
            ));
            let Job::Finish(counts, render) = receiver.recv().unwrap() else {
                panic!("missing summary")
            };
            assert_eq!(counts["extracted"], 3);
            assert_eq!(counts["submitted"], 0);
            assert_eq!(counts["writer_full"], 1);
            assert_eq!(counts["shutdown_poll"], "not_attempted");
            assert!(render.last.is_some());
        });
        drop(timing);
        consumer.join().unwrap();
    }
}
