use std::time::{Duration, Instant};

/// Streaming can drain the required working set before charging gameplay frames.
/// Queue, memory and device admission remain with each resource owner.
#[derive(bevy::prelude::Resource, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum StreamingPhase {
    InitialLoading,
    #[default]
    Gameplay,
}

impl StreamingPhase {
    pub(crate) fn is_initial_loading(self) -> bool {
        self == Self::InitialLoading
    }

    pub(crate) fn allowance(self, gameplay: Duration) -> Duration {
        match self {
            Self::InitialLoading => Duration::MAX,
            Self::Gameplay => gameplay,
        }
    }

    pub(crate) fn repay(self, debt: &mut Duration, gameplay: Duration) -> Option<Duration> {
        match self {
            Self::InitialLoading => {
                *debt = Duration::ZERO;
                Some(Duration::MAX)
            }
            Self::Gameplay => repay_frame_debt(debt, gameplay),
        }
    }
}

/// Measures resumable work charged to one frame. An indivisible first
/// operation may overrun so a positive allowance always permits progress.
pub(crate) struct FrameBudget<Clock> {
    clock: Clock,
    attempted: bool,
    pub(crate) limit: Duration,
    pub(crate) spent: Duration,
    pub(crate) completed: usize,
}

impl<Clock: FnMut() -> Instant> FrameBudget<Clock> {
    pub(crate) fn new(limit: Duration, clock: Clock) -> Self {
        Self {
            clock,
            attempted: false,
            limit,
            spent: Duration::ZERO,
            completed: 0,
        }
    }

    pub(crate) fn has_time(&self) -> bool {
        !self.attempted || self.spent < self.limit
    }

    pub(crate) fn run<T>(&mut self, work: impl FnOnce() -> Option<T>) -> Option<T> {
        if !self.has_time() {
            return None;
        }
        self.attempted = true;
        let start = (self.clock)();
        let result = work();
        self.spent += (self.clock)().saturating_duration_since(start);
        self.completed += usize::from(result.is_some());
        result
    }
}

pub(crate) fn repay_frame_debt(debt: &mut Duration, allowance: Duration) -> Option<Duration> {
    let remaining = allowance.saturating_sub(*debt);
    *debt = debt.saturating_sub(allowance);
    (!remaining.is_zero()).then_some(remaining)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Publisher {
    Placement,
    Mesh,
    Texture,
    Terrain,
}

#[derive(Default)]
struct PublicationLane {
    estimate: Duration,
    deferred_since: Option<u64>,
    last_deferred: u64,
    spent: Duration,
    completed: usize,
}

/// Main-world CPU allowance shared by the ready queues. Owners keep their own
/// staging limits, priorities and residency permits.
#[derive(bevy::prelude::Resource)]
pub(crate) struct PublicationBudget {
    limit: Duration,
    frame: u64,
    remaining: Duration,
    debt: Duration,
    attempted: bool,
    preferred: Option<usize>,
    lanes: [PublicationLane; 4],
    phase: StreamingPhase,
}

impl PublicationBudget {
    pub(crate) fn new(limit: Duration) -> Self {
        Self {
            limit,
            frame: 0,
            remaining: limit,
            debt: Duration::ZERO,
            attempted: false,
            preferred: None,
            lanes: Default::default(),
            phase: StreamingPhase::Gameplay,
        }
    }

    fn begin_frame_in(&mut self, phase: StreamingPhase) {
        if self.phase != phase {
            self.debt = Duration::ZERO;
            self.lanes = Default::default();
            self.phase = phase;
        }
        self.remaining = phase
            .repay(&mut self.debt, self.limit)
            .unwrap_or_default();
        self.attempted = false;
        self.preferred = None;
        let mut oldest = None;
        for (index, lane) in self.lanes.iter_mut().enumerate() {
            lane.spent = Duration::ZERO;
            lane.completed = 0;
            if lane.last_deferred != self.frame {
                lane.deferred_since = None;
            }
            if let Some(since) = lane.deferred_since
                && oldest.is_none_or(|prior| since < prior)
            {
                oldest = Some(since);
                self.preferred = Some(index);
            }
        }
        self.frame += 1;
    }

    /// Called only for eligible ready work. An aged lane gets the first use of
    /// the next frame's credit, even when its system is ordered later.
    pub(crate) fn admit(&mut self, publisher: Publisher) -> bool {
        if self.phase.is_initial_loading() {
            return true;
        }
        let index = publisher as usize;
        let lane = &mut self.lanes[index];
        if self.remaining.is_zero()
            || self.preferred.is_some_and(|preferred| preferred != index)
            || (self.attempted && lane.estimate > self.remaining)
        {
            lane.deferred_since.get_or_insert(self.frame);
            lane.last_deferred = self.frame;
            return false;
        }
        self.attempted = true;
        self.preferred = None;
        lane.deferred_since = None;
        true
    }

    pub(crate) fn record(&mut self, publisher: Publisher, spent: Duration) {
        self.attempted = true;
        let lane = &mut self.lanes[publisher as usize];
        lane.spent += spent;
        lane.completed += 1;
        if self.phase.is_initial_loading() {
            return;
        }
        lane.estimate = if lane.estimate.is_zero() {
            spent
        } else {
            lane.estimate - lane.estimate / 4 + spent / 4
        };
        self.debt += spent.saturating_sub(self.remaining);
        self.remaining = self.remaining.saturating_sub(spent);
    }
}

pub(crate) fn begin_publication_frame(
    mut budget: bevy::prelude::ResMut<PublicationBudget>,
    phase: Option<bevy::prelude::Res<StreamingPhase>>,
) {
    for (publisher, lane) in ["placement", "mesh", "texture", "terrain"]
        .into_iter()
        .zip(&budget.lanes)
    {
        let deferred = lane.deferred_since.is_some() && lane.last_deferred == budget.frame;
        if lane.completed != 0 || deferred {
            bevy::log::debug!(
                target: "mundus_viewer::stream::publication_work",
                frame = budget.frame, publisher, completed = lane.completed, deferred,
                work_us = %lane.spent.as_micros(), estimate_us = %lane.estimate.as_micros(),
                shared_debt_us = %budget.debt.as_micros(), phase = ?budget.phase,
                "streaming publication allowance"
            );
        }
    }
    budget.begin_frame_in(phase.as_deref().copied().unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, collections::VecDeque};

    #[test]
    fn initial_publication_drains_ready_lanes_without_leaving_gameplay_debt() {
        let ms = Duration::from_millis;
        let mut budget = PublicationBudget::new(ms(1));
        budget.begin_frame_in(StreamingPhase::InitialLoading);
        assert!(budget.admit(Publisher::Placement));
        budget.record(Publisher::Placement, ms(8));
        assert!(budget.admit(Publisher::Mesh));
        budget.record(Publisher::Mesh, ms(3));
        assert!(budget.admit(Publisher::Texture));
        assert_eq!(budget.debt, Duration::ZERO);

        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Placement));
        budget.record(Publisher::Placement, ms(1));
        assert!(!budget.admit(Publisher::Mesh));
        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Mesh));
    }

    #[test]
    fn initial_loading_discards_local_debt_and_ignores_gameplay_allowances() {
        let allowance = Duration::from_millis(2);
        let mut debt = Duration::from_millis(5);
        let phase = StreamingPhase::InitialLoading;
        assert_eq!(phase.allowance(allowance), Duration::MAX);
        assert_eq!(phase.repay(&mut debt, allowance), Some(Duration::MAX));
        assert_eq!(debt, Duration::ZERO);
        assert_eq!(
            StreamingPhase::Gameplay.repay(&mut debt, allowance),
            Some(allowance)
        );
    }

    #[test]
    fn an_unsuccessful_attempt_spends_the_publication_allowance() {
        let start = Instant::now();
        let now = Cell::new(start);
        let limit = Duration::from_micros(10);
        let mut budget = FrameBudget::new(limit, || now.get());
        assert_eq!(
            budget.run(|| {
                now.set(start + Duration::from_micros(12));
                None::<()>
            }),
            None
        );
        assert_eq!(budget.completed, 0);
        assert_eq!(budget.spent, Duration::from_micros(12));
        assert!(!budget.has_time());
        assert_eq!(
            budget.run::<()>(|| panic!("exhausted budget admitted more work")),
            None
        );
    }

    #[test]
    fn publication_uses_the_remaining_allowance_after_partial_repayment() {
        let start = Instant::now();
        let now = Cell::new(start);
        let mut debt = Duration::from_micros(41);
        let allowance = repay_frame_debt(&mut debt, Duration::from_micros(500));
        assert_eq!(allowance, Some(Duration::from_micros(459)));
        assert_eq!(debt, Duration::ZERO);

        let mut queued_pages = VecDeque::from([(1, 400), (2, 80), (3, 1)]);
        let mut budget = FrameBudget::new(allowance.unwrap(), || now.get());
        let mut apply = || {
            let (id, elapsed_us) = queued_pages.pop_front()?;
            now.set(now.get() + Duration::from_micros(elapsed_us));
            Some(id)
        };
        assert_eq!(budget.run(&mut apply), Some(1));
        assert_eq!(budget.run(&mut apply), Some(2));
        assert_eq!(budget.run(&mut apply), None);
        assert_eq!(queued_pages.front(), Some(&(3, 1)));
        assert_eq!(
            budget.spent.saturating_sub(budget.limit),
            Duration::from_micros(21)
        );
    }

    #[test]
    fn shared_publication_reserves_the_next_turn_for_a_deferred_owner() {
        let ms = Duration::from_millis;
        let mut budget = PublicationBudget::new(ms(1));
        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Placement));
        budget.record(Publisher::Placement, ms(1));
        assert!(!budget.admit(Publisher::Mesh));
        assert!(!budget.admit(Publisher::Texture));

        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(!budget.admit(Publisher::Placement));
        assert!(budget.admit(Publisher::Mesh));
        budget.record(Publisher::Mesh, ms(1));
        assert!(!budget.admit(Publisher::Texture));

        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Texture));
    }

    #[test]
    fn shared_publication_accounts_for_a_costly_indivisible_operation() {
        let us = Duration::from_micros;
        let mut budget = PublicationBudget::new(us(1000));
        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Placement));
        budget.record(Publisher::Placement, us(1650));
        assert!(!budget.admit(Publisher::Mesh));

        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Mesh));
        budget.record(Publisher::Mesh, us(100));
        assert!(!budget.admit(Publisher::Placement));

        budget.begin_frame_in(StreamingPhase::Gameplay);
        assert!(budget.admit(Publisher::Placement));
    }

    #[test]
    fn publication_defers_when_repayment_consumes_the_allowance() {
        let allowance = Duration::from_micros(500);
        let mut debt = Duration::from_micros(1000);
        assert_eq!(repay_frame_debt(&mut debt, allowance), None);
        assert_eq!(debt, allowance);
        assert_eq!(repay_frame_debt(&mut debt, allowance), None);
        assert_eq!(debt, Duration::ZERO);
        assert_eq!(repay_frame_debt(&mut debt, allowance), Some(allowance));
    }
}
