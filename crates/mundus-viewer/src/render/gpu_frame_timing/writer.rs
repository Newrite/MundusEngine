use super::timeline::{self, Frame, GameFinished, RenderFinished};
use super::{ENCODING, FREE, MAP_ERROR, MAPPED, RING_SLOTS, SUBMITTED, Slot};
use std::{
    io::{self, Write},
    sync::{atomic::Ordering, mpsc::Receiver},
};

pub(super) enum Job {
    Skipped(u64, &'static str, f32),
    Pending(u64, Slot, f32),
    Frame(Frame),
    GameFinished(GameFinished),
    Finish(serde_json::Value, RenderFinished),
}

struct Sample {
    row: u64,
    slot: Slot,
    period: f32,
}

impl Sample {
    fn write_if_ready(&self, csv: &mut impl Write, closing: bool) -> io::Result<bool> {
        let state = self.slot.status.load(Ordering::Acquire);
        let (status, submitted, ticks) = match state {
            MAPPED => {
                let ticks = self
                    .slot
                    .buffer
                    .slice(..)
                    .get_mapped_range()
                    .ok()
                    .map(|mapped| {
                        let begin = u64::from_ne_bytes(mapped[..8].try_into().unwrap());
                        let end = u64::from_ne_bytes(mapped[8..16].try_into().unwrap());
                        (begin, end)
                    });
                // Drop the mapped range before unmapping, and unmap before releasing the slot.
                self.slot.buffer.unmap();
                let status = match ticks {
                    Some((begin, end)) if begin > 0 && end > begin => "ok",
                    Some(_) => "invalid_ticks",
                    None => "map_error",
                };
                (status, true, ticks)
            }
            MAP_ERROR => ("map_error", true, None),
            SUBMITTED if closing => ("pending_at_exit", true, None),
            ENCODING if closing => ("not_submitted", false, None),
            _ => return Ok(false),
        };
        self.slot.status.store(FREE, Ordering::Release);
        write_row(csv, self.row, status, submitted, ticks, self.period)?;
        Ok(true)
    }
}

fn write_row(
    csv: &mut impl Write,
    row: u64,
    status: &str,
    submitted: bool,
    ticks: Option<(u64, u64)>,
    period: f32,
) -> io::Result<()> {
    write!(csv, "{row},{status},{submitted},")?;
    if let Some((begin, end)) = ticks {
        write!(csv, "{begin},{end}")?;
    } else {
        write!(csv, ",")?;
    }
    writeln!(csv, ",{period}")
}

fn write_rtgi(
    out: &mut impl Write,
    frame: &Frame,
    at: u64,
    receipt: &crate::rtgi::RouteReceipt,
) -> io::Result<()> {
    let flag = |value| match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "",
    };
    write!(
        out,
        "{},{at},{},{},{},{},{},{},{},{},{},{},{}",
        frame.row(),
        receipt.expected,
        receipt.published,
        receipt.acknowledged,
        receipt.rejected_through,
        receipt.target_ready,
        receipt.atlas_bound,
        receipt.irradiance_layout,
        receipt.forward_opaque,
        receipt.deferred_opaque,
        receipt.deferred_masked,
        flag(receipt.deferred_irradiance_pipeline),
    )?;
    if let Some([min, max]) = receipt.field_y {
        write!(out, ",{min},{max}")?;
    } else {
        write!(out, ",,")?;
    }
    write!(out, ",{}", flag(receipt.terrain_aabb_overlaps_field))?;
    if let Some((point, age)) = frame.rtgi_receiver {
        write!(out, ",{},{},{},{age}", point.x, point.y, point.z)?;
    } else {
        write!(out, ",,,,")?;
    }
    let (phase, coord) = frame.rtgi_exterior.unwrap_or(("", None));
    write!(out, ",{},{phase}", flag(receipt.receiver_inside_field))?;
    if let Some([x, z]) = coord {
        writeln!(out, ",{x},{z}")
    } else {
        writeln!(out, ",,")
    }
}

pub(super) fn run(
    receiver: Receiver<Job>,
    mut csv: impl Write,
    summary: impl Write,
    route: (impl Write, impl Write, Option<impl Write>),
    mut shadows: Option<(impl Write, Option<impl Write>)>,
    mut camera_geometry: Option<impl Write>,
) -> io::Result<()> {
    writeln!(
        csv,
        "flight_row,status,submitted,begin_tick,end_tick,period_ns"
    )?;
    let (mut timeline_csv, mut uploads, mut rtgi) = route;
    writeln!(timeline_csv, "{}", timeline::HEADER)?;
    if let Some(out) = &mut rtgi {
        writeln!(
            out,
            "flight_row,receipt_ns,expected_generation,published_generation,acknowledged_generation,rejected_through,target_ready,atlas_bound,irradiance_layout,forward_opaque,deferred_opaque,deferred_masked,deferred_irradiance_pipeline,field_min_y,field_max_y,terrain_aabb_overlaps_field,receiver_x,receiver_y,receiver_z,receiver_age_ns,receiver_inside_field,exterior_phase,cell_x,cell_z"
        )?;
    }
    writeln!(uploads, "{}", timeline::UPLOAD_HEADER)?;
    if let Some((out, reuse)) = &mut shadows {
        writeln!(out, "{}", super::shadows::HEADER)?;
        if let Some(reuse) = reuse {
            writeln!(reuse, "{}", super::c3_reuse::HEADER)?;
        }
    }
    if let Some(out) = &mut camera_geometry {
        writeln!(out, "{}", super::camera_geometry::HEADER)?;
    }
    let mut write_frame = |frame: Frame| {
        if let Some(out) = &mut camera_geometry {
            super::camera_geometry::write(&frame, out)?;
        }
        if let Some((out, reuse)) = &mut shadows {
            super::shadows::write(&frame, out)?;
            if let Some(reuse) = reuse {
                super::c3_reuse::write(&frame, reuse)?;
            }
        }
        if let (Some(out), Some((at, receipt))) = (&mut rtgi, &frame.rtgi) {
            write_rtgi(out, &frame, *at, receipt)?;
        }
        frame.write(&mut timeline_csv, &mut uploads)
    };
    let mut pending: Vec<Sample> = Vec::with_capacity(RING_SLOTS);
    let mut game_finished = None;
    let mut render_finished = None;
    let mut final_counts = None;
    loop {
        let job = receiver
            .recv()
            .map_err(|_| io::Error::other("GPU timing recorder closed without summary"))?;
        match job {
            Job::Skipped(row, reason, period) => {
                write_row(&mut csv, row, reason, false, None, period)?
            }
            Job::Pending(row, slot, period) => pending.push(Sample { row, slot, period }),
            Job::Frame(frame) => write_frame(frame)?,
            Job::GameFinished(mut exit) => {
                if let Some(last) = exit.last.take() {
                    write_frame(last)?;
                }
                game_finished = Some(exit);
            }
            Job::Finish(counts, mut exit) => {
                if let Some(last) = exit.last.take() {
                    write_frame(last)?;
                }
                render_finished = Some(exit);
                final_counts = Some(counts);
            }
        }
        let mut i = 0;
        while i < pending.len() {
            if pending[i].write_if_ready(&mut csv, final_counts.is_some())? {
                pending.swap_remove(i);
            } else {
                i += 1;
            }
        }
        if game_finished.is_some() && render_finished.is_some() && final_counts.is_some() {
            break;
        }
    }
    timeline::write_summary(
        &mut timeline_csv,
        game_finished.expect("game writer closure"),
        render_finished.expect("render writer closure"),
    )?;
    timeline_csv.flush()?;
    uploads.flush()?;
    if let Some(out) = &mut rtgi {
        out.flush()?;
    }
    if let Some(out) = &mut camera_geometry {
        out.flush()?;
    }
    if let Some((out, reuse)) = &mut shadows {
        out.flush()?;
        if let Some(reuse) = reuse {
            reuse.flush()?;
        }
    }
    csv.flush()?;
    serde_json::to_writer_pretty(summary, &final_counts.expect("GPU writer closure"))?;
    Ok(())
}
