use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

use super::physical::{LocalFallback, NativeLimits, PendingGrowth, Physical, SampleTicket};

#[derive(Clone)]
pub(super) struct Pool(Arc<Ledger>);

#[derive(Default)]
struct Ledger {
    observations: Mutex<Observations>,
    limit: AtomicU64,
    hard_limit: AtomicU64,
    reserved: AtomicU64,
    pinned: AtomicU64,
    pending: AtomicU64,
    retiring: AtomicU64,
    replacement_source: AtomicU64,
    released: AtomicU64,
    replacements: AtomicU64,
    streams: [AtomicU64; Consumer::ALL.len()],
    confirmed: [AtomicU64; Consumer::ALL.len()],
    host_limit: AtomicU64,
    unified: AtomicBool,
    unified_limit: AtomicU64,
    unified_hard_limit: AtomicU64,
    host_reserved: AtomicU64,
    host_uploading: AtomicU64,
    host_retained: AtomicU64,
    host_retiring: AtomicU64,
    host_reclaimable: AtomicU64,
    host_committed: AtomicU64,
    observe_host_activity: AtomicBool,
    host_denied_attempts: AtomicU64,
    physical_unified: AtomicBool,
    physical_revision: AtomicU64,
}

#[derive(Default)]
struct Observations {
    needs: [CoverageNeed; Consumer::ALL.len()],
    last: usize,
    host_committed_released: u128,
    host_activity: HostActivity,
    backing: Option<Backing>,
    test_mesh_growth_limit: Option<u64>,
    test_mesh_growth_denial: Option<u64>,
    mesh_coverage_growth: Option<u64>,
    pinned_growth: u64,
}

impl Observations {
    fn mesh_coverage_growth(&self) -> u64 {
        self.mesh_coverage_growth
            .filter(|&bytes| {
                self.test_mesh_growth_limit
                    .is_none_or(|limit| bytes <= limit)
            })
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct Backing {
    budget: Physical,
    fallback_local: u64,
    fallback_unified: Option<u64>,
    dedicated_live: u64,
    dedicated_retiring: u64,
    dedicated_released: u128,
    dedicated_release_at_sample: u128,
    mesh_live: u64,
    mesh_copying: u64,
    slab_created: u128,
    mesh_created_before_observation: u128,
    host_credit: u64,
    host_release_at_sample: u128,
    native_deficit: BackingShortage,
    applied_sample: Option<SampleTicket>,
    projected_mesh_reclaim: u64,
}

#[derive(Default)]
struct BackingShortage {
    local: u128,
    shared: u128,
}

impl Backing {
    fn uncredited_host(&self, host: u64, released: u128) -> u64 {
        let surviving = u128::from(self.host_credit)
            .saturating_sub(released - self.host_release_at_sample) as u64;
        host.saturating_sub(surviving)
    }

    fn accounted(&self) -> u128 {
        u128::from(self.dedicated_live)
            + u128::from(self.mesh_live)
            + u128::from(self.mesh_copying)
            + self.mesh_created_before_observation
            + u128::from(self.budget.pending_bytes())
    }

    fn shared_free(&self, host: u64, native: Option<u64>) -> u64 {
        native
            .or_else(|| {
                self.fallback_unified.map(|limit| {
                    u128::from(limit).saturating_sub(self.accounted() + u128::from(host)) as u64
                })
            })
            .unwrap_or(u64::MAX)
    }

    fn free(&self, host: u64, uncredited: u64, transition: bool) -> u64 {
        let native = self.budget.available_growth(uncredited, transition);
        native
            .local
            .unwrap_or_else(|| {
                u128::from(self.fallback_local).saturating_sub(self.accounted()) as u64
            })
            .min(self.shared_free(host, native.unified))
    }

    fn shared_fits(&self, host: u64, uncredited: u64, protected: u64) -> bool {
        self.budget.overage(uncredited, false).unified == 0
            && self.fallback_unified.is_none_or(|limit| {
                self.accounted() + u128::from(host) + u128::from(protected) <= u128::from(limit)
            })
            && protected
                <= self.shared_free(
                    host,
                    self.budget.available_growth(uncredited, false).unified,
                )
    }

    fn stable_shortage(&self, retained_host: u64) -> BackingShortage {
        let live = u128::from(self.dedicated_live)
            + u128::from(self.mesh_live)
            + self.mesh_created_before_observation;
        BackingShortage {
            local: if self.budget.needs_local_fallback() {
                live.saturating_sub(u128::from(self.fallback_local))
            } else {
                self.native_deficit
                    .local
                    .saturating_sub(self.released_dedicated())
            },
            shared: self.fallback_unified.map_or_else(
                || {
                    self.native_deficit
                        .shared
                        .saturating_sub(self.released_dedicated())
                },
                |limit| (live + u128::from(retained_host)).saturating_sub(u128::from(limit)),
            ),
        }
    }

    fn released_dedicated(&self) -> u128 {
        self.dedicated_released - self.dedicated_release_at_sample
    }

    fn dedicated_reclaim(&self, shortage: BackingShortage, projected_mesh: u64) -> u128 {
        let projected_mesh = if self.budget.needs_local_fallback() {
            0
        } else {
            u128::from(projected_mesh)
        };
        shortage
            .local
            .saturating_sub(projected_mesh)
            .max(shortage.shared)
            .saturating_sub(u128::from(self.dedicated_retiring))
    }

    /// Returns the additional texture bytes to reclaim, or None when freeing
    /// every direct texture still could not satisfy the pending coverage.
    fn coverage_shortage(
        &self,
        growth: u64,
        host: u64,
        released: u128,
        projected_mesh: u64,
    ) -> Option<u128> {
        let shortage = self.dedicated_reclaim(
            self.projected_shortage(growth, host, released),
            projected_mesh,
        );
        (shortage <= u128::from(self.dedicated_live - self.dedicated_retiring)).then_some(shortage)
    }

    fn projected_shortage(&self, growth: u64, host: u64, released: u128) -> BackingShortage {
        if growth == 0 {
            return BackingShortage::default();
        }
        let uncredited = self.uncredited_host(host, released);
        if growth <= self.free(host, uncredited, false) {
            return BackingShortage::default();
        }
        let growth = u128::from(growth);
        let native = self.budget.available_growth(uncredited, false);
        let overage = self.budget.overage(uncredited, false);
        let missing = |free: u64, deficit| {
            growth
                .saturating_add(deficit)
                .saturating_sub(u128::from(free))
                .saturating_sub(self.released_dedicated())
        };

        // The explicit fallback sees released bytes directly. A submitted
        // resize copy also has a known future release.
        let fallback_demand = growth + self.accounted() - u128::from(self.mesh_copying);
        BackingShortage {
            local: native.local.map_or_else(
                || fallback_demand.saturating_sub(u128::from(self.fallback_local)),
                |free| missing(free, overage.local),
            ),
            shared: native.unified.map_or_else(
                || {
                    self.fallback_unified.map_or(0, |cap| {
                        (fallback_demand + u128::from(host)).saturating_sub(u128::from(cap))
                    })
                },
                |free| missing(free, overage.unified),
            ),
        }
    }

    fn reserve(
        &mut self,
        bytes: u64,
        protected: u64,
        host: u64,
        released: u128,
        transition: bool,
    ) -> Option<PendingGrowth> {
        let uncredited = self.uncredited_host(host, released);
        if bytes == 0 {
            return self
                .budget
                .try_reserve(0, uncredited, transition, LocalFallback::Granted);
        }
        let free = self.free(host, uncredited, transition);
        if bytes.checked_add(protected)? > free {
            return None;
        }
        self.budget
            .try_reserve(bytes, uncredited, transition, LocalFallback::Granted)
    }
}

#[derive(Clone, Copy, Default)]
struct CoverageNeed {
    gpu: u64,
    host: u64,
    physical: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Consumer {
    Texture,
    Mesh,
    Reflection,
    Terrain,
    Shadow,
    Vegetation,
    StaticModel,
    Records,
}

impl Consumer {
    const ALL: [Self; 8] = [
        Self::Texture,
        Self::Mesh,
        Self::Reflection,
        Self::Terrain,
        Self::Shadow,
        Self::Vegetation,
        Self::StaticModel,
        Self::Records,
    ];
}

#[derive(Clone, Copy)]
pub(crate) enum BackingKind {
    /// The shared renderer allocator admits and reports actual backing growth.
    AllocatorManaged,
    /// The resource owns exactly the backing charged by its reservation.
    Dedicated,
}

#[derive(Clone)]
pub(crate) struct Account {
    pool: Pool,
    consumer: Consumer,
    backing: BackingKind,
}

pub(crate) struct Lease {
    account: Account,
    bytes: u64,
    state: State,
    replacement: bool,
    pinned: bool,
    host: HostCharge,
    physical: DedicatedBacking,
}

#[derive(Default)]
enum DedicatedBacking {
    #[default]
    None,
    Pending(PendingGrowth),
    Live,
}

pub(super) struct MeshGrowth {
    pool: Pool,
    permit: Option<PendingGrowth>,
    bytes: u64,
}

/// Mapped staging buffers remain charged while the queue can still read them.
/// The submission completion callback owns this lease.
pub(crate) struct UploadLease {
    pool: Pool,
    bytes: u64,
}

enum HostCharge {
    Pending {
        peak: u64,
        upload: u64,
    },
    Retained {
        reserved: u64,
        committed: u64,
        optional: bool,
    },
}

#[derive(Clone, Copy)]
enum Admission<'a> {
    Pinned,
    Ordinary,
    Coverage,
    Replacement(&'a Lease),
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct PoolSnapshot {
    pub(crate) limit: u64,
    pub(crate) hard_limit: u64,
    pub(crate) reserved: u64,
    pub(crate) pinned: u64,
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
    pub(crate) owners: [OwnerSnapshot; Consumer::ALL.len()],
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct OwnerSnapshot {
    pub(crate) consumer: Consumer,
    pub(crate) reserved: u64,
    pub(crate) coverage_need: u64,
    pub(crate) confirmed: u64,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct HostSnapshot {
    pub(crate) limit: u64,
    pub(crate) unified_limit: Option<u64>,
    pub(crate) unified_hard_limit: Option<u64>,
    /// All accepted host charges, partitioned into pending, uploading and retained.
    pub(crate) reserved: u64,
    pub(crate) pending: u64,
    pub(crate) uploading: u64,
    pub(crate) retained: u64,
    /// Retained charges for resources awaiting their retirement fence.
    pub(crate) retiring: u64,
    /// Known retained backing eligible for native sample credit.
    pub(crate) committed: u64,
    /// Lifetime counters collected only while the pressure route is enabled.
    #[serde(flatten)]
    pub(super) activity: HostActivity,
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub(super) struct HostActivity {
    pub(super) admitted_bytes: u128,
    pub(super) denied_attempts: u64,
    pub(super) upload_completed_bytes: u128,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct NativeSampleBasis {
    pub(super) host_committed: u64,
    pub(super) host_released: u128,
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
            host_limit: AtomicU64::new(u64::MAX),
            ..Default::default()
        }))
    }

    pub(super) fn account(&self, consumer: Consumer, backing: BackingKind) -> Account {
        Account {
            pool: self.clone(),
            consumer,
            backing,
        }
    }

    pub(super) fn enable_physical(&self, fallback_local: u64, fallback_host: u64) {
        let state = &self.0;
        let mut observation = state.observations.lock().unwrap();
        assert!(observation.backing.is_none());
        observation.backing = Some(Backing {
            fallback_local,
            fallback_unified: Some(fallback_host),
            ..Default::default()
        });
        state.physical_unified.store(true, Relaxed);
    }

    pub(super) fn start_physical_sample(&self) -> (SampleTicket, NativeSampleBasis) {
        let state = &self.0;
        let mut observation = state.observations.lock().unwrap();
        let basis = self.native_sample_basis_locked(&observation);
        let backing = observation
            .backing
            .as_mut()
            .expect("physical budget enabled");
        (backing.budget.start_sample(), basis)
    }

    pub(super) fn apply_physical_sample(
        &self,
        ticket: SampleTicket,
        limits: NativeLimits,
        host_start: NativeSampleBasis,
        fallback_unified: Option<u64>,
    ) -> u64 {
        let state = &self.0;
        let mut observation = state.observations.lock().unwrap();
        let released = observation.host_committed_released;
        let host_credit = (u128::from(host_start.host_committed)
            .saturating_sub(released.saturating_sub(host_start.host_released))
            as u64)
            .min(self.host_committed());
        let backing = observation
            .backing
            .as_mut()
            .expect("physical budget enabled");
        if backing.budget.apply_sample(ticket, limits) {
            if backing.applied_sample != Some(ticket) {
                backing.applied_sample = Some(ticket);
                backing.projected_mesh_reclaim = 0;
                backing.dedicated_release_at_sample = backing.dedicated_released;
            }
            backing.host_credit = host_credit;
            backing.host_release_at_sample = released;
            backing.fallback_unified = fallback_unified;
            let deficit = |limit: super::physical::Headroom| {
                limit.target.min(limit.hard).min(0).unsigned_abs()
            };
            backing.native_deficit = BackingShortage {
                local: limits.local.map_or(0, deficit),
                shared: limits.unified.map_or(0, deficit),
            };
            state.physical_unified.store(
                limits.unified.is_some() || fallback_unified.is_some(),
                Relaxed,
            );
            state.physical_revision.fetch_add(1, Relaxed);
        }
        host_credit
    }

    pub(super) fn physical_revision(&self) -> u64 {
        self.0.physical_revision.load(Relaxed)
    }

    /// Optional route-only ceiling for one positive mesh backing request.
    pub(super) fn set_test_mesh_growth_limit(&self, limit: Option<u64>) {
        let state = &self.0;
        let mut observation = state.observations.lock().unwrap();
        observation.test_mesh_growth_denial = None;
        if observation.test_mesh_growth_limit != limit {
            observation.test_mesh_growth_limit = limit;
            state.physical_revision.fetch_add(1, Relaxed);
        }
    }

    pub(super) fn test_mesh_growth_denial(&self) -> Option<u64> {
        self.0.observations.lock().unwrap().test_mesh_growth_denial
    }

    pub(super) fn set_mesh_coverage_growth(&self, need: Option<u64>) {
        self.0.observations.lock().unwrap().mesh_coverage_growth = need;
    }

    pub(super) fn reserve_mesh_growth(&self, bytes: u64, coverage: bool) -> Option<MeshGrowth> {
        let state = &self.0;
        let mut observation = state.observations.lock().unwrap();
        if observation
            .test_mesh_growth_limit
            .is_some_and(|limit| bytes > limit)
        {
            observation.test_mesh_growth_denial = Some(bytes);
            return None;
        }
        let protected = self
            .coverage_claim(&observation)
            .filter(|&(owner, _)| !coverage || owner != Consumer::Mesh as usize);
        let protected = protected.map_or_else(CoverageNeed::default, |(_, need)| need);
        let host = state
            .host_reserved
            .load(Relaxed)
            .checked_add(protected.host)?;
        let released = observation.host_committed_released;
        let backing = observation.backing.as_mut()?;
        let permit = backing.reserve(bytes, protected.physical, host, released, false)?;
        Some(MeshGrowth {
            pool: self.clone(),
            permit: Some(permit),
            bytes,
        })
    }

    pub(super) fn observe_mesh_backing(&self, current: u64, copying: u64, created: u128) {
        let state = &self.0;
        let mut observation = state.observations.lock().unwrap();
        let Some(backing) = &mut observation.backing else {
            return;
        };
        let before = backing.accounted();
        // A renderer reset publishes its new allocator counter before grants.
        let increment = created.checked_sub(backing.slab_created).unwrap_or(created);
        let unmanaged = increment
            .checked_sub(backing.mesh_created_before_observation)
            .expect("managed backing creation is present in the allocator receipt");
        backing
            .budget
            .record_unmanaged_creation(unmanaged)
            .expect("mesh backing growth is representable");
        backing.slab_created = created;
        backing.mesh_created_before_observation = 0;
        backing.mesh_live = current;
        backing.mesh_copying = copying;
        if backing.accounted() < before {
            state.physical_revision.fetch_add(1, Relaxed);
        }
    }

    pub(super) fn set_limits(&self, limit: u64, hard_limit: u64) {
        let _observation = self.0.observations.lock().unwrap();
        self.set_gpu_limits(limit, hard_limit);
    }

    /// GPU limits count logical GPU allocations; the host limit counts host
    /// payloads, sidecars and mapped upload buffers. On UMA the optional
    /// (target, hard) limits cap the sum of those two reservations.
    pub(super) fn set_memory_limits(
        &self,
        limit: u64,
        hard_limit: u64,
        host_limit: u64,
        unified_limits: Option<(u64, u64)>,
    ) {
        let state = &self.0;
        let _observation = state.observations.lock().unwrap();
        let (unified_limit, unified_hard_limit) = unified_limits.unwrap_or_default();
        self.set_gpu_limits(limit, hard_limit);
        state.host_limit.store(host_limit, Relaxed);
        state
            .unified_limit
            .store(unified_limit.min(unified_hard_limit), Relaxed);
        state.unified_hard_limit.store(unified_hard_limit, Relaxed);
        state.unified.store(unified_limits.is_some(), Relaxed);
    }

    fn set_gpu_limits(&self, limit: u64, hard_limit: u64) {
        self.0.hard_limit.store(hard_limit, Relaxed);
        self.0.limit.store(limit.min(hard_limit), Relaxed);
    }

    pub(super) fn limit(&self) -> u64 {
        self.0.limit.load(Relaxed)
    }

    pub(super) fn reserved(&self) -> u64 {
        self.0.reserved.load(Relaxed)
    }

    /// Active render targets are physical commitments, outside the streaming quota.
    fn streaming_reserved(&self) -> u64 {
        self.reserved().saturating_sub(self.0.pinned.load(Relaxed))
    }

    #[cfg(test)]
    pub(super) fn committed(&self) -> u64 {
        self.reserved().saturating_sub(self.0.pending.load(Relaxed))
    }

    /// Only the known backing of observed CPU sidecars can be credited to a
    /// native sample. Worker and queue buffers are transient reservation demand.
    pub(super) fn host_committed(&self) -> u64 {
        self.0.host_committed.load(Relaxed)
    }

    /// Capture committed backing and cumulative releases together. A later
    /// observation can discount anything released during sampling, even if
    /// new allocations bring the committed byte totals back to the same values.
    #[cfg(test)]
    fn native_sample_basis(&self) -> NativeSampleBasis {
        let observations = self.0.observations.lock().unwrap();
        self.native_sample_basis_locked(&observations)
    }

    fn native_sample_basis_locked(&self, observations: &Observations) -> NativeSampleBasis {
        NativeSampleBasis {
            host_committed: self.host_committed(),
            host_released: observations.host_committed_released,
        }
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(super) fn observe_host_activity(&self) {
        self.0.observe_host_activity.store(true, Relaxed);
    }

    pub(super) fn host_snapshot(&self) -> HostSnapshot {
        let observation = self.0.observations.lock().unwrap();
        self.host_snapshot_locked(&observation)
    }

    fn host_snapshot_locked(&self, observation: &Observations) -> HostSnapshot {
        let state = &self.0;
        let reserved = state.host_reserved.load(Relaxed);
        let uploading = state.host_uploading.load(Relaxed);
        let retained = state.host_retained.load(Relaxed);
        HostSnapshot {
            limit: state.host_limit.load(Relaxed),
            unified_limit: state.active_unified_limit(&state.unified_limit),
            unified_hard_limit: state.active_unified_limit(&state.unified_hard_limit),
            reserved,
            pending: reserved - uploading - retained,
            uploading,
            retained,
            retiring: state.host_retiring.load(Relaxed),
            committed: self.host_committed(),
            activity: HostActivity {
                denied_attempts: state.host_denied_attempts.load(Relaxed),
                ..observation.host_activity
            },
        }
    }

    pub(super) fn snapshot(&self) -> PoolSnapshot {
        let coverage = self.0.observations.lock().unwrap();
        self.snapshot_locked(&coverage)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn snapshots(&self) -> (PoolSnapshot, HostSnapshot) {
        let observation = self.0.observations.lock().unwrap();
        (
            self.snapshot_locked(&observation),
            self.host_snapshot_locked(&observation),
        )
    }

    fn snapshot_locked(&self, coverage: &Observations) -> PoolSnapshot {
        let state = &self.0;
        let owners = Consumer::ALL.map(|consumer| {
            let index = consumer as usize;
            OwnerSnapshot {
                consumer,
                reserved: state.streams[index].load(Relaxed),
                coverage_need: coverage.needs[index].gpu,
                confirmed: state.confirmed[index].load(Relaxed),
            }
        });
        let texture = owners[Consumer::Texture as usize];
        let mesh = owners[Consumer::Mesh as usize];
        PoolSnapshot {
            limit: self.limit(),
            hard_limit: state.hard_limit.load(Relaxed),
            reserved: self.reserved(),
            pinned: state.pinned.load(Relaxed),
            pending: state.pending.load(Relaxed),
            retiring: state.retiring.load(Relaxed),
            released: state.released.load(Relaxed),
            replacements: state.replacements.load(Relaxed),
            texture: texture.reserved,
            mesh: mesh.reserved,
            texture_coverage_need: texture.coverage_need,
            mesh_coverage_need: mesh.coverage_need,
            confirmed: owners
                .iter()
                .fold(0u64, |sum, owner| sum.saturating_add(owner.confirmed)),
            texture_confirmed: texture.confirmed,
            mesh_confirmed: mesh.confirmed,
            owners,
        }
    }

    fn coverage_claim(&self, coverage: &Observations) -> Option<(usize, CoverageNeed)> {
        self.coverage_after_host_reclaim(coverage, 0)
    }

    fn coverage_after_host_reclaim(
        &self,
        coverage: &Observations,
        reclaimable: u64,
    ) -> Option<(usize, CoverageNeed)> {
        if coverage.pinned_growth > 0
            && let Some(backing) = &coverage.backing
        {
            // Publish only a physically attainable claim. Pinned maps and retiring
            // predecessors cannot be counted as victims for their own successor.
            let growth = coverage.pinned_growth;
            let host = self.0.host_reserved.load(Relaxed);
            let releasable = backing
                .dedicated_live
                .saturating_sub(backing.dedicated_retiring)
                .saturating_sub(self.0.pinned.load(Relaxed));
            if backing
                .coverage_shortage(
                    growth,
                    host,
                    coverage.host_committed_released,
                    backing.projected_mesh_reclaim,
                )
                .is_some_and(|needed| needed <= u128::from(releasable))
            {
                return Some((
                    Consumer::Shadow as usize,
                    CoverageNeed {
                        physical: growth,
                        ..Default::default()
                    },
                ));
            }
        }
        let count = coverage.needs.len();
        (1..=count).find_map(|offset| {
            let owner = (coverage.last + offset) % count;
            let need = coverage.needs[owner];
            self.can_request_coverage(need, reclaimable)
                .then_some((owner, need))
        })
    }

    fn can_request_coverage(&self, need: CoverageNeed, reclaimable: u64) -> bool {
        let state = &self.0;
        if need.gpu == 0 || need.gpu > self.limit() {
            return false;
        }
        // Coverage may wait for the admitted worker and upload buffers to
        // drain. Live sidecars still count toward independent host capacity.
        let live = state.live_host_retained().saturating_sub(reclaimable);
        state
            .host_limit
            .load(Relaxed)
            .checked_sub(live)
            .is_some_and(|free| need.host <= free)
            && state
                .active_unified_limit(&state.unified_limit)
                .is_none_or(|limit| {
                    need.gpu
                        .checked_add(need.host)
                        .is_some_and(|bytes| bytes <= limit)
                })
    }
}

impl Ledger {
    fn live_host_retained(&self) -> u64 {
        self.host_retained
            .load(Relaxed)
            .saturating_sub(self.host_retiring.load(Relaxed))
    }

    fn active_unified_limit(&self, limit: &AtomicU64) -> Option<u64> {
        self.unified.load(Relaxed).then(|| limit.load(Relaxed))
    }

    fn unified_gpu_limit(&self, limit: &AtomicU64) -> u64 {
        self.active_unified_limit(limit).map_or(u64::MAX, |limit| {
            limit.saturating_sub(self.host_reserved.load(Relaxed))
        })
    }
}

impl Account {
    fn owns_backing(&self) -> bool {
        matches!(self.backing, BackingKind::Dedicated)
    }

    pub(crate) fn shares_host_backing(&self) -> bool {
        self.pool.0.physical_unified.load(Relaxed)
    }

    pub(crate) fn free(&self) -> u64 {
        let coverage = self.pool.0.observations.lock().unwrap();
        self.available(
            self.pool
                .coverage_claim(&coverage)
                .map_or_else(CoverageNeed::default, |(_, need)| need),
            &coverage,
            true,
        )
    }

    pub(crate) fn coverage_free(&self) -> u64 {
        let coverage = self.pool.0.observations.lock().unwrap();
        self.available(
            self.coverage_protection(self.pool.coverage_claim(&coverage)),
            &coverage,
            false,
        )
    }

    fn available(
        &self,
        protected: CoverageNeed,
        observation: &Observations,
        ordinary: bool,
    ) -> u64 {
        let state = &self.pool.0;
        // Physical host pressure consumes GPU headroom only when the two
        // domains share RAM. Admission still checks the independent host cap.
        let host = state
            .host_reserved
            .load(Relaxed)
            .saturating_add(protected.host);
        let unified = state
            .active_unified_limit(&state.unified_limit)
            .map_or(u64::MAX, |limit| limit.saturating_sub(host));
        let logical = self
            .pool
            .limit()
            .min(unified)
            .saturating_sub(protected.gpu)
            .saturating_sub(self.pool.streaming_reserved());
        let mesh_growth = if ordinary {
            self.protected_mesh_growth(observation, host, protected.physical)
        } else {
            0
        };
        logical.min(
            self.physical_free(observation, host, false)
                .saturating_sub(protected.physical)
                .saturating_sub(mesh_growth),
        )
    }

    fn protected_mesh_growth(&self, observation: &Observations, host: u64, prior: u64) -> u64 {
        let growth = observation.mesh_coverage_growth();
        if growth != 0
            && self.owns_backing()
            && observation.backing.as_ref().is_some_and(|backing| {
                backing
                    .coverage_shortage(
                        growth.saturating_add(prior),
                        host,
                        observation.host_committed_released,
                        0,
                    )
                    .is_some()
            })
        {
            growth
        } else {
            0
        }
    }

    fn physical_free(&self, observation: &Observations, host: u64, transition: bool) -> u64 {
        if self.owns_backing()
            && let Some(backing) = &observation.backing
        {
            let uncredited = backing.uncredited_host(host, observation.host_committed_released);
            return backing.free(host, uncredited, transition);
        }
        u64::MAX
    }

    fn coverage_protection(&self, claim: Option<(usize, CoverageNeed)>) -> CoverageNeed {
        claim
            .filter(|&(owner, _)| owner != self.consumer as usize)
            .map_or_else(CoverageNeed::default, |(_, need)| need)
    }

    pub(crate) fn budget(&self) -> u64 {
        self.pool.limit()
    }

    /// Advisory host bytes left after the proposed GPU charge. Discrete
    /// adapters can determine this from the independent host charge alone.
    /// The final admission checks the same limits together under the lock.
    pub(crate) fn host_headroom(&self, gpu_bytes: u64, replacement: bool) -> u64 {
        let state = &self.pool.0;
        let unified_limit = if replacement {
            &state.unified_hard_limit
        } else {
            &state.unified_limit
        };
        let unified_host = state
            .active_unified_limit(unified_limit)
            .map_or(u64::MAX, |limit| {
                limit
                    .saturating_sub(self.pool.streaming_reserved())
                    .saturating_sub(gpu_bytes)
            });
        let host = state.host_reserved.load(Relaxed);
        let independent = state
            .host_limit
            .load(Relaxed)
            .min(unified_host)
            .saturating_sub(host);
        if !state.physical_unified.load(Relaxed) {
            return independent;
        }
        let observation = state.observations.lock().unwrap();
        let backing = observation
            .backing
            .as_ref()
            .expect("physical budget enabled");
        let host = state.host_reserved.load(Relaxed);
        let uncredited = backing.uncredited_host(host, observation.host_committed_released);
        let physical = if self.owns_backing() { gpu_bytes } else { 0 };
        let native = backing.budget.available_growth(uncredited, replacement);
        independent.min(
            backing
                .shared_free(host, native.unified)
                .saturating_sub(physical),
        )
    }

    /// The texture scheduler has a current, GPU-fitting candidate whose
    /// staging bound was rejected. Count it only if the host cap alone vetoes it.
    pub(crate) fn note_host_candidate_denial(&self, host_peak: u64) {
        let state = &self.pool.0;
        if state.observe_host_activity.load(Relaxed)
            && host_peak
                > state
                    .host_limit
                    .load(Relaxed)
                    .saturating_sub(state.host_reserved.load(Relaxed))
        {
            state.host_denied_attempts.fetch_add(1, Relaxed);
        }
    }

    pub(crate) fn set_coverage_need(&self, bytes: Option<u64>) {
        self.set_staged_coverage_need(bytes.map(|bytes| (bytes, 0)));
    }

    /// Publish the smallest essential candidate's (GPU, peak host) charge.
    pub(crate) fn set_staged_coverage_need(&self, request: Option<(u64, u64)>) {
        let (gpu, host) = request.unwrap_or_default();
        self.pool.0.observations.lock().unwrap().needs[self.consumer as usize] =
            self.coverage_need(gpu, host);
    }

    fn coverage_need(&self, gpu: u64, host: u64) -> CoverageNeed {
        let physical = if self.owns_backing() { gpu } else { 0 };
        CoverageNeed {
            gpu,
            host,
            physical,
        }
    }

    /// Check whether a candidate can request reclaim, including GPU bytes
    /// that may become available on UMA. Final admission checks live charges.
    pub(crate) fn can_request_coverage(&self, gpu: u64, host: u64) -> bool {
        self.pool.can_request_coverage(
            self.coverage_need(gpu, host),
            self.pool.0.host_reclaimable.load(Relaxed),
        )
    }

    /// Independent RAM deficit that optional retained payloads can relieve.
    /// Workers, upload buffers and already retiring sidecars drain on their own.
    pub(crate) fn host_reclaim_pressure(&self) -> u64 {
        let state = &self.pool.0;
        if state.host_reclaimable.load(Relaxed) == 0 {
            return 0;
        }
        let observation = state.observations.lock().unwrap();
        let reclaimable = state.host_reclaimable.load(Relaxed);
        let need = self
            .pool
            .coverage_after_host_reclaim(&observation, reclaimable)
            .map_or(0, |(_, need)| need.host);
        let deficit = (u128::from(state.live_host_retained()) + u128::from(need))
            .saturating_sub(u128::from(state.host_limit.load(Relaxed)));
        deficit.min(u128::from(reclaimable)) as u64
    }

    pub(crate) fn allowance(&self) -> u64 {
        self.pool.0.streams[self.consumer as usize]
            .load(Relaxed)
            .saturating_add(self.free())
    }

    pub(crate) fn pressure(&self) -> u64 {
        let coverage = self.pool.0.observations.lock().unwrap();
        self.pressure_for(self.pool.coverage_claim(&coverage), &coverage)
    }

    /// Immediate, read-only check for the combined ordinary model charge. The
    /// actual GPU and host leases still have to be admitted by their owners.
    pub(crate) fn model_admission_fits(&self, gpu: u64, host: u64) -> bool {
        let pool = &self.pool;
        let state = &pool.0;
        let observations = state.observations.lock().unwrap();
        let protected = pool
            .coverage_claim(&observations)
            .map_or_else(CoverageNeed::default, |(_, need)| need);
        let gpu_demand =
            u128::from(pool.streaming_reserved()) + u128::from(gpu) + u128::from(protected.gpu);
        let base_host = u128::from(state.host_reserved.load(Relaxed)) + u128::from(protected.host);
        let host_demand = base_host + u128::from(host);
        if pool.reserved().checked_add(gpu).is_none()
            || gpu_demand > u128::from(pool.limit())
            || host_demand > u128::from(state.host_limit.load(Relaxed))
            || state
                .active_unified_limit(&state.unified_limit)
                .is_some_and(|limit| gpu_demand + host_demand > u128::from(limit))
        {
            return false;
        }
        let Some(backing) = &observations.backing else {
            return true;
        };
        let host_demand = host_demand as u64;
        let uncredited = backing.uncredited_host(host_demand, observations.host_committed_released);
        let physical = gpu.saturating_add(protected.physical);
        if gpu != 0 {
            let mesh =
                self.protected_mesh_growth(&observations, base_host as u64, protected.physical);
            if physical.saturating_add(mesh) > backing.free(host_demand, uncredited, false) {
                return false;
            }
        }
        host == 0 || backing.shared_fits(host_demand, uncredited, physical)
    }

    /// Additional resident GPU and host bytes to reclaim for an ordinary model
    /// charge. Pending host scratch and queued retirements drain independently.
    /// A zero deficit also covers requests that cannot fit the configured caps.
    pub(crate) fn model_admission_shortfall(
        &self,
        gpu: u64,
        host: u64,
        standby_host: u64,
    ) -> (u64, u64) {
        let pool = &self.pool;
        let state = &pool.0;
        let observations = state.observations.lock().unwrap();
        let claim = pool
            .coverage_claim(&observations)
            .or_else(|| pool.coverage_after_host_reclaim(&observations, standby_host));
        let protected = claim.map_or_else(CoverageNeed::default, |(_, need)| need);
        let required_gpu = u128::from(gpu) + u128::from(protected.gpu);
        let required_host = u128::from(host) + u128::from(protected.host);
        let gpu_limit = u128::from(pool.limit());
        let host_limit = u128::from(state.host_limit.load(Relaxed));
        let unified_limit = state
            .active_unified_limit(&state.unified_limit)
            .map(u128::from);
        let required_physical = u128::from(gpu) + u128::from(protected.physical);
        let fallback_shared = observations.backing.as_ref().and_then(|backing| {
            backing.fallback_unified.filter(|_| {
                host != 0 || backing.budget.available_growth(0, false).unified.is_none()
            })
        });
        let impossible_backing = observations.backing.as_ref().is_some_and(|backing| {
            (gpu != 0
                && backing.budget.needs_local_fallback()
                && required_physical > u128::from(backing.fallback_local))
                || fallback_shared
                    .is_some_and(|limit| required_physical + required_host > u128::from(limit))
        });
        if (gpu != 0 || host != 0)
            && (required_gpu > gpu_limit
                || required_host > host_limit
                || unified_limit.is_some_and(|limit| required_gpu + required_host > limit)
                || impossible_backing)
        {
            return (0, 0);
        }

        let retiring_gpu = state.retiring.load(Relaxed);
        let replacement = state.replacement_source.load(Relaxed);
        let gpu_demand = required_gpu
            + u128::from(
                pool.streaming_reserved()
                    .saturating_sub(retiring_gpu)
                    .saturating_sub(replacement),
            );
        let live_host = state.live_host_retained();
        let host_demand = required_host + u128::from(live_host);
        let mut gpu_deficit = gpu_demand.saturating_sub(gpu_limit);
        let mut host_deficit = host_demand.saturating_sub(host_limit);
        let mut shared_deficit =
            unified_limit.map_or(0, |limit| (gpu_demand + host_demand).saturating_sub(limit));

        if let Some(backing) = &observations.backing {
            let bytes = |value: u128| u64::try_from(value).unwrap_or(u64::MAX);
            let protected_host = live_host.saturating_add(protected.host);
            let mesh =
                self.protected_mesh_growth(&observations, protected_host, protected.physical);
            let growth = bytes(required_physical).saturating_add(mesh);
            let projected_host = bytes(host_demand);
            let released = observations.host_committed_released;
            let stable = backing.stable_shortage(live_host);
            let projected = backing.projected_shortage(growth, projected_host, released);
            let native_host = if growth == 0 {
                backing
                    .budget
                    .overage(backing.uncredited_host(projected_host, released), false)
                    .unified
                    .saturating_sub(backing.released_dedicated())
            } else {
                0
            };
            let fallback_host = fallback_shared.map_or(0, |limit| {
                (backing.accounted() + u128::from(growth) + host_demand)
                    .saturating_sub(u128::from(backing.mesh_copying) + u128::from(limit))
            });
            let physical_relief = u128::from(backing.dedicated_retiring) + u128::from(replacement);
            let mesh_relief = if backing.budget.needs_local_fallback() {
                0
            } else {
                u128::from(backing.projected_mesh_reclaim)
            };
            gpu_deficit = gpu_deficit.max(
                stable
                    .local
                    .max(projected.local)
                    .saturating_sub(physical_relief + mesh_relief),
            );
            shared_deficit = shared_deficit.max(
                stable
                    .shared
                    .max(projected.shared)
                    .max(native_host)
                    .max(fallback_host)
                    .saturating_sub(physical_relief),
            );
        }

        // A unified shortfall can be paid by either resource domain. Count
        // required independent relief first so the shared deficit is paid once.
        let shared_deficit = shared_deficit.saturating_sub(gpu_deficit + host_deficit);
        if gpu == 0 && (host != 0 || standby_host != 0) {
            host_deficit += shared_deficit;
        } else {
            gpu_deficit += shared_deficit;
        }
        (
            u64::try_from(gpu_deficit).unwrap_or(u64::MAX),
            u64::try_from(host_deficit).unwrap_or(u64::MAX),
        )
    }

    /// Native local deficit that one optional mesh allocation could relieve.
    pub(crate) fn native_mesh_reclaim_pressure(&self) -> u64 {
        let observation = self.pool.0.observations.lock().unwrap();
        self.native_mesh_reclaim_pressure_locked(&observation)
    }

    /// Set aside one expected local relief for victim selection this epoch.
    /// The renderer still needs to retire its allocation, and only a native
    /// observation can reopen the physical admission budget.
    pub(crate) fn try_project_mesh_reclaim(&self, bytes: u64) -> bool {
        if bytes == 0 {
            return false;
        }
        let mut observation = self.pool.0.observations.lock().unwrap();
        let relief = bytes.min(self.native_mesh_reclaim_pressure_locked(&observation));
        if relief == 0 {
            return false;
        }
        observation
            .backing
            .as_mut()
            .expect("native local budget")
            .projected_mesh_reclaim = relief;
        true
    }

    fn native_mesh_reclaim_pressure_locked(&self, observation: &Observations) -> u64 {
        let Some(backing) = &observation.backing else {
            return 0;
        };
        if !matches!(self.consumer, Consumer::Mesh)
            || backing.budget.needs_local_fallback()
            || backing.projected_mesh_reclaim != 0
        {
            return 0;
        }
        let state = &self.pool.0;
        let prior = dedicated_coverage_claim(self.pool.coverage_claim(observation));
        let host = state.host_reserved.load(Relaxed).saturating_add(prior.host);
        let pending = prior
            .physical
            .saturating_add(observation.mesh_coverage_growth());
        let projected =
            backing.projected_shortage(pending, host, observation.host_committed_released);
        let remaining = backing
            .native_deficit
            .local
            .saturating_sub(backing.released_dedicated())
            .max(projected.local)
            .saturating_sub(
                u128::from(backing.dedicated_retiring)
                    + u128::from(state.replacement_source.load(Relaxed)),
            );
        u64::try_from(remaining).unwrap_or(u64::MAX)
    }

    fn pressure_for(
        &self,
        claim: Option<(usize, CoverageNeed)>,
        observation: &Observations,
    ) -> u64 {
        let state = &self.pool.0;
        let need = claim.map_or_else(CoverageNeed::default, |(_, need)| need);
        let gpu_demand = u128::from(self.pool.streaming_reserved()) + u128::from(need.gpu);
        let gpu_relief = u128::from(state.retiring.load(Relaxed))
            + u128::from(state.replacement_source.load(Relaxed));
        let gpu = gpu_demand.saturating_sub(u128::from(self.pool.limit()) + gpu_relief);
        // Worker and queue buffers will release on their own. Reclaim only
        // resident GPU and host demand when a unified limit is cut.
        let retained = state.host_retained.load(Relaxed);
        let retiring_host = state.host_retiring.load(Relaxed);
        let unified = state
            .active_unified_limit(&state.unified_limit)
            .map_or(0, |limit| {
                let demand = gpu_demand + u128::from(retained) + u128::from(need.host);
                let relief = u128::from(limit) + gpu_relief + u128::from(retiring_host);
                demand.saturating_sub(relief)
            });
        let backing = if self.owns_backing() {
            observation.backing.as_ref().map_or(0, |backing| {
                let prior = dedicated_coverage_claim(claim);
                let host = state.host_reserved.load(Relaxed).saturating_add(prior.host);
                let released = observation.host_committed_released;
                let pending = prior
                    .physical
                    .saturating_add(observation.mesh_coverage_growth());
                let expected_mesh = backing.projected_mesh_reclaim;
                let projected = backing
                    .coverage_shortage(pending, host, released, expected_mesh)
                    .or_else(|| {
                        backing.coverage_shortage(prior.physical, host, released, expected_mesh)
                    });
                backing
                    .dedicated_reclaim(
                        backing.stable_shortage(state.live_host_retained()),
                        expected_mesh,
                    )
                    .max(projected.unwrap_or_default())
                    .saturating_sub(u128::from(state.replacement_source.load(Relaxed)))
            })
        } else {
            0
        };
        u64::try_from(gpu.max(unified).max(backing)).unwrap_or(u64::MAX)
    }

    pub(crate) fn allows_growth(&self) -> bool {
        let state = &self.pool.0;
        let coverage = state.observations.lock().unwrap();
        let claim = self.pool.coverage_claim(&coverage);
        let protected = claim.map_or_else(CoverageNeed::default, |(_, need)| need);
        let host = state
            .host_limit
            .load(Relaxed)
            .checked_sub(state.host_reserved.load(Relaxed));
        state.replacement_source.load(Relaxed) == 0
            && host.is_some_and(|free| protected.host <= free)
            && self.available(protected, &coverage, true) > 0
            && self.pressure_for(claim, &coverage) == 0
    }

    pub(crate) fn set_pinned_growth(&self, bytes: u64) {
        self.pool.0.observations.lock().unwrap().pinned_growth = bytes;
    }

    pub(crate) fn reserve_pinned(&self, bytes: u64) -> Option<Lease> {
        self.reserve_for(bytes, 0, 0, Admission::Pinned)
    }

    pub(crate) fn reserve(&self, bytes: u64) -> Option<Lease> {
        self.reserve_staged(bytes, 0, 0)
    }

    pub(crate) fn reserve_staged(&self, bytes: u64, host_peak: u64, upload: u64) -> Option<Lease> {
        self.reserve_for(bytes, host_peak, upload, Admission::Ordinary)
    }

    pub(crate) fn reserve_coverage(&self, bytes: u64) -> Option<Lease> {
        self.reserve_coverage_staged(bytes, 0, 0)
    }

    pub(crate) fn reserve_coverage_staged(
        &self,
        bytes: u64,
        host_peak: u64,
        upload: u64,
    ) -> Option<Lease> {
        self.reserve_for(bytes, host_peak, upload, Admission::Coverage)
    }

    pub(crate) fn replacement_headroom(&self) -> u64 {
        let state = &self.pool.0;
        let coverage = state.observations.lock().unwrap();
        if self.pressure_for(self.pool.coverage_claim(&coverage), &coverage) == 0
            || state.replacement_source.load(Relaxed) != 0
        {
            return 0;
        }
        state
            .hard_limit
            .load(Relaxed)
            .min(state.unified_gpu_limit(&state.unified_hard_limit))
            .saturating_sub(self.pool.streaming_reserved())
            .min(self.physical_free(&coverage, state.host_reserved.load(Relaxed), true))
    }

    pub(crate) fn reserve_replacement(&self, bytes: u64, incumbent: &Lease) -> Option<Lease> {
        self.reserve_replacement_staged(bytes, 0, 0, incumbent)
    }

    pub(crate) fn reserve_replacement_staged(
        &self,
        bytes: u64,
        host_peak: u64,
        upload: u64,
        incumbent: &Lease,
    ) -> Option<Lease> {
        self.reserve_for(bytes, host_peak, upload, Admission::Replacement(incumbent))
    }

    fn reserve_for(
        &self,
        bytes: u64,
        host_peak: u64,
        upload: u64,
        admission: Admission<'_>,
    ) -> Option<Lease> {
        let pool = &self.pool;
        let state = &pool.0;
        let mut coverage = state.observations.lock().unwrap();
        let claim = pool.coverage_claim(&coverage);
        let pinned = matches!(admission, Admission::Pinned);
        let (protected, replacement_source) = match admission {
            Admission::Pinned => {
                if !self.owns_backing() || coverage.backing.is_none() {
                    return None;
                }
                (CoverageNeed::default(), 0)
            }
            Admission::Ordinary => (
                claim.map_or_else(CoverageNeed::default, |(_, need)| need),
                0,
            ),
            Admission::Coverage => (self.coverage_protection(claim), 0),
            Admission::Replacement(incumbent) => {
                if bytes == 0
                    || bytes >= incumbent.bytes
                    || incumbent.state != State::Resident
                    || incumbent.replacement
                    || incumbent.account.consumer as usize != self.consumer as usize
                    || !Arc::ptr_eq(&incumbent.account.pool.0, state)
                    || state.replacement_source.load(Relaxed) != 0
                    || self.pressure_for(claim, &coverage) == 0
                {
                    return None;
                }
                (CoverageNeed::default(), incumbent.bytes)
            }
        };
        let (limit, unified_limit) = if replacement_source == 0 {
            (pool.limit(), &state.unified_limit)
        } else {
            (state.hard_limit.load(Relaxed), &state.unified_hard_limit)
        };
        let next = pool.reserved().checked_add(bytes)?;
        let gpu_with_coverage = pool
            .streaming_reserved()
            .checked_add(bytes)?
            .checked_add(protected.gpu)?;
        if upload > host_peak || (!pinned && gpu_with_coverage > limit) {
            return None;
        }
        let host = state.host_reserved.load(Relaxed).checked_add(host_peak)?;
        let host_with_coverage = host.checked_add(protected.host)?;
        if !pinned && host_with_coverage > state.host_limit.load(Relaxed) {
            // Count only a final admission veto by the independent host cap.
            if state.observe_host_activity.load(Relaxed) {
                state.host_denied_attempts.fetch_add(1, Relaxed);
            }
            return None;
        }
        let unified_limit = match state.active_unified_limit(unified_limit) {
            Some(limit) if !pinned => limit.checked_sub(host_with_coverage)?,
            Some(_) => u64::MAX,
            None => u64::MAX,
        };
        if !pinned && gpu_with_coverage > unified_limit {
            return None;
        }
        let mut physical = DedicatedBacking::None;
        let released = coverage.host_committed_released;
        let mesh_growth = if matches!(admission, Admission::Ordinary) {
            // Judge the coverage request on its own, before this optional
            // texture consumes more staging capacity.
            self.protected_mesh_growth(
                &coverage,
                host_with_coverage - host_peak,
                protected.physical,
            )
        } else {
            0
        };
        if let Some(backing) = &mut coverage.backing {
            let transition = replacement_source != 0;
            if self.owns_backing() && bytes > 0 {
                physical = DedicatedBacking::Pending(backing.reserve(
                    bytes,
                    protected.physical.saturating_add(mesh_growth),
                    host_with_coverage,
                    released,
                    transition,
                )?);
            } else if host_peak > 0 {
                let uncredited = backing.uncredited_host(host_with_coverage, released);
                if !backing.shared_fits(host_with_coverage, uncredited, protected.physical) {
                    return None;
                }
            }
        }
        // Commit both charges and the replacement claim together. No partial
        // reservation is visible to another admission or a snapshot.
        if replacement_source != 0 {
            state.replacement_source.store(replacement_source, Relaxed);
        }
        if pinned {
            state.pinned.fetch_add(bytes, Relaxed);
        }
        state.reserved.store(next, Relaxed);
        state.host_reserved.store(host, Relaxed);
        state.streams[self.consumer as usize].fetch_add(bytes, Relaxed);
        state.pending.fetch_add(bytes, Relaxed);
        if state.observe_host_activity.load(Relaxed) {
            coverage.host_activity.admitted_bytes += u128::from(host_peak);
        }
        if matches!(admission, Admission::Coverage) {
            let owner = self.consumer as usize;
            coverage.last = owner;
            coverage.needs[owner] = CoverageNeed::default();
        }
        Some(Lease {
            account: self.clone(),
            bytes,
            state: State::Pending,
            replacement: replacement_source != 0,
            pinned,
            physical,
            host: HostCharge::Pending {
                peak: host_peak,
                upload,
            },
        })
    }
}

fn dedicated_coverage_claim(claim: Option<(usize, CoverageNeed)>) -> CoverageNeed {
    claim
        .filter(|&(_, need)| need.physical != 0)
        .map_or_else(CoverageNeed::default, |(_, need)| need)
}

impl Lease {
    /// Current product-level reservations. Shared slabs and fenced staging
    /// may still carry separate physical memory charges.
    pub(crate) fn reservation_bytes(&self) -> (u64, u64) {
        let host = match self.host {
            HostCharge::Pending { peak, .. } => peak,
            HostCharge::Retained { reserved, .. } => reserved,
        };
        (self.bytes, host)
    }

    /// Change quota participation without surrendering the physical reservation.
    pub(crate) fn set_pinned(&mut self, pinned: bool) {
        if self.pinned == pinned {
            return;
        }
        debug_assert_eq!(self.state, State::Resident);
        let ledger = &self.account.pool.0;
        let _observation = ledger.observations.lock().unwrap();
        if pinned {
            ledger.pinned.fetch_add(self.bytes, Relaxed);
        } else {
            ledger.pinned.fetch_sub(self.bytes, Relaxed);
        }
        self.pinned = pinned;
    }

    pub(crate) fn confirm(&mut self) {
        if self.state == State::Pending {
            let ledger = &self.account.pool.0;
            let _observation = ledger.observations.lock().unwrap();
            confirm(ledger, self.account.consumer, &mut self.state, self.bytes);
        }
    }

    /// After Bevy finishes preparation, keep CPU sidecars with this lease
    /// and transfer the queued upload buffers to the returned fence lease.
    /// The caller supplies the sidecar reservation and its known backing,
    /// both covered by the admitted peak.
    pub(crate) fn confirm_upload(&mut self, retained: u64, committed: u64) -> Option<UploadLease> {
        self.confirm_upload_with_optional_host(retained, committed, 0)
            .0
    }

    /// Separate an optional CPU payload from the mesh and its GPU reservation.
    /// The caller holds the host-only lease until it has dropped the final payload owner.
    pub(crate) fn confirm_upload_with_optional_host(
        &mut self,
        retained: u64,
        committed: u64,
        optional: u64,
    ) -> (Option<UploadLease>, Option<Self>) {
        let HostCharge::Pending { peak, upload } = self.host else {
            return (None, None);
        };
        assert_ne!(self.state, State::Retiring);
        assert!(committed <= retained && retained <= peak - upload);
        assert!(optional <= retained - committed);

        let pool = &self.account.pool;
        let ledger = &pool.0;
        let mut observation = ledger.observations.lock().unwrap();
        commit_dedicated(&mut self.physical, self.bytes, &mut observation);
        confirm(ledger, self.account.consumer, &mut self.state, self.bytes);
        ledger
            .host_reserved
            .fetch_sub(peak - upload - retained, Relaxed);
        ledger.host_uploading.fetch_add(upload, Relaxed);
        ledger.host_retained.fetch_add(retained, Relaxed);
        ledger.host_reclaimable.fetch_add(optional, Relaxed);
        ledger.host_committed.fetch_add(committed, Relaxed);
        self.host = HostCharge::Retained {
            reserved: retained - optional,
            committed,
            optional: false,
        };
        if peak > upload + retained && ledger.physical_unified.load(Relaxed) {
            ledger.physical_revision.fetch_add(1, Relaxed);
        }
        let upload = (upload != 0).then(|| UploadLease {
            pool: pool.clone(),
            bytes: upload,
        });
        let optional = (optional != 0).then(|| Self {
            account: self.account.clone(),
            bytes: 0,
            state: State::Resident,
            replacement: false,
            pinned: false,
            physical: DedicatedBacking::None,
            host: HostCharge::Retained {
                reserved: optional,
                committed: 0,
                optional: true,
            },
        });
        (upload, optional)
    }

    pub(crate) fn retire(&mut self) {
        debug_assert_ne!(self.state, State::Retiring);
        let ledger = &self.account.pool.0;
        let mut observations = ledger.observations.lock().unwrap();
        if std::mem::take(&mut self.pinned) {
            ledger.pinned.fetch_sub(self.bytes, Relaxed);
        }
        // An unverified texture can have reached the device. Only an
        // abandoned read cancels its physical reservation without creation.
        commit_dedicated(&mut self.physical, self.bytes, &mut observations);
        if matches!(self.physical, DedicatedBacking::Live) {
            observations.backing.as_mut().unwrap().dedicated_retiring += self.bytes;
        }
        // A rejected GPU allocation can still own memory. Preserve its host
        // charge through retirement even when preparation wasn't verified.
        confirm(ledger, self.account.consumer, &mut self.state, self.bytes);
        ledger.retiring.fetch_add(self.bytes, Relaxed);
        if let HostCharge::Retained {
            reserved,
            committed,
            optional,
        } = &mut self.host
        {
            // CPU sidecars can drop before the GPU fence. Keep their reserved
            // charge through retirement while withdrawing native sample credit.
            let credit = std::mem::take(committed);
            ledger.host_committed.fetch_sub(credit, Relaxed);
            observations.host_committed_released += u128::from(credit);
            ledger.host_retiring.fetch_add(*reserved, Relaxed);
            if *optional {
                ledger.host_reclaimable.fetch_sub(*reserved, Relaxed);
            }
        }
        self.state = State::Retiring;
        clear_replacement(ledger, &mut self.replacement);
    }

    pub(crate) fn finish_replacement(&mut self) {
        if self.replacement {
            let ledger = &self.account.pool.0;
            let _observation = ledger.observations.lock().unwrap();
            debug_assert_eq!(self.state, State::Resident);
            ledger.replacements.fetch_add(1, Relaxed);
            clear_replacement(ledger, &mut self.replacement);
        }
    }
}

fn commit_dedicated(texture: &mut DedicatedBacking, bytes: u64, observation: &mut Observations) {
    if matches!(texture, DedicatedBacking::Pending(_)) {
        let DedicatedBacking::Pending(permit) = std::mem::replace(texture, DedicatedBacking::Live)
        else {
            unreachable!();
        };
        let backing = observation
            .backing
            .as_mut()
            .expect("live dedicated backing belongs to physical budget");
        backing.budget.finish(permit, bytes);
        backing.dedicated_live += bytes;
    }
}

fn confirm(ledger: &Ledger, consumer: Consumer, state: &mut State, bytes: u64) {
    if *state == State::Pending {
        ledger.pending.fetch_sub(bytes, Relaxed);
        ledger.confirmed[consumer as usize].fetch_add(bytes, Relaxed);
        *state = State::Resident;
    }
}

fn clear_replacement(ledger: &Ledger, replacement: &mut bool) {
    if std::mem::take(replacement) {
        ledger.replacement_source.store(0, Relaxed);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let pool = &self.account.pool.0;
        let mut observations = pool.observations.lock().unwrap();
        let mut revise = false;
        if let Some(backing) = &mut observations.backing {
            match std::mem::take(&mut self.physical) {
                DedicatedBacking::Pending(permit) => {
                    backing.budget.finish(permit, 0);
                    revise = true;
                }
                DedicatedBacking::Live => {
                    backing.dedicated_live -= self.bytes;
                    backing.dedicated_released += u128::from(self.bytes);
                    if self.state == State::Retiring {
                        backing.dedicated_retiring -= self.bytes;
                    }
                    revise =
                        backing.budget.needs_local_fallback() || backing.fallback_unified.is_some();
                }
                DedicatedBacking::None => {}
            }
        }
        if self.pinned {
            pool.pinned.fetch_sub(self.bytes, Relaxed);
        }
        pool.streams[self.account.consumer as usize].fetch_sub(self.bytes, Relaxed);
        // Publish the released capacity before clearing the reclaim already in
        // flight, so a concurrent pressure check cannot over-evict.
        pool.reserved.fetch_sub(self.bytes, Relaxed);
        match self.host {
            HostCharge::Pending { peak, .. } => {
                pool.host_reserved.fetch_sub(peak, Relaxed);
                revise |= peak != 0 && pool.physical_unified.load(Relaxed);
            }
            HostCharge::Retained {
                reserved,
                committed,
                optional,
            } => {
                pool.host_reserved.fetch_sub(reserved, Relaxed);
                pool.host_retained.fetch_sub(reserved, Relaxed);
                pool.host_committed.fetch_sub(committed, Relaxed);
                observations.host_committed_released += u128::from(committed);
                revise |= reserved != 0 && pool.physical_unified.load(Relaxed);
                if self.state == State::Retiring {
                    pool.host_retiring.fetch_sub(reserved, Relaxed);
                } else if optional {
                    pool.host_reclaimable.fetch_sub(reserved, Relaxed);
                }
            }
        }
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
        if revise {
            pool.physical_revision.fetch_add(1, Relaxed);
        }
        clear_replacement(pool, &mut self.replacement);
    }
}

impl Drop for UploadLease {
    fn drop(&mut self) {
        let pool = &self.pool.0;
        let mut observation = pool.observations.lock().unwrap();
        pool.host_reserved.fetch_sub(self.bytes, Relaxed);
        pool.host_uploading.fetch_sub(self.bytes, Relaxed);
        if pool.observe_host_activity.load(Relaxed) {
            observation.host_activity.upload_completed_bytes += u128::from(self.bytes);
        }
        if pool.physical_unified.load(Relaxed) {
            pool.physical_revision.fetch_add(1, Relaxed);
        }
    }
}

impl MeshGrowth {
    pub(super) fn commit(mut self) {
        let state = &self.pool.0;
        let mut observation = state.observations.lock().unwrap();
        let backing = observation
            .backing
            .as_mut()
            .expect("mesh permit belongs to physical budget");
        backing
            .budget
            .finish(self.permit.take().unwrap(), self.bytes);
        backing.mesh_created_before_observation += u128::from(self.bytes);
    }
}

impl Drop for MeshGrowth {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            let state = &self.pool.0;
            let mut observation = state.observations.lock().unwrap();
            let backing = observation
                .backing
                .as_mut()
                .expect("mesh permit belongs to physical budget");
            backing.budget.finish(permit, 0);
            state.physical_revision.fetch_add(1, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_stream_can_borrow_capacity_and_release_only_after_the_fence() {
        let pool = Pool::new(100);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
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
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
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
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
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

    #[test]
    fn roles_share_host_allowance_and_a_cut_waits_for_stale_read_or_upload_fence() {
        let pool = Pool::new(100);
        pool.set_memory_limits(100, 100, 80, None);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut lod = mesh.reserve_staged(45, 50, 28).unwrap();
        let tail = texture.reserve_coverage_staged(30, 30, 14).unwrap();
        assert_eq!((pool.reserved(), pool.host_snapshot().pending), (75, 80));
        assert_eq!(pool.host_committed(), 0);
        assert!(texture.reserve_staged(1, 1, 1).is_none());
        assert_eq!(pool.reserved(), 75);

        pool.set_memory_limits(100, 100, 40, None);
        drop(tail); // Completed read discarded before reaching render preparation.
        assert_eq!((pool.reserved(), pool.host_snapshot().reserved), (45, 50));
        assert!(texture.reserve_coverage_staged(1, 1, 0).is_none());
        let callback = lod.confirm_upload(8, 6).unwrap();
        let host = pool.host_snapshot();
        assert_eq!((host.reserved, host.pending, host.uploading), (36, 0, 28));
        assert_eq!((host.retained, host.committed), (8, 6));
        assert_eq!(pool.committed(), 45);
        assert!(texture.reserve_staged(1, 5, 2).is_none());
        assert!(lod.confirm_upload(8, 6).is_none());

        drop(callback); // Queue completion releases only the upload.
        assert_eq!(pool.host_snapshot().reserved, 8);
        assert_eq!(texture.host_headroom(99, false), 32);
        let tail = texture.reserve_staged(1, 32, 16).unwrap();
        lod.retire();
        assert_eq!(pool.host_snapshot().retiring, 8);
        assert_eq!(pool.host_committed(), 0);
        drop(lod); // The residency fence releases the CPU sidecar charge.
        assert_eq!(pool.host_committed(), 0);
        assert_eq!(pool.host_snapshot().reserved, 32);
        drop(tail);
        assert_eq!(pool.host_snapshot().reserved, 0);
    }

    #[test]
    fn unified_admission_charges_host_and_gpu_once_per_request() {
        let pool = Pool::new(100);
        pool.set_memory_limits(100, 100, 80, Some((75, 85)));
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut lod = mesh.reserve_staged(32, 24, 12).unwrap();
        assert_eq!(texture.host_headroom(9, false), 10);
        assert_eq!(texture.host_headroom(9, true), 20);
        assert!(texture.reserve_staged(10, 10, 6).is_none());
        let tail = texture.reserve_staged(9, 10, 6).unwrap();
        assert_eq!((pool.reserved(), pool.host_snapshot().reserved), (41, 34));
        assert_eq!(texture.free(), 0);
        assert_eq!(texture.pressure(), 0);
        drop(tail);

        let upload = lod.confirm_upload(6, 4).unwrap();
        pool.set_memory_limits(100, 100, 80, Some((40, 50)));
        assert_eq!(texture.pressure(), 0); // Transient buffers will clear unaided.
        assert!(texture.reserve_staged(1, 1, 1).is_none());
        drop(upload);
        assert!(texture.reserve_staged(1, 1, 1).is_some());
        pool.set_memory_limits(100, 100, 80, Some((35, 50)));
        assert_eq!(texture.pressure(), 3);
        lod.retire();
        assert_eq!(texture.pressure(), 0);
        assert!(texture.reserve_staged(1, 1, 1).is_none());
        drop(lod);
        assert!(texture.reserve_staged(1, 1, 1).is_some());
        pool.set_memory_limits(u64::MAX, u64::MAX, u64::MAX, Some((u64::MAX, u64::MAX)));
        assert!(texture.reserve_staged(u64::MAX, 1, 0).is_none());
        assert_eq!(pool.host_snapshot().unified_limit, Some(u64::MAX));
    }

    #[test]
    fn optional_host_reclaim_ignores_transient_bytes_and_impossible_coverage() {
        let pool = Pool::new(100);
        pool.set_memory_limits(100, 100, 100, None);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut paired = mesh.reserve_staged(25, 40, 12).unwrap();
        let (upload, optional) = paired.confirm_upload_with_optional_host(16, 0, 16);
        let mut optional = optional.unwrap();
        let mut skin = mesh.reserve_staged(30, 25, 0).unwrap();
        assert!(skin.confirm_upload(20, 8).is_none());
        let worker = texture.reserve_staged(5, 20, 0).unwrap();
        let gpu = pool.snapshot();
        pool.set_memory_limits(100, 100, 40, None);
        let host = pool.host_snapshot();
        assert_eq!((host.reserved, host.retained), (68, 36));
        assert_eq!(mesh.host_reclaim_pressure(), 0);
        assert_eq!(mesh.free(), 40);
        assert!(!mesh.allows_growth());

        assert!(!texture.can_request_coverage(5, 21));
        texture.set_staged_coverage_need(Some((5, 21)));
        assert_eq!(mesh.host_reclaim_pressure(), 0);
        assert!(texture.can_request_coverage(5, 12));
        texture.set_staged_coverage_need(Some((5, 12)));
        assert_eq!(mesh.host_reclaim_pressure(), 8);
        assert_eq!(mesh.pressure(), 0);
        assert!(texture.reserve_coverage_staged(5, 12, 0).is_none());

        pool.set_memory_limits(100, 100, 30, None);
        assert!(!texture.can_request_coverage(5, 12));
        assert_eq!(mesh.host_reclaim_pressure(), 6);
        optional.retire();
        assert_eq!(pool.host_snapshot().retiring, 16);
        assert_eq!(mesh.host_reclaim_pressure(), 0);
        drop(optional);
        let after = pool.host_snapshot();
        assert_eq!(
            (after.reserved, after.pending, after.uploading),
            (52, 20, 12)
        );
        assert_eq!(
            (after.retained, after.retiring, after.committed),
            (20, 0, 8)
        );
        let after_gpu = pool.snapshot();
        assert_eq!(
            (
                after_gpu.reserved,
                after_gpu.pending,
                after_gpu.retiring,
                after_gpu.released
            ),
            (gpu.reserved, gpu.pending, gpu.retiring, gpu.released)
        );
        drop((worker, upload));
        assert_eq!(pool.host_snapshot().reserved, 20);
    }

    #[test]
    fn model_admission_projects_candidate_and_protects_existing_coverage() {
        let pool = Pool::new(100);
        pool.set_memory_limits(100, 100, 100, None);
        let model = pool.account(Consumer::StaticModel, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut resident = model.reserve_staged(80, 60, 0).unwrap();
        resident.confirm_upload(60, 0);
        let worker = model.reserve_staged(0, 20, 0).unwrap();
        mesh.set_staged_coverage_need(Some((10, 10)));

        assert!(model.model_admission_fits(10, 10));
        assert!(!model.model_admission_fits(0, 21));
        assert_eq!(model.model_admission_shortfall(0, 21, 0), (0, 0));
        assert!(!model.model_admission_fits(25, 40));
        assert_eq!(model.model_admission_shortfall(25, 40, 0), (15, 10));
        assert_eq!(model.model_admission_shortfall(95, 0, 60), (0, 0));
        assert_eq!(model.model_admission_shortfall(0, 101, 60), (0, 0));

        drop(worker);
        assert!(model.model_admission_fits(0, 21));
        resident.retire();
        assert_eq!(model.model_admission_shortfall(25, 40, 0), (0, 0));
        assert!(!model.model_admission_fits(25, 40));
        drop(resident);
        assert!(model.model_admission_fits(25, 40));
    }

    #[test]
    fn model_standby_host_exposes_an_attainable_coverage_claim() {
        let pool = Pool::new(100);
        pool.set_memory_limits(100, 100, 100, None);
        let model = pool.account(Consumer::StaticModel, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut resident = model.reserve_staged(0, 90, 0).unwrap();
        resident.confirm_upload(90, 0);
        mesh.set_staged_coverage_need(Some((10, 20)));

        assert_eq!(model.model_admission_shortfall(0, 0, 5), (0, 0));
        assert_eq!(model.model_admission_shortfall(0, 0, 10), (0, 10));
        assert_eq!(model.model_admission_shortfall(0, 5, 20), (0, 15));
        assert!(model.model_admission_fits(0, 5));
    }

    #[test]
    fn model_admission_counts_shared_backing_once() {
        let pool = Pool::new(100);
        pool.set_memory_limits(100, 100, 100, Some((100, 100)));
        pool.enable_physical(100, 100);
        let model = pool.account(Consumer::StaticModel, BackingKind::Dedicated);
        let mut resident = model.reserve_staged(45, 45, 0).unwrap();
        resident.confirm_upload(45, 0);

        assert!(model.model_admission_fits(4, 6));
        assert!(!model.model_admission_fits(5, 6));
        assert_eq!(model.model_admission_shortfall(5, 6, 0), (1, 0));
        assert!(!model.model_admission_fits(0, 11));
        assert_eq!(model.model_admission_shortfall(0, 11, 0), (0, 1));
    }

    #[test]
    fn full_unified_cap_requests_reclaim_but_independent_host_limit_does_not() {
        let pool = Pool::new(100);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut detail = texture.reserve_staged(90, 10, 10).unwrap();
        let upload = detail.confirm_upload(0, 0).unwrap();
        pool.set_memory_limits(100, 100, 20, Some((100, 100)));
        assert_eq!((pool.reserved(), pool.host_snapshot().reserved), (90, 10));
        assert_eq!(texture.pressure(), 0);
        assert_eq!(mesh.host_headroom(5, false), 0);
        assert!(mesh.can_request_coverage(5, 10));
        mesh.set_staged_coverage_need(Some((5, 10)));
        assert_eq!(texture.pressure(), 5); // Upload completion supplies the other ten.
        assert_eq!(texture.free(), 0);
        assert!(mesh.reserve_coverage_staged(5, 10, 2).is_none());
        drop(upload);
        assert_eq!(texture.pressure(), 5);

        pool.set_memory_limits(100, 100, 9, None);
        assert!(!mesh.can_request_coverage(5, 10));
        assert_eq!(texture.pressure(), 0);
        pool.set_memory_limits(100, 100, 20, None);
        assert_eq!(texture.pressure(), 0);
        assert_eq!(texture.free(), 5);
        assert!(texture.reserve_staged(4, 11, 0).is_none()); // Host protection.
        assert!(texture.reserve_staged(6, 1, 0).is_none()); // GPU protection.
        assert!(texture.reserve_staged(5, 10, 10).is_some());

        pool.set_memory_limits(100, 100, 20, Some((100, 100)));
        detail.retire();
        assert_eq!(texture.pressure(), 0);
        assert!(mesh.reserve_coverage_staged(5, 10, 2).is_none());
        drop(detail);
        assert!(mesh.reserve_coverage_staged(5, 10, 2).is_some());
        assert_eq!(pool.snapshot().mesh_coverage_need, 0);
    }

    #[test]
    fn failed_replacement_leaves_credit_and_unverified_upload_waits_for_retirement() {
        let pool = Pool::new(100);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut old = texture.reserve(80).unwrap();
        old.confirm();
        pool.set_memory_limits(30, 90, 12, Some((35, 98)));
        assert!(texture.reserve_replacement_staged(5, 13, 4, &old).is_none());
        assert!(texture.reserve_replacement_staged(8, 11, 4, &old).is_none());
        assert_eq!(texture.replacement_headroom(), 10);
        assert_eq!(pool.host_snapshot().reserved, 0);

        let mut next = texture.reserve_replacement_staged(5, 9, 4, &old).unwrap();
        next.retire(); // The verifier rejected a real allocation before host transfer.
        assert_eq!(pool.host_snapshot().reserved, 9);
        assert_eq!(pool.host_committed(), 0);
        assert_eq!(texture.replacement_headroom(), 4);
        drop(next); // Safe after final queue acknowledgement.
        assert_eq!(pool.host_snapshot().reserved, 0);
        assert_eq!(texture.replacement_headroom(), 10);
        assert_eq!(pool.committed(), 80);
        assert_eq!(pool.snapshot().replacements, 0);
    }

    #[test]
    fn native_basis_distinguishes_turnover_from_surviving_committed_bytes() {
        let pool = Pool::new(100);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut previous = mesh.reserve_staged(80, 30, 10).unwrap();
        let upload = previous.confirm_upload(15, 12).unwrap();
        let start = pool.native_sample_basis();
        assert_eq!((start.host_committed, start.host_released), (12, 0));

        let pending = texture.reserve_staged(20, 10, 5).unwrap();
        drop(pending);
        drop(upload);
        assert_eq!(pool.native_sample_basis(), start);

        previous.retire();
        let retiring = pool.native_sample_basis();
        assert_eq!((retiring.host_committed, retiring.host_released), (0, 12));
        assert_eq!(pool.host_snapshot().retained, 15);
        drop(previous);

        let mut replacement = mesh.reserve_staged(80, 30, 10).unwrap();
        let upload = replacement.confirm_upload(15, 12).unwrap();
        let receipt = pool.native_sample_basis();
        assert_eq!((receipt.host_committed, receipt.host_released), (12, 12));
        drop(upload);
        drop(replacement);
        let released = pool.native_sample_basis();
        assert_eq!((released.host_committed, released.host_released), (0, 24));
    }

    fn physical_sample(pool: &Pool, local: Option<i128>, unified: Option<i128>) -> u64 {
        use super::super::physical::Headroom;
        let same = |available| Headroom {
            target: available,
            hard: available,
        };
        let (ticket, basis) = pool.start_physical_sample();
        pool.apply_physical_sample(
            ticket,
            NativeLimits {
                local: local.map(same),
                unified: unified.map(same),
            },
            basis,
            None,
        )
    }

    #[test]
    fn pinned_shadow_coverage_can_demote_and_repin_with_one_physical_charge() {
        let pool = Pool::new(10);
        pool.enable_physical(100, 200);
        let shadow = pool.account(Consumer::Shadow, BackingKind::Dedicated);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut lease = shadow.reserve_pinned(60).unwrap();
        lease.confirm_upload(0, 0);
        let before = pool.snapshot();
        assert_eq!(
            (
                before.reserved,
                before.pinned,
                before.owners[Consumer::Shadow as usize].confirmed
            ),
            (60, 60, 60)
        );
        assert!(texture.reserve(10).is_some());
        assert!(shadow.reserve_pinned(41).is_none());
        lease.set_pinned(false);
        assert_eq!(shadow.pressure(), 50);
        assert!(texture.reserve(1).is_none());
        assert!(shadow.reserve_pinned(41).is_none());
        lease.set_pinned(true);
        assert_eq!(shadow.pressure(), 0);
        assert_eq!(pool.snapshot().pinned, 60);
        assert_eq!(pool.snapshot().released, 0); // Reclassification has released no backing.
        lease.retire();
        assert_eq!((pool.snapshot().pinned, pool.snapshot().retiring), (0, 60));
        assert!(shadow.reserve_pinned(41).is_none());
        drop(lease);
        assert!(shadow.reserve_pinned(41).is_some());
    }

    #[test]
    fn pinned_growth_reclaims_only_for_physically_attainable_upgrades() {
        let pool = Pool::new(64);
        pool.enable_physical(100, 200);
        let shadow = pool.account(Consumer::Shadow, BackingKind::Dedicated);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut active = shadow.reserve_pinned(60).unwrap();
        active.confirm_upload(0, 0);
        let mut idle = texture.reserve(30).unwrap();
        idle.confirm_upload(0, 0);
        shadow.set_pinned_growth(50);
        assert_eq!(texture.pressure(), 0); // Old active + proposed successor exceed physical capacity.
        shadow.set_pinned_growth(35);
        assert_eq!(texture.pressure(), 25);
        idle.retire();
        assert_eq!(texture.pressure(), 0);
        assert!(shadow.reserve_pinned(35).is_none());
        drop(idle);
        assert!(shadow.reserve_pinned(35).is_some());
        shadow.set_pinned_growth(0);
        physical_sample(&pool, Some(100), Some(8));
        assert!(shadow.reserve_pinned(9).is_none());
    }

    #[test]
    fn reflection_capacity_is_charged_until_the_retirement_lease_drops() {
        let pool = Pool::new(256);
        pool.enable_physical(64, 128);
        physical_sample(&pool, None, None);
        let reflection = pool.account(Consumer::Reflection, BackingKind::Dedicated);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut view = reflection.reserve(60).unwrap();
        view.confirm_upload(0, 0);
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.reserved, 60);
        assert_eq!(snapshot.confirmed, 60);
        assert_eq!(snapshot.mesh_confirmed + snapshot.texture_confirmed, 0);
        assert_eq!(snapshot.owners[Consumer::Reflection as usize].reserved, 60);
        assert!(texture.reserve(8).is_none());

        view.retire();
        assert_eq!(pool.snapshot().retiring, 60);
        assert!(texture.reserve(8).is_none());
        drop(view);
        assert_eq!(pool.snapshot().released, 60);
        assert!(texture.reserve(8).is_some());
    }

    #[test]
    fn known_backing_fallback_counts_copy_overlap_and_new_grants_before_observation() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        physical_sample(&pool, None, None);
        pool.observe_mesh_backing(60, 20, 80);
        pool.reserve_mesh_growth(20, false).unwrap().commit();
        assert!(pool.reserve_mesh_growth(1, false).is_none());
        pool.observe_mesh_backing(80, 20, 100);
        physical_sample(&pool, None, None);
        assert!(pool.reserve_mesh_growth(1, false).is_none());
        pool.observe_mesh_backing(80, 0, 100);
        assert!(pool.reserve_mesh_growth(20, false).is_some());
    }

    #[test]
    fn gross_native_budget_charges_unmanaged_and_managed_once_and_never_refunds_retirement() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        physical_sample(&pool, Some(100), None);
        pool.observe_mesh_backing(30, 0, 30);
        pool.reserve_mesh_growth(40, false).unwrap().commit();
        pool.observe_mesh_backing(70, 0, 70);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let read = texture.reserve_staged(30, 0, 0).unwrap();
        assert!(pool.reserve_mesh_growth(1, false).is_none());
        drop(read);
        let mut image = texture.reserve_staged(30, 0, 0).unwrap();
        drop(image.confirm_upload(0, 0));
        image.retire();
        drop(image);
        assert!(pool.reserve_mesh_growth(1, false).is_none());
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        assert!(mesh.reserve_staged(200, 20, 5).is_some());
        assert_eq!((texture.pressure(), mesh.pressure()), (0, 0));
        physical_sample(&pool, Some(30), None);
        assert!(pool.reserve_mesh_growth(30, false).is_some());
    }

    #[test]
    fn essential_texture_protects_physical_growth_and_unified_host_is_separate_from_slots() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        physical_sample(&pool, Some(100), Some(40));
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let large_reused_mesh = mesh.reserve_coverage_staged(500, 10, 5).unwrap();
        texture.set_staged_coverage_need(Some((15, 5)));
        assert!(pool.reserve_mesh_growth(11, false).is_none());
        let permitted = pool.reserve_mesh_growth(10, false).unwrap();
        let image = texture.reserve_coverage_staged(15, 5, 0).unwrap();
        assert!(mesh.reserve_staged(1, 1, 0).is_none());
        drop((permitted, image, large_reused_mesh));
        assert!(mesh.reserve_staged(500, 40, 0).is_some());
    }

    #[test]
    fn observed_shortage_reclaims_only_textures_and_waits_for_the_next_sample() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut image = texture.reserve(20).unwrap();
        drop(image.confirm_upload(0, 0));
        physical_sample(&pool, Some(-15), None);
        assert_eq!((texture.pressure(), mesh.pressure()), (15, 0));
        image.retire();
        assert_eq!(texture.pressure(), 0);
        drop(image);
        assert_eq!(texture.pressure(), 0);
        assert!(texture.reserve(1).is_none());
        assert!(mesh.reserve(100).is_some());
    }

    #[test]
    fn route_growth_ceiling_records_a_positive_offer_and_leaves_reuse_available() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        physical_sample(&pool, Some(100), None);
        pool.set_test_mesh_growth_limit(Some(0));
        assert!(pool.reserve_mesh_growth(0, false).is_some());
        assert_eq!(pool.test_mesh_growth_denial(), None);
        assert!(pool.reserve_mesh_growth(40, false).is_none());
        assert_eq!(pool.test_mesh_growth_denial(), Some(40));
        let revision = pool.physical_revision();
        pool.set_test_mesh_growth_limit(None);
        assert_eq!(pool.test_mesh_growth_denial(), None);
        assert_ne!(pool.physical_revision(), revision);
        assert!(pool.reserve_mesh_growth(40, false).is_some());
    }

    fn resident_texture(texture: &Account, bytes: u64) -> Lease {
        let mut lease = texture.reserve(bytes).unwrap();
        assert!(lease.confirm_upload(0, 0).is_none());
        lease
    }

    #[test]
    fn full_fallback_reclaims_texture_backing_for_actual_mesh_coverage() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        physical_sample(&pool, None, None);
        pool.observe_mesh_backing(60, 0, 60);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut optional = resident_texture(&texture, 16);
        let _resident = resident_texture(&texture, 24);

        assert!(pool.reserve_mesh_growth(16, false).is_none());
        assert_eq!(texture.pressure(), 0);
        pool.set_test_mesh_growth_limit(Some(0));
        pool.set_mesh_coverage_growth(Some(16));
        assert_eq!(texture.pressure(), 0);
        pool.set_test_mesh_growth_limit(None);
        assert_eq!((texture.pressure(), mesh.pressure()), (16, 0));

        optional.retire();
        assert_eq!(texture.pressure(), 0);
        assert!(pool.reserve_mesh_growth(16, true).is_none());
        drop(optional); // The queue really releases the backing here.
        assert_eq!(texture.free(), 0);
        assert_eq!(texture.coverage_free(), 16);
        assert!(texture.reserve(1).is_none());
        pool.reserve_mesh_growth(16, true).unwrap().commit();
        pool.observe_mesh_backing(76, 0, 76);
        pool.set_mesh_coverage_growth(None);
        assert_eq!(texture.pressure(), 0);
    }

    #[test]
    fn full_fallback_reclaims_texture_backing_for_essential_texture_coverage() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        physical_sample(&pool, None, None);
        pool.observe_mesh_backing(60, 0, 60);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut optional = resident_texture(&texture, 16);
        let _resident = resident_texture(&texture, 24);

        texture.set_coverage_need(Some(16));
        assert_eq!(texture.pressure(), 16);
        optional.retire();
        assert_eq!(texture.pressure(), 0);
        assert!(texture.reserve_coverage(16).is_none());
        drop(optional);
        assert!(texture.reserve_coverage(16).is_some());
        assert_eq!(texture.pressure(), 0);
    }

    #[test]
    fn native_projection_adds_signed_deficit_and_counts_retirements_once() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut first = resident_texture(&texture, 16);
        let mut next = resident_texture(&texture, 8);
        let _resident = resident_texture(&texture, 16);
        physical_sample(&pool, Some(-8), None);
        pool.set_mesh_coverage_growth(Some(16));

        assert_eq!(texture.pressure(), 24);
        first.retire();
        assert_eq!(texture.pressure(), 8);
        drop(first);
        assert_eq!(texture.pressure(), 8);
        next.retire();
        assert_eq!(texture.pressure(), 0);
        drop(next);
        assert!(pool.reserve_mesh_growth(16, true).is_none());
        physical_sample(&pool, Some(16), None);
        assert!(pool.reserve_mesh_growth(16, true).is_some());
    }

    #[test]
    fn mesh_projection_limits_victim_selection_until_a_new_native_observation() {
        use super::super::physical::Headroom;

        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        pool.observe_mesh_backing(60, 0, 60);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let _optional = resident_texture(&texture, 40);
        let (ticket, basis) = pool.start_physical_sample();
        let mut limits = NativeLimits {
            local: Some(Headroom { target: 0, hard: 0 }),
            unified: None,
        };
        pool.apply_physical_sample(ticket, limits, basis, None);
        pool.set_mesh_coverage_growth(Some(16));
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 16);
        assert!(mesh.try_project_mesh_reclaim(10));
        assert_eq!(texture.pressure(), 6);
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 0);
        assert!(!mesh.try_project_mesh_reclaim(6));

        pool.observe_mesh_backing(50, 0, 60);
        assert!(pool.reserve_mesh_growth(1, true).is_none());
        limits.local.as_mut().unwrap().hard = 1;
        pool.apply_physical_sample(ticket, limits, basis, None);
        assert_eq!(texture.pressure(), 6);
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 0);
        physical_sample(&pool, Some(0), None);
        assert_eq!(texture.pressure(), 16);
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 16);
        assert!(pool.reserve_mesh_growth(1, true).is_none());
    }

    #[test]
    fn mesh_projection_neither_offsets_host_pressure_nor_runs_without_native_local_data() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let _optional = resident_texture(&texture, 40);

        physical_sample(&pool, None, Some(-20));
        assert_eq!(texture.pressure(), 20);
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 0);
        assert!(!mesh.try_project_mesh_reclaim(20));
        physical_sample(&pool, Some(-12), Some(-20));
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 12);
        assert!(mesh.try_project_mesh_reclaim(20));
        assert_eq!(texture.pressure(), 20);
        assert!(!mesh.try_project_mesh_reclaim(1));
    }

    #[test]
    fn mesh_reclaim_yields_to_scheduled_texture_retirement() {
        let pool = Pool::new(1_000);
        pool.enable_physical(100, 200);
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mesh = pool.account(Consumer::Mesh, BackingKind::AllocatorManaged);
        let mut optional = resident_texture(&texture, 20);
        physical_sample(&pool, Some(-4), None);
        pool.set_mesh_coverage_growth(Some(16));
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 20);
        optional.retire();
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 0);
        assert!(!mesh.try_project_mesh_reclaim(4));
        drop(optional);
        assert_eq!(mesh.native_mesh_reclaim_pressure(), 0);
        assert!(pool.reserve_mesh_growth(1, true).is_none());
    }
}
