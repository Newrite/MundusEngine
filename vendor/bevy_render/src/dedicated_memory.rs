//! A renderer owner can use a host memory policy without depending on its ledger.

use std::sync::{Arc, Mutex};

use crate::renderer::RenderQueue;

/// The host charge for one independently reclaimable GPU allocation.
pub trait DedicatedGpuLease: Send + Sync + 'static {
    /// The render owner created the charged backing.
    fn confirm(&mut self);

    /// Reclassify an existing physical charge when optional backing becomes frame-pinned, or vice versa.
    fn set_pinned(&mut self, _pinned: bool) {}

    /// The backing is no longer used by new submissions.
    fn retire(&mut self);
}

type Policy = dyn Fn(u64) -> Option<Box<dyn DedicatedGpuLease>> + Send + Sync;
type Release = Box<dyn FnOnce() + Send + Sync>;
type Retired = Arc<Mutex<Vec<Retirement>>>;

struct Retirement {
    lease: Option<Box<dyn DedicatedGpuLease>>,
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
            state: ReservationState::Reserved,
        })
    }

    /// Bytes still needed after projected releases have been considered.
    pub fn pressure(&self) -> u64 {
        (self.pressure)()
    }

    /// Return a suballocation to its owner after all prior readers have finished.
    pub fn recycle_after_use(&self, recycle: impl FnOnce() + Send + Sync + 'static) {
        self.retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Retirement {
                lease: None,
                destroy: Some(Box::new(recycle)),
            });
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
    state: ReservationState,
}

enum ReservationState {
    Reserved,
    Allocating,
    Confirmed,
}

impl DedicatedGpuReservation {
    /// The coordinated group has started creating its backing descriptors.
    ///
    /// Dropping an unused permit returns it immediately. Once backing creation
    /// begins, even a partially prepared group must retire at the queue fence.
    pub fn begin_allocation(&mut self) {
        if matches!(self.state, ReservationState::Reserved) {
            self.state = ReservationState::Allocating;
        }
    }

    /// Mark descriptor creation complete.
    pub fn confirm(&mut self) {
        if !matches!(self.state, ReservationState::Confirmed)
            && let Some(lease) = &mut self.lease
        {
            lease.confirm();
            self.state = ReservationState::Confirmed;
        }
    }

    /// Keep the acquisition and physical identity while changing its policy class.
    pub fn set_pinned(&mut self, pinned: bool) {
        if let Some(lease) = &mut self.lease {
            lease.set_pinned(pinned);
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
        if matches!(self.state, ReservationState::Reserved) {
            return;
        }
        if let Some(mut lease) = self.lease.take() {
            lease.retire();
            self.retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Retirement {
                    lease: Some(lease),
                    destroy: self.destroy.take(),
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Charge(Arc<Mutex<Vec<&'static str>>>);

    impl DedicatedGpuLease for Charge {
        fn confirm(&mut self) {
            self.0.lock().unwrap().push("confirm");
        }

        fn retire(&mut self) {
            self.0.lock().unwrap().push("retire");
        }
    }

    impl Drop for Charge {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("release");
        }
    }

    #[test]
    fn unallocated_reservation_can_cancel_but_partial_backing_must_retire() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let charged = events.clone();
        let budget =
            DedicatedGpuBudget::new(move |_| Some(Box::new(Charge(charged.clone()))), || 0);
        drop(budget.reserve(128).unwrap());
        assert_eq!(*events.lock().unwrap(), ["release"]);
        assert!(budget.retired.lock().unwrap().is_empty());

        let mut partial = budget.reserve(128).unwrap();
        partial.begin_allocation();
        drop(partial);
        assert_eq!(*events.lock().unwrap(), ["release", "retire"]);
        assert_eq!(budget.retired.lock().unwrap().len(), 1);

        let mut created = budget.reserve(128).unwrap();
        created.confirm();
        created.confirm();
        drop(created);
        assert_eq!(
            *events.lock().unwrap(),
            ["release", "retire", "confirm", "retire"]
        );
        assert_eq!(budget.retired.lock().unwrap().len(), 2);
    }
}
