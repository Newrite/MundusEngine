//! A renderer owner can use a host memory policy without depending on its ledger.

use std::sync::{Arc, Mutex};

use crate::renderer::RenderQueue;

/// The host charge for one independently reclaimable GPU allocation.
pub trait DedicatedGpuLease: Send + Sync + 'static {
    /// The render owner created the charged backing.
    fn confirm(&mut self);

    /// The backing is no longer used by new submissions.
    fn retire(&mut self);
}

type Policy = dyn Fn(u64) -> Option<Box<dyn DedicatedGpuLease>> + Send + Sync;
type Release = Box<dyn FnOnce() + Send + Sync>;
type Retired = Arc<Mutex<Vec<Retirement>>>;

struct Retirement {
    lease: Box<dyn DedicatedGpuLease>,
    destroy: Option<Release>,
}

/// Admission and queue-fenced retirement for one renderer owner.
pub struct DedicatedGpuBudget {
    reserve: Box<Policy>,
    pressure: Box<dyn Fn() -> u64 + Send + Sync>,
    retired: Retired,
}

impl DedicatedGpuBudget {
    /// Create an adapter for the application's policy and projected pressure.
    pub fn new(
        reserve: impl Fn(u64) -> Option<Box<dyn DedicatedGpuLease>> + Send + Sync + 'static,
        pressure: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            reserve: Box::new(reserve),
            pressure: Box::new(pressure),
            retired: Arc::default(),
        }
    }

    /// Reserve physical backing before creating the descriptor.
    pub fn reserve(&self, bytes: u64) -> Option<DedicatedGpuReservation> {
        Some(DedicatedGpuReservation {
            lease: Some((self.reserve)(bytes)?),
            retired: self.retired.clone(),
            destroy: None,
            bytes,
            confirmed: false,
        })
    }

    /// Bytes still needed after projected releases have been considered.
    pub fn pressure(&self) -> u64 {
        (self.pressure)()
    }

    /// Release withdrawn backing after its last possible queue readers.
    pub fn fence_retired(&self, queue: &RenderQueue) {
        let retired = std::mem::take(
            &mut *self
                .retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !retired.is_empty() {
            queue.on_submitted_work_done(move || {
                for Retirement { lease, destroy } in retired {
                    if let Some(destroy) = destroy {
                        destroy();
                    }
                    drop(lease);
                }
            });
        }
    }
}

/// A permit held by one allocation while available to renderer consumers.
pub struct DedicatedGpuReservation {
    lease: Option<Box<dyn DedicatedGpuLease>>,
    retired: Retired,
    destroy: Option<Release>,
    bytes: u64,
    confirmed: bool,
}

impl DedicatedGpuReservation {
    /// Mark descriptor creation complete.
    pub fn confirm(&mut self) {
        if !self.confirmed
            && let Some(lease) = &mut self.lease
        {
            lease.confirm();
            self.confirmed = true;
        }
    }

    /// The bytes released when this backing retires.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Destroy this backing at the fence when another cache can hold references.
    pub fn destroy_after_use(&mut self, destroy: impl FnOnce() + Send + Sync + 'static) {
        self.destroy = Some(Box::new(destroy));
    }
}

impl Drop for DedicatedGpuReservation {
    fn drop(&mut self) {
        if let Some(mut lease) = self.lease.take() {
            lease.retire();
            self.retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Retirement {
                    lease,
                    destroy: self.destroy.take(),
                });
        }
    }
}
