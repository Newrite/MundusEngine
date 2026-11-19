use super::{ENCODING, FREE, MAP_ERROR, MAPPED, RING_SLOTS, SUBMITTED, Slot};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    sync::{atomic::Ordering, mpsc::Receiver},
};

pub(super) enum Job {
    Skipped(u64, &'static str, f32),
    Pending(u64, Slot, f32),
    Finish(serde_json::Value),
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

pub(super) fn run(
    receiver: Receiver<Job>,
    mut csv: BufWriter<File>,
    summary: File,
) -> io::Result<()> {
    writeln!(
        csv,
        "flight_row,status,submitted,begin_tick,end_tick,period_ns"
    )?;
    let mut pending: Vec<Sample> = Vec::with_capacity(RING_SLOTS);
    loop {
        let job = receiver
            .recv()
            .map_err(|_| io::Error::other("GPU timing recorder closed without summary"))?;
        let mut final_counts = None;
        match job {
            Job::Skipped(row, reason, period) => {
                write_row(&mut csv, row, reason, false, None, period)?
            }
            Job::Pending(row, slot, period) => pending.push(Sample { row, slot, period }),
            Job::Finish(counts) => final_counts = Some(counts),
        }
        let mut i = 0;
        while i < pending.len() {
            if pending[i].write_if_ready(&mut csv, final_counts.is_some())? {
                pending.swap_remove(i);
            } else {
                i += 1;
            }
        }
        if let Some(counts) = final_counts {
            csv.flush()?;
            serde_json::to_writer_pretty(summary, &counts)?;
            return Ok(());
        }
    }
}
