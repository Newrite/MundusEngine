//! Bounded scheduling of current forest tier windows on the startup packet store.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::sync::Weak;
use std::time::Duration;

use mundus_vfs::ResourceFingerprint;
use mundus_world::Bounds;
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::selection::HlodDistanceBands;

use super::{
    Arc, AsyncComputeTaskPool, AtomicBool, CurrentForestTiers, Entity, ForestStartup,
    ForestTierPolicy, ForestTierStartup, HlodNode, HlodRequest, Instant, Ordering, PlacementPages,
    ReadyTiers, Stream, Task, TierState, Vfs, WorldError, block_on, cook, finish_tiers, poll_once,
    prepare_tiers,
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ForestTierIntent {
    Current,
    Prefetch,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ForestTierRequest {
    pub(crate) node: HlodNode,
    pub(crate) bounds: Bounds,
    pub(crate) intent: ForestTierIntent,
}

#[derive(Clone)]
pub(crate) struct ForestTierRequestScope {
    pub(crate) room: Entity,
    pub(crate) source: Arc<PlacementPages>,
    pub(crate) authority: [u8; 32],
    pub(crate) request: HlodRequest,
    owner_live: Arc<AtomicBool>,
}

impl ForestTierRequestScope {
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.room == other.room
            && self.authority == other.authority
            && self.request == other.request
            && Arc::ptr_eq(&self.source, &other.source)
            && Arc::ptr_eq(&self.owner_live, &other.owner_live)
    }

    fn is_current(&self, stream: &Stream) -> bool {
        let space = &self.source.space().id;
        self.owner_live.load(Ordering::Acquire)
            && stream.mounted_placement_authority(space) == Some(self.authority)
            && stream
                .placement_page_source(space)
                .is_some_and(|(room, source)| {
                    room == self.room && Arc::ptr_eq(source, &self.source)
                })
    }
}

/// An immutable, authenticated window. A consumer can pin it across preparation
/// of another window, subject to the same mounted placement authority.
#[derive(Clone)]
pub(crate) struct ForestTierWindow {
    scope: ForestTierRequestScope,
    vfs: Arc<Vfs>,
    ready: Arc<ReadyTiers>,
    requested: Arc<[HlodNode]>,
    cache: Arc<std::path::PathBuf>,
}

/// Holds a publication's identity without keeping its host reservation alive.
pub(crate) struct ForestTierPublication(Weak<ReadyTiers>);

impl ForestTierWindow {
    pub(crate) fn publication(&self) -> ForestTierPublication {
        ForestTierPublication(Arc::downgrade(&self.ready))
    }

    pub(crate) fn matches_publication(&self, publication: &ForestTierPublication) -> bool {
        publication.0.as_ptr() == Arc::as_ptr(&self.ready)
    }

    pub(crate) fn roots(&self) -> &[HlodNode] {
        &self.ready.admission.roots
    }

    pub(crate) fn declined(&self) -> &[HlodNode] {
        &self.ready.admission.declined
    }

    pub(crate) fn with_current<T>(
        &self,
        stream: &Stream,
        visit: impl FnOnce(CurrentForestTiers<'_>) -> T,
    ) -> Option<T> {
        self.with_companion(stream, None, |_, tiers| visit(tiers))
    }

    pub(crate) fn with_companion<'a, T>(
        &'a self,
        stream: &Stream,
        companion: Option<&'a Self>,
        visit: impl FnOnce(&'a [HlodNode], CurrentForestTiers<'a>) -> T,
    ) -> Option<T> {
        if !self.scope.is_current(stream) || self.ready.request != self.scope.request {
            return None;
        }
        let mut tiers = self.ready.view(&self.scope, &self.vfs, &self.cache);
        let mut roots = &[][..];
        if let Some(companion) = companion.filter(|window| {
            window.scope.same(&self.scope)
                && Arc::ptr_eq(&window.vfs, &self.vfs)
                && window.ready.request == tiers.request
                && window.ready.geometry.fingerprint() == tiers.geometry_manifest
        }) {
            tiers.plans.additional = Some(&companion.ready.plans);
            tiers.slabs.additional = Some(&companion.ready.slabs);
            roots = companion.roots();
        }
        Some(visit(roots, tiers))
    }
}

#[derive(Default)]
pub(super) struct Requests {
    desired: Option<Desired>,
    worker: Option<Worker>,
    published: Option<ForestTierWindow>,
    retry: Retry,
    early: Early,
}

#[derive(Default)]
struct Early {
    attempted: Option<(ForestTierRequestScope, HlodNode)>,
    worker: Option<Worker>,
    published: Option<ForestTierWindow>,
}

struct Desired {
    scope: ForestTierRequestScope,
    window: Window,
}

struct Window {
    roots: Arc<[HlodNode]>,
    nodes: BTreeSet<HlodNode>,
}

struct Worker {
    scope: ForestTierRequestScope,
    roots: Arc<[HlodNode]>,
    live: Arc<AtomicBool>,
    task: Task<Result<Option<ReadyTiers>, WorldError>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

#[derive(Default)]
enum Retry {
    #[default]
    Ready,
    Deferred {
        until: Instant,
        delay: Duration,
    },
    Rejected,
}

impl Retry {
    fn allows_work(&self, now: Instant) -> bool {
        match self {
            Self::Ready => true,
            Self::Deferred { until, .. } => now >= *until,
            Self::Rejected => false,
        }
    }

    fn defer(&mut self, now: Instant) {
        let delay = match self {
            Self::Deferred { delay, .. } => (*delay * 2).min(Duration::from_secs(2)),
            _ => Duration::from_millis(125),
        };
        *self = Self::Deferred {
            until: now + delay,
            delay,
        };
    }
}

impl ForestTierStartup {
    pub(crate) fn request_worker_pending(&self) -> bool {
        self.requests.worker.is_some()
    }

    pub(crate) fn request_rejected(&self) -> bool {
        matches!(self.requests.retry, Retry::Rejected)
    }

    pub(crate) fn request_max_nodes(&self) -> usize {
        self.job.policy.max_nodes()
    }

    pub(crate) fn request_max_rows_per_node(&self) -> u64 {
        u64::from(self.job.policy.max_rows_per_node())
    }

    pub(crate) fn request_dependencies(&self, root: HlodNode) -> Option<Vec<HlodNode>> {
        self.job.policy.dependency_window([root]).ok()
    }

    pub(crate) fn source_draw_grant(&self) -> usize {
        self.job.lower.node_packet_read_grant().max_rows as usize
    }

    pub(crate) fn request_placement_bases(&self) -> &GroupPlacementBases {
        self.job.lower.placement_bases()
    }

    pub(crate) fn configured_distance_bands(&self) -> Option<HlodDistanceBands> {
        self.job.bands
    }

    pub(crate) fn request_distance_bands(&self, stream: &Stream) -> Option<HlodDistanceBands> {
        self.request_scope(stream)?;
        self.job.bands
    }

    pub(crate) fn request_scope(&self, stream: &Stream) -> Option<ForestTierRequestScope> {
        let (room, _) = stream.placement_page_source(&self.space)?;
        let scope = ForestTierRequestScope {
            room,
            source: self.pages.clone(),
            authority: self.authority,
            request: self.request,
            owner_live: self.current.clone(),
        };
        scope.is_current(stream).then_some(scope)
    }

    /// Offer the latest candidates, ranked within each intent. At most the
    /// authored node grant is inspected; callers put current candidates first
    /// if they can supply more. Discovery bounds only qualify the offer. The
    /// authenticated cooked bounds determine spatial readiness.
    pub(crate) fn set_requests(
        &mut self,
        stream: &Stream,
        scope: &ForestTierRequestScope,
        offers: impl IntoIterator<Item = ForestTierRequest>,
    ) -> Option<usize> {
        if !scope.same(&self.request_scope(stream)?) {
            return None;
        }
        let window = admit(&self.job.policy, offers);
        let count = window.roots.len();
        self.requests.set(Desired {
            scope: scope.clone(),
            window,
        });
        Some(count)
    }

    pub(crate) fn current_window(&self, stream: &Stream) -> Option<ForestTierWindow> {
        let published = self.requests.published.as_ref()?;
        published
            .scope
            .is_current(stream)
            .then(|| published.clone())
    }

    /// Start one exact read-only packed window without waiting on the private store writer.
    /// The rolling scheduler remains responsible for its ordinary discovery window.
    pub(crate) fn request_early_window(
        &mut self,
        stream: &Stream,
        scope: &ForestTierRequestScope,
        node: HlodNode,
        geometry: ResourceFingerprint,
    ) {
        if !self.vfs.is_packed_snapshot() || !scope.is_current(stream) {
            return;
        }
        let requests = &mut self.requests;
        if requests.early.worker.is_some()
            || requests.early.published.is_some()
            || requests.ordinary_covers(scope, node)
            || requests
                .early
                .attempted
                .as_ref()
                .is_some_and(|(prior, attempted)| prior.same(scope) && *attempted == node)
        {
            return;
        }
        let roots: Arc<[HlodNode]> = Arc::from([node]);
        let live = Arc::new(AtomicBool::new(true));
        let task = AsyncComputeTaskPool::get().spawn({
            let job = self.job.clone();
            let vfs = self.vfs.clone();
            let scope = scope.clone();
            let roots = roots.clone();
            let live = live.clone();
            async move {
                let prepared = (cook::Window {
                    policy: &job.policy,
                    lower: &job.lower,
                    output: &job.output,
                    roots: &roots,
                })
                .read_mounted(
                    &scope.source,
                    &vfs,
                    scope.request,
                    &BTreeMap::new(),
                    || scope.owner_live.load(Ordering::Acquire) && live.load(Ordering::Acquire),
                )?;
                prepared
                    .filter(|prepared| prepared.report.geometry.fingerprint() == geometry)
                    .map(|prepared| finish_tiers(&job, prepared))
                    .transpose()
            }
        });
        requests.early.attempted = Some((scope.clone(), node));
        requests.early.worker = Some(Worker {
            scope: scope.clone(),
            roots,
            live,
            task,
        });
    }

    /// The early closure is valid until the ordinary window has the same root
    /// or the source's mounted authority changes.
    pub(crate) fn early_window(&self, stream: &Stream) -> Option<ForestTierWindow> {
        let window = self.requests.early.published.as_ref()?;
        let node = window.requested[0];
        (window.scope.is_current(stream) && !self.requests.ordinary_covers(&window.scope, node))
            .then(|| window.clone())
    }

    pub(super) fn poll_requests(&mut self, stream: &Stream, lower: Option<&ForestStartup>) {
        let requests = &mut self.requests;
        requests.collect(stream, &self.vfs, &self.job.output, Instant::now());
        requests.collect_early(stream, &self.vfs, &self.job.output);
        if requests.worker.is_some() || lower.is_some_and(ForestStartup::worker_pending) {
            return;
        }
        let Some(desired) = &requests.desired else {
            return;
        };
        if desired.window.roots.is_empty()
            || !requests.retry.allows_work(Instant::now())
            || requests.published.as_ref().is_some_and(|published| {
                published.scope.same(&desired.scope)
                    && (published.requested == desired.window.roots
                        || published.roots() == desired.window.roots.as_ref())
            })
        {
            return;
        }

        // Share only exact canonical slabs used by this window. Verification
        // and all store I/O happen in the worker.
        let ordinary = lower.and_then(|owner| {
            owner.shared_slab(
                &desired.scope.source,
                desired.scope.authority,
                desired.scope.request,
            )
        });
        let previous = requests
            .published
            .as_ref()
            .map(|window| &window.ready.slabs);
        let early = requests
            .early
            .published
            .as_ref()
            .filter(|window| window.scope.same(&desired.scope))
            .map(|window| &window.ready.slabs);
        let bootstrap = match &self.state {
            TierState::Ready(ready) => Some(&ready.slabs),
            _ => None,
        };
        let shared = desired
            .window
            .nodes
            .iter()
            .filter_map(|node| {
                ordinary
                    .filter(|slab| slab.packet().parent() == *node)
                    .or_else(|| previous.and_then(|slabs| slabs.get(node)))
                    .or_else(|| early.and_then(|slabs| slabs.get(node)))
                    .or_else(|| bootstrap.and_then(|slabs| slabs.get(node)))
                    .map(|slab| (*node, slab.clone()))
            })
            .collect();
        let scope = desired.scope.clone();
        let roots = desired.window.roots.clone();
        let live = Arc::new(AtomicBool::new(true));
        let task = AsyncComputeTaskPool::get().spawn({
            let job = self.job.clone();
            let scope = scope.clone();
            let roots = roots.clone();
            let live = live.clone();
            async move {
                prepare_tiers(&scope.source, &job, scope.request, &roots, &shared, || {
                    scope.owner_live.load(Ordering::Acquire) && live.load(Ordering::Acquire)
                })
            }
        });
        requests.worker = Some(Worker {
            scope,
            roots,
            live,
            task,
        });
    }
}

impl Requests {
    fn ordinary_covers(&self, scope: &ForestTierRequestScope, node: HlodNode) -> bool {
        self.published.as_ref().is_some_and(|window| {
            window.scope.same(scope) && window.ready.plans.contains_key(&node)
        })
    }

    fn collect_early(&mut self, stream: &Stream, vfs: &Arc<Vfs>, cache: &std::path::Path) {
        if self.early.published.as_ref().is_some_and(|window| {
            !window.scope.is_current(stream)
                || self.ordinary_covers(&window.scope, window.requested[0])
        }) {
            self.early.published = None;
        }
        let Some(worker) = &mut self.early.worker else {
            return;
        };
        if !worker.scope.is_current(stream) {
            worker.live.store(false, Ordering::Release);
        }
        let Some(result) = block_on(poll_once(&mut worker.task)) else {
            return;
        };
        let worker = self
            .early
            .worker
            .take()
            .expect("polled early worker exists");
        let node = worker.roots[0];
        if !worker.live.load(Ordering::Acquire) || self.ordinary_covers(&worker.scope, node) {
            return;
        }
        match result {
            Ok(Some(ready)) => {
                bevy::log::debug!(room = ?worker.scope.room, ?node,
                    tiers = ready.plans.len(), slabs = ready.slabs.len(),
                    "forest mounted early CPU window ready");
                self.early.published = Some(ForestTierWindow {
                    scope: worker.scope.clone(),
                    requested: worker.roots.clone(),
                    vfs: vfs.clone(),
                    ready: Arc::new(ready),
                    cache: Arc::new(cache.to_owned()),
                });
            }
            Ok(None) => {
                bevy::log::debug!(room = ?worker.scope.room, ?node,
                    "forest mounted early CPU window unavailable");
            }
            Err(error) => {
                bevy::log::debug!(room = ?worker.scope.room, ?node, %error,
                    "forest mounted early CPU window rejected");
            }
        }
    }

    fn set(&mut self, next: Desired) {
        if self.desired.as_ref().is_some_and(|active| {
            active.scope.same(&next.scope) && active.window.roots == next.window.roots
        }) {
            return;
        }
        if let Some(worker) = &self.worker {
            // Retain the task handle until it stops writing to the shared store.
            worker.live.store(false, Ordering::Release);
        }
        self.desired = Some(next);
        self.retry = Retry::Ready;
    }

    fn collect(&mut self, stream: &Stream, vfs: &Arc<Vfs>, cache: &std::path::Path, now: Instant) {
        if self
            .desired
            .as_ref()
            .is_some_and(|desired| !desired.scope.is_current(stream))
        {
            if let Some(worker) = &self.worker {
                worker.live.store(false, Ordering::Release);
            }
            self.desired = None;
            self.retry = Retry::Ready;
        }
        if self
            .published
            .as_ref()
            .is_some_and(|published| !published.scope.is_current(stream))
        {
            self.published = None;
        }
        let Some(worker) = &mut self.worker else {
            return;
        };
        let Some(result) = block_on(poll_once(&mut worker.task)) else {
            return;
        };
        let worker = self.worker.take().expect("polled forest worker exists");
        if !worker.live.load(Ordering::Acquire) {
            return;
        }
        match result {
            Ok(Some(ready)) => {
                if !ready.admission.declined.is_empty() {
                    bevy::log::info!(
                        room = ?worker.scope.room,
                        declined = ?ready.admission.declined,
                        requested_roots = worker.roots.len(),
                        admitted_roots = ready.admission.roots.len(),
                        "forest CPU window subdivided over-grant tiers"
                    );
                }
                bevy::log::debug!(
                    room = ?worker.scope.room,
                    requested = ?worker.roots,
                    roots = ?ready.admission.roots,
                    declined = ?ready.admission.declined,
                    tiers = ready.plans.len(),
                    slabs = ready.slabs.len(),
                    slab_working_bytes = ready.slab_working_bytes,
                    shared_slabs = ready.shared_slabs,
                    mounted = ready.mounted,
                    cold_slabs = ready.cold_slabs,
                    source_placement_bytes = ready.source_placement_bytes,
                    written_tier_bytes = ready.written_tier_bytes,
                    "forest CPU request window ready"
                );
                self.published = Some(ForestTierWindow {
                    scope: worker.scope.clone(),
                    requested: worker.roots.clone(),
                    vfs: vfs.clone(),
                    ready: Arc::new(ready),
                    cache: Arc::new(cache.to_owned()),
                });
                self.retry = Retry::Ready;
            }
            Ok(None) => self.retry.defer(now),
            Err(error) if transient(&error) => {
                bevy::log::debug!(%error, roots = ?worker.roots, "forest CPU request deferred");
                self.retry.defer(now);
            }
            Err(error) => {
                bevy::log::warn!(%error, roots = ?worker.roots, "forest CPU request rejected");
                self.retry = Retry::Rejected;
            }
        }
    }
}

fn admit(policy: &ForestTierPolicy, offers: impl IntoIterator<Item = ForestTierRequest>) -> Window {
    let max = policy.max_nodes();
    let mut offers: Vec<_> = offers.into_iter().take(max).collect();
    offers.sort_by_key(|offer| offer.intent);
    let mut roots = BTreeSet::new();
    let mut nodes = BTreeSet::new();
    for offer in offers {
        if roots.contains(&offer.node)
            || !offer
                .bounds
                .min
                .into_iter()
                .zip(offer.bounds.max)
                .all(|(min, max)| min.is_finite() && max.is_finite() && min <= max)
        {
            continue;
        }
        let Ok(local) = policy.dependency_window([offer.node]) else {
            continue;
        };
        let added = local.iter().filter(|node| !nodes.contains(*node)).count();
        if added <= max - nodes.len() {
            nodes.extend(local);
            roots.insert(offer.node);
        }
    }
    Window {
        roots: roots.into_iter().collect(),
        nodes,
    }
}

pub(super) fn transient(error: &WorldError) -> bool {
    match error {
        WorldError::Resource { source, .. } => transient(source),
        WorldError::ReadGrant { .. } => true,
        WorldError::Io { source, .. } => matches!(
            source.kind(),
            ErrorKind::WouldBlock
                | ErrorKind::Interrupted
                | ErrorKind::TimedOut
                | ErrorKind::AlreadyExists
                | ErrorKind::OutOfMemory
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use mundus_world::hlod::HlodLevel;

    use super::*;

    fn policy() -> ForestTierPolicy {
        let mut authored: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        authored["limits"]["max_nodes"] = 21.into();
        ForestTierPolicy::from_bytes(&serde_json::to_vec(&authored).unwrap()).unwrap()
    }

    fn offer(level: HlodLevel, cell: [i128; 2], intent: ForestTierIntent) -> ForestTierRequest {
        ForestTierRequest {
            node: HlodNode::new(level, cell).unwrap(),
            bounds: Bounds {
                min: [0.0; 3],
                max: [1.0; 3],
            },
            intent,
        }
    }

    #[test]
    fn shared_descendants_count_once_and_disjoint_current_roots_win() {
        use ForestTierIntent::{Current, Prefetch};
        use HlodLevel::{Cell256, Cell1024};

        let upper = offer(Cell1024, [8, 4], Prefetch);
        let nested = offer(Cell256, [33, 19], Current);
        let disjoint = offer(Cell256, [50, 30], Current);
        let policy = policy();

        let fits = admit(&policy, [upper, nested, nested]);
        assert_eq!(&*fits.roots, [nested.node, upper.node]);
        assert_eq!(fits.nodes.len(), 21);

        let full = admit(&policy, [upper, nested, disjoint]);
        assert_eq!(&*full.roots, [nested.node, disjoint.node]);
        assert_eq!(full.nodes.len(), 2);
    }

    #[test]
    fn retries_back_off_until_the_authored_request_changes() {
        let now = Instant::now();
        let mut retry = Retry::Ready;
        for _ in 0..10 {
            retry.defer(now);
        }
        assert!(!retry.allows_work(now + Duration::from_secs(1)));
        assert!(retry.allows_work(now + Duration::from_secs(2)));
        assert!(!Retry::Rejected.allows_work(now + Duration::from_secs(2)));
    }
}
