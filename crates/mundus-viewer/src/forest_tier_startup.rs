//! Selected-room CPU preparation of authored forest tiers on the shared packet store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::forest_packets::ForestPacketPolicy;
use mundus_cook::hlod::forest_tiers::ForestTierPolicy;
use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::forest_canopy::{ForestCanopyMeshData, ForestCanopyProxy};
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::selection::HlodDistanceBands;
use mundus_world::hlod::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PlacementPages, WorldError, WorldIndex};

use crate::forest_spatial::{ForestSpatialIndex, ForestSpatialTiers, ForestTierScope};
use crate::forest_startup::ForestStartup;
use crate::geometry::MeshStream;
use crate::stream::{self, Stream};

mod canopy;
pub(crate) use canopy::CanopyJobs;
pub(crate) mod cook;
pub(crate) mod regional;
mod requests;
pub(crate) mod visual;
use requests::Requests;
pub(crate) use requests::{
    ForestTierIntent, ForestTierPublication, ForestTierRequest, ForestTierRequestScope,
    ForestTierWindow,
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
    geometry: Arc<ForestGeometry>,
    spatial: Option<ForestSpatialIndex>,
    plans: BTreeMap<HlodNode, NodeTierPlan>,
    slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    canopies: BTreeMap<HlodNode, Arc<ForestCanopyProxy>>,
    admission: cook::TierAdmission,
    slab_working_bytes: u64,
    warm_tiers: usize,
    planned_rows: u64,
    cold_slabs: usize,
    shared_slabs: usize,
    source_placement_bytes: u64,
    written_tier_bytes: u64,
    mounted: bool,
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
    pub(crate) geometry: &'a Arc<ForestGeometry>,
    pub(crate) spatial: Option<ForestSpatialTiers<'a>>,
    pub(crate) plans: TierRecords<'a, NodeTierPlan>,
    pub(crate) slabs: TierRecords<'a, Arc<NodeTierSlab>>,
    pub(crate) canopies: &'a BTreeMap<HlodNode, Arc<ForestCanopyProxy>>,
    pub(crate) slab_working_bytes: u64,
    pub(crate) cache: &'a Path,
    pub(crate) editor_sequence: Option<&'a Arc<AtomicU64>>,
}

/// The rolling window owns overlapping records. A disjoint cooked closure is
/// visible immediately without copying either window's records.
pub(crate) struct TierRecords<'a, T> {
    primary: &'a BTreeMap<HlodNode, T>,
    additional: Option<&'a BTreeMap<HlodNode, T>>,
}

impl<'a, T> TierRecords<'a, T> {
    fn new(primary: &'a BTreeMap<HlodNode, T>) -> Self {
        Self {
            primary,
            additional: None,
        }
    }

    pub(crate) fn get(&self, node: &HlodNode) -> Option<&'a T> {
        self.primary
            .get(node)
            .or_else(|| self.additional?.get(node))
    }

    pub(crate) fn contains_key(&self, node: &HlodNode) -> bool {
        self.get(node).is_some()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'a HlodNode, &'a T)> {
        self.primary.iter().chain(
            self.additional
                .into_iter()
                .flat_map(|records| records.iter())
                .filter(|(node, _)| !self.primary.contains_key(node)),
        )
    }
}

pub(crate) struct ForestCanopyReader {
    output: PathBuf,
    target: HlodProductTarget,
    grant: HlodPublicationGrant,
    current: Arc<AtomicBool>,
}

impl ForestCanopyReader {
    pub(crate) fn read(
        self,
        proxy: &ForestCanopyProxy,
    ) -> Result<ForestCanopyMeshData, WorldError> {
        let store = HlodProductService::open_node_packets_if_current(
            &self.output,
            self.target,
            self.grant,
            || self.current.load(Ordering::Acquire),
        )?;
        store.read_canopy_mesh(proxy, proxy.mesh.body.len)
    }
}

impl ForestTierStartup {
    pub(crate) fn canopy_reader(&self) -> ForestCanopyReader {
        ForestCanopyReader {
            output: self.job.output.clone(),
            target: self.job.lower.target().clone(),
            grant: self
                .job
                .policy
                .publication_grant(self.job.lower.publication_grant()),
            current: self.current.clone(),
        }
    }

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
        (ready.request == scope.request)
            .then(|| visit(ready.view(&scope, &self.vfs, &self.job.output)))
    }
}

impl ReadyTiers {
    fn view<'a>(
        &'a self,
        scope: &'a ForestTierRequestScope,
        vfs: &'a Arc<Vfs>,
        cache: &'a Path,
    ) -> CurrentForestTiers<'a> {
        let geometry_manifest = self.geometry.fingerprint();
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
            geometry_manifest,
            geometry: &self.geometry,
            spatial: self.spatial.as_ref().map(|index| {
                index.current(
                    ForestTierScope {
                        room: scope.room,
                        authority: scope.authority,
                        request: scope.request,
                        geometry_manifest,
                    },
                    &self.plans,
                )
            }),
            plans: TierRecords::new(&self.plans),
            slabs: TierRecords::new(&self.slabs),
            canopies: &self.canopies,
            slab_working_bytes: self.slab_working_bytes,
            cache,
            editor_sequence: None,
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
    app.insert_resource(CanopyJobs::from_source(vfs))
        .insert_resource(ForestTierStartup {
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
    mut canopies: ResMut<CanopyJobs>,
    memory: Res<crate::memory::Memory>,
) {
    if !owner.selected_source_is_current(&stream) {
        owner.current.store(false, Ordering::Release);
        canopies.invalidate();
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
    canopies.poll(
        &owner,
        &stream,
        &memory,
        !lower.as_ref().is_some_and(|lower| lower.worker_pending()),
    );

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
                tiers = current.plans.primary.len(),
                spatial_bands = current.spatial.is_some(),
                slabs = current.slabs.primary.len(),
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
    (cook::Window {
        policy: &job.policy,
        lower: &job.lower,
        output: &job.output,
        roots,
    })
    .reconcile_runtime(pages, request, shared, &current)?
    .map(|prepared| finish_tiers(job, prepared))
    .transpose()
}

fn finish_tiers(job: &TierJob, prepared: cook::Prepared) -> Result<ReadyTiers, WorldError> {
    let cook::Prepared {
        report,
        slabs,
        canopies,
        admission,
    } = prepared;
    let spatial = job
        .bands
        .map(|bands| ForestSpatialIndex::new(bands, report.request, &report.plans, &slabs.by_node))
        .transpose()?;
    Ok(ReadyTiers {
        request: report.request,
        lower: job.lower.clone(),
        geometry: report.geometry,
        spatial,
        plans: report.plans,
        slabs: slabs.by_node,
        canopies,
        admission,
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
        mounted: slabs.mounted,
    })
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}
