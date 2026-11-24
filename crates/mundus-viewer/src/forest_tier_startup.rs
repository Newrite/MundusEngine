//! Selected-room CPU preparation of authored forest tiers on the shared packet store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy};
use mundus_cook::hlod::forest_tiers::{ForestTierPolicy, ForestTierProgress, ForestTierWork};
use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::selection::HlodDistanceBands;
use mundus_world::hlod::service::HlodProductService;
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PlacementPages, WorldError, WorldIndex};

use crate::forest_spatial::{ForestSpatialIndex, ForestSpatialTiers, ForestTierScope};
use crate::forest_startup::ForestStartup;
use crate::geometry::MeshStream;
use crate::stream::{self, Stream};

mod requests;
use requests::Requests;
pub(crate) use requests::{
    ForestTierIntent, ForestTierRequest, ForestTierRequestScope, ForestTierWindow,
};

#[derive(Resource)]
pub(crate) struct ForestTierStartup {
    space: String,
    vfs: Arc<Vfs>,
    pages: Arc<PlacementPages>,
    authority: [u8; 32],
    request: HlodRequest,
    current: Arc<AtomicBool>,
    job: Arc<TierJob>,
    state: TierState,
    requests: Requests,
    started: Instant,
    announced: bool,
}

struct TierJob {
    policy: ForestTierPolicy,
    lower: Arc<ForestPacketPolicy>,
    output: PathBuf,
    bands: Option<HlodDistanceBands>,
}

enum TierState {
    AwaitingRequests,
    Pending,
    Working(Task<Result<Option<ReadyTiers>, String>>),
    Ready(ReadyTiers),
    Unavailable,
}

struct ReadyTiers {
    request: HlodRequest,
    lower: Arc<ForestPacketPolicy>,
    geometry_manifest: ResourceFingerprint,
    spatial: Option<ForestSpatialIndex>,
    plans: BTreeMap<HlodNode, NodeTierPlan>,
    slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    slab_working_bytes: u64,
    warm_tiers: usize,
    planned_rows: u64,
    cold_slabs: usize,
    shared_slabs: usize,
    source_placement_bytes: u64,
    written_tier_bytes: u64,
}

/// An authenticated local closure pinned to this exact authored mount cut and
/// currently published placement source. A later application must recheck the
/// callback or fence itself with the same authority.
pub(crate) struct CurrentForestTiers<'a> {
    pub(crate) space: &'a str,
    pub(crate) room: Entity,
    pub(crate) source: &'a Arc<PlacementPages>,
    pub(crate) bases: &'a GroupPlacementBases,
    pub(crate) max_rows: usize,
    pub(crate) authority: [u8; 32],
    pub(crate) request: HlodRequest,
    pub(crate) vfs: &'a Arc<Vfs>,
    pub(crate) world: &'a Arc<WorldIndex>,
    pub(crate) geometry_manifest: ResourceFingerprint,
    pub(crate) spatial: Option<ForestSpatialTiers<'a>>,
    pub(crate) plans: &'a BTreeMap<HlodNode, NodeTierPlan>,
    pub(crate) slabs: &'a BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    pub(crate) slab_working_bytes: u64,
}

impl ForestTierStartup {
    fn selected_source_is_current(&self, stream: &Stream) -> bool {
        stream
            .selected_placement_source(&self.space)
            .is_some_and(|(pages, authority)| {
                Arc::ptr_eq(pages, &self.pages) && authority == self.authority
            })
    }

    pub(crate) fn with_current_tiers<T>(
        &self,
        stream: &Stream,
        visit: impl FnOnce(CurrentForestTiers<'_>) -> T,
    ) -> Option<T> {
        let TierState::Ready(ready) = &self.state else {
            return None;
        };
        let scope = self.request_scope(stream)?;
        (ready.request == scope.request).then(|| visit(ready.view(&scope, &self.vfs)))
    }
}

impl ReadyTiers {
    fn view<'a>(
        &'a self,
        scope: &'a ForestTierRequestScope,
        vfs: &'a Arc<Vfs>,
    ) -> CurrentForestTiers<'a> {
        CurrentForestTiers {
            space: &scope.source.space().id,
            room: scope.room,
            source: &scope.source,
            bases: self.lower.placement_bases(),
            max_rows: self.lower.node_packet_read_grant().max_rows as usize,
            authority: scope.authority,
            request: scope.request,
            vfs,
            world: scope.source.source().1,
            geometry_manifest: self.geometry_manifest,
            spatial: self.spatial.as_ref().map(|index| {
                index.current(
                    ForestTierScope {
                        room: scope.room,
                        authority: scope.authority,
                        request: scope.request,
                        geometry_manifest: self.geometry_manifest,
                    },
                    &self.plans,
                )
            }),
            plans: &self.plans,
            slabs: &self.slabs,
            slab_working_bytes: self.slab_working_bytes,
        }
    }
}

impl Drop for ForestTierStartup {
    fn drop(&mut self) {
        self.current.store(false, Ordering::Release);
    }
}

pub(crate) fn install(
    app: &mut App,
    vfs: &Arc<Vfs>,
    policy: ForestTierPolicy,
    lower: Arc<ForestPacketPolicy>,
    output: PathBuf,
) -> Result<(), String> {
    let space = policy.scope().1.to_owned();
    let stream = app.world().resource::<Stream>();
    let (pages, authority) = stream
        .selected_placement_source(&space)
        .ok_or("missing sealed placement source for forest tiers")?;
    let pages = pages.clone();
    match policy.validate_source(&pages, lower.node_packet_recipe()) {
        Ok(()) => app
            .world_mut()
            .resource_mut::<Stream>()
            .configure_forest_leaf_batches(&pages, lower.placement_bases().clone()),
        Err(error) => warn!(%space, %error, "forest stock leaf grouping unavailable"),
    }
    let bands = match ForestSpatialIndex::read_bands(pages.source().0) {
        Ok(bands) => bands,
        Err(error) => {
            warn!(%space, %error, "forest spatial bands unavailable");
            None
        }
    };
    if app
        .world()
        .resource::<MeshStream>()
        .forest_geometry_manifest()
        .is_none()
    {
        match policy.open_geometry(vfs.clone(), pages.source().1.clone()) {
            Ok(Some(catalog)) => {
                if let Err(error) = app
                    .world_mut()
                    .resource_mut::<MeshStream>()
                    .install_forest_geometry(catalog)
                {
                    warn!(%space, %error, "forest tier geometry unavailable");
                }
            }
            Ok(None) => warn!(%space, "forest tier geometry manifest unavailable"),
            Err(error) => warn!(%space, %error, "forest tier geometry unavailable"),
        }
    }
    let state = if policy.startup_nodes().is_empty() {
        TierState::AwaitingRequests
    } else {
        TierState::Pending
    };
    app.insert_resource(ForestTierStartup {
        space,
        vfs: vfs.clone(),
        pages,
        authority,
        request: HlodRequest {
            source_generation: 1,
            sequence: 1,
        },
        current: Arc::new(AtomicBool::new(true)),
        job: Arc::new(TierJob {
            policy,
            lower,
            output,
            bands,
        }),
        state,
        requests: Requests::default(),
        started: Instant::now(),
        announced: false,
    })
    .add_systems(Update, poll.after(stream::stream_spaces));
    Ok(())
}

fn poll(
    stream: Res<Stream>,
    lower: Option<Res<ForestStartup>>,
    mut owner: ResMut<ForestTierStartup>,
) {
    if !owner.selected_source_is_current(&stream) {
        owner.current.store(false, Ordering::Release);
        if !matches!(owner.state, TierState::Working(_)) {
            owner.state = TierState::Unavailable;
        }
    }

    if matches!(owner.state, TierState::Pending) {
        // The ordinary startup may be writing canonical slabs to this same store.
        if lower.as_ref().is_some_and(|owner| owner.worker_pending()) {
            return;
        }
        let pages = owner.pages.clone();
        let request = owner.request;
        let job = owner.job.clone();
        let current = owner.current.clone();
        let shared = lower
            .as_ref()
            .and_then(|lower| lower.shared_slab(&pages, owner.authority, request))
            .map(|slab| (slab.packet().parent(), slab.clone()))
            .into_iter()
            .collect();
        owner.state = TierState::Working(AsyncComputeTaskPool::get().spawn(async move {
            prepare_tiers(
                &pages,
                &job,
                request,
                job.policy.startup_nodes(),
                &shared,
                || current.load(Ordering::Acquire),
            )
            .and_then(|ready| {
                if ready.is_none() && current.load(Ordering::Acquire) {
                    Err(invalid("forest tier geometry manifest is unavailable"))
                } else {
                    Ok(ready)
                }
            })
            .map_err(|error| error.to_string())
        }));
    }

    if let TierState::Working(worker) = &mut owner.state
        && let Some(result) = block_on(poll_once(worker))
    {
        owner.state = if owner.current.load(Ordering::Acquire) {
            match result {
                Ok(Some(ready)) => TierState::Ready(ready),
                Ok(None) => TierState::Unavailable,
                Err(error) => {
                    warn!(space = %owner.space, %error, "forest CPU tiers unavailable");
                    TierState::Unavailable
                }
            }
        } else {
            TierState::Unavailable
        };
    }

    if matches!(owner.state, TierState::Working(_)) {
        return;
    }
    owner.poll_requests(&stream, lower.as_deref());

    if owner.announced {
        return;
    }
    let TierState::Ready(ready) = &owner.state else {
        return;
    };
    owner.announced = owner
        .with_current_tiers(&stream, |current| {
            info!(
                space = %current.space,
                room = ?current.room,
                authority = %blake3::Hash::from_bytes(current.authority).to_hex(),
                request = ?current.request,
                world = %current.world.id,
                authored_packed = current.vfs.is_packed_snapshot(),
                placement_space = %current.source.space().id,
                geometry_manifest = ?current.geometry_manifest,
                tiers = current.plans.len(),
                spatial_bands = current.spatial.is_some(),
                slabs = current.slabs.len(),
                slab_working_bytes = current.slab_working_bytes,
                warm_tiers = ready.warm_tiers,
                cold_slabs = ready.cold_slabs,
                shared_slabs = ready.shared_slabs,
                lower_row_grant = current.max_rows,
                planned_rows = ready.planned_rows,
                source_placement_bytes = ready.source_placement_bytes,
                written_tier_bytes = ready.written_tier_bytes,
                elapsed = ?owner.started.elapsed(),
                "forest CPU tiers ready"
            );
        })
        .is_some();
}

fn prepare_tiers(
    pages: &PlacementPages,
    job: &TierJob,
    request: HlodRequest,
    roots: &[HlodNode],
    shared: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    current: impl Fn() -> bool,
) -> Result<Option<ReadyTiers>, WorldError> {
    if !current() {
        return Ok(None);
    }
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages,
        resolver: &resolver,
        recipe: job.lower.node_packet_recipe(),
    };
    let Some(mut work) =
        ForestTierWork::start(&job.policy, source, roots.iter().copied(), request)?
    else {
        return Ok(None);
    };
    let Some(slabs) = open_slabs(
        source,
        &job.lower,
        work.required_slabs(),
        &job.output,
        request,
        shared,
        &current,
    )?
    else {
        return Ok(None);
    };

    let open = || {
        HlodProductService::open_node_packets_if_current(
            &job.output,
            job.lower.target().clone(),
            job.policy.publication_grant(job.lower.publication_grant()),
            &current,
        )
    };
    let store = open()?;
    loop {
        match work.advance(&store, &slabs.by_node, &current)? {
            ForestTierProgress::More => {}
            ForestTierProgress::Ready => break,
            ForestTierProgress::Cancelled => return Ok(None),
            ForestTierProgress::WaitingForSlab(node) => {
                return Err(invalid(format!(
                    "current canonical forest slab {node:?} is missing"
                )));
            }
        }
    }
    drop(store);
    let report = work.publish(open, &current, &current)?;
    let spatial = job
        .bands
        .map(|bands| ForestSpatialIndex::new(bands, report.request, &report.plans, &slabs.by_node))
        .transpose()?;
    Ok(Some(ReadyTiers {
        request: report.request,
        lower: job.lower.clone(),
        geometry_manifest: report.geometry.fingerprint(),
        spatial,
        plans: report.plans,
        slabs: slabs.by_node,
        slab_working_bytes: slabs.working_bytes,
        warm_tiers: report.warm,
        planned_rows: report.planned_rows,
        cold_slabs: slabs.cold_count,
        shared_slabs: slabs.shared_count,
        source_placement_bytes: slabs.source_placement_bytes,
        written_tier_bytes: report
            .publication
            .as_ref()
            .map_or(0, |stats| stats.entries.written_bytes),
    }))
}

struct Slabs {
    by_node: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    working_bytes: u64,
    cold_count: usize,
    shared_count: usize,
    source_placement_bytes: u64,
}

fn open_slabs(
    source: NodePacketSource<'_>,
    lower: &ForestPacketPolicy,
    nodes: &[HlodNode],
    output: &Path,
    request: HlodRequest,
    shared: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    current: impl Fn() -> bool,
) -> Result<Option<Slabs>, WorldError> {
    let read = lower.node_packet_read_grant();
    let open = || {
        HlodProductService::open_node_packets_if_current(
            output,
            lower.target().clone(),
            lower.publication_grant(),
            &current,
        )
    };
    let select = |_: &str| Some(source.recipe.donor.tier as usize);
    let working_bytes = read
        .working_bytes
        .checked_mul(nodes.len() as u64)
        .ok_or_else(|| invalid("forest slab working-set accounting overflow"))?;
    let mut slabs = Slabs {
        by_node: BTreeMap::new(),
        working_bytes,
        cold_count: 0,
        shared_count: 0,
        source_placement_bytes: 0,
    };
    let mut store = open()?;
    for &node in nodes {
        if !current() {
            return Ok(None);
        }
        if let Some(shared) = shared.get(&node)
            && store.retained_tier_slab_is_current(source, shared, request)?
        {
            slabs.by_node.insert(node, shared.clone());
            slabs.shared_count += 1;
            continue;
        }
        let slab = match store.reopen_tier_slab(source, node, request, read, select)? {
            Some(slab) => slab,
            None => {
                // Each miss has the original source-byte/write grants of one
                // reconcile window, even when the requested tier spans many cells.
                drop(store);
                let report = forest_packets::reconcile(
                    source.pages,
                    lower,
                    &[node],
                    output,
                    request,
                    &current,
                    &current,
                )?;
                slabs.cold_count += report.nodes.len() - report.hits;
                slabs.source_placement_bytes = slabs
                    .source_placement_bytes
                    .checked_add(report.placement_payload_bytes)
                    .ok_or_else(|| invalid("forest source-read accounting overflow"))?;
                if !current() {
                    return Ok(None);
                }
                store = open()?;
                store
                    .reopen_tier_slab(source, node, request, read, select)?
                    .ok_or_else(|| {
                        invalid(format!("current canonical forest slab {node:?} is missing"))
                    })?
            }
        };
        slabs.by_node.insert(node, Arc::new(slab));
    }
    Ok(Some(slabs))
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}
