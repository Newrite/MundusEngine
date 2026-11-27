//! CPU marks for the opt-in terrain-flight timing stream.
use super::writer::Job;
use crate::route::TerrainFlightRoute;
use bevy::pbr::StaticMeshUploadStats;
use bevy::{app::MainScheduleOrder, ecs::schedule::ScheduleLabel, prelude::*};
use bevy::render::{Render, RenderApp, RenderSystems};
use std::{
    io::{self, Write},
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    time::Instant,
};

#[derive(ScheduleLabel, Clone, Debug, PartialEq, Eq, Hash)]
struct FlightAfterLast;

#[derive(Clone, Copy)]
pub(super) struct Clock(Instant);

impl Clock {
    pub(super) fn new() -> Self {
        Self(Instant::now())
    }

    fn at(self, instant: Instant) -> u64 {
        // Nanoseconds fit in u64 for centuries, including the entire process lifetime.
        instant.saturating_duration_since(self.0).as_nanos() as u64
    }

    pub(super) fn now(self) -> u64 {
        self.at(Instant::now())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    row: NonZeroU64,
    game_first: u64,
    recorded: u64,
    game_after_last: u64,
}

#[cfg(test)]
impl Snapshot {
    pub(super) fn test(row: u64) -> Option<Self> {
        Some(Self {
            row: NonZeroU64::new(row)?,
            game_first: 10,
            recorded: 20,
            game_after_last: 30,
        })
    }
}

#[derive(Resource)]
pub(super) struct GameTimeline {
    clock: Clock,
    first: Option<u64>,
    pub(super) snapshot: Option<Snapshot>,
    extracted_row: Arc<AtomicU64>,
    jobs: SyncSender<Job>,
    rows: u64,
    writer_dropped: u64,
}

impl GameTimeline {
    fn start(&mut self, at: u64) {
        self.first = Some(at);
    }

    fn finish(&mut self, row: u64, recorded: Option<Instant>, at: u64) {
        let (Some(first), Some(row), Some(recorded)) =
            (self.first.take(), NonZeroU64::new(row), recorded)
        else {
            return;
        };
        if self.snapshot.is_some_and(|old| old.row >= row) {
            return;
        }
        let recorded = self.clock.at(recorded);
        if !(first <= recorded && recorded <= at) {
            return;
        }
        if let Some(old) = self.take_unextracted()
            && self.jobs.try_send(Job::Frame(Frame::new(old))).is_err()
        {
            self.writer_dropped += 1;
        }
        self.snapshot = Some(Snapshot {
            row,
            game_first: first,
            recorded,
            game_after_last: at,
        });
        self.rows += 1;
        #[cfg(feature = "tracy")]
        trace_anchor("app", row.get(), at);
    }

    fn take_unextracted(&mut self) -> Option<Snapshot> {
        self.snapshot
            .take()
            .filter(|old| self.extracted_row.load(Ordering::Acquire) < old.row.get())
    }
}

impl Drop for GameTimeline {
    fn drop(&mut self) {
        let last = self.take_unextracted().map(Frame::new);
        // Shutdown only. The writer cannot depend on the world destruction order.
        let _ = self.jobs.send(Job::GameFinished(GameFinished {
            last,
            rows: self.rows,
            writer_dropped: self.writer_dropped,
        }));
    }
}

pub(super) fn install(
    app: &mut App,
    clock: Clock,
    extracted_row: Arc<AtomicU64>,
    jobs: SyncSender<Job>,
) {
    app.world_mut()
        .resource_mut::<MainScheduleOrder>()
        .insert_after(Last, FlightAfterLast);
    app.insert_resource(GameTimeline {
        clock,
        first: None,
        snapshot: None,
        extracted_row,
        jobs,
        rows: 0,
        writer_dropped: 0,
    })
    .add_systems(First, game_first)
    .add_systems(FlightAfterLast, game_after_last);

    if bevy::log::tracing::enabled!(target: "bevy_render::frame_preparation", bevy::log::Level::DEBUG) {
        use RenderSystems::{
            CreateViews, ExtractCommands, PhaseSort, Prepare, PrepareAssets, PrepareBindGroups,
            PrepareViews, Queue, Specialize,
        };
        app.sub_app_mut(RenderApp)
            .init_resource::<Preparation>()
            .add_systems(Render, (
                start_preparation.before(ExtractCommands),
                preparation_mark::<0>.after(ExtractCommands).before(PrepareAssets),
                preparation_mark::<1>.after(CreateViews).before(Specialize),
                preparation_mark::<2>.after(Specialize).before(PrepareViews),
                preparation_mark::<3>.after(PrepareViews).before(Queue),
                preparation_mark::<4>.after(Queue).before(PhaseSort),
                preparation_mark::<5>.after(PhaseSort).before(Prepare),
                preparation_mark::<6>.after(PrepareBindGroups).before(RenderSystems::Render),
                report_preparation.after(Prepare).after(bevy::pbr::PrepareDirectionalGpuScene)
                    .after(preparation_mark::<6>).before(RenderSystems::Render),
            ));
    }
}

#[derive(Default, Resource)]
struct Preparation {
    previous: Option<Instant>,
    elapsed: [u64; 7],
}

fn start_preparation(mut preparation: ResMut<Preparation>) {
    preparation.previous = Some(Instant::now());
}

fn preparation_mark<const INDEX: usize>(mut preparation: ResMut<Preparation>) {
    let now = Instant::now();
    if let Some(previous) = preparation.previous.replace(now) {
        preparation.elapsed[INDEX] = now.duration_since(previous).as_micros() as u64;
    }
}

fn report_preparation(
    frame: Res<bevy::diagnostic::FrameCount>,
    preparation: Res<Preparation>,
) {
    let [apply_us, asset_mesh_and_create_views_us, specialize_us, prepare_views_us, queue_us, phase_sort_us, prepare_resources_us] =
        preparation.elapsed;
    let before_render_us = preparation.previous.map_or(0, |at| at.elapsed().as_micros() as u64);
    debug!(target: "bevy_render::frame_preparation",
        frame = frame.0, apply_us, asset_mesh_and_create_views_us, specialize_us, prepare_views_us,
        queue_us, phase_sort_us, prepare_resources_us, before_render_us, "render preparation stages");
}

fn game_first(mut game: ResMut<GameTimeline>) {
    let at = game.clock.now();
    game.start(at);
}

fn game_after_last(route: Res<TerrainFlightRoute>, mut game: ResMut<GameTimeline>) {
    let at = game.clock.now();
    game.finish(route.recorded_rows(), route.recorded_at(), at);
}

#[cfg(feature = "tracy")]
pub(super) fn trace_anchor(stage: &'static str, row: u64, cpu_ns: u64) {
    if tracy_client::Client::is_connected()
        && let Some(client) = tracy_client::Client::running()
    {
        client.message(
            &format!("streaming.timeline stage={stage} row={row} cpu_ns={cpu_ns}"),
            0,
        );
    }
}

pub(super) struct RenderTimeline {
    pub(super) clock: Clock,
    extracted_row: Arc<AtomicU64>,
    pub(super) frame: Option<Frame>,
    last_seen: u64,
    counts: RenderCounts,
}

impl RenderTimeline {
    pub(super) fn new(clock: Clock, extracted_row: Arc<AtomicU64>) -> Self {
        Self {
            clock,
            extracted_row,
            frame: None,
            last_seen: 0,
            counts: RenderCounts::default(),
        }
    }

    /// Called after closing the previous extraction epoch, including repeat epochs.
    pub(super) fn extract(&mut self, row: u64, game: Option<Snapshot>, at: u64) -> bool {
        if row == 0 {
            self.counts.zero += 1;
            return false;
        }
        if row == self.last_seen {
            self.counts.repeated += 1;
            return false;
        }
        if row < self.last_seen {
            self.counts.mismatch += 1;
            return false;
        }
        self.last_seen = row;
        let Some(game) = game.filter(|game| game.row.get() == row && at >= game.game_after_last)
        else {
            self.counts.mismatch += 1;
            return false;
        };
        self.extracted_row.store(row, Ordering::Release);
        self.counts.extracted += 1;
        let mut frame = Frame::new(game);
        frame.extracted = Some(at);
        self.frame = Some(frame);
        true
    }

    pub(super) fn dropped(&mut self) {
        self.counts.writer_dropped += 1;
    }

    pub(super) fn finish(&mut self) -> RenderFinished {
        RenderFinished {
            last: self.frame.take(),
            counts: self.counts,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct RenderCounts {
    extracted: u64,
    zero: u64,
    repeated: u64,
    mismatch: u64,
    writer_dropped: u64,
}

pub(super) struct GameFinished {
    pub(super) last: Option<Frame>,
    rows: u64,
    writer_dropped: u64,
}

pub(super) struct RenderFinished {
    pub(super) last: Option<Frame>,
    counts: RenderCounts,
}

pub(super) struct Frame {
    game: Snapshot,
    extracted: Option<u64>,
    pub(super) render_before_extract_commands: Option<u64>,
    pub(super) graph_before_begin: Option<u64>,
    pub(super) graph_before_submit: Option<u64>,
    pub(super) graph_after_submit_set: Option<u64>,
    pub(super) render_after_post_cleanup: Option<u64>,
    pub(super) gpu_request: &'static str,
    pub(super) static_uploads: StaticMeshUploadStats,
    pub(super) shadows: Option<Box<super::shadows::Sample>>,
    pub(super) camera_geometry: Option<Box<super::camera_geometry::Sample>>,
    pub(super) c3_reuse: Option<Box<super::c3_reuse::Observation>>,
    pub(super) first_return: bool,
}

impl Frame {
    fn new(game: Snapshot) -> Self {
        Self {
            game,
            extracted: None,
            render_before_extract_commands: None,
            graph_before_begin: None,
            graph_before_submit: None,
            graph_after_submit_set: None,
            render_after_post_cleanup: None,
            gpu_request: "not_attempted",
            static_uploads: StaticMeshUploadStats::default(),
            shadows: None,
            camera_geometry: None,
            c3_reuse: None,
            first_return: false,
        }
    }

    pub(super) fn row(&self) -> u64 {
        self.game.row.get()
    }

    pub(super) fn extracted(&self) -> bool {
        self.extracted.is_some()
    }

    fn status(&self) -> &'static str {
        if self.extracted.is_none() {
            "not_extracted"
        } else if self.render_before_extract_commands.is_none() {
            "not_rendered"
        } else if self.graph_before_begin.is_none() {
            "no_render_graph"
        } else if self.graph_after_submit_set.is_none() {
            "no_graph_submit_mark"
        } else if self.render_after_post_cleanup.is_none() {
            "no_post_cleanup_mark"
        } else {
            "complete"
        }
    }

    pub(super) fn write(&self, csv: &mut impl Write, uploads: &mut impl Write) -> io::Result<()> {
        if self.extracted.is_some() {
            let stats = &self.static_uploads;
            if let Some(cpu) = stats.prepare_cpu {
                writeln!(
                    uploads,
                    "{},prepared,{},{},{},{},{},{},{},{},{},{},{}",
                    self.game.row,
                    cpu.as_nanos(),
                    stats.write_calls,
                    stats.instances,
                    stats.bytes,
                    stats.initial_bytes,
                    stats.page_range_bytes,
                    stats.mesh_source_bytes,
                    stats.material_source_bytes,
                    stats.other_source_bytes,
                    stats.unavailable_bytes,
                    stats.binding_key_bytes,
                )?;
            } else {
                writeln!(uploads, "{},prepare_unobserved,,,,,,,,,,,", self.game.row)?;
            }
        }
        write!(
            csv,
            "frame,{},{},{},{},{},{}",
            self.game.row,
            self.status(),
            self.gpu_request,
            self.game.game_first,
            self.game.recorded,
            self.game.game_after_last,
        )?;
        for mark in [
            self.extracted,
            self.render_before_extract_commands,
            self.graph_before_begin,
            self.graph_before_submit,
            self.graph_after_submit_set,
            self.render_after_post_cleanup,
        ] {
            write!(csv, ",")?;
            if let Some(at) = mark {
                write!(csv, "{at}")?;
            }
        }
        writeln!(csv, ",,,,,,,")
    }
}

pub(super) const HEADER: &str = "record_type,flight_row,render_status,gpu_request,\
    game_first_ns,route_record_ns,game_after_last_ns,extract_snapshot_ns,\
    render_before_extract_commands_ns,graph_before_begin_ns,graph_before_submit_ns,graph_after_submit_set_ns,\
    render_after_post_cleanup_ns,game_rows,extract_observed,extract_zero,extract_repeated,\
    extract_mismatch,game_writer_dropped,render_writer_dropped";

pub(super) const UPLOAD_HEADER: &str = "flight_row,status,static_prepare_cpu_ns,write_calls,\
    instances_written,bytes_written,initial_bytes,page_range_bytes,mesh_source_bytes,\
    material_source_bytes,other_source_bytes,unavailable_bytes,binding_key_bytes";

pub(super) fn write_summary(
    csv: &mut impl Write,
    game: GameFinished,
    render: RenderFinished,
) -> io::Result<()> {
    let counts = render.counts;
    writeln!(
        csv,
        "summary,,,,,,,,,,,,,{},{},{},{},{},{},{}",
        game.rows,
        counts.extracted,
        counts.zero,
        counts.repeated,
        counts.mismatch,
        game.writer_dropped,
        counts.writer_dropped,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc::sync_channel, time::Duration};

    #[test]
    fn timeline_copies_only_the_matching_game_snapshot_and_counts_repeats() {
        let clock = Clock::new();
        let (jobs, receiver) = sync_channel(4);
        let watermark = Arc::new(AtomicU64::new(0));
        let mut game = GameTimeline {
            clock,
            first: None,
            snapshot: None,
            extracted_row: watermark.clone(),
            jobs,
            rows: 0,
            writer_dropped: 0,
        };
        let mut render = RenderTimeline::new(clock, watermark);
        let record = |ns| clock.0 + Duration::from_nanos(ns);
        assert!(!render.extract(0, None, 10));
        game.start(20);
        game.finish(1, Some(record(30)), 40);
        assert!(render.extract(1, game.snapshot, 50));
        let mut frame = render.frame.take().unwrap();
        assert_eq!(frame.status(), "not_rendered");
        frame.render_before_extract_commands = Some(60);
        frame.graph_before_begin = Some(70);
        frame.graph_before_submit = Some(75);
        frame.graph_after_submit_set = Some(80);
        frame.render_after_post_cleanup = Some(90);
        assert_eq!(frame.status(), "complete");
        assert!(!render.extract(1, game.snapshot, 100));
        assert!(render.frame.is_none());

        // The next row is never extracted. It is retired with only its own game marks.
        game.start(110);
        game.finish(2, Some(record(120)), 130);
        game.start(140);
        game.finish(3, Some(record(150)), 160);
        let Job::Frame(missed) = receiver.try_recv().unwrap() else {
            panic!("missing unextracted row");
        };
        assert_eq!(missed.status(), "not_extracted");
        assert_eq!(missed.game.row.get(), 2);
        assert_eq!(missed.game.recorded, 120);
        assert!(render.extract(3, game.snapshot, 170));
        assert!(!render.extract(4, game.snapshot, 180));

        let mut csv = Vec::new();
        let mut uploads = Vec::new();
        frame.static_uploads = StaticMeshUploadStats {
            prepare_cpu: Some(Duration::from_nanos(12)),
            write_calls: 2,
            instances: 3,
            bytes: 528,
            mesh_source_bytes: 176,
            binding_key_bytes: 352,
            ..default()
        };
        frame.write(&mut csv, &mut uploads).unwrap();
        assert_eq!(uploads, b"1,prepared,12,2,3,528,0,0,176,0,0,0,352\n");
        let data = String::from_utf8(csv).unwrap();
        assert!(data.starts_with("frame,1,complete,not_attempted,20,30,40,50,60,70,75,80,90,"));
        assert_eq!(
            data.trim_end().split(',').count(),
            HEADER.split(',').count()
        );

        drop(game);
        let Job::GameFinished(game) = receiver.try_recv().unwrap() else {
            panic!("missing game closure");
        };
        assert!(game.last.is_none());
        let mut render = render.finish();
        let last = render.last.take().unwrap();
        let mut uploads = Vec::new();
        last.write(&mut io::sink(), &mut uploads).unwrap();
        let data = String::from_utf8(uploads).unwrap();
        assert!(data.starts_with("3,prepare_unobserved,"));
        assert_eq!(
            data.trim_end().split(',').count(),
            UPLOAD_HEADER.split(',').count()
        );
        let mut csv = Vec::new();
        write_summary(&mut csv, game, render).unwrap();
        let data = String::from_utf8(csv).unwrap();
        assert_eq!(
            data.trim_end().split(',').count(),
            HEADER.split(',').count()
        );
        assert!(data.trim_end().ends_with(",3,2,1,1,1,0,0"));
    }

    #[test]
    fn writer_keeps_the_unextracted_frame_in_either_shutdown_order() {
        for render_first in [false, true] {
            let clock = Clock::new();
            let (jobs, receiver) = sync_channel(4);
            let watermark = Arc::new(AtomicU64::new(0));
            let mut game = GameTimeline {
                clock,
                first: None,
                snapshot: None,
                extracted_row: watermark.clone(),
                jobs: jobs.clone(),
                rows: 0,
                writer_dropped: 0,
            };
            let mut render = RenderTimeline::new(clock, watermark);
            game.start(10);
            game.finish(1, Some(clock.0 + Duration::from_nanos(20)), 30);
            // A timestamp from an earlier Game frame must never be backfilled.
            game.start(40);
            game.finish(2, Some(clock.0 + Duration::from_nanos(20)), 60);
            let finish = Job::Finish(serde_json::json!({"extracted": 0}), render.finish());
            if render_first {
                assert!(jobs.try_send(finish).is_ok());
                drop(game);
            } else {
                drop(game);
                assert!(jobs.try_send(finish).is_ok());
            }
            let (mut gpu, mut summary, mut timeline) = (Vec::new(), Vec::new(), Vec::new());
            let mut uploads = Vec::new();
            super::super::writer::run(
                receiver,
                &mut gpu,
                &mut summary,
                &mut timeline,
                &mut uploads,
                None::<(io::Sink, Option<io::Sink>)>,
                None::<io::Sink>,
            )
            .unwrap();
            assert_eq!(
                String::from_utf8(uploads)
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>(),
                [UPLOAD_HEADER]
            );
            assert_eq!(
                gpu,
                b"flight_row,status,submitted,begin_tick,end_tick,period_ns\n"
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&summary).unwrap()["extracted"],
                0
            );
            let timeline = String::from_utf8(timeline).unwrap();
            let rows: Vec<_> = timeline.lines().collect();
            assert_eq!(rows.len(), 3);
            assert!(rows[1].starts_with("frame,1,not_extracted,not_attempted,10,20,30,"));
            assert!(rows[2].ends_with(",1,0,0,0,0,0,0"));
        }
    }
}
