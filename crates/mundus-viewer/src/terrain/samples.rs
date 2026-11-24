//! Logical ownership of the unique sample image, separate from the shared
//! patch mesh and packed vegetation tables. The scheduler reserves a cohort
//! before starting any member of an atomic terrain cut or edit. A dormant
//! page keeps its lease and preparation certificate. Source changes or device
//! replacement revoke the affected certificates before re-admission.
use super::{Account, Cost, Lease};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct SampleBudget {
    pub(super) account: Option<Account>,
    pub(super) coverage: Option<u64>,
    optional: Option<u64>,
}

impl SampleBudget {
    pub(super) fn begin(&mut self) {
        self.coverage = None;
        self.optional = None;
    }

    fn denied(&mut self, bytes: u64, required: bool) {
        let need = if required {
            &mut self.coverage
        } else {
            &mut self.optional
        };
        *need = Some(need.map_or(bytes, |old| old.min(bytes)));
    }

    pub(super) fn retry_ready(&self) -> bool {
        self.account.as_ref().is_some_and(|account| {
            self.coverage
                .is_some_and(|bytes| bytes <= account.coverage_free())
                || self
                    .optional
                    .is_some_and(|bytes| bytes <= account.free() && account.allows_growth())
        })
    }

    pub(super) fn reserve(&mut self, cost: Cost, required: bool) -> Result<Option<Lease>, ()> {
        let Some(account) = &self.account else {
            return Ok(None);
        };
        let bytes = cost.sample_bytes();
        let lease = if required {
            account.reserve_coverage(bytes)
        } else if account.allows_growth() {
            account.reserve(bytes)
        } else {
            None
        };
        lease.map(Some).ok_or_else(|| self.denied(bytes, required))
    }

    pub(super) fn reserve_cut<K: Ord>(
        &mut self,
        total: u64,
        members: impl Iterator<Item = (K, Cost)>,
        required: bool,
    ) -> Result<BTreeMap<K, Lease>, u64> {
        let mut leases = BTreeMap::new();
        let Some(account) = &self.account else {
            return Ok(leases);
        };
        if total == 0 {
            return Ok(leases);
        }
        let free = if required {
            account.coverage_free()
        } else if account.allows_growth() {
            account.free()
        } else {
            0
        };
        if total > free {
            self.denied(total, required);
            return Err(free);
        }
        for (key, cost) in members {
            // A concurrent backing allocation can win after the aggregate
            // headroom check. Dropping the partial map cancels every grant.
            let bytes = cost.sample_bytes();
            let grant = if required {
                account.reserve_coverage(bytes)
            } else {
                account.reserve(bytes)
            };
            let Some(lease) = grant else {
                drop(leases);
                let available = if required {
                    account.coverage_free()
                } else {
                    account.free()
                };
                self.denied(total, required);
                return Err(available);
            };
            leases.insert(key, lease);
        }
        Ok(leases)
    }

    pub(super) fn denied_by_headroom(&self) -> bool {
        self.account.as_ref().is_some_and(|account| {
            self.coverage
                .is_some_and(|need| need > account.coverage_free())
                || self.optional.is_some_and(|need| need > account.free())
        })
    }

    pub(super) fn pressured(&self) -> bool {
        self.account
            .as_ref()
            .is_some_and(|account| account.pressure() != 0)
    }
}
