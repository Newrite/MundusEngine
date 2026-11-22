use super::DrawOutcome;

/// Counts prepared item outcomes on an explicitly observed render pass.
/// Raw-pass access prevents complete physical accounting for the affected item.
#[derive(Default, Debug)]
pub struct PreparedDrawOutcomes {
    pub issued_success: u64,
    pub success_without_draw: u64,
    pub skipped: u64,
    pub skipped_after_draw: u64,
    pub unreported: u64,
    pub failed: u64,
    pub missing: u64,
    pub untracked: u64,
}

impl PreparedDrawOutcomes {
    pub(super) fn record(
        &mut self,
        outcome: Option<DrawOutcome>,
        before: Option<(u64, u64)>,
        after: Option<(u64, u64)>,
    ) {
        let draws = before
            .zip(after)
            .and_then(|((start, raw), (end, raw_end))| {
                if raw == raw_end {
                    end.checked_sub(start)
                } else {
                    None
                }
            });
        if draws.is_none() {
            self.untracked += 1;
        }
        match (outcome, draws) {
            (Some(DrawOutcome::Success), Some(0)) => self.success_without_draw += 1,
            (Some(DrawOutcome::Success), Some(_)) => self.issued_success += 1,
            (Some(DrawOutcome::Success), None) => {}
            (Some(DrawOutcome::Skipped), count) => {
                self.skipped += 1;
                if count.is_some_and(|n| n > 0) {
                    self.skipped_after_draw += 1;
                }
            }
            (Some(DrawOutcome::Unreported), _) => self.unreported += 1,
            (None, _) => self.failed += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuple_status_does_not_imply_gpu_work() {
        let mut counts = PreparedDrawOutcomes::default();
        let before = Some((2, 0));
        for (outcome, after) in [
            (Some(DrawOutcome::Success), Some((3, 0))),
            (Some(DrawOutcome::Success), before),
            (Some(DrawOutcome::Skipped), before),
            (Some(DrawOutcome::Skipped), Some((3, 0))),
            (Some(DrawOutcome::Success), Some((3, 1))),
            (Some(DrawOutcome::Success), None),
            (Some(DrawOutcome::Unreported), Some((3, 0))),
            (None, Some((3, 0))),
        ] {
            counts.record(outcome, before, after);
        }
        assert_eq!((counts.issued_success, counts.success_without_draw), (1, 1));
        assert_eq!((counts.skipped, counts.skipped_after_draw), (2, 1));
        assert_eq!(
            (counts.untracked, counts.unreported, counts.failed),
            (2, 1, 1)
        );
    }
}
