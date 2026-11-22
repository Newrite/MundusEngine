use super::{wgpu_wrapper, PendingCommandBuffers};
use alloc::sync::Arc;
use bevy_ecs::prelude::Resource;
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU64, Ordering},
};
use wgpu::{CommandBuffer, Queue, SubmissionIndex};

wgpu_wrapper!(#[derive(Clone)] struct WrappedQueue(Queue));

/// Process-local identity and number of observed submit calls on this RenderQueue handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueSubmitSnapshot {
    pub queue_id: u64,
    pub submitted: u64,
}

struct SubmitObserver {
    queue_id: u64,
    submitted: AtomicU64,
}

/// The render queue used to submit command buffers and write GPU resources.
#[derive(Clone, Resource)]
pub struct RenderQueue {
    queue: WrappedQueue,
    observer: Option<Arc<SubmitObserver>>,
}

impl RenderQueue {
    pub fn new(queue: Queue) -> Self {
        Self {
            queue: WrappedQueue::new(queue),
            observer: None,
        }
    }

    pub fn into_inner(self) -> Queue {
        self.queue.into_inner()
    }

    /// Enables observation on this handle and its subsequent clones.
    /// Direct wgpu queue calls and previously cloned handles are outside the observer.
    pub fn observe_submissions(&mut self) -> QueueSubmitSnapshot {
        static NEXT_QUEUE: AtomicU64 = AtomicU64::new(1);
        let observer = self.observer.get_or_insert_with(|| {
            Arc::new(SubmitObserver {
                queue_id: NEXT_QUEUE.fetch_add(1, Ordering::Relaxed),
                submitted: AtomicU64::new(0),
            })
        });
        observer.snapshot()
    }

    pub fn submission_snapshot(&self) -> Option<QueueSubmitSnapshot> {
        self.observer.as_ref().map(|observer| observer.snapshot())
    }

    /// Submits to wgpu unchanged. Capture ordinals count returned submit calls.
    pub fn submit(&self, buffers: impl IntoIterator<Item = CommandBuffer>) -> SubmissionIndex {
        let submission = self.queue.submit(buffers);
        if let Some(observer) = &self.observer {
            observer.submitted.fetch_add(1, Ordering::Relaxed);
        }
        submission
    }
}

impl SubmitObserver {
    fn snapshot(&self) -> QueueSubmitSnapshot {
        QueueSubmitSnapshot {
            queue_id: self.queue_id,
            submitted: self.submitted.load(Ordering::Relaxed),
        }
    }
}

impl Deref for RenderQueue {
    type Target = Queue;
    fn deref(&self) -> &Queue {
        &self.queue
    }
}

impl DerefMut for RenderQueue {
    fn deref_mut(&mut self) -> &mut Queue {
        // A caller can replace the underlying queue through this reference.
        self.observer = None;
        &mut self.queue
    }
}

/// Queue and pending-list positions at a render graph boundary.
#[derive(Clone, Copy)]
pub struct PendingSubmitBoundary {
    queue: QueueSubmitSnapshot,
    drains: u64,
}

impl PendingSubmitBoundary {
    pub fn observe(queue: &mut RenderQueue, pending: &mut PendingCommandBuffers) -> Self {
        Self {
            queue: queue.observe_submissions(),
            drains: pending.observe_drains(),
        }
    }
    pub fn queue_id(&self) -> u64 {
        self.queue.queue_id
    }

    pub fn snapshot(queue: &RenderQueue, pending: &PendingCommandBuffers) -> Option<Self> {
        Some(Self {
            queue: queue.submission_snapshot()?,
            drains: pending.observed_drains()?,
        })
    }

    /// Confirms one pending batch reached this queue during the graph submit set.
    pub fn submitted_batch(
        start: Option<Self>,
        before: Option<Self>,
        after: Option<Self>,
    ) -> Result<QueueSubmitSnapshot, &'static str> {
        let (Some(start), Some(before), Some(after)) = (start, before, after) else {
            return Err("missing_submit_boundary");
        };
        if start.queue.queue_id != before.queue.queue_id
            || before.queue.queue_id != after.queue.queue_id
        {
            return Err("queue_changed");
        }
        if start.drains != before.drains {
            return Err("early_pending_drain");
        }
        if after.drains.checked_sub(before.drains) != Some(1) {
            return Err("pending_drain_count");
        }
        if after.queue.submitted.checked_sub(before.queue.submitted) != Some(1) {
            return Err("queue_submit_count");
        }
        Ok(after.queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attribution_requires_a_single_graph_drain_and_submit_on_the_same_queue() {
        let point = |queue_id, submitted, drains| {
            Some(PendingSubmitBoundary {
                queue: QueueSubmitSnapshot {
                    queue_id,
                    submitted,
                },
                drains,
            })
        };
        let start = point(7, 35, 12);
        let before = point(7, 40, 12);
        let after = point(7, 41, 13);
        assert_eq!(
            PendingSubmitBoundary::submitted_batch(start, before, after),
            Ok(after.unwrap().queue)
        );
        assert_eq!(
            PendingSubmitBoundary::submitted_batch(None, before, after),
            Err("missing_submit_boundary")
        );
        assert_eq!(
            PendingSubmitBoundary::submitted_batch(start, before, point(8, 41, 13)),
            Err("queue_changed")
        );
        assert_eq!(
            PendingSubmitBoundary::submitted_batch(start, point(7, 40, 13), after),
            Err("early_pending_drain")
        );
        for drains in [12, 14] {
            assert_eq!(
                PendingSubmitBoundary::submitted_batch(start, before, point(7, 41, drains)),
                Err("pending_drain_count")
            );
        }
        for submitted in [40, 42] {
            assert_eq!(
                PendingSubmitBoundary::submitted_batch(start, before, point(7, submitted, 13)),
                Err("queue_submit_count")
            );
        }
    }
}
