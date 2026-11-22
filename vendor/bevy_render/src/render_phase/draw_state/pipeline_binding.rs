use super::Change;

#[derive(Default)]
pub(super) enum PipelineBinding<Id, P> {
    #[default]
    Immediate,
    Deferred(Option<(Id, P)>),
}

impl<Id: Eq, P> PipelineBinding<Id, P> {
    pub(super) fn request(&mut self, id: Id, pipeline: P) -> Option<P> {
        match self {
            Self::Immediate => Some(pipeline),
            Self::Deferred(pending) => {
                *pending = Some((id, pipeline));
                None
            }
        }
    }

    pub(super) fn replace(&mut self, stock: Id, alternate: P) -> bool {
        if let Self::Deferred(Some((id, pending))) = self
            && *id == stock
        {
            *pending = alternate;
            return true;
        }
        false
    }

    pub(super) fn take(&mut self) -> Option<P> {
        match self {
            Self::Immediate => None,
            Self::Deferred(pending) => pending.take().map(|(_, pipeline)| pipeline),
        }
    }

    pub(super) fn take_before(&mut self, change: Change) -> Option<P> {
        match change {
            Change::OtherDraw | Change::OtherCommand | Change::RawAccess => self.take(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_neighbors_skip_stock_binds_and_fallback_uses_the_requested_pipeline() {
        fn encode(mut binding: PipelineBinding<u8, u8>) -> (Vec<u8>, Vec<u8>) {
            let mut current = None;
            let mut sets = Vec::new();
            let mut draws = Vec::new();
            for (stock, alternate) in [(1, None), (1, Some(2)), (1, Some(2)), (1, None)] {
                let mut bind = |pipeline| {
                    if current != Some(pipeline) {
                        sets.push(pipeline);
                        current = Some(pipeline);
                    }
                };
                if let Some(pipeline) = binding.request(stock, stock) {
                    bind(pipeline);
                }
                if let Some(alternate) = alternate
                    && !binding.replace(stock, alternate)
                {
                    bind(alternate);
                }
                if let Some(pipeline) = binding.take_before(Change::OtherDraw) {
                    bind(pipeline);
                }
                draws.push(current.unwrap());
            }
            (sets, draws)
        }

        let (stock_sets, stock_draws) = encode(PipelineBinding::Immediate);
        let (deferred_sets, deferred_draws) = encode(PipelineBinding::Deferred(None));
        assert_eq!(stock_sets, [1, 2, 1, 2, 1]);
        assert_eq!(deferred_sets, [1, 2, 1]);
        assert_eq!(stock_draws, [1, 2, 2, 1]);
        assert_eq!(deferred_draws, stock_draws);
    }

    #[test]
    fn bindings_leave_the_request_pending_and_observing_commands_consume_it() {
        let mut binding = PipelineBinding::Deferred(None);
        binding.request(1, 1);
        for change in [
            Change::Bin,
            Change::OtherBinding,
            Change::Vertex,
            Change::Index,
        ] {
            assert_eq!(binding.take_before(change), None);
        }
        assert!(!binding.replace(2, 3));
        assert_eq!(binding.take_before(Change::RawAccess), Some(1));
        for (change, pipeline) in [(Change::RawAccess, 2), (Change::OtherCommand, 3)] {
            binding.request(pipeline, pipeline);
            assert_eq!(binding.take_before(change), Some(pipeline));
            assert_eq!(binding.take_before(change), None);
        }
        binding.request(4, 4);
        assert_eq!(binding.take(), Some(4));
        assert_eq!(binding.take(), None);
    }
}
