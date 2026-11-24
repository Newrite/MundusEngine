//! Forest products on the editor's verified placement owner.

use std::cmp::Ordering as Order;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::EditorSourceGrant;
use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy, ForestPacketReport};
use mundus_world::PlacementPages;
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};

use super::source::Verified;

#[derive(Clone)]
struct Cut {
    pages: Arc<PlacementPages>,
    authority: [u8; 32],
}

struct Worker {
    request: HlodRequest,
    cut: Cut,
    task: Task<Result<ForestPacketReport, String>>,
}

pub(super) struct Rebuild {
    policy: Arc<ForestPacketPolicy>,
    output: PathBuf,
    last_cut: Option<Cut>,
    pending: BTreeSet<HlodNode>,
    issued: bool,
    worker: Option<Worker>,
    report: Option<ForestPacketReport>,
    status: String,
}

impl Rebuild {
    pub(super) fn new(policy: ForestPacketPolicy, output: PathBuf) -> Self {
        Self {
            policy: Arc::new(policy),
            output,
            last_cut: None,
            pending: BTreeSet::new(),
            issued: false,
            worker: None,
            report: None,
            status: "Forest packets are awaiting the current placement source".into(),
        }
    }

    pub(super) fn status(&self) -> &str {
        &self.status
    }

    pub(super) fn source_grant(&self) -> Option<EditorSourceGrant> {
        self.policy.editor_source_grant()
    }

    pub(super) fn invalidate(&mut self) {
        self.issued = false;
        self.report.take();
        self.status = "Forest packets are awaiting the current placement source".into();
    }

    pub(super) fn accept_source(&mut self, pages: Arc<PlacementPages>, authority: [u8; 32]) {
        if let Some(previous) = &self.last_cut {
            for cell in changed_cells(&previous.pages, &pages) {
                if (self.has_forest_base(&previous.pages, cell)
                    || self.has_forest_base(&pages, cell))
                    && let Ok(parent) = HlodNode::new(HlodLevel::Cell256, cell)
                {
                    self.pending.insert(parent);
                }
            }
        }
        self.last_cut = Some(Cut { pages, authority });
    }

    #[cfg(test)]
    pub(super) fn published(&self) -> Option<&ForestPacketReport> {
        self.report.as_ref()
    }

    /// Returns false if the accepted source's file proof has expired.
    pub(super) fn poll(
        &mut self,
        request: Option<HlodRequest>,
        pages: Option<&Arc<PlacementPages>>,
        verified: Option<&Arc<Verified>>,
        sequence: &Arc<AtomicU64>,
    ) -> bool {
        let completed = self
            .worker
            .as_mut()
            .and_then(|worker| block_on(poll_once(&mut worker.task)));
        if let Some(result) = completed
            && let Some(worker) = self.worker.take()
        {
            let current = self.last_cut.as_ref().is_some_and(|cut| {
                cut.authority == worker.cut.authority
                    && Arc::ptr_eq(&cut.pages, &worker.cut.pages)
                    && pages.is_some_and(|pages| Arc::ptr_eq(pages, &cut.pages))
            });
            if request == Some(worker.request) && current {
                if !verified.is_some_and(|proof| proof.current()) {
                    return false;
                }
                match result {
                    Ok(report) if report.request == worker.request => {
                        self.accept_publication(report, worker.cut.authority);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.status = format!("Forest packet update unavailable: {error}");
                    }
                }
            }
        }
        if !self.issued
            && self.worker.is_none()
            && let (Some(request), Some(pages), Some(proof), Some(cut)) =
                (request, pages, verified, self.last_cut.as_ref())
            && Arc::ptr_eq(pages, &cut.pages)
        {
            self.start(request, cut.clone(), proof.clone(), sequence.clone());
        }
        true
    }

    fn start(
        &mut self,
        request: HlodRequest,
        cut: Cut,
        proof: Arc<Verified>,
        sequence: Arc<AtomicU64>,
    ) {
        self.issued = true;
        let parents: BTreeSet<_> = self
            .policy
            .startup_parents()
            .iter()
            .copied()
            .chain(self.pending.iter().copied())
            .collect();
        if parents.is_empty() {
            self.status = "No forest packets requested".into();
            return;
        }
        let parents: Vec<_> = parents.into_iter().collect();
        let policy = self.policy.clone();
        let output = self.output.clone();
        let pages = cut.pages.clone();
        self.status = "Preparing current forest packets".into();
        self.worker = Some(Worker {
            request,
            cut,
            task: AsyncComputeTaskPool::get().spawn(async move {
                forest_packets::reconcile(
                    &pages,
                    &policy,
                    &parents,
                    &output,
                    request,
                    || sequence.load(Ordering::Acquire) == request.sequence,
                    || proof.current(),
                )
                .map_err(|error| error.to_string())
            }),
        });
    }

    fn accept_publication(&mut self, report: ForestPacketReport, authority: [u8; 32]) {
        for node in &report.nodes {
            self.pending.remove(&node.parent);
        }
        let dirty = report.nodes.len() - report.hits;
        let catalog_bytes = report
            .publication
            .as_ref()
            .map_or(0, |stats| stats.catalog_bytes);
        let node_rows: Vec<_> = report
            .nodes
            .iter()
            .map(|node| (node.parent.xz(), node.rows))
            .collect();
        self.status = format!(
            "Forest packets current ({} built, {} warm)",
            dirty, report.hits
        );
        info!(
            space = %self.policy.target().space,
            profile = %self.policy.target().profile,
            authority = %blake3::Hash::from_bytes(authority).to_hex(),
            request = ?report.request,
            warm_nodes = report.hits,
            dirty_nodes = dirty,
            source_placement_bytes = report.placement_payload_bytes,
            catalog_bytes,
            ?node_rows,
            "editor forest CPU node packets ready"
        );
        self.report = Some(report);
    }

    fn has_forest_base(&self, pages: &PlacementPages, cell: [i128; 2]) -> bool {
        let rows = pages.pages();
        let first = rows.partition_point(|page| page.id.cell < cell);
        rows[first..]
            .iter()
            .take_while(|page| page.id.cell == cell)
            .any(|page| {
                page.bases
                    .iter()
                    .any(|base| self.policy.includes_base(base))
            })
    }
}

fn changed_cells(before: &PlacementPages, after: &PlacementPages) -> BTreeSet<[i128; 2]> {
    let mut changed = BTreeSet::new();
    if before.index_fingerprint() == after.index_fingerprint() {
        return changed;
    }
    let mut old = before.pages().iter().peekable();
    let mut new = after.pages().iter().peekable();
    loop {
        match (old.peek(), new.peek()) {
            (Some(a), Some(b)) => match a.id.cmp(&b.id) {
                Order::Less => {
                    changed.insert(a.id.cell);
                    old.next();
                }
                Order::Greater => {
                    changed.insert(b.id.cell);
                    new.next();
                }
                Order::Equal => {
                    if a.byte_len() != b.byte_len() || a.payload_digest() != b.payload_digest() {
                        changed.insert(a.id.cell);
                    }
                    old.next();
                    new.next();
                }
            },
            (Some(_), None) => {
                changed.extend(old.map(|page| page.id.cell));
                break;
            }
            (None, Some(_)) => {
                changed.extend(new.map(|page| page.id.cell));
                break;
            }
            (None, None) => break,
        }
    }
    changed
}
