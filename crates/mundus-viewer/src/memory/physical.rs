//! Gross backing growth between asynchronous native memory observations.
//!
//! The shared ledger serializes changes to this state. Descriptor bytes are
//! charged before creating a GPU allocation. Only a new native observation
//! removes successful creations from the epoch charge.

#[derive(Default)]
pub(super) struct Physical {
    created: u128,
    pending: u64,
    last_ticket: u128,
    observation: Option<Observation>,
    revision: u128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Observation {
    ticket: SampleTicket,
    limits: NativeLimits,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SampleTicket {
    sequence: u128,
    created: u128,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct NativeLimits {
    pub(super) local: Option<Headroom>,
    pub(super) unified: Option<Headroom>,
}

/// Signed headroom in bytes after applying an observed usage and margin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Headroom {
    pub(super) target: i128,
    pub(super) hard: i128,
}

impl Headroom {
    fn limit(self, transition: bool) -> i128 {
        if transition {
            self.hard
        } else {
            self.target.min(self.hard)
        }
    }

    fn available(self, demand: u128, transition: bool) -> u64 {
        let limit = u128::try_from(self.limit(transition)).unwrap_or(0);
        u64::try_from(limit.saturating_sub(demand)).unwrap_or(u64::MAX)
    }

    fn overage(self, demand: u128, transition: bool) -> u128 {
        let limit = self.limit(transition);
        match u128::try_from(limit) {
            Ok(available) => demand.saturating_sub(available),
            Err(_) => demand.saturating_add(limit.unsigned_abs()),
        }
    }
}

/// When the native local segment is unavailable, only the caller can grant
/// an allocation against an alternate limit based on known ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LocalFallback {
    NotGranted,
    Granted,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Overage {
    pub(super) local: u128,
    pub(super) unified: u128,
}

/// Positive incremental backing capacity. An absent domain supplies no native
/// constraint. Callers apply the separately managed fallback for the local domain.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct AvailableGrowth {
    pub(super) local: Option<u64>,
    pub(super) unified: Option<u64>,
}

/// The caller must consume this grant with `Physical::finish` on its originating
/// counter, including on cancellation. The ledger can wrap it in an RAII lease.
#[derive(Debug)]
#[must_use = "finish the pending growth after creation or cancellation"]
pub(super) struct PendingGrowth(u64);

impl Physical {
    /// Capture this before dispatching the query for this counter's device.
    pub(super) fn start_sample(&mut self) -> SampleTicket {
        self.last_ticket += 1;
        SampleTicket {
            sequence: self.last_ticket,
            created: self.created,
        }
    }

    /// Install the limits associated with this ticket. Updating margins on
    /// the same observation preserves the watermark. Older receipts are ignored.
    pub(super) fn apply_sample(&mut self, ticket: SampleTicket, limits: NativeLimits) -> bool {
        assert!(ticket.sequence <= self.last_ticket && ticket.created <= self.created);
        let next = Observation { ticket, limits };
        if self
            .observation
            .is_some_and(|current| current.ticket.sequence > ticket.sequence || current == next)
        {
            return false;
        }
        self.observation = Some(next);
        self.revision += 1;
        true
    }

    pub(super) fn needs_local_fallback(&self) -> bool {
        self.observation
            .is_none_or(|observation| observation.limits.local.is_none())
    }

    /// Uncreated backing already promised to callers. An alternate owned
    /// backing limit can add this to its live total without duplicating it.
    pub(super) fn pending_bytes(&self) -> u64 {
        self.pending
    }

    /// Accepted demand that may be absent from the applied observation.
    /// Pending grants are included even if acquired before its ticket.
    pub(super) fn outstanding_growth(&self) -> Option<u128> {
        self.observation
            .map(|observation| self.growth_since(observation.ticket))
    }

    /// Advisory positive growth to consider before building a candidate.
    /// The caller includes any prospective host reservation in the same input.
    pub(super) fn available_growth(
        &self,
        uncredited_host: u64,
        transition: bool,
    ) -> AvailableGrowth {
        let Some(observation) = self.observation else {
            return AvailableGrowth::default();
        };
        let growth = self.growth_since(observation.ticket);
        AvailableGrowth {
            local: observation
                .limits
                .local
                .map(|limit| limit.available(growth, transition)),
            unified: observation.limits.unified.map(|limit| {
                limit.available(
                    growth.saturating_add(u128::from(uncredited_host)),
                    transition,
                )
            }),
        }
    }

    /// Report how far each active native limit is exceeded. The input is
    /// current host reservations, excluding only known sampled host backing.
    pub(super) fn overage(&self, uncredited_host: u64, transition: bool) -> Overage {
        self.overage_with_growth(0, uncredited_host, transition)
    }

    /// Changes on an applied observation or the return of unused grant bytes.
    /// Callers also need to consider changes to the host or fallback allowance.
    pub(super) fn revision(&self) -> u128 {
        self.revision
    }

    /// Evaluate incremental backing growth. The caller separately admits
    /// host staging and any logical asset limits before committing the work.
    pub(super) fn try_reserve(
        &mut self,
        bytes: u64,
        uncredited_host: u64,
        transition: bool,
        local_fallback: LocalFallback,
    ) -> Option<PendingGrowth> {
        // Reusing compatible backing places no new demand on physical limits.
        if bytes == 0 {
            return Some(PendingGrowth(0));
        }
        if self.needs_local_fallback() && local_fallback != LocalFallback::Granted {
            return None;
        }
        let pending = self.pending.checked_add(bytes)?;
        // Leave representable room to commit every outstanding grant.
        self.created.checked_add(u128::from(pending))?;
        if self.overage_with_growth(bytes, uncredited_host, transition) != Overage::default() {
            return None;
        }
        self.pending = pending;
        Some(PendingGrowth(bytes))
    }

    /// Promote actually created bytes and release any unused part of the
    /// grant. A failed or canceled operation that created no backing passes zero.
    pub(super) fn finish(&mut self, grant: PendingGrowth, created: u64) {
        assert!(
            created <= grant.0,
            "created backing exceeds the pending grant"
        );
        self.pending = self
            .pending
            .checked_sub(grant.0)
            .expect("pending grant belongs to this counter");
        self.created += u128::from(created);
        if created < grant.0 {
            self.revision += 1;
        }
    }

    /// Charge backing observed outside the managed grant path. This does not
    /// authorize its creation or return an existing pending grant.
    pub(super) fn record_unmanaged_creation(&mut self, bytes: u128) -> Option<()> {
        let created = self.created.checked_add(bytes)?;
        created.checked_add(u128::from(self.pending))?;
        self.created = created;
        Some(())
    }

    fn growth_since(&self, ticket: SampleTicket) -> u128 {
        self.created - ticket.created + u128::from(self.pending)
    }

    fn overage_with_growth(&self, bytes: u64, uncredited_host: u64, transition: bool) -> Overage {
        let Some(observation) = self.observation else {
            return Overage::default();
        };
        let growth = self
            .growth_since(observation.ticket)
            .saturating_add(u128::from(bytes));
        Overage {
            local: observation
                .limits
                .local
                .map_or(0, |limit| limit.overage(growth, transition)),
            unified: observation.limits.unified.map_or(0, |limit| {
                limit.overage(
                    growth.saturating_add(u128::from(uncredited_host)),
                    transition,
                )
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LocalFallback::{Granted, NotGranted};

    fn local(target: i128, hard: i128) -> NativeLimits {
        NativeLimits {
            local: Some(Headroom { target, hard }),
            unified: None,
        }
    }

    #[test]
    fn pending_before_ticket_and_created_during_query_are_charged_once() {
        let mut counter = Physical::default();
        let initial = counter.start_sample();
        counter.apply_sample(initial, local(100, 120));
        let earlier = counter.try_reserve(30, 0, false, NotGranted).unwrap();
        let inflight = counter.start_sample();
        let later = counter.try_reserve(20, 0, false, NotGranted).unwrap();
        counter.finish(earlier, 30);
        assert_eq!(counter.outstanding_growth(), Some(50));
        counter.apply_sample(inflight, local(60, 80));
        assert_eq!(counter.outstanding_growth(), Some(50));
        assert!(counter.try_reserve(11, 0, false, NotGranted).is_none());
        let fit = counter.try_reserve(10, 0, false, NotGranted).unwrap();
        counter.finish(later, 20);
        assert_eq!(counter.outstanding_growth(), Some(60));
        counter.finish(fit, 0);
        assert_eq!(counter.outstanding_growth(), Some(50));
    }

    #[test]
    fn pre_ticket_grant_stays_pending_when_the_receipt_arrives_first() {
        let mut counter = Physical::default();
        let hold = counter.try_reserve(15, 0, false, Granted).unwrap();
        assert_eq!(counter.pending_bytes(), 15);
        let sample = counter.start_sample();
        counter.apply_sample(sample, local(30, 30));
        assert_eq!(counter.outstanding_growth(), Some(15));
        counter.finish(hold, 15);
        assert_eq!(counter.pending_bytes(), 0);
        assert_eq!(counter.outstanding_growth(), Some(15));
    }

    #[test]
    fn same_sample_reapply_preserves_grants_and_older_receipts_cannot_reopen_capacity() {
        let mut counter = Physical::default();
        let old = counter.start_sample();
        let limits = local(100, 120);
        counter.apply_sample(old, limits);
        let current = counter.try_reserve(45, 0, false, NotGranted).unwrap();
        let revision = counter.revision();
        assert!(!counter.apply_sample(old, limits));
        assert_eq!(counter.revision(), revision);
        assert_eq!(counter.outstanding_growth(), Some(45));
        counter.finish(current, 45);
        assert_eq!(counter.outstanding_growth(), Some(45));

        let hold = counter.try_reserve(20, 0, false, NotGranted).unwrap();
        let cut = counter.start_sample();
        counter.apply_sample(cut, local(15, 30));
        assert_eq!(counter.outstanding_growth(), Some(20));
        assert_eq!(counter.overage(0, false).local, 5);
        assert_eq!(counter.available_growth(0, false).local, Some(0));
        assert_eq!(counter.available_growth(0, true).local, Some(10));
        assert!(!counter.apply_sample(old, limits));
        assert!(counter.try_reserve(1, 0, false, NotGranted).is_none());
        let transition = counter.try_reserve(10, 0, true, NotGranted).unwrap();
        counter.finish(transition, 0);
        counter.finish(hold, 0);
        assert_eq!(counter.overage(0, false).local, 0);
    }

    #[test]
    fn changed_margins_keep_the_same_watermark() {
        let mut counter = Physical::default();
        let ticket = counter.start_sample();
        counter.apply_sample(ticket, local(30, 40));
        let hold = counter.try_reserve(25, 0, false, NotGranted).unwrap();
        counter.finish(hold, 25);
        assert!(counter.apply_sample(ticket, local(20, 40)));
        assert_eq!(counter.outstanding_growth(), Some(25));
        assert_eq!(counter.overage(0, false).local, 5);
    }

    #[test]
    fn partial_abort_only_releases_the_bytes_not_created() {
        let mut counter = Physical::default();
        let sample = counter.start_sample();
        counter.apply_sample(sample, local(25, 35));
        let grant = counter.try_reserve(20, 0, false, NotGranted).unwrap();
        let revision = counter.revision();
        counter.finish(grant, 9);
        assert_eq!(counter.outstanding_growth(), Some(9));
        assert!(counter.revision() > revision);
        let next = counter.try_reserve(16, 0, false, NotGranted).unwrap();
        assert!(counter.try_reserve(1, 0, false, NotGranted).is_none());
        counter.finish(next, 0);
        assert_eq!(counter.outstanding_growth(), Some(9));
    }

    #[test]
    fn observed_unmanaged_creation_uses_headroom_without_touching_grants() {
        let mut counter = Physical::default();
        counter.record_unmanaged_creation(10).unwrap();
        let sample = counter.start_sample();
        counter.apply_sample(sample, local(40, 60));
        let grant = counter.try_reserve(13, 0, false, NotGranted).unwrap();
        counter.record_unmanaged_creation(19).unwrap();
        assert!(counter.record_unmanaged_creation(u128::MAX).is_none());
        assert_eq!(counter.pending_bytes(), 13);
        assert_eq!(counter.outstanding_growth(), Some(32));
        assert_eq!(counter.available_growth(0, false).local, Some(8));
        counter.finish(grant, 0);
        assert_eq!(counter.outstanding_growth(), Some(19));
    }

    #[test]
    fn missing_local_requires_fallback_and_unified_still_checks_host() {
        let mut counter = Physical::default();
        assert!(counter.needs_local_fallback());
        assert_eq!(counter.outstanding_growth(), None);
        assert!(counter.try_reserve(20, 20, false, NotGranted).is_none());
        let sample = counter.start_sample();
        counter.apply_sample(
            sample,
            NativeLimits {
                local: None,
                unified: Some(Headroom {
                    target: 40,
                    hard: 50,
                }),
            },
        );
        assert!(counter.try_reserve(20, 20, false, NotGranted).is_none());
        assert!(counter.try_reserve(21, 20, false, Granted).is_none());
        let grant = counter.try_reserve(20, 20, false, Granted).unwrap();
        assert_eq!(
            counter.available_growth(25, true),
            AvailableGrowth {
                local: None,
                unified: Some(5),
            }
        );
        assert_eq!(counter.overage(25, false).unified, 5);
        assert_eq!(counter.overage(25, true).unified, 0);
        counter.finish(grant, 20);
    }

    #[test]
    fn zero_growth_can_reuse_existing_slabs_under_deficit() {
        let mut counter = Physical::default();
        let sample = counter.start_sample();
        counter.apply_sample(
            sample,
            NativeLimits {
                local: Some(Headroom {
                    target: -17,
                    hard: -3,
                }),
                unified: Some(Headroom {
                    target: -10,
                    hard: 4,
                }),
            },
        );
        assert_eq!(
            counter.overage(20, false),
            Overage {
                local: 17,
                unified: 30
            }
        );
        assert_eq!(
            counter.overage(20, true),
            Overage {
                local: 3,
                unified: 16
            }
        );
        assert!(counter.try_reserve(1, 0, true, NotGranted).is_none());
        let existing = counter.try_reserve(0, 20, false, NotGranted).unwrap();
        let revision = counter.revision();
        counter.finish(existing, 0);
        assert_eq!(counter.outstanding_growth(), Some(0));
        assert_eq!(counter.revision(), revision);
    }
}
