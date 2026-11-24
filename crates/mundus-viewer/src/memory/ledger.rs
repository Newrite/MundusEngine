use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Clone)]
pub(super) struct Pool(Arc<Ledger>);

#[derive(Default)]
struct Ledger {
    limit: AtomicU64,
    reserved: AtomicU64,
    pending: AtomicU64,
    retiring: AtomicU64,
    streams: [AtomicU64; 2],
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
            ..Default::default()
        }))
    }

    pub(super) fn account(&self, consumer: Consumer) -> Account {
        Account {
            pool: self.clone(),
            consumer,
        }
    }

    pub(super) fn set_limit(&self, bytes: u64) {
        self.0.limit.store(bytes, Relaxed);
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
}

impl Account {
    pub(crate) fn free(&self) -> u64 {
        self.pool.limit().saturating_sub(self.pool.reserved())
    }

    pub(crate) fn allowance(&self) -> u64 {
        self.pool.0.streams[self.consumer as usize]
            .load(Relaxed)
            .saturating_add(self.free())
    }

    pub(crate) fn pressure(&self) -> u64 {
        self.pool
            .reserved()
            .saturating_sub(self.pool.limit())
            .saturating_sub(self.pool.0.retiring.load(Relaxed))
    }

    pub(crate) fn reserve(&self, bytes: u64) -> Option<Lease> {
        let pool = &self.pool;
        pool.0
            .reserved
            .fetch_update(Relaxed, Relaxed, |reserved| {
                let next = reserved.checked_add(bytes)?;
                (next <= pool.limit()).then_some(next)
            })
            .ok()?;
        pool.0.streams[self.consumer as usize].fetch_add(bytes, Relaxed);
        pool.0.pending.fetch_add(bytes, Relaxed);
        Some(Lease {
            account: self.clone(),
            bytes,
            state: State::Pending,
        })
    }
}

impl Lease {
    pub(crate) fn confirm(&mut self) {
        if self.state == State::Pending {
            self.account.pool.0.pending.fetch_sub(self.bytes, Relaxed);
            self.state = State::Resident;
        }
    }

    pub(crate) fn retire(&mut self) {
        debug_assert_ne!(self.state, State::Retiring);
        // An upload rejected by the asset verifier can still own GPU memory.
        self.confirm();
        self.account.pool.0.retiring.fetch_add(self.bytes, Relaxed);
        self.state = State::Retiring;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let pool = &self.account.pool.0;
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

            pool.set_limit(20);
            assert_eq!(mesh.pressure(), 80);
            mesh_lod.retire();
            assert_eq!(texture.pressure(), 0);
            assert_eq!(pool.committed(), 100);
            assert!(mesh.reserve(1).is_none());
            drop(mesh_lod); // The queue callback owns this release in the viewer.
            assert_eq!(pool.committed(), 20);

            pool.set_limit(100);
            let next_mip = texture.reserve(80).unwrap();
            assert_eq!(pool.committed(), 20);
            drop(next_mip); // A stale read leaves no reservation behind.
            drop(texture_mip);
            assert_eq!(pool.reserved(), 0);
        }
    }
}
