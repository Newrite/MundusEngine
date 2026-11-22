//! Elapsed wall time between weak render-schedule probes on one extracted flight row.
use super::{Frame, Timing};
use bevy::{
    ecs::{schedule::ScheduleConfigs, system::ScheduleSystem},
    prelude::*,
    render::{Render, RenderApp, RenderSystems},
};
use std::io::{self, Write};

pub(super) const HEADER: &str = "flight_row,status,render_before_extract_commands_ns,\
    probe_prepare_meshes_ns,probe_create_views_ns,probe_specialize_ns,probe_prepare_views_ns,\
    probe_queue_ns,probe_phase_sort_ns,probe_prepare_ns,probe_render_ns,graph_before_begin_ns";

const COUNT: usize = 8;

#[derive(Default)]
pub(super) struct Marks {
    times: [u64; COUNT],
    count: usize,
    invalid: bool,
    pub(super) mesh_history: Option<bevy::pbr::MeshTransformHistorySample>,
}

pub(super) const MESH_HISTORY_HEADER: &str = "flight_row,status,render_frame,collector_ns,parallel_occupied,parallel_skipped,queued_occupied,queued_skipped,new_slots";

pub(super) fn write_mesh_history(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    if let Some(sample) = frame.phases.as_ref().and_then(|marks| marks.mesh_history) {
        writeln!(
            out,
            "{},observed,{},{},{},{},{},{},{}",
            frame.row(),
            sample.frame,
            sample.collect_elapsed.as_nanos(),
            sample.parallel_occupied,
            sample.parallel_skipped,
            sample.queued_occupied,
            sample.queued_skipped,
            sample.new_slots
        )
    } else {
        writeln!(out, "{},unobserved,,,,,,,", frame.row())
    }
}

pub(super) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp).add_systems(Render, probes());
}

fn probes() -> ScheduleConfigs<ScheduleSystem> {
    use RenderSystems::*;
    // These conflict with one another. Independent render work can run across a probe,
    // including PrepareAssets in the first intervals. No phase is made an exclusive barrier.
    (
        probe::<0>
            .after_weak(ExtractCommands)
            .before_weak(PrepareMeshes),
        probe::<1>
            .after_weak(PrepareMeshes)
            .before_weak(CreateViews),
        probe::<2>.after_weak(CreateViews).before_weak(Specialize),
        probe::<3>.after_weak(Specialize).before_weak(PrepareViews),
        probe::<4>.after_weak(PrepareViews).before_weak(Queue),
        probe::<5>.after_weak(Queue).before_weak(PhaseSort),
        probe::<6>.after_weak(PhaseSort).before_weak(Prepare),
        probe::<7>.after_weak(Prepare).before_weak(Render),
    )
        .chain_weak()
}

fn probe<const INDEX: usize>(mut timing: ResMut<Timing>) {
    let now = timing.timeline.clock.now();
    let pending = timing.next_row;
    if let Some(frame) = &mut timing.timeline.frame {
        record(frame, pending, INDEX, now);
    }
}

fn record(frame: &mut Frame, pending: Option<u64>, index: usize, now: u64) {
    let Some(start) = frame.render_before_extract_commands else {
        return;
    };
    if pending != Some(frame.row()) || frame.graph_before_begin.is_some() {
        return;
    }
    let marks = frame.phases.get_or_insert_with(Default::default);
    let previous = marks.count.checked_sub(1).map_or(start, |i| marks.times[i]);
    if marks.count != index || now < previous {
        marks.invalid = true;
        return;
    }
    marks.times[index] = now;
    marks.count += 1;
}

pub(super) fn write(frame: &Frame, out: &mut impl Write) -> io::Result<()> {
    let marks = frame.phases.as_deref();
    let status = match (
        frame.render_before_extract_commands,
        marks,
        frame.graph_before_begin,
    ) {
        (None, _, _) => "no_render_start",
        (_, Some(m), _) if m.invalid => "invalid_order",
        (_, _, None) => "no_graph_begin",
        (_, Some(m), Some(end)) if m.count == COUNT => {
            if end < m.times[COUNT - 1] {
                "invalid_order"
            } else {
                "complete"
            }
        }
        _ => "missing_probe",
    };
    write!(out, "{},{status}", frame.row())?;
    for t in std::iter::once(frame.render_before_extract_commands)
        .chain((0..COUNT).map(|i| marks.filter(|m| i < m.count).map(|m| m.times[i])))
        .chain(std::iter::once(frame.graph_before_begin))
    {
        write!(out, ",")?;
        if let Some(t) = t {
            write!(out, "{t}")?;
        }
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use super::super::{Clock, RenderTimeline, Snapshot};
    use super::*;
    use std::sync::{Arc, atomic::AtomicU64, mpsc::sync_channel};

    #[test]
    fn render_phase_timing_rejects_stale_missing_out_of_order_and_late_marks() {
        let mut timeline = RenderTimeline::new(Clock::new(), Arc::new(AtomicU64::new(0)));
        assert!(timeline.extract(12, Snapshot::test(12), 45));
        let frame = timeline.frame.as_mut().unwrap();
        frame.render_before_extract_commands = Some(50);
        record(frame, Some(11), 0, 51);
        assert!(frame.phases.is_none());
        let row = |frame: &Frame| {
            let mut bytes = Vec::new();
            write(frame, &mut bytes).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        frame.graph_before_begin = Some(80);
        record(frame, Some(12), 0, 81);
        assert!(row(frame).starts_with("12,missing_probe,50,"));
        frame.graph_before_begin = None;
        record(frame, Some(12), 1, 51);
        assert!(row(frame).starts_with("12,invalid_order,"));
        frame.phases = None;
        for index in 0..COUNT {
            record(frame, Some(12), index, 51 + index as u64 * 3);
        }
        frame.graph_before_begin = Some(71);
        assert!(row(frame).starts_with("12,invalid_order,"));
        frame.graph_before_begin = Some(80);
        record(frame, None, 0, 85);
        assert_eq!(row(frame), "12,complete,50,51,54,57,60,63,66,69,72,80\n");
    }

    #[test]
    fn render_phase_timing_probes_run_in_order_in_the_stock_headless_schedule() {
        let (jobs, _receiver) = sync_channel(8);
        let mut timing = Timing {
            queries: None,
            period_ns: 0.,
            device_status: "uninitialized",
            backend: String::new(),
            timeline: RenderTimeline::new(Clock::new(), Arc::new(AtomicU64::new(0))),
            next_row: None,
            extracted: 0,
            submitted: 0,
            writer_full: 0,
            jobs,
        };
        timing.observe_extract(9, Snapshot::test(9), 40);
        let mut world = World::new();
        world.insert_resource(timing);
        let mut schedule = Render::base_schedule();
        schedule.add_systems((
            super::super::render_before_extract_commands.before(RenderSystems::ExtractCommands),
            probes(),
            (|mut timing: ResMut<Timing>| {
                let now = timing.timeline.clock.now();
                timing.timeline.frame.as_mut().unwrap().graph_before_begin = Some(now);
            })
            .in_set(RenderSystems::Render),
        ));
        schedule.run(&mut world);
        let mut out = Vec::new();
        write(
            world.resource::<Timing>().timeline.frame.as_ref().unwrap(),
            &mut out,
        )
        .unwrap();
        let row = std::str::from_utf8(&out)
            .unwrap()
            .trim()
            .split(',')
            .collect::<Vec<_>>();
        assert_eq!(&row[..2], &["9", "complete"]);
        let t: Vec<u64> = row[2..].iter().map(|s| s.parse().unwrap()).collect();
        assert_eq!(
            t.windows(2).map(|w| w[1] - w[0]).sum::<u64>(),
            t[COUNT + 1] - t[0]
        );
    }
}
