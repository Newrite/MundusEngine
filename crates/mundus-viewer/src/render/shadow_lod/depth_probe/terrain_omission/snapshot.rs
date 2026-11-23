//! Gather a bounded slice from each ordinary shadow pass while the seed is current.
use super::{Candidate, capture_candidate};
use bevy::{
    pbr::{Shadow, ShadowDepthSeedDraws, ShadowDepthSeedObserver, ShadowDepthSeedWork},
    prelude::{World, info},
};
use std::{
    mem::{size_of, size_of_val},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const OBSERVE_CPU: Duration = Duration::from_micros(400);
const OBSERVE_ITEMS: u32 = 768;
const INPUT_BYTES: usize = 64 << 20;

#[derive(Default)]
pub(super) struct Collection {
    next: u64,
    pending: Option<Arc<Frame>>,
    batches: Vec<Vec<Candidate>>,
    bytes: usize,
    groups: usize,
    frames: u32,
    max_observe: Duration,
    missed: u8,
}

struct Frame {
    remaining: usize,
    batch: Mutex<Batch>,
    progress: OnceLock<Progress>,
}

#[derive(Default)]
struct Batch {
    candidates: Vec<Candidate>,
    bytes: usize,
    at_capacity: bool,
}

struct Progress {
    next: u64,
    complete: bool,
    items: u32,
    elapsed: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CollectionStatus {
    Pending,
    Complete,
    Unavailable,
}

impl Collection {
    pub(super) fn has_payload(&self) -> bool {
        self.pending.is_some() || !self.batches.is_empty()
    }

    pub(super) fn miss(&mut self) -> CollectionStatus {
        self.missed += 1;
        if self.missed >= 2 {
            CollectionStatus::Unavailable
        } else {
            CollectionStatus::Pending
        }
    }

    pub(super) fn advance(&mut self) -> CollectionStatus {
        let Some(frame) = self.pending.take() else {
            return CollectionStatus::Pending;
        };
        let Some(progress) = frame.progress.get() else {
            return self.miss();
        };
        let Ok(mut batch) = frame.batch.lock() else {
            return CollectionStatus::Unavailable;
        };
        self.next = progress.next;
        self.frames += 1;
        self.max_observe = self.max_observe.max(progress.elapsed);
        self.missed = 0;
        self.bytes += batch.bytes;
        self.groups += batch.candidates.len();
        if !batch.candidates.is_empty() {
            self.batches.push(std::mem::take(&mut batch.candidates));
        }
        if progress.complete || batch.at_capacity {
            CollectionStatus::Complete
        } else {
            debug_assert!(progress.items != 0);
            CollectionStatus::Pending
        }
    }

    pub(super) fn observe(&mut self) -> ShadowDepthSeedWork {
        let frame = Arc::new(Frame {
            remaining: INPUT_BYTES - self.bytes,
            batch: Mutex::default(),
            progress: OnceLock::default(),
        });
        self.pending = Some(frame.clone());
        ShadowDepthSeedWork::Observe {
            from: self.next,
            limit: OBSERVE_CPU,
            max_items: OBSERVE_ITEMS,
            observer: frame,
        }
    }

    pub(super) fn finish(self, seed_frame: u32, frame: u32) -> Vec<Vec<Candidate>> {
        info!(
            seed_frame,
            frame,
            frames = self.frames,
            scanned_through = self.next,
            groups = self.groups,
            bytes = self.bytes,
            max_observe_us = self.max_observe.as_micros() as u64,
            "captured stock C3 terrain omission inputs"
        );
        self.batches
    }
}

impl ShadowDepthSeedObserver for Frame {
    fn observe(&self, world: &World, draws: &ShadowDepthSeedDraws<'_>, item: &Shadow) -> bool {
        if self.progress.get().is_some() {
            return false;
        }
        let Some(candidate) = capture_candidate(world, draws, item) else {
            return true;
        };
        let Ok(mut batch) = self.batch.lock() else {
            return false;
        };
        let charge = size_of::<Candidate>() * 3 + size_of_val(&*candidate.poses);
        let Some(next) = batch
            .bytes
            .checked_add(charge)
            .filter(|&next| next <= self.remaining)
        else {
            batch.at_capacity = true;
            return false;
        };
        batch.bytes = next;
        batch.candidates.push(candidate);
        true
    }

    fn finish(&self, next: u64, complete: bool, items: u32, elapsed: Duration) {
        let _ = self.progress.set(Progress {
            next,
            complete,
            items,
            elapsed,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_only_after_the_physical_pass_confirms_prefix_and_progress() {
        let mut collection = Collection::default();
        assert!(matches!(
            collection.observe(),
            ShadowDepthSeedWork::Observe { from: 0, .. }
        ));
        collection
            .pending
            .as_ref()
            .unwrap()
            .finish(465, false, 400, Duration::from_micros(398));
        assert_eq!(collection.advance(), CollectionStatus::Pending);

        assert!(matches!(
            collection.observe(),
            ShadowDepthSeedWork::Observe { from: 465, .. }
        ));
        assert_eq!(collection.advance(), CollectionStatus::Pending);
        assert!(matches!(
            collection.observe(),
            ShadowDepthSeedWork::Observe { from: 465, .. }
        ));
        assert_eq!(collection.advance(), CollectionStatus::Unavailable);
        assert_eq!(collection.max_observe, Duration::from_micros(398));
        assert_eq!(collection.frames, 1);
    }
}
