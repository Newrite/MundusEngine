use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};

#[derive(Clone)]
pub(super) struct Pool(Arc<Ledger>);

#[derive(Default)]
struct Ledger {
    observations: Mutex<()>,
    limit: AtomicU64,
    hard_limit: AtomicU64,
    reserved: AtomicU64,
    pending: AtomicU64,
    retiring: AtomicU64,
    replacement_source: AtomicU64,
    released: AtomicU64,
    replacements: AtomicU64,
    streams: [AtomicU64; 2],
    confirmed: [AtomicU64; 2],
    coverage_needs: [AtomicU64; 2],
    last_coverage: AtomicUsize,
}

#[derive(Clone, Copy)]
pub(crate) enum Consumer {
    Texture,
    Mesh,
}

#[derive(Clone)]
pub(crate) struct Account {
    pool: Pool,
    consumer: Consumer,
}

pub(crate) struct Lease {
    account: Account,
    bytes: u64,
    state: State,
    replacement: bool,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct PoolSnapshot {
    pub(crate) limit: u64,
    pub(crate) hard_limit: u64,
    pub(crate) reserved: u64,
    pub(crate) pending: u64,
    pub(crate) retiring: u64,
    pub(crate) released: u64,
    pub(crate) replacements: u64,
    pub(crate) texture: u64,
    pub(crate) mesh: u64,
    pub(crate) texture_coverage_need: u64,
    pub(crate) mesh_coverage_need: u64,
    pub(crate) confirmed: u64,
    pub(crate) texture_confirmed: u64,
    pub(crate) mesh_confirmed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Pending,
    Resident,
    Retiring,
}

impl Pool {
    pub(super) fn new(limit: u64) -> Self {
        Self(Arc::new(Ledger {
            limit: AtomicU64::new(limit),
            hard_limit: AtomicU64::new(limit),
            ..Default::default()
        }))
    }

    pub(super) fn account(&self, consumer: Consumer) -> Account {
        Account {
            pool: self.clone(),
            consumer,
        }
    }

    pub(super) fn set_limits(&self, limit: u64, hard_limit: u64) {
        let _observation = self.0.observations.lock().unwrap();
        self.0.hard_limit.store(hard_limit, Relaxed);
        self.0.limit.store(limit.min(hard_limit), Relaxed);
    }

    pub(super) fn limit(&self) -> u64 {
        self.0.limit.load(Relaxed)
    }

    pub(super) fn reserved(&self) -> u64 {
        self.0.reserved.load(Relaxed)
    }

    pub(super) fn committed(&self) -> u64 {
        self.reserved().saturating_sub(self.0.pending.load(Relaxed))
    }

    pub(super) fn snapshot(&self) -> PoolSnapshot {
        let state = &self.0;
        let _observation = state.observations.lock().unwrap();
        let texture_confirmed = state.confirmed[0].load(Relaxed);
        let mesh_confirmed = state.confirmed[1].load(Relaxed);
        PoolSnapshot {
            limit: self.limit(),
            hard_limit: state.hard_limit.load(Relaxed),
            reserved: self.reserved(),
            pending: state.pending.load(Relaxed),
            retiring: state.retiring.load(Relaxed),
            released: state.released.load(Relaxed),
            replacements: state.replacements.load(Relaxed),
            texture: state.streams[0].load(Relaxed),
            mesh: state.streams[1].load(Relaxed),
            texture_coverage_need: state.coverage_needs[0].load(Relaxed),
            mesh_coverage_need: state.coverage_needs[1].load(Relaxed),
            confirmed: texture_confirmed.saturating_add(mesh_confirmed),
            texture_confirmed,
            mesh_confirmed,
        }
    }

    fn coverage_claim(&self) -> Option<(usize, u64)> {
        let limit = self.limit();
        let last = self.0.last_coverage.load(Relaxed);
        [1 - last, last].into_iter().find_map(|owner| {
            let bytes = self.0.coverage_needs[owner].load(Relaxed);
            (bytes != 0 && bytes <= limit).then_some((owner, bytes))
        })
    }
}

impl Account {
    pub(crate) fn free(&self) -> u64 {
        self.available(self.pool.coverage_claim().map_or(0, |(_, bytes)| bytes))
    }

    pub(crate) fn coverage_free(&self) -> u64 {
        self.available(self.coverage_protection())
    }

    fn available(&self, protected: u64) -> u64 {
        self.pool
            .limit()
            .saturating_sub(protected)
            .saturating_sub(self.pool.reserved())
    }

    fn coverage_protection(&self) -> u64 {
        self.pool
            .coverage_claim()
            .filter(|&(owner, _)| owner != self.consumer as usize)
            .map_or(0, |(_, bytes)| bytes)
    }

    pub(crate) fn budget(&self) -> u64 {
        self.pool.limit()
    }

    pub(crate) fn set_coverage_need(&self, bytes: Option<u64>) {
        self.pool.0.coverage_needs[self.consumer as usize].store(bytes.unwrap_or(0), Relaxed);
    }

    pub(crate) fn allowance(&self) -> u64 {
        self.pool.0.streams[self.consumer as usize]
            .load(Relaxed)
            .saturating_add(self.free())
    }

    pub(crate) fn pressure(&self) -> u64 {
        let need = self.pool.coverage_claim().map_or(0, |(_, bytes)| bytes);
        self.pool
            .reserved()
            .saturating_add(need)
            .saturating_sub(self.pool.limit())
            .saturating_sub(self.pool.0.retiring.load(Relaxed))
            .saturating_sub(self.pool.0.replacement_source.load(Relaxed))
    }

    pub(crate) fn allows_growth(&self) -> bool {
        self.pool.0.replacement_source.load(Relaxed) == 0 && self.free() > 0 && self.pressure() == 0
    }

    pub(crate) fn reserve(&self, bytes: u64) -> Option<Lease> {
        let protected = self.pool.coverage_claim().map_or(0, |(_, bytes)| bytes);
        self.reserve_with_limit(bytes, self.pool.limit().saturating_sub(protected), false)
    }

    pub(crate) fn reserve_coverage(&self, bytes: u64) -> Option<Lease> {
        let lease = self.reserve_with_limit(
            bytes,
            self.pool.limit().saturating_sub(self.coverage_protection()),
            false,
        )?;
        self.pool
            .0
            .last_coverage
            .store(self.consumer as usize, Relaxed);
        self.set_coverage_need(None);
        Some(lease)
    }

    pub(crate) fn replacement_headroom(&self) -> u64 {
        let state = &self.pool.0;
        if self.pressure() == 0 || state.replacement_source.load(Relaxed) != 0 {
            return 0;
        }
        state
            .hard_limit
            .load(Relaxed)
            .saturating_sub(self.pool.reserved())
    }

    pub(crate) fn reserve_replacement(&self, bytes: u64, incumbent: &Lease) -> Option<Lease> {
        if bytes == 0
            || bytes >= incumbent.bytes
            || incumbent.state != State::Resident
            || incumbent.replacement
            || incumbent.account.consumer as usize != self.consumer as usize
            || !Arc::ptr_eq(&incumbent.account.pool.0, &self.pool.0)
            || bytes > self.replacement_headroom()
        {
            return None;
        }
        let state = &self.pool.0;
        state
            .replacement_source
            .compare_exchange(0, incumbent.bytes, Relaxed, Relaxed)
            .ok()?;
        let lease = self.reserve_with_limit(bytes, state.hard_limit.load(Relaxed), true);
        if lease.is_none() {
            state.replacement_source.store(0, Relaxed);
        }
        lease
    }

    fn reserve_with_limit(&self, bytes: u64, limit: u64, replacement: bool) -> Option<Lease> {
        let pool = &self.pool;
        let _observation = pool.0.observations.lock().unwrap();
        pool.0
            .reserved
            .try_update(Relaxed, Relaxed, |reserved| {
                let next = reserved.checked_add(bytes)?;
                (next <= limit).then_some(next)
            })
            .ok()?;
        pool.0.streams[self.consumer as usize].fetch_add(bytes, Relaxed);
        pool.0.pending.fetch_add(bytes, Relaxed);
        Some(Lease {
            account: self.clone(),
            bytes,
            state: State::Pending,
            replacement,
        })
    }
}

impl Lease {
    pub(crate) fn confirm(&mut self) {
        if self.state == State::Pending {
            let state = &self.account.pool.0;
            let _observation = state.observations.lock().unwrap();
            state.pending.fetch_sub(self.bytes, Relaxed);
            state.confirmed[self.account.consumer as usize].fetch_add(self.bytes, Relaxed);
            self.state = State::Resident;
        }
    }

    pub(crate) fn retire(&mut self) {
        debug_assert_ne!(self.state, State::Retiring);
        // An upload rejected by the asset verifier can still own GPU memory.
        self.confirm();
        let state = &self.account.pool.0;
        {
            let _observation = state.observations.lock().unwrap();
            state.retiring.fetch_add(self.bytes, Relaxed);
        }
        self.state = State::Retiring;
        self.clear_replacement();
    }

    fn clear_replacement(&mut self) -> bool {
        if std::mem::take(&mut self.replacement) {
            self.account.pool.0.replacement_source.store(0, Relaxed);
            true
        } else {
            false
        }
    }

    pub(crate) fn finish_replacement(&mut self) {
        if self.clear_replacement() {
            debug_assert_eq!(self.state, State::Resident);
            self.account.pool.0.replacements.fetch_add(1, Relaxed);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.clear_replacement();
        let pool = &self.account.pool.0;
        let _observation = pool.observations.lock().unwrap();
        pool.streams[self.account.consumer as usize].fetch_sub(self.bytes, Relaxed);
        // Publish the released capacity before clearing the reclaim already in
        // flight, so a concurrent pressure check cannot over-evict.
        pool.reserved.fetch_sub(self.bytes, Relaxed);
        match self.state {
            State::Pending => {
                pool.pending.fetch_sub(self.bytes, Relaxed);
            }
            State::Resident => {}
            State::Retiring => {
                pool.retiring.fetch_sub(self.bytes, Relaxed);
                pool.released.fetch_add(self.bytes, Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_stream_can_borrow_capacity_and_release_only_after_the_fence() {
        let pool = Pool::new(100);
        let mesh = pool.account(Consumer::Mesh);
        let texture = pool.account(Consumer::Texture);
        for _ in 0..32 {
            let mut mesh_lod = mesh.reserve(80).unwrap();
            assert_eq!(pool.committed(), 0);
            mesh_lod.confirm();
            let mut texture_mip = texture.reserve(20).unwrap();
            texture_mip.confirm();
            assert_eq!((mesh.allowance(), texture.allowance()), (80, 20));
            assert!(texture.reserve(1).is_none());

            pool.set_limits(20, 100);
            assert_eq!(mesh.pressure(), 80);
            mesh_lod.retire();
            assert_eq!(texture.pressure(), 0);
            assert_eq!(pool.committed(), 100);
            assert!(mesh.reserve(1).is_none());
            drop(mesh_lod); // The queue callback owns this release in the viewer.
            assert_eq!(pool.committed(), 20);

            pool.set_limits(100, 100);
            let next_mip = texture.reserve(80).unwrap();
            assert_eq!(pool.committed(), 20);
            drop(next_mip); // A stale read leaves no reservation behind.
            drop(texture_mip);
            assert_eq!(pool.reserved(), 0);
        }
    }

    #[test]
    fn cold_coverage_protects_capacity_even_when_the_budget_is_full() {
        let pool = Pool::new(100);
        let mesh = pool.account(Consumer::Mesh);
        let texture = pool.account(Consumer::Texture);
        let mut detail = texture.reserve(20).unwrap();
        let _current = texture.reserve(80).unwrap();
        detail.confirm();
        mesh.set_coverage_need(Some(20));
        assert_eq!(texture.pressure(), 20);
        detail.retire();
        assert_eq!(texture.pressure(), 0);
        assert!(mesh.reserve_coverage(20).is_none());
        drop(detail);
        assert!(texture.reserve(1).is_none());
        assert_eq!(mesh.coverage_free(), 20);
        let _coverage = mesh.reserve_coverage(20).unwrap();
        assert_eq!(pool.snapshot().mesh_coverage_need, 0);
    }

    #[test]
    fn replacement_charges_both_tails_and_preserves_the_old_one_on_cancel() {
        let pool = Pool::new(100);
        let texture = pool.account(Consumer::Texture);
        let mut old = texture.reserve(80).unwrap();
        old.confirm();
        pool.set_limits(30, 85);
        assert!(texture.reserve_replacement(6, &old).is_none());
        let next = texture.reserve_replacement(5, &old).unwrap();
        assert_eq!(pool.reserved(), 85);
        assert_eq!(pool.committed(), 80);
        assert_eq!(texture.replacement_headroom(), 0);
        drop(next);
        assert_eq!(pool.reserved(), 80);
        assert_eq!(pool.snapshot().replacements, 0);

        let mut next = texture.reserve_replacement(5, &old).unwrap();
        next.confirm();
        old.retire();
        next.finish_replacement();
        assert_eq!(pool.snapshot().replacements, 1);
        assert_eq!(pool.snapshot().released, 0);
        assert_eq!(pool.reserved(), 85);
        drop(old);
        assert_eq!(pool.snapshot().released, 80);
        assert_eq!(pool.reserved(), 5);
        assert!(texture.allows_growth());
    }
}
