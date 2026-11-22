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
                if let Some(pipeline) = binding.take() {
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
    fn an_alternate_can_only_replace_its_pending_stock_request() {
        let mut binding = PipelineBinding::Deferred(None);
        assert_eq!(binding.request(1, 10), None);
        assert!(!binding.replace(2, 20));
        assert_eq!(binding.take(), Some(10));
        assert!(!binding.replace(1, 20));
        assert_eq!(binding.request(1, 11), None);
        assert!(binding.replace(1, 20));
        assert_eq!(binding.take(), Some(20));
        assert_eq!(binding.take(), None);
    }
}
