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
    /// Fully processed specialized bins and their accepted / stock-fallback item counts.
    pub bulk: [u64; 3],
    /// Sampled CPU time preparing common state across finalized specialized bins.
    pub bulk_setup_ns: u64,
    /// Material binding resolutions attempted in those bins, excluding cache hits.
    pub bulk_material_resolves: u64,
    /// Actual private calls issued to wgpu, single and fixed-count multi respectively.
    pub issued_calls: [u64; 2],
    /// Number of original records addressed by the fixed-count multi calls.
    pub multi_records: u64,
    /// Loops completed normally and loops aborted by a draw error, respectively.
    pub loops: [u64; 2],
    /// Known private indexed commands, including individually excluded commands.
    pub private_draws: u64,
    /// Other observed draw API calls (a multidraw call counts once).
    pub other_draw_calls: u64,
    /// Physical pipeline binds after tracked-state suppression.
    pub pipeline_sets: u64,
    /// Single-pass direct draw count and ordered argument fingerprint, when requested.
    pub direct_order: Option<[u64; 2]>,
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
        for (a, b) in self.bulk.iter_mut().zip(other.bulk) {
            *a += b;
        }
        self.bulk_setup_ns += other.bulk_setup_ns;
        self.bulk_material_resolves += other.bulk_material_resolves;
        for (sum, add) in self.issued_calls.iter_mut().zip(other.issued_calls) {
            *sum += add;
        }
        self.multi_records += other.multi_records;
        for (sum, add) in self.loops.iter_mut().zip(other.loops) {
            *sum += add;
        }
        self.private_draws += other.private_draws;
        self.other_draw_calls += other.other_draw_calls;
        self.pipeline_sets += other.pipeline_sets;
        // Ordered receipts belong to a single explicitly sampled pass.
        debug_assert!(self.direct_order.is_none() && other.direct_order.is_none());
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
    pub(super) fn bulk_bin(
        &mut self,
        [accepted, fallback]: [u64; 2],
        setup_ns: u64,
        materials: u64,
    ) {
        self.summary.bulk[0] += 1;
        self.summary.bulk[1] += accepted;
        self.summary.bulk[2] += fallback;
        self.summary.bulk_setup_ns += setup_ns;
        self.summary.bulk_material_resolves += materials;
    }
    pub(super) fn issued(&mut self, count: u32) {
        self.summary.issued_calls[usize::from(count > 1)] += 1;
        if count > 1 {
            self.summary.multi_records += u64::from(count);
        }
    }
    pub(super) fn new() -> Self {
        Self {
            previous: None,
            length: 0,
            raw: false,
            summary: IndexedRunSummary::default(),
        }
    }

    pub(super) fn start_direct_order(&mut self) {
        self.summary.direct_order = Some([0, 0xcbf29ce484222325]);
    }

    pub(super) fn direct(&mut self, words: [u32; 6]) {
        if let Some([count, digest]) = &mut self.summary.direct_order {
            *count += 1;
            for word in words {
                *digest = (*digest ^ u64::from(word)).wrapping_mul(0x100000001b3);
            }
        }
    }

    pub(super) fn change(&mut self, change: Change) {
        match change {
            Change::RawAccess => {
                self.raw = true;
                self.summary.raw_accesses += 1;
            }
            Change::OtherDraw => self.summary.other_draw_calls += 1,
            Change::Pipeline => self.summary.pipeline_sets += 1,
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

/// One contiguous sequence of five-word DrawIndexedIndirectArgs under unchanged state.
pub(super) struct Span<B> {
    pub buffer: B,
    pub offset: u64,
    pub count: u32,
}

pub(super) struct PrivateBatch<B> {
    pending: Option<Span<B>>,
    device_limit: u32,
}

impl<B: Copy> PrivateBatch<B> {
    pub(super) fn new(device_limit: u32) -> Self {
        Self {
            pending: None,
            device_limit,
        }
    }

    pub(super) fn barrier(&mut self, change: Change) -> Option<Span<B>> {
        if matches!(change, Change::RawAccess) {
            self.device_limit = 0;
        }
        self.pending.take()
    }

    pub(super) fn push(
        &mut self,
        buffer: B,
        offset: u64,
        size: u64,
        complete: bool,
        same_buffer: impl Fn(B, B) -> bool,
        mut issue: impl FnMut(Span<B>),
    ) {
        const STRIDE: u64 = 20;
        let eligible = self.device_limit > 1
            && complete
            && offset.is_multiple_of(STRIDE)
            && offset.checked_add(STRIDE).is_some_and(|end| end <= size);
        if eligible
            && let Some(run) = &mut self.pending
            && run.count < self.device_limit
            && same_buffer(run.buffer, buffer)
            && run.offset.checked_add(u64::from(run.count) * STRIDE) == Some(offset)
        {
            run.count += 1;
            return;
        }
        if let Some(run) = self.pending.take() {
            issue(run);
        }
        let single = Span {
            buffer,
            offset,
            count: 1,
        };
        if eligible {
            self.pending = Some(single);
        } else {
            issue(single);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_census_counts_binds_and_preserves_direct_argument_order() {
        fn sample(words: &[[u32; 6]]) -> IndexedRunSummary {
            let mut runs = IndexedRuns::<u64>::new();
            runs.start_direct_order();
            runs.change(Change::Pipeline);
            for &word in words {
                runs.change(Change::OtherDraw);
                runs.direct(word);
            }
            runs.finish(true)
        }

        let a = [1, 0, 30, 0, 1, 5];
        let b = [1, 0, 30, 0, 5, 9];
        let sampled = sample(&[a, b]);
        assert_eq!(sampled.pipeline_sets, 1);
        assert_eq!(sampled.other_draw_calls, 2);
        assert_eq!(sampled.direct_order.unwrap()[0], 2);
        assert_eq!(sampled.direct_order, sample(&[a, b]).direct_order);
        assert_ne!(sampled.direct_order, sample(&[b, a]).direct_order);
    }

    #[test]
    fn native_batches_preserve_every_offset_order_and_backend_limit() {
        let mut batch = PrivateBatch::new(2);
        let mut output = Vec::new();
        for (buffer, offset) in [(1, 0), (1, 20), (1, 40), (2, 60), (2, 20)] {
            batch.push(buffer, offset, 100, true, |a, b| a == b, |s| output.push(s));
        }
        output.extend(batch.barrier(Change::PhaseEnd));
        assert_eq!(
            output
                .iter()
                .map(|s| (s.buffer, s.offset, s.count))
                .collect::<Vec<_>>(),
            [(1, 0, 2), (1, 40, 1), (2, 60, 1), (2, 20, 1)]
        );
    }

    #[test]
    fn raw_state_changes_and_errors_flush_all_preceding_commands() {
        for change in [
            Change::Pipeline,
            Change::DynamicOffsets,
            Change::ModelPage,
            Change::Material,
            Change::OtherBinding,
            Change::Vertex,
            Change::Index,
            Change::OtherDraw,
            Change::OtherCommand,
            Change::Bin,
            Change::PhaseEnd,
            Change::RawAccess,
        ] {
            let mut batch = PrivateBatch::new(15);
            let mut output = Vec::new();
            for offset in [0, 20] {
                batch.push(1, offset, 100, true, |a, b| a == b, |s| output.push(s));
            }
            output.extend(batch.barrier(change));
            assert_eq!(output.len(), 1);
            assert_eq!(output[0].count, 2);
            for offset in [40, 60] {
                batch.push(1, offset, 100, true, |a, b| a == b, |s| output.push(s));
            }
            output.extend(batch.barrier(Change::PhaseEnd));
            let counts = output.iter().map(|s| s.count).collect::<Vec<_>>();
            if matches!(change, Change::RawAccess) {
                assert_eq!(counts, [2, 1, 1]);
            } else {
                assert_eq!(counts, [2, 2]);
            }
        }
    }

    #[test]
    fn unsupported_or_incomplete_arguments_issue_individually_without_reading_the_gpu() {
        let last_aligned = u64::MAX - u64::MAX % 20;
        for (limit, complete, size, offsets) in [
            (0, true, 100, [0, 20]),
            (1, true, 100, [0, 20]),
            (10, false, 100, [0, 20]),
            (10, true, 39, [0, 20]),
            (10, true, 100, [4, 24]),
            (10, true, u64::MAX, [last_aligned, 0]),
        ] {
            let mut batch = PrivateBatch::new(limit);
            let mut output = Vec::new();
            for offset in offsets {
                batch.push(1, offset, size, complete, |a, b| a == b, |s| output.push(s));
            }
            output.extend(batch.barrier(Change::PhaseEnd));
            assert_eq!(
                output
                    .iter()
                    .map(|s| (s.offset, s.count))
                    .collect::<Vec<_>>(),
                [(offsets[0], 1), (offsets[1], 1)]
            );
        }
    }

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
