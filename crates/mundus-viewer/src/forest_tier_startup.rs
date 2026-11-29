//! Selected-room CPU preparation of authored forest tiers on the shared packet store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::forest_packets::ForestPacketPolicy;
use mundus_cook::hlod::forest_preprocess::PreparedForest;
use mundus_cook::hlod::forest_tiers::ForestTierPolicy;
use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::selection::HlodDistanceBands;
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PlacementPages, WorldError, WorldIndex};

use crate::forest_spatial::{ForestSpatialIndex, ForestSpatialTiers, ForestTierScope};
use crate::forest_startup::ForestStartup;
use crate::geometry::MeshStream;
use crate::stream::{self, Stream};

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
    prepared: Arc<PreparedForest>,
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
    prepared: Arc<PreparedForest>,
    admission: TierAdmission,
    slab_working_bytes: u64,
    shared_slabs: usize,
}

struct TierAdmission {
    roots: Arc<[HlodNode]>,
    declined: Vec<HlodNode>,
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
    pub(crate) prepared: Option<&'a Arc<PreparedForest>>,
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

impl ForestTierStartup {
    pub(crate) fn prepared(&self) -> &Arc<PreparedForest> {
        &self.job.prepared
    }

    pub(crate) fn owns_space(&self, space: &str) -> bool {
        self.space == space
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
            prepared: Some(&self.prepared),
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
    prepared: Arc<PreparedForest>,
) -> Result<(), String> {
    let space = policy.scope().1.to_owned();
    let stream = app.world().resource::<Stream>();
    let (pages, authority) = stream
        .selected_placement_source(&space)
        .ok_or("missing sealed placement source for forest tiers")?;
    let pages = pages.clone();
    app.world_mut()
        .resource_mut::<Stream>()
        .configure_forest_leaf_batches(&pages, lower.placement_bases().clone());
    let bands = match ForestSpatialIndex::read_bands(pages.source().0) {
        Ok(bands) => bands,
        Err(error) => {
            warn!(%space, %error, "forest spatial bands unavailable");
            None
        }
    };
    let mut meshes = app.world_mut().resource_mut::<MeshStream>();
    if meshes.forest_geometry_manifest().is_none() {
        meshes
            .install_forest_geometry(prepared.geometry().clone())
            .map_err(|error| error.to_string())?;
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
            prepared,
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
            prepare_tiers(&job, request, job.policy.startup_nodes(), &shared, || {
                current.load(Ordering::Acquire)
            })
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
                tiers = current.plans.primary.len(),
                spatial_bands = current.spatial.is_some(),
                slabs = current.slabs.primary.len(),
                slab_working_bytes = current.slab_working_bytes,
                shared_slabs = ready.shared_slabs,
                lower_row_grant = current.max_rows,
                elapsed = ?owner.started.elapsed(),
                "forest CPU tiers ready"
            );
        })
        .is_some();
}

fn prepare_tiers(
    job: &TierJob,
    request: HlodRequest,
    roots: &[HlodNode],
    shared: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    current: impl Fn() -> bool,
) -> Result<Option<ReadyTiers>, WorldError> {
    let Some(prepared) = job.prepared.load_window(roots, request, shared, current)? else {
        return Ok(None);
    };
    let spatial = job
        .bands
        .map(|bands| ForestSpatialIndex::new(bands, request, &prepared.plans, &prepared.slabs))
        .transpose()?;
    let shared_slabs = prepared
        .slabs
        .iter()
        .filter(|(node, slab)| {
            shared
                .get(node)
                .is_some_and(|prior| Arc::ptr_eq(prior, slab))
        })
        .count();
    Ok(Some(ReadyTiers {
        request,
        lower: job.lower.clone(),
        geometry: prepared.geometry,
        spatial,
        plans: prepared.plans,
        slabs: prepared.slabs,
        prepared: job.prepared.clone(),
        admission: TierAdmission {
            roots: prepared.roots.into(),
            declined: prepared.declined,
        },
        slab_working_bytes: prepared.working_bytes,
        shared_slabs,
    }))
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}
