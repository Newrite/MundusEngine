//! Consecutive private indexed commands within one sampled deferred unbatchable loop.
use core::any::TypeId;

pub(super) fn sampled_phase<P: 'static, Eye: Eq>(
    owner: Eye,
    view: Eye,
    phases: &[TypeId; 2],
) -> Option<usize> {
    (owner == view).then(|| phases.iter().position(|p| *p == TypeId::of::<P>()))?
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    Bin,
    Pipeline,
    ModelPage,
    Material,
    OtherBinding,
    DynamicOffsets,
    Vertex,
    Index,
    OtherDraw,
    OtherCommand,
    RawAccess,
    ArgumentBuffer,
    ArgumentOffset,
    PhaseEnd,
}

/// Counts from the original command stream, scoped to one sampled view and phase.
#[derive(Debug, Default)]
pub struct IndexedRunSummary {
    /// Loops completed normally and loops aborted by a draw error, respectively.
    pub loops: [u64; 2],
    /// Known private indexed commands, including individually excluded commands.
    pub private_draws: u64,
    /// Other observed draw API calls (a multidraw call counts once).
    pub other_draw_calls: u64,
    /// Number of raw-pass escapes. The operations inside them are unknowable.
    pub raw_accesses: u64,
    /// Private commands after escape, or with incomplete tracked state.
    pub unknown_private: u64,
    /// Number of certified runs including singletons.
    pub runs: u64,
    /// Additional members beyond the first, summed across all certified runs.
    pub adjacent_pairs: u64,
    /// Longest certified run.
    pub max_run: u64,
    /// Length classes 1, 2, 3, 4, 5–8, 9–16, 17–32, 33–64, 65–128, 129+.
    pub lengths: [u64; 10],
    /// First actual interruption of a run, in the order of the receipt schema.
    pub endings: [u64; 14],
}

impl IndexedRunSummary {
    pub(super) fn add(&mut self, other: Self) {
        for (sum, add) in self.loops.iter_mut().zip(other.loops) {
            *sum += add;
        }
        self.private_draws += other.private_draws;
        self.other_draw_calls += other.other_draw_calls;
        self.raw_accesses += other.raw_accesses;
        self.unknown_private += other.unknown_private;
        self.runs += other.runs;
        self.adjacent_pairs += other.adjacent_pairs;
        self.max_run = self.max_run.max(other.max_run);
        for (sum, add) in self.lengths.iter_mut().zip(other.lengths) {
            *sum += add;
        }
        for (sum, add) in self.endings.iter_mut().zip(other.endings) {
            *sum += add;
        }
    }
}

// Match actual tracked binding identity, including all dynamic offsets in their declared order.
pub(super) fn binding_change<Id: Copy + Eq>(
    current: Option<&(Option<Id>, Vec<u32>)>,
    slot: usize,
    id: Id,
    offsets: &[u32],
) -> Option<Change> {
    if let Some((Some(bound), previous)) = current
        && *bound == id
    {
        return (previous.as_slice() != offsets).then_some(Change::DynamicOffsets);
    }
    Some(match slot {
        2 => Change::ModelPage,
        3 => Change::Material,
        _ => Change::OtherBinding,
    })
}

pub(super) struct IndexedRuns<Id> {
    previous: Option<(Id, u64)>,
    length: u64,
    raw: bool,
    summary: IndexedRunSummary,
}

impl<Id: Copy + Eq> IndexedRuns<Id> {
    pub(super) fn new() -> Self {
        Self {
            previous: None,
            length: 0,
            raw: false,
            summary: IndexedRunSummary::default(),
        }
    }

    pub(super) fn change(&mut self, change: Change) {
        match change {
            Change::RawAccess => {
                self.raw = true;
                self.summary.raw_accesses += 1;
            }
            Change::OtherDraw => self.summary.other_draw_calls += 1,
            _ => {}
        }
        if self.length == 0 {
            return;
        }
        let bucket = match self.length {
            1..=4 => self.length as usize - 1,
            5..=8 => 4,
            9..=16 => 5,
            17..=32 => 6,
            33..=64 => 7,
            65..=128 => 8,
            _ => 9,
        };
        self.summary.lengths[bucket] += 1;
        self.summary.endings[change as usize] += 1;
        self.summary.runs += 1;
        self.summary.adjacent_pairs += self.length - 1;
        self.summary.max_run = self.summary.max_run.max(self.length);
        self.previous = None;
        self.length = 0;
    }

    pub(super) fn private_draw(&mut self, id: Id, offset: u64, complete_state: bool) {
        self.summary.private_draws += 1;
        if self.raw || !complete_state || !offset.is_multiple_of(20) {
            self.change(Change::OtherCommand);
            self.summary.unknown_private += 1;
            return;
        }
        if let Some((prev, start)) = self.previous {
            if prev != id {
                self.change(Change::ArgumentBuffer);
            } else if start.checked_add(20) != Some(offset) {
                self.change(Change::ArgumentOffset);
            }
        }
        self.previous = Some((id, offset));
        self.length += 1;
    }

    pub(super) fn finish(mut self, success: bool) -> IndexedRunSummary {
        self.change(Change::PhaseEnd);
        self.summary.loops[usize::from(!success)] += 1;
        self.summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_mesh_different_page_and_dynamic_offsets_end_actual_runs() {
        let mut r = IndexedRuns::new();
        let page = (Some(3), vec![4, 8]);
        r.private_draw(1, 0, true);
        assert!(binding_change(Some(&page), 2, 3, &[4, 8]).is_none());
        r.private_draw(1, 20, true);
        r.change(binding_change(Some(&page), 2, 4, &[4, 8]).unwrap());
        r.private_draw(1, 40, true);
        r.change(binding_change(Some(&page), 2, 3, &[8, 4]).unwrap());
        r.private_draw(1, 60, true);
        let s = r.finish(true);
        assert_eq!(
            (s.private_draws, s.runs, s.adjacent_pairs, s.max_run),
            (4, 3, 1, 2)
        );
        assert_eq!(s.endings[Change::DynamicOffsets as usize], 1);
        assert_eq!(s.endings[Change::ModelPage as usize], 1);
    }

    #[test]
    fn original_order_and_other_commands_limit_runs() {
        let mut r = IndexedRuns::new();
        r.private_draw(1, 0, true);
        r.private_draw(1, 40, true);
        r.private_draw(2, 60, true);
        r.change(Change::OtherDraw);
        r.private_draw(2, 80, true);
        r.change(Change::Bin);
        r.private_draw(2, 100, true);
        r.change(Change::OtherCommand);
        r.private_draw(2, 120, true);
        r.private_draw(2, 140, false);
        r.change(Change::RawAccess);
        r.private_draw(2, 160, true);
        r.private_draw(2, 180, true);
        let s = r.finish(false);
        assert_eq!(
            (s.private_draws, s.unknown_private, s.runs, s.adjacent_pairs),
            (9, 3, 6, 0)
        );
        assert_eq!(
            (s.other_draw_calls, s.raw_accesses, s.loops),
            (1, 1, [0, 1])
        );
    }

    #[test]
    fn observed_eye_and_phase_must_both_match() {
        let phases = [TypeId::of::<u8>(), TypeId::of::<u32>()];
        assert_eq!(sampled_phase::<u32, _>(7, 7, &phases), Some(1));
        assert_eq!(sampled_phase::<u32, _>(7, 8, &phases), None);
        assert_eq!(sampled_phase::<u64, _>(7, 7, &phases), None);
    }
}
