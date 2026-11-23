//! Optional raw recorder spans for the exact extracted flight row.
use super::{Timing, extract_row};
use crate::{
    render::shared_updates::TileEnvelopeCalibration, route::TerrainFlightRoute,
    rtgi::timing::Frame as RtgiFrame,
};
use bevy::{
    diagnostic::FrameCount,
    pbr::AtmosphereLutCounts,
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RawGpuSpans, RenderDiagnosticsPlugin},
        renderer::{
            PendingCommandBuffers, PendingSubmitBoundary, QueueSubmitSnapshot, RenderGraph,
            RenderGraphSystems, RenderQueue,
        },
    },
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

mod lighting;
pub(crate) mod memory;
mod views;
pub(crate) use views::install as install_view_tags;

const CAPACITY: usize = 8;

#[derive(Default)]
struct Counts {
    last_flight_row: AtomicU64,
    inflight: AtomicUsize,
    inflight_full: AtomicU64,
    writer_full: AtomicU64,
}

#[derive(Resource)]
struct Expected(Arc<Counts>);

#[derive(Clone, Copy)]
struct Tag {
    row: u64,
    app_frame: u32,
    serial: u64,
    environment_actions: [&'static str; 2],
    rtgi: RtgiFrame,
    luts: AtmosphereLutCounts,
    submission: Result<QueueSubmitSnapshot, &'static str>,
}

struct Packet(Tag, RawGpuSpans);

#[derive(Clone)]
struct Sink {
    tx: SyncSender<Packet>,
    counts: Arc<Counts>,
}

fn status(reason: &'static str) -> RawGpuSpans {
    RawGpuSpans {
        status: reason,
        period_ns: 0.0,
        omitted: 0,
        spans: Vec::new(),
    }
}

impl Sink {
    fn send(&self, tag: Tag, spans: RawGpuSpans) {
        if self.tx.try_send(Packet(tag, spans)).is_err() {
            self.counts.writer_full.fetch_add(1, Relaxed);
        }
    }
}

// The callback belongs to one submitted Bevy FrameData. Destruction before its
// map is consumed is a terminal observation, including on normal route exit.
struct Ticket {
    tag: Option<Tag>,
    sink: Sink,
    tiles: Option<TileEnvelopeCalibration>,
}

impl Ticket {
    fn complete(mut self, spans: RawGpuSpans) {
        if let Some(tag) = self.tag.take() {
            if let Some(tiles) = &self.tiles {
                tiles.observe(tag.app_frame, tag.submission, Some(&spans));
            }
            self.sink.send(tag, spans);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.sink.counts.inflight.fetch_sub(1, Relaxed);
        if let Some(tag) = self.tag.take() {
            if let Some(tiles) = &self.tiles {
                tiles.observe(tag.app_frame, tag.submission, None);
            }
            self.sink.send(tag, status("pending_at_exit"));
        }
    }
}

#[derive(Resource)]
struct Capture {
    sink: Sink,
    serial: u64,
    extracted: Option<Tag>,
    at_extract: Option<PendingSubmitBoundary>,
    before_submit: Option<PendingSubmitBoundary>,
}

impl Capture {
    fn submission(
        &self,
        queue: &RenderQueue,
        pending: &PendingCommandBuffers,
    ) -> Result<QueueSubmitSnapshot, &'static str> {
        PendingSubmitBoundary::submitted_batch(
            self.at_extract,
            self.before_submit,
            PendingSubmitBoundary::snapshot(queue, pending),
        )
    }

    fn close_unsubmitted(&mut self) {
        if let Some(tag) = self.extracted.take() {
            self.sink.send(tag, status("not_submitted"));
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.close_unsubmitted();
    }
}

pub(crate) fn install(app: &mut App, dir: &Path) -> io::Result<JoinHandle<io::Result<()>>> {
    let csv = BufWriter::new(File::create(dir.join("gpu_pass_rows.csv"))?);
    let summary = File::create(dir.join("gpu_pass_rows_summary.json"))?;
    let view_csv = BufWriter::new(File::create(dir.join("gpu_view_rows.csv"))?);
    // One scratch byte per flight row on disk lets reordered callbacks and
    // failed queue offers be reconciled without retaining the flight in memory.
    let ledger = tempfile::tempfile_in(dir)?;
    let (tx, rx) = sync_channel(CAPACITY);
    let counts = Arc::new(Counts::default());
    let writer_counts = counts.clone();
    let worker = thread::Builder::new()
        .name("gpu-pass-rows".into())
        .spawn(move || write_stream(rx, csv, ledger, summary, &writer_counts, view_csv))?;
    let owns_recorder = !app.is_plugin_added::<RenderDiagnosticsPlugin>();
    if owns_recorder {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    app.insert_resource(Expected(counts.clone()))
        .add_systems(Last, count_rows);
    let rtgi = RtgiFrame::for_app(app);
    views::install(app.sub_app_mut(RenderApp));
    app.sub_app_mut(RenderApp)
        .insert_resource(RawGpuPassSpans::new(owns_recorder))
        .insert_resource(rtgi)
        .init_resource::<AtmosphereLutCounts>()
        .insert_resource(Capture {
            sink: Sink { tx, counts },
            serial: 0,
            extracted: None,
            at_extract: None,
            before_submit: None,
        })
        .add_systems(ExtractSchedule, latch.after(extract_row))
        .add_systems(
            RenderGraph,
            (
                before_submit
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                submit
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
            ),
        );
    Ok(worker)
}

fn count_rows(route: Res<TerrainFlightRoute>, expected: Res<Expected>) {
    expected
        .0
        .last_flight_row
        .store(route.recorded_rows(), Relaxed);
}

fn latch(
    app_frame: Extract<Res<FrameCount>>,
    timing: Res<Timing>,
    mut capture: ResMut<Capture>,
    mut rtgi: ResMut<RtgiFrame>,
    mut luts: ResMut<AtmosphereLutCounts>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    rtgi.reset();
    *luts = AtmosphereLutCounts::default();
    capture.close_unsubmitted();
    capture.serial += 1;
    capture.before_submit = None;
    capture.at_extract = Some(PendingSubmitBoundary::observe(&mut queue, &mut pending));
    capture.extracted = timing
        .timeline
        .frame
        .as_ref()
        .filter(|frame| frame.extracted())
        .map(|f| Tag {
            row: f.row(),
            app_frame: app_frame.0,
            serial: capture.serial,
            rtgi: RtgiFrame::default(),
            luts: AtmosphereLutCounts::default(),
            environment_actions: ["unobserved"; 2],
            submission: Err("not_submitted"),
        });
}

fn before_submit(
    mut c: ResMut<Capture>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    c.before_submit = PendingSubmitBoundary::snapshot(&queue, &pending);
}

fn submit(
    mut c: ResMut<Capture>,
    mut recorder: ResMut<DiagnosticsRecorder>,
    reuse: Option<Res<bevy::pbr::AtmosphereEnvironmentReuse>>,
    rtgi: Res<RtgiFrame>,
    luts: Res<AtmosphereLutCounts>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    tiles: Option<Res<TileEnvelopeCalibration>>,
) {
    let Some(mut tag) = c.extracted.take() else {
        return;
    };
    tag.rtgi = *rtgi;
    tag.luts = *luts;
    tag.environment_actions = reuse
        .as_deref()
        .map_or(["disabled"; 2], |cache| cache.actions());
    tag.submission = c.submission(&queue, &pending);
    let counts = &c.sink.counts;
    if counts
        .inflight
        .try_update(Relaxed, Relaxed, |n| (n < CAPACITY).then_some(n + 1))
        .is_err()
    {
        counts.inflight_full.fetch_add(1, Relaxed);
        if let Some(tiles) = tiles.as_deref() {
            tiles.observe(tag.app_frame, tag.submission, None);
        }
        c.sink.send(tag, status("observer_inflight_limit"));
        return;
    }
    let ticket = Ticket {
        tag: Some(tag),
        sink: c.sink.clone(),
        tiles: tiles.as_deref().cloned(),
    };
    recorder.observe_submitted_gpu_spans(move |spans| ticket.complete(spans));
}

fn write_stream(
    rx: Receiver<Packet>,
    mut csv: impl Write,
    mut ledger: impl Read + Write + Seek,
    summary: impl Write,
    counts: &Counts,
    mut view_csv: impl Write,
) -> io::Result<()> {
    views::header(&mut view_csv)?;
    writeln!(
        csv,
        "flight_row,render_serial,record,status,ordinal,kind,path,begin_tick,end_tick,delta_tick,period_ns,elapsed_ns,span_count,omitted_spans,queue_id,submission_id,submission_status,pending_owner,environment_filter_status,environment_filter_union_ticks,environment_capture_action,environment_filter_action,job_id,rtgi_status,rtgi_command_union_ticks,rtgi_environment_status,rtgi_environment_union_ticks,rtgi_expected_spans,rtgi_range_upload_bytes,atmosphere_lut_status,atmosphere_lut_union_ticks,atmosphere_lut_views,atmosphere_lut_ready,transmittance_lut_dispatches,multiscattering_lut_dispatches,sky_view_lut_dispatches,aerial_view_lut_dispatches,rtgi_atlas_count,rtgi_atlas_resident_bytes,rtgi_atlas_prepared_job,rtgi_atlas_texture,rtgi_atlas_view,rtgi_atlas_prepared_bytes,rtgi_atlas_clear_method,rtgi_atlas_clear_bytes,rtgi_atlas_clear_job,rtgi_atlas_clear_texture,rtgi_atlas_clear_view,app_frame"
    )?;
    let (mut frames, mut spans, mut max_row) = (0u64, 0u64, 0u64);
    let mut frame_status_counts = BTreeMap::<&'static str, u64>::new();
    let mut span_status_counts = BTreeMap::<&'static str, u64>::new();
    let mut submission_counts = BTreeMap::<&'static str, u64>::new();
    let mut environment_counts = BTreeMap::<&'static str, u64>::new();
    let mut rtgi_counts = BTreeMap::<&'static str, u64>::new();
    let mut combined_counts = BTreeMap::<&'static str, u64>::new();
    let mut capture_actions = BTreeMap::<&'static str, u64>::new();
    let mut filter_actions = BTreeMap::<&'static str, u64>::new();
    let mut lut_status_counts = BTreeMap::<&'static str, u64>::new();
    let mut omitted_spans = 0u64;
    for Packet(tag, result) in rx {
        ledger.seek(SeekFrom::Start(tag.row - 1))?;
        ledger.write_all(&[1])?;
        frames += 1;
        max_row = max_row.max(tag.row);
        let frame_status = match result.status {
            "mapped" if result.omitted > 0 => "partial_span_limit",
            "mapped" if result.spans.is_empty() => "empty_recording",
            "mapped" if result.spans.iter().all(|span| span.status != "ok") => "no_valid_gpu_spans",
            "mapped" if result.spans.iter().any(|span| span.status != "ok") => "partial_timestamps",
            s => s,
        };
        *frame_status_counts.entry(frame_status).or_default() += 1;
        omitted_spans += result.omitted as u64;
        let luts = lighting::atmosphere_ticks(&result, tag.submission.is_ok(), tag.luts);
        let lut_status = luts.err().unwrap_or("ok");
        *lut_status_counts.entry(lut_status).or_default() += 1;
        let environment = lighting::environment_ticks(&result, tag.submission.is_ok());
        views::emit(&mut view_csv, tag, &result)?;
        let (queue_id, submission_id, submit_status) = match tag.submission {
            Ok(observed) => (
                observed.queue_id.to_string(),
                observed.submitted.to_string(),
                "confirmed",
            ),
            Err(reason) => (String::new(), String::new(), reason),
        };
        let times = lighting::rtgi_ticks(
            &result,
            tag.submission.is_ok(),
            tag.rtgi,
            tag.environment_actions[1],
        );
        let rtgi = times.map(|(rtgi, _)| rtgi);
        let combined = times.and_then(|(_, combined)| combined);
        let rtgi_status = rtgi.err().unwrap_or("ok");
        let combined_status = combined.err().unwrap_or("ok");
        *rtgi_counts.entry(rtgi_status).or_default() += 1;
        *combined_counts.entry(combined_status).or_default() += 1;
        let environment_status = environment.as_ref().err().copied().unwrap_or("ok");
        *submission_counts.entry(submit_status).or_default() += 1;
        *environment_counts.entry(environment_status).or_default() += 1;
        *capture_actions
            .entry(tag.environment_actions[0])
            .or_default() += 1;
        *filter_actions
            .entry(tag.environment_actions[1])
            .or_default() += 1;
        write!(
            csv,
            "{},{},frame,{},,,,,,,{},,{},{},{queue_id},{submission_id},{submit_status},,{},{},{},{},,{rtgi_status},{},{combined_status},{},{},{}",
            tag.row,
            tag.serial,
            frame_status,
            result.period_ns,
            result.spans.len(),
            result.omitted,
            environment_status,
            environment
                .ok()
                .map(|ticks| ticks.to_string())
                .unwrap_or_default(),
            tag.environment_actions[0],
            tag.environment_actions[1],
            rtgi.ok().map(|v| v.to_string()).unwrap_or_default(),
            combined.ok().map(|v| v.to_string()).unwrap_or_default(),
            tag.rtgi
                .update_seen
                .then(|| tag.rtgi.expected.iter().sum::<u32>().to_string())
                .unwrap_or_default(),
            tag.rtgi
                .update_seen
                .then(|| tag.rtgi.range_upload_bytes.to_string())
                .unwrap_or_default(),
        )?;
        write!(
            csv,
            ",{lut_status},{}",
            luts.ok().map(|n| n.to_string()).unwrap_or_default()
        )?;
        if tag.submission.is_ok() {
            write!(csv, ",{},{}", tag.luts.views, tag.luts.ready)?;
            for n in tag.luts.dispatched {
                write!(csv, ",{n}")?;
            }
        } else {
            write!(csv, ",,,,,,")?;
        }
        if tag.rtgi.enabled && tag.rtgi.update_seen {
            write!(csv, ",{},{}", tag.rtgi.atlas_count, tag.rtgi.atlas_bytes)?;
            if let Some(p) = tag.rtgi.atlas_prepared {
                write!(csv, ",{},{},{},{}", p.job, p.texture, p.view, p.bytes)?;
            } else {
                write!(csv, ",,,,")?;
            }
            if let Some((p, method)) = tag.rtgi.atlas_clear {
                writeln!(
                    csv,
                    ",{method},{},{},{},{},{}",
                    p.bytes, p.job, p.texture, p.view, tag.app_frame
                )?;
            } else {
                writeln!(csv, ",,0,,,,{}", tag.app_frame)?;
            }
        } else {
            writeln!(csv, ",,,,,,,,,,,,{}", tag.app_frame)?;
        }
        for span in result.spans {
            spans += 1;
            *span_status_counts.entry(span.status).or_default() += 1;
            write!(
                csv,
                "{},{},span,{},{},{},\"render/{}\",",
                tag.row,
                tag.serial,
                span.status,
                span.ordinal,
                span.kind,
                span.path.replace('"', "\"\"")
            )?;
            if let Some(b) = span.begin {
                write!(csv, "{b}")?;
            }
            write!(csv, ",")?;
            if let Some(e) = span.end {
                write!(csv, "{e}")?;
            }
            write!(csv, ",")?;
            if let Some(ticks) = span
                .begin
                .zip(span.end)
                .and_then(|(b, e)| e.checked_sub(b))
                .filter(|_| span.status == "ok")
            {
                write!(
                    csv,
                    "{ticks},{},{},,",
                    result.period_ns,
                    ticks as f64 * f64::from(result.period_ns)
                )?;
            } else {
                write!(csv, ",{},,,", result.period_ns)?;
            }
            if let Some(owner) = span.pending_owner {
                write!(csv, ",{queue_id},{submission_id},{submit_status},")?;
                write!(csv, "\"{}\",,", owner.replace('"', "\"\""))?;
            } else {
                write!(csv, ",,,unattributed,,,")?;
            }
            writeln!(
                csv,
                ",,,{},,,,,,,,,,,,,,,,,,,,,,,,,,",
                span.job_id.map(|v| v.to_string()).unwrap_or_default()
            )?;
        }
    }
    let expected = counts.last_flight_row.load(Relaxed).max(max_row);
    ledger.seek(SeekFrom::Start(0))?;
    let mut ledger = BufReader::new(ledger);
    let mut gaps = 0u64;
    for row in 1..=expected {
        let mut flag = [0];
        if ledger.read(&mut flag)? == 0 || flag[0] == 0 {
            writeln!(
                csv,
                "{row},,frame,observation_gap,,,,,,,,,,,,,missing_submit_boundary,,unobserved,,unobserved,unobserved,,unobserved,,unobserved,,,,unobserved,,,,,,,,,,,,,,,,,,,"
            )?;
            gaps += 1;
        }
    }
    csv.flush()?;
    *lut_status_counts.entry("unobserved").or_default() += gaps;
    view_csv.flush()?;
    frame_status_counts.insert("observation_gap", gaps);
    *submission_counts
        .entry("missing_submit_boundary")
        .or_default() += gaps;
    *environment_counts.entry("unobserved").or_default() += gaps;
    *capture_actions.entry("unobserved").or_default() += gaps;
    *filter_actions.entry("unobserved").or_default() += gaps;
    *rtgi_counts.entry("unobserved").or_default() += gaps;
    *combined_counts.entry("unobserved").or_default() += gaps;
    serde_json::to_writer_pretty(
        summary,
        &serde_json::json!({
            "expected_rows":expected,"reported_frames":frames,"spans":spans,"observation_gaps":gaps,
            "frame_status_counts":frame_status_counts,"span_status_counts":span_status_counts,"omitted_spans":omitted_spans,
            "writer_offers_lost":counts.writer_full.load(Relaxed),"inflight_limit":counts.inflight_full.load(Relaxed),
            "inflight_capacity":CAPACITY,"writer_frame_queue_capacity":CAPACITY,"ordinal":"recorder close order within one recorder frame",
            "environment_capture_actions":capture_actions,"environment_filter_actions":filter_actions,
            "submission_status_counts":submission_counts,"environment_filter_status_counts":environment_counts,
            "submission_scope":"returned calls through the observed RenderApp RenderQueue; IDs local to this capture and queue; attribution requires one nonempty pending drain and one submit in the graph submit set, with no earlier drain since extraction",
            "environment_scope":"union of explicitly owned environment_map_filter intervals on that submission; zero means no tagged environment passes in a complete recording; other lighting, direct queue writes and readbacks remain uncovered",
            "rtgi_status_counts":rtgi_counts,"rtgi_environment_status_counts":combined_counts,
            "rtgi_scope":"job-tagged graph encoder intervals for BLAS groups, TLAS, trace, timestamp and receipt transfers and atlas initialization/retirement; queue.write_buffer range uploads have byte counts only; buffer initialization, CPU build and map callbacks, raster sampling, dynamic memory and other queues remain uncovered",
            "rtgi_atlas_scope":"observed prepared RTGI allocations still matching RenderAssets texture identities at graph update; bytes from logical RGBA16F extent, no host zero upload. Prepared job/texture/view are first-observed physical identities. Clear bytes count encoded whole-volume writes; elapsed needs confirmed rtgi_atlas_init. Driver backing, padding, hidden initialization and GPU resources retained after removal from RenderAssets are outside this census",
            "rtgi_environment_scope":"interval union of those RTGI commands and explicitly tagged pre-graph environment filtering on the same confirmed queue and submission",
            "atmosphere_lut_status_counts":lut_status_counts,
            "atmosphere_lut_scope":"four atmosphere_lut dispatch scopes on the confirmed queue and submission; zero requires a complete timestamp recording and at least one ready producer visit matching each dispatch count",
            "time_scope":"nested spans overlap; duplicate paths are distinct; no inferred camera identity"
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::render::diagnostic::RawGpuSpan;
    use std::io::Cursor;

    #[test]
    fn reversed_readbacks_keep_raw_ticks_duplicate_paths_and_missing_rows() {
        let (tx, rx) = sync_channel(CAPACITY);
        let counts = Counts::default();
        counts.last_flight_row.store(4, Relaxed);
        let tick = (1u64 << 61) + 17;
        for (row, serial) in [(3, 41), (1, 39)] {
            let spans = (0..2)
                .map(|ordinal| RawGpuSpan {
                    view: None,
                    ordinal,
                    job_id: None,
                    pending_owner: Some("environment_map_filter"),
                    path: "view/opaque".into(),
                    kind: "render",
                    begin: Some(tick),
                    end: Some(tick + 3),
                    status: "ok",
                })
                .collect();
            tx.send(Packet(
                Tag {
                    row,
                    app_frame: 500 + row as u32,
                    serial,
                    rtgi: RtgiFrame::default(),
                    luts: AtmosphereLutCounts::default(),
                    environment_actions: ["encoded", "reused"],
                    submission: Ok(QueueSubmitSnapshot {
                        queue_id: 3,
                        submitted: serial + 12,
                    }),
                },
                RawGpuSpans {
                    status: "mapped",
                    period_ns: 0.5,
                    omitted: 0,
                    spans,
                },
            ))
            .unwrap();
        }
        drop(tx);
        let (mut csv, mut summary) = (Vec::new(), Vec::new());
        write_stream(
            rx,
            &mut csv,
            Cursor::new(Vec::new()),
            &mut summary,
            &counts,
            io::sink(),
        )
        .unwrap();
        let csv = String::from_utf8(csv).unwrap();
        let rows = csv
            .lines()
            .skip(1)
            .map(|l| l.split(',').collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert!(rows.iter().all(|r| r.len() == 49));
        assert_eq!([rows[0][48], rows[3][48]], ["503", "501"]);
        assert!([1, 2, 4, 5, 6, 7].iter().all(|&i| rows[i][48].is_empty()));
        assert_eq!(&rows[0][..4], &["3", "41", "frame", "mapped"]);
        assert_eq!(&rows[3][..4], &["1", "39", "frame", "mapped"]);
        assert_eq!(
            &rows[0][29..37],
            &["lut_view_unobserved", "", "0", "0", "0", "0", "0", "0"]
        );
        assert_eq!(
            &rows[6][29..37],
            &["unobserved", "", "", "", "", "", "", ""]
        );
        assert_eq!(&rows[0][20..22], &["encoded", "reused"]);
        assert_eq!(
            &rows[0][22..29],
            &["", "rtgi_disabled", "", "rtgi_disabled", "", "", ""]
        );
        assert_eq!(
            &rows[6][22..29],
            &["", "unobserved", "", "unobserved", "", "", ""]
        );
        assert_eq!(&rows[1][4..7], &["0", "render", "\"render/view/opaque\""]);
        assert_eq!(&rows[2][4..7], &["1", "render", "\"render/view/opaque\""]);
        assert_eq!(rows[1][7], tick.to_string());
        assert_eq!(rows[1][8], (tick + 3).to_string());
        assert_eq!(&rows[1][9..12], &["3", "0.5", "1.5"]);
        assert_eq!(&rows[0][14..20], &["3", "53", "confirmed", "", "ok", "3"]);
        assert_eq!(
            &rows[1][14..18],
            &["3", "53", "confirmed", "\"environment_map_filter\""]
        );
        assert_eq!(&rows[6][..4], &["2", "", "frame", "observation_gap"]);
        assert_eq!(&rows[7][..4], &["4", "", "frame", "observation_gap"]);
        let json: serde_json::Value = serde_json::from_slice(&summary).unwrap();
        assert_eq!(json["reported_frames"], 2);
        assert_eq!(json["environment_capture_actions"]["encoded"], 2);
        assert_eq!(json["environment_filter_actions"]["reused"], 2);
        assert_eq!(json["environment_filter_status_counts"]["unobserved"], 2);
        assert_eq!(json["submission_status_counts"]["confirmed"], 2);
        assert_eq!(json["observation_gaps"], 2);
    }

    #[test]
    fn writer_keeps_job_generation_and_actual_submission_with_unioned_frame_rows() {
        use crate::rtgi::timing::Stage;
        let (tx, rx) = sync_channel(1);
        let mut frame = RtgiFrame {
            enabled: true,
            update_seen: true,
            range_upload_bytes: 8,
            atlas_count: 1,
            atlas_bytes: 5184,
            atlas_prepared: Some(crate::rtgi::timing::AtlasAllocation {
                job: 42,
                texture: 18,
                view: 19,
                bytes: 5184,
            }),
            ..Default::default()
        };
        frame.expected[Stage::Trace as usize] = 1;
        let spans = [
            (Some(Stage::Trace.label()), Some(42), 20, 50),
            (Some("environment_map_filter"), None, 10, 30),
        ]
        .map(|(pending_owner, job_id, b, e)| RawGpuSpan {
            view: None,
            ordinal: 0,
            pending_owner,
            job_id,
            path: "owned".into(),
            kind: "encoder",
            begin: Some(b),
            end: Some(e),
            status: "ok",
        })
        .into();
        tx.send(Packet(
            Tag {
                row: 1,
                app_frame: 76,
                serial: 5,
                environment_actions: ["encoded", "encoded"],
                rtgi: frame,
                luts: AtmosphereLutCounts::default(),
                submission: Ok(QueueSubmitSnapshot {
                    queue_id: 2,
                    submitted: 91,
                }),
            },
            RawGpuSpans {
                status: "mapped",
                period_ns: 1.,
                omitted: 0,
                spans,
            },
        ))
        .unwrap();
        drop(tx);
        let (mut csv, mut summary) = (Vec::new(), Vec::new());
        write_stream(
            rx,
            &mut csv,
            Cursor::new(Vec::new()),
            &mut summary,
            &Counts::default(),
            io::sink(),
        )
        .unwrap();
        let csv = String::from_utf8(csv).unwrap();
        let rows = csv
            .lines()
            .map(|l| l.split(',').collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert!(rows.iter().all(|r| r.len() == 49));
        assert_eq!(rows[1][48], "76");
        assert_eq!(&rows[1][22..29], &["", "ok", "30", "ok", "40", "1", "8"]);
        assert_eq!(
            &rows[2][14..18],
            &["2", "91", "confirmed", "\"rtgi_trace\""]
        );
        assert_eq!(rows[2][22], "42");
        assert_eq!(
            &rows[1][37..45],
            &["1", "5184", "42", "18", "19", "5184", "", "0"]
        );
        assert_eq!(rows[3][22], "");
    }

    #[test]
    fn terminal_ticket_and_nonblocking_queue_loss_are_accounted_separately() {
        let (tx, rx) = sync_channel(1);
        let counts = Arc::new(Counts::default());
        let sink = Sink {
            tx,
            counts: counts.clone(),
        };
        counts.inflight.store(1, Relaxed);
        drop(Ticket {
            tag: Some(Tag {
                row: 2,
                app_frame: 105,
                serial: 5,
                rtgi: RtgiFrame::default(),
                luts: AtmosphereLutCounts::default(),
                environment_actions: ["unobserved"; 2],
                submission: Err("not_submitted"),
            }),
            sink: sink.clone(),
            tiles: None,
        });
        sink.send(
            Tag {
                row: 3,
                app_frame: 106,
                serial: 6,
                rtgi: RtgiFrame::default(),
                luts: AtmosphereLutCounts::default(),
                environment_actions: ["unobserved"; 2],
                submission: Err("not_submitted"),
            },
            status("not_submitted"),
        );
        let Packet(tag, p) = rx.recv().unwrap();
        assert_eq!((tag.row, tag.serial, p.status), (2, 5, "pending_at_exit"));
        assert_eq!(counts.inflight.load(Relaxed), 0);
        assert_eq!(counts.writer_full.load(Relaxed), 1);
    }
}
