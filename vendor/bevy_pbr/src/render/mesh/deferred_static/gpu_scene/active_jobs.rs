//! Dense dispatch order over stable per-run job slots.
use alloc::vec::Vec;

const INACTIVE: u32 = u32::MAX;

#[derive(Default)]
pub(super) struct ActiveJobs {
    slots: Vec<u32>,
    positions: Vec<u32>,
    changed: Vec<u32>,
}

impl ActiveJobs {
    pub(super) fn slots(&self) -> &[u32] {
        &self.slots
    }

    pub(super) fn set(&mut self, index: u32, active: bool) {
        let job = index as usize;
        if active {
            if self.positions.len() <= job {
                self.positions.resize(job + 1, INACTIVE);
            }
            if self.positions[job] == INACTIVE {
                let position = self.slots.len() as u32;
                self.positions[job] = position;
                self.slots.push(index);
                self.changed.push(position);
            }
        } else if let Some(position) = self.positions.get_mut(job) {
            let removed = core::mem::replace(position, INACTIVE);
            if removed != INACTIVE {
                self.slots.swap_remove(removed as usize);
                if let Some(&moved) = self.slots.get(removed as usize) {
                    self.positions[moved as usize] = removed;
                    self.changed.push(removed);
                }
            }
        }
    }

    pub(super) fn write_ranges(
        &mut self,
        full: bool,
        mut write: impl FnMut(usize, &[u32]),
    ) -> usize {
        let length = self.slots.len();
        let mut words = 0;
        self.changed
            .retain(|&position| (position as usize) < length);
        if full || self.changed.len() > length / 2 {
            if length != 0 {
                write(0, &self.slots);
                words = length;
            }
        } else {
            self.changed.sort_unstable();
            self.changed.dedup();
            for span in self.changed.chunk_by(|left, right| *right - *left <= 4) {
                let start = span[0] as usize;
                let end = *span.last().expect("span has one or more entries") as usize + 1;
                write(start, &self.slots[start..end]);
                words += end - start;
            }
        }
        self.changed.clear();
        words
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_jobs_change_in_place_when_retained_slots_hide_and_reveal() {
        let mut jobs = ActiveJobs::default();
        for index in [2, 100, 501, 12, 98] {
            jobs.set(index, true);
        }
        assert_eq!(jobs.slots(), &[2, 100, 501, 12, 98]);
        let mut writes = Vec::new();
        let mut write = |start, values: &[u32]| writes.push((start, values.to_vec()));
        jobs.write_ranges(true, &mut write);
        jobs.set(100, false);
        jobs.set(100, false);
        jobs.set(98, true);
        jobs.write_ranges(false, &mut write);
        jobs.set(100, true);
        jobs.set(98, false);
        jobs.write_ranges(false, &mut write);
        assert_eq!(jobs.slots(), &[2, 100, 501, 12]);
        assert_eq!(
            writes,
            vec![
                (0, vec![2, 100, 501, 12, 98]),
                (1, vec![98]),
                (1, vec![100])
            ],
        );
    }

    #[test]
    fn disappearing_tail_is_not_uploaded_and_can_be_reused() {
        let mut jobs = ActiveJobs::default();
        jobs.set(4, true);
        jobs.set(8, true);
        jobs.set(4, false);
        jobs.set(8, false);
        jobs.write_ranges(false, |_, _| panic!("nothing is active"));
        jobs.set(4, true);
        jobs.write_ranges(false, |start, slots| {
            assert_eq!(start, 0);
            assert_eq!(slots, &[4]);
        });
        assert_eq!(jobs.slots(), &[4]);
    }
}
