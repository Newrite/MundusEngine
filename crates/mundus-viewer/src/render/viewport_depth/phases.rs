use bevy::prelude::*;
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Instant,
};

/// Shared only by an explicit fixed HDR capture and its asynchronous readbacks.
#[derive(Clone, Resource)]
pub(crate) struct HdrPhases {
    required: NonZeroUsize,
    origin: Instant,
    samples: Arc<Mutex<Samples>>,
}

#[derive(Default)]
struct Samples {
    generation: Option<u64>,
    jitter: Vec<Option<[u32; 2]>>,
}

impl HdrPhases {
    pub(crate) fn new(required: NonZeroUsize) -> Self {
        Self {
            required,
            origin: Instant::now(),
            samples: Default::default(),
        }
    }

    pub(crate) fn elapsed_us(&self) -> u128 {
        self.origin.elapsed().as_micros()
    }

    fn key(jitter: Option<Vec2>) -> Option<[u32; 2]> {
        jitter.map(|j| j.to_array().map(f32::to_bits))
    }

    pub(super) fn defer_duplicate(&self, generation: u64, jitter: Option<Vec2>) -> bool {
        let s = self.samples.lock().unwrap();
        s.generation == Some(generation)
            && s.jitter.len() < self.required.get()
            && s.jitter.contains(&Self::key(jitter))
    }

    pub(super) fn record(&self, generation: u64, jitter: Option<Vec2>) {
        let mut s = self.samples.lock().unwrap();
        if s.generation.is_some_and(|old| generation < old) {
            return;
        }
        if s.generation != Some(generation) {
            s.generation = Some(generation);
            s.jitter.clear();
        }
        let key = Self::key(jitter);
        if s.jitter.len() < self.required.get() && !s.jitter.contains(&key) {
            s.jitter.push(key);
            info!(
                "viewport_hdr phase generation={generation} jitter={jitter:?} registered={} required={}",
                s.jitter.len(),
                self.required
            );
        }
    }

    pub(crate) fn ready(&self, generation: u64) -> bool {
        let s = self.samples.lock().unwrap();
        s.generation == Some(generation) && s.jitter.len() == self.required.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_capture_needs_distinct_completed_phases_from_the_bound_generation() {
        let phases = HdrPhases::new(NonZeroUsize::new(2).unwrap());
        phases.record(4, Some(Vec2::X));
        assert!(phases.defer_duplicate(4, Some(Vec2::X)));
        assert!(!phases.defer_duplicate(4, Some(Vec2::Y)));
        phases.record(4, Some(Vec2::X));
        assert!(!phases.ready(4));
        phases.record(5, Some(Vec2::Y));
        phases.record(4, Some(Vec2::Y));
        assert!(!phases.ready(4));
        assert!(!phases.ready(5));
        phases.record(5, Some(Vec2::X));
        assert!(phases.ready(5));
        assert!(!phases.defer_duplicate(5, Some(Vec2::X)));
    }
}
