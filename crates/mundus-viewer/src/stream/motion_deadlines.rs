use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;

/// An axis of cumulative motion, with one conservative wakeup per owner.
pub(super) struct MotionDeadlines<K> {
    units: f64,
    travelled: u64,
    due: BTreeSet<(u64, K)>,
    scheduled: HashMap<K, u64>,
}

impl<K: Copy + Eq + Hash + Ord> MotionDeadlines<K> {
    pub(super) fn new(units: f64) -> Self {
        Self {
            units,
            travelled: 0,
            due: BTreeSet::new(),
            scheduled: HashMap::new(),
        }
    }

    pub(super) fn advance(&mut self, distance: f64, work: &mut BTreeSet<K>) {
        self.travelled = self
            .travelled
            .saturating_add((distance * self.units).ceil() as u64);
        while let Some(&(deadline, key)) = self.due.first() {
            if deadline > self.travelled {
                break;
            }
            self.due.pop_first();
            self.scheduled.remove(&key);
            work.insert(key);
        }
        if self.travelled == u64::MAX {
            self.travelled = 0;
        }
    }

    pub(super) fn schedule(&mut self, key: K, remaining: f64) {
        self.remove(key);
        // Round travel up and margins down. A zero margin is safe until
        // nonzero motion. Callers recheck the original anchor on a wakeup.
        let deadline = self
            .travelled
            .saturating_add(((remaining * self.units).floor() as u64).max(1));
        self.scheduled.insert(key, deadline);
        self.due.insert((deadline, key));
    }

    pub(super) fn remove(&mut self, key: K) {
        if let Some(deadline) = self.scheduled.remove(&key) {
            self.due.remove(&(deadline, key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_motion_replays_only_due_and_current_owners() {
        let mut deadlines = MotionDeadlines::new(4096.0);
        let mut work = BTreeSet::new();
        deadlines.schedule(1, 0.25);
        deadlines.schedule(2, 1.0);
        deadlines.schedule(3, 0.25);
        deadlines.remove(3);
        deadlines.schedule(2, 0.75);
        deadlines.advance(0.125, &mut work);
        assert!(work.is_empty());
        deadlines.advance(0.125, &mut work);
        assert_eq!(work, BTreeSet::from([1]));
        work.clear();
        deadlines.schedule(1, 0.0);
        deadlines.advance(0.0, &mut work);
        assert!(work.is_empty());
        deadlines.advance(0.5, &mut work);
        assert_eq!(work, BTreeSet::from([1, 2]));
    }
}
