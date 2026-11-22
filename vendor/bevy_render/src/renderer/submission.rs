use super::wgpu_wrapper;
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
