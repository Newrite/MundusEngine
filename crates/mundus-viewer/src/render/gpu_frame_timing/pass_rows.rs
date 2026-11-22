//! Optional raw recorder spans for the exact extracted flight row.
use super::{Timing, extract_row};
use crate::route::TerrainFlightRoute;
use bevy::{
    prelude::*,
    render::{
        ExtractSchedule, RenderApp,
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RawGpuSpans, RenderDiagnosticsPlugin},
        renderer::{RenderGraph, RenderGraphSystems},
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
    serial: u64,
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
}

impl Ticket {
    fn complete(mut self, spans: RawGpuSpans) {
        if let Some(tag) = self.tag.take() {
            self.sink.send(tag, spans);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.sink.counts.inflight.fetch_sub(1, Relaxed);
        if let Some(tag) = self.tag.take() {
            self.sink.send(tag, status("pending_at_exit"));
        }
    }
}

#[derive(Resource)]
struct Capture {
    sink: Sink,
    serial: u64,
    extracted: Option<Tag>,
}

impl Capture {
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
    // One scratch byte per flight row on disk lets reordered callbacks and
    // failed queue offers be reconciled without retaining the flight in memory.
    let ledger = tempfile::tempfile_in(dir)?;
    let (tx, rx) = sync_channel(CAPACITY);
    let counts = Arc::new(Counts::default());
    let writer_counts = counts.clone();
    let worker = thread::Builder::new()
        .name("gpu-pass-rows".into())
        .spawn(move || write_stream(rx, csv, ledger, summary, &writer_counts))?;
    let owns_recorder = !app.is_plugin_added::<RenderDiagnosticsPlugin>();
    if owns_recorder {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    app.insert_resource(Expected(counts.clone()))
        .add_systems(Last, count_rows);
    app.sub_app_mut(RenderApp)
        .insert_resource(RawGpuPassSpans::new(owns_recorder))
        .insert_resource(Capture {
            sink: Sink { tx, counts },
            serial: 0,
            extracted: None,
        })
        .add_systems(ExtractSchedule, latch.after(extract_row))
        .add_systems(
            RenderGraph,
            submit
                .after(RenderGraphSystems::Submit)
                .before(RenderGraphSystems::Finish),
        );
    Ok(worker)
}

fn count_rows(route: Res<TerrainFlightRoute>, expected: Res<Expected>) {
    expected
        .0
        .last_flight_row
        .store(route.recorded_rows(), Relaxed);
}

fn latch(timing: Res<Timing>, mut capture: ResMut<Capture>) {
    capture.close_unsubmitted();
    capture.serial += 1;
    capture.extracted = timing
        .timeline
        .frame
        .as_ref()
        .filter(|frame| frame.extracted())
        .map(|f| Tag {
            row: f.row(),
            serial: capture.serial,
        });
}

fn submit(mut c: ResMut<Capture>, mut recorder: ResMut<DiagnosticsRecorder>) {
    let Some(tag) = c.extracted.take() else {
        return;
    };
    let counts = &c.sink.counts;
    if counts
        .inflight
        .try_update(Relaxed, Relaxed, |n| (n < CAPACITY).then_some(n + 1))
        .is_err()
    {
        counts.inflight_full.fetch_add(1, Relaxed);
        c.sink.send(tag, status("observer_inflight_limit"));
        return;
    }
    let ticket = Ticket {
        tag: Some(tag),
        sink: c.sink.clone(),
    };
    recorder.observe_submitted_gpu_spans(move |spans| ticket.complete(spans));
}

fn write_stream(
    rx: Receiver<Packet>,
    mut csv: impl Write,
    mut ledger: impl Read + Write + Seek,
    summary: impl Write,
    counts: &Counts,
) -> io::Result<()> {
    writeln!(
        csv,
        "flight_row,render_serial,record,status,ordinal,kind,path,begin_tick,end_tick,delta_tick,period_ns,elapsed_ns,span_count,omitted_spans"
    )?;
    let (mut frames, mut spans, mut max_row) = (0u64, 0u64, 0u64);
    let mut frame_status_counts = BTreeMap::<&'static str, u64>::new();
    let mut span_status_counts = BTreeMap::<&'static str, u64>::new();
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
        writeln!(
            csv,
            "{},{},frame,{},,,,,,,{},,{},{}",
            tag.row,
            tag.serial,
            frame_status,
            result.period_ns,
            result.spans.len(),
            result.omitted
        )?;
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
            writeln!(csv)?;
        }
    }
    let expected = counts.last_flight_row.load(Relaxed).max(max_row);
    ledger.seek(SeekFrom::Start(0))?;
    let mut ledger = BufReader::new(ledger);
    let mut gaps = 0u64;
    for row in 1..=expected {
        let mut flag = [0];
        if ledger.read(&mut flag)? == 0 || flag[0] == 0 {
            writeln!(csv, "{row},,frame,observation_gap,,,,,,,,,,")?;
            gaps += 1;
        }
    }
    csv.flush()?;
    frame_status_counts.insert("observation_gap", gaps);
    serde_json::to_writer_pretty(
        summary,
        &serde_json::json!({
            "expected_rows":expected,"reported_frames":frames,"spans":spans,"observation_gaps":gaps,
            "frame_status_counts":frame_status_counts,"span_status_counts":span_status_counts,"omitted_spans":omitted_spans,
            "writer_offers_lost":counts.writer_full.load(Relaxed),"inflight_limit":counts.inflight_full.load(Relaxed),
            "inflight_capacity":CAPACITY,"writer_frame_queue_capacity":CAPACITY,"ordinal":"recorder close order within one submission",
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
                    ordinal,
                    path: "view/opaque".into(),
                    kind: "render",
                    begin: Some(tick),
                    end: Some(tick + 3),
                    status: "ok",
                })
                .collect();
            tx.send(Packet(
                Tag { row, serial },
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
        write_stream(rx, &mut csv, Cursor::new(Vec::new()), &mut summary, &counts).unwrap();
        let csv = String::from_utf8(csv).unwrap();
        let rows = csv
            .lines()
            .skip(1)
            .map(|l| l.split(',').collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert!(rows.iter().all(|r| r.len() == 14));
        assert_eq!(&rows[0][..4], &["3", "41", "frame", "mapped"]);
        assert_eq!(&rows[3][..4], &["1", "39", "frame", "mapped"]);
        assert_eq!(&rows[1][4..7], &["0", "render", "\"render/view/opaque\""]);
        assert_eq!(&rows[2][4..7], &["1", "render", "\"render/view/opaque\""]);
        assert_eq!(rows[1][7], tick.to_string());
        assert_eq!(rows[1][8], (tick + 3).to_string());
        assert_eq!(&rows[1][9..12], &["3", "0.5", "1.5"]);
        assert_eq!(&rows[6][..4], &["2", "", "frame", "observation_gap"]);
        assert_eq!(&rows[7][..4], &["4", "", "frame", "observation_gap"]);
        let json: serde_json::Value = serde_json::from_slice(&summary).unwrap();
        assert_eq!(json["reported_frames"], 2);
        assert_eq!(json["observation_gaps"], 2);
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
            tag: Some(Tag { row: 2, serial: 5 }),
            sink: sink.clone(),
        });
        sink.send(Tag { row: 3, serial: 6 }, status("not_submitted"));
        let Packet(tag, p) = rx.recv().unwrap();
        assert_eq!((tag.row, tag.serial, p.status), (2, 5, "pending_at_exit"));
        assert_eq!(counts.inflight.load(Relaxed), 0);
        assert_eq!(counts.writer_full.load(Relaxed), 1);
    }
}
