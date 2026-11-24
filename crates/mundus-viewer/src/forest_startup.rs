//! Background CPU product startup against the game's sealed placement cut.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy, ForestPacketReport};
use mundus_world::PlacementPages;
use mundus_world::hlod::HlodRequest;

use crate::stream::{self, Stream};

#[derive(Resource)]
struct ForestStartup {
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
}

impl Drop for ForestStartup {
    fn drop(&mut self) {
        self.current.store(false, Ordering::Release);
    }
}

pub(crate) fn install(
    app: &mut App,
    policy: ForestPacketPolicy,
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
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let current = Arc::new(AtomicBool::new(true));
    let worker_current = current.clone();
    let started = Instant::now();
    let worker = AsyncComputeTaskPool::get().spawn(async move {
        forest_packets::reconcile(
            &input,
            &policy,
            policy.startup_parents(),
            &output,
            request,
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
    })
    .add_systems(Update, poll.after(stream::stream_spaces));
    Ok(())
}

fn poll(stream: Res<Stream>, mut owner: ResMut<ForestStartup>) {
    if owner.accepted || (owner.worker.is_none() && owner.report.is_none()) {
        return;
    }
    let is_current =
        stream
            .selected_placement_source(&owner.space)
            .is_some_and(|(pages, authority)| {
                Arc::ptr_eq(pages, &owner.pages) && authority == owner.authority
            });
    if !is_current {
        owner.current.store(false, Ordering::Release);
        owner.worker = None;
        owner.report = None;
        owner.accepted = false;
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
}
