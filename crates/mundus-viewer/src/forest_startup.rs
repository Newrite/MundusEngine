//! Background CPU product startup against the game's sealed placement cut.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::forest_packets::{
    self, ForestMainView, ForestPacketPolicy, ForestPacketReport,
};
use mundus_vfs::Vfs;
use mundus_world::PlacementPages;
use mundus_world::hlod::HlodRequest;
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::NodePacket;
use mundus_world::hlod::node_packet::tier::NodeTierSlab;
use mundus_world::hlod::selection::HlodDistanceBands;

use crate::{
    SceneIndex,
    geometry::MeshStream,
    stream::{self, Stream},
};

#[derive(Resource)]
pub(crate) struct ForestStartup {
    space: String,
    profile: String,
    pages: Arc<PlacementPages>,
    authority: [u8; 32],
    request: HlodRequest,
    current: Arc<AtomicBool>,
    worker: Option<Task<Result<ForestPacketReport, String>>>,
    report: Option<ForestPacketReport>,
    accepted: bool,
    started: Instant,
    main: Option<MainPolicy>,
}

struct MainPolicy {
    view: ForestMainView,
    bases: GroupPlacementBases,
}

/// The exact product and inputs for one current mounted room. Bounds and
/// ownership ranges are carried by the packet's parent and child spans.
pub(crate) struct CurrentForestPacket<'a> {
    pub(crate) space: &'a str,
    pub(crate) source: &'a Arc<PlacementPages>,
    pub(crate) authority: [u8; 32],
    pub(crate) request: HlodRequest,
    pub(crate) packet: &'a Arc<NodePacket>,
    pub(crate) bases: &'a GroupPlacementBases,
    pub(crate) distance_bands: &'a HlodDistanceBands,
    pub(crate) distinct_parent: bool,
    pub(crate) max_rows: usize,
    pub(crate) charged_bytes: u64,
}

impl ForestStartup {
    pub(crate) fn worker_pending(&self) -> bool {
        self.worker.is_some()
    }

    /// CPU-tier preparation can share this verified slab before room mounting
    /// when both workers have the same selected source and request.
    pub(crate) fn shared_slab(
        &self,
        pages: &Arc<PlacementPages>,
        authority: [u8; 32],
        request: HlodRequest,
    ) -> Option<&Arc<NodeTierSlab>> {
        let report = self.report.as_ref()?;
        if !self.current.load(Ordering::Acquire)
            || !Arc::ptr_eq(pages, &self.pages)
            || authority != self.authority
            || request != self.request
            || report.request != request
        {
            return None;
        }
        Some(&report.retained.as_ref()?.slab)
    }

    fn selected_source_is_current(&self, stream: &Stream) -> bool {
        stream
            .selected_placement_source(&self.space)
            .is_some_and(|(pages, authority)| {
                Arc::ptr_eq(pages, &self.pages) && authority == self.authority
            })
    }

    /// Recheck the live cut for every consumer callback. Consumers which defer
    /// application must still fence that later application against current source.
    pub(crate) fn with_current_main_packet<T>(
        &self,
        stream: &Stream,
        visit: impl FnOnce(CurrentForestPacket<'_>) -> T,
    ) -> Option<T> {
        let main = self.main.as_ref()?;
        let report = self.report.as_ref()?;
        let retained = report.retained.as_ref()?;
        if !self.accepted
            || !self.current.load(Ordering::Acquire)
            || !self.selected_source_is_current(stream)
            || stream.mounted_placement_authority(&self.space) != Some(self.authority)
            || report.request != self.request
            || !retained.slab.packet().matches_request(self.request)
            || retained.slab.packet().parent() != main.view.parent
        {
            return None;
        }
        Some(visit(CurrentForestPacket {
            space: &self.space,
            source: &self.pages,
            authority: self.authority,
            request: self.request,
            packet: retained.slab.packet_arc(),
            bases: &main.bases,
            distance_bands: &main.view.distance_bands,
            distinct_parent: main.view.parent_geometry.is_some(),
            max_rows: main.view.max_rows.get() as usize,
            charged_bytes: retained.charged_bytes,
        }))
    }
}

impl Drop for ForestStartup {
    fn drop(&mut self) {
        self.current.store(false, Ordering::Release);
    }
}

pub(crate) fn install(
    app: &mut App,
    vfs: &Arc<Vfs>,
    policy: Arc<ForestPacketPolicy>,
    output: PathBuf,
) -> Result<(), String> {
    let space = policy.target().space.clone();
    let profile = policy.target().profile.clone();
    let stream = app.world().resource::<Stream>();
    let (pages, authority) = stream
        .selected_placement_source(&space)
        .ok_or("missing sealed placement source for forest packets")?;
    let pages = pages.clone();
    let input = pages.clone();
    let main = policy
        .read_main_view(pages.source().0)
        .map_err(|error| error.to_string())?
        .map(|view| MainPolicy {
            view,
            bases: policy.placement_bases().clone(),
        });
    let retain = main.as_ref().map(|main| main.view.parent);
    let render_main = main.is_some();
    let steady_deferred = main.as_ref().is_some_and(|m| m.view.steady_deferred);
    if let Some(geometry) = main
        .as_ref()
        .and_then(|main| main.view.parent_geometry.as_ref())
    {
        let world = app.world().resource::<SceneIndex>().0.clone();
        match ForestGeometry::open(
            vfs.clone(),
            world,
            &geometry.profile,
            &geometry.recipe,
            geometry.metadata_bytes.get(),
        ) {
            Ok(Some(catalog)) => {
                if let Err(error) = app
                    .world_mut()
                    .resource_mut::<MeshStream>()
                    .install_forest_geometry(catalog)
                {
                    warn!(profile = %geometry.profile, %error, "forest parent geometry unavailable");
                }
            }
            Ok(None) => {
                warn!(profile = %geometry.profile, "forest parent geometry manifest unavailable")
            }
            Err(error) => {
                warn!(profile = %geometry.profile, %error, "forest parent geometry unavailable")
            }
        }
    }
    if let Some(parent) = policy.deferred_singletons_parent() {
        app.world_mut()
            .resource_mut::<Stream>()
            .configure_forest_deferred_singletons(
                &pages,
                parent,
                policy.placement_bases().clone(),
            )?;
    }
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let current = Arc::new(AtomicBool::new(true));
    let worker_current = current.clone();
    let started = Instant::now();
    let worker = AsyncComputeTaskPool::get().spawn(async move {
        forest_packets::reconcile_with_retention(
            &input,
            &policy,
            policy.startup_parents(),
            &output,
            request,
            retain,
            || worker_current.load(Ordering::Acquire),
            || true,
        )
        .map_err(|error| error.to_string())
    });
    app.insert_resource(ForestStartup {
        space,
        profile,
        pages,
        authority,
        request,
        current,
        worker: Some(worker),
        report: None,
        accepted: false,
        started,
        main,
    })
    .add_systems(Update, poll.after(stream::stream_spaces));
    if render_main {
        crate::forest_view::install(app, steady_deferred);
    }
    Ok(())
}

fn poll(stream: Res<Stream>, mut owner: ResMut<ForestStartup>) {
    if (owner.accepted && owner.main.is_none())
        || (owner.worker.is_none() && owner.report.is_none())
    {
        return;
    }
    if !owner.selected_source_is_current(&stream) {
        owner.current.store(false, Ordering::Release);
        owner.worker = None;
        owner.report = None;
        owner.accepted = false;
        return;
    }
    if owner.accepted {
        return;
    }
    if let Some(worker) = &mut owner.worker
        && let Some(result) = block_on(poll_once(worker))
    {
        owner.worker = None;
        match result {
            Ok(report) if report.request == owner.request => owner.report = Some(report),
            Ok(_) => {}
            Err(error) => {
                warn!(space = %owner.space, profile = %owner.profile, %error, "forest CPU node packets unavailable")
            }
        }
    }
    if stream.mounted_placement_authority(&owner.space) != Some(owner.authority) {
        return;
    }
    let Some(report) = &owner.report else { return };
    let node_rows: Vec<_> = report
        .nodes
        .iter()
        .map(|node| (node.parent.xz(), node.rows))
        .collect();
    let written_entries = report
        .publication
        .as_ref()
        .map_or(0, |stats| stats.entries.written_entries);
    let written_bytes = report
        .publication
        .as_ref()
        .map_or(0, |stats| stats.entries.written_bytes);
    let catalog_bytes = report
        .publication
        .as_ref()
        .map_or(0, |stats| stats.catalog_bytes);
    info!(
        space = %owner.space,
        profile = %owner.profile,
        authority = %blake3::Hash::from_bytes(owner.authority).to_hex(),
        request = ?report.request,
        warm_nodes = report.hits,
        dirty_nodes = report.nodes.len() - report.hits,
        source_placement_bytes = report.placement_payload_bytes,
        written_entries,
        written_bytes,
        catalog_bytes,
        elapsed = ?owner.started.elapsed(),
        ?node_rows,
        "forest CPU node packets ready"
    );
    owner.accepted = true;
    owner.with_current_main_packet(&stream, |packet| {
        info!(
            space = %packet.space,
            request = ?packet.request,
            authority = %blake3::Hash::from_bytes(packet.authority).to_hex(),
            parent = ?packet.packet.parent().xz(),
            packet_rows = packet.packet.members().len(),
            retained_working_bytes = packet.charged_bytes,
            "main-view forest CPU packet available"
        );
    });
}
