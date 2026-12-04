//! Forest products on the editor's verified placement owner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::EditorSourceGrant;
use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy, ForestPacketReport};
use mundus_cook::hlod::forest_preprocess::{
    ForestPreprocess, ForestPreprocessOptions, PreparedForestWindow,
};
use mundus_cook::hlod::forest_tiers::{ForestTierPolicy, ForestTierReport};
use mundus_vfs::Vfs;
use mundus_world::hlod::forest_canopy::FOREST_CANOPY_RECIPE_KEY;
use mundus_world::hlod::service::HlodPublicationGrant;
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{EditorPlacementSource, PlacementPage, PlacementPageId, PlacementPages};

use super::{RebuildError, source::Verified};
use crate::forest_tier_startup::{CurrentForestTiers, cook::EditorWindows};

#[derive(Clone)]
struct Cut {
    pages: Arc<PlacementPages>,
    vfs: Arc<Vfs>,
    authority: [u8; 32],
    footprint: Arc<BTreeSet<[i128; 2]>>,
}

struct Worker {
    request: HlodRequest,
    cut: Cut,
    task: Task<Result<Publication, RebuildError>>,
    upper_root: Option<HlodNode>,
}

enum Publication {
    Lower(ForestPacketReport),
    Upper {
        root: HlodNode,
        prepared: Box<PreparedForestWindow>,
        report: Box<ForestTierReport>,
        canopy: bool,
    },
}

pub(super) struct Rebuild {
    policy: Arc<ForestPacketPolicy>,
    output: PathBuf,
    last_cut: Option<Cut>,
    pending: BTreeSet<HlodNode>,
    pending_upper: BTreeSet<HlodNode>,
    visual_demand: Vec<HlodNode>,
    visual_windows: EditorWindows,
    canopy_revision: u64,
    failed_upper: BTreeSet<HlodNode>,
    #[cfg(test)]
    upper_report: Option<ForestTierReport>,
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
            pending_upper: BTreeSet::new(),
            visual_demand: Vec::new(),
            visual_windows: EditorWindows::default(),
            canopy_revision: 0,
            failed_upper: BTreeSet::new(),
            #[cfg(test)]
            upper_report: None,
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

    pub(super) fn configure_forest_source(&self, space: &str, stream: &mut crate::stream::Stream) {
        stream.configure_editor_forest_leaf_batches(
            space,
            Arc::new(self.policy.placement_bases().clone()),
        );
    }

    pub(super) fn canopy_store(
        &self,
        tiers: &ForestTierPolicy,
    ) -> (&Arc<ForestPacketPolicy>, &Path, HlodPublicationGrant) {
        let grant = tiers.publication_grant(self.policy.publication_grant());
        (&self.policy, &self.output, grant)
    }

    pub(super) fn canopy_revision(&self) -> u64 {
        self.canopy_revision
    }

    pub(super) fn canopy_rebuilding(&self) -> bool {
        self.pending_upper
            .iter()
            .any(|root| !self.failed_upper.contains(root))
    }

    pub(super) fn invalidate(&mut self) {
        self.issued = false;
        self.report.take();
        self.visual_windows = EditorWindows::default();
        self.failed_upper.clear();
        #[cfg(test)]
        self.upper_report.take();
        self.status = "Forest packets are awaiting the current placement source".into();
    }

    pub(super) fn request_visual_roots(&mut self, roots: impl IntoIterator<Item = HlodNode>) {
        let mut seen = BTreeSet::new();
        let next: Vec<_> = roots
            .into_iter()
            .filter(|node| node.level() == HlodLevel::Cell1024 && seen.insert(*node))
            .collect();
        if next == self.visual_demand {
            return;
        }
        self.visual_demand = next;
        self.visual_windows.retain(&seen);
        if self.next_upper().is_some() {
            self.issued = false;
        }
    }

    pub(super) fn current_visual<'a>(
        &'a self,
        request: HlodRequest,
        pages: &'a Arc<PlacementPages>,
        sequence: &'a Arc<AtomicU64>,
        room: Entity,
    ) -> Option<(&'a [HlodNode], CurrentForestTiers<'a>)> {
        let cut = self
            .last_cut
            .as_ref()
            .filter(|cut| Arc::ptr_eq(&cut.pages, pages))?;
        self.visual_windows.tiers(
            room,
            cut.authority,
            request,
            pages,
            &cut.vfs,
            &self.policy,
            &self.output,
            sequence,
        )
    }

    fn next_upper(&self) -> Option<HlodNode> {
        self.pending_upper
            .iter()
            .chain(&self.visual_demand)
            .find(|root| !self.failed_upper.contains(root) && !self.visual_windows.contains(**root))
            .copied()
    }

    pub(super) fn diff_input(&self) -> DiffInput {
        DiffInput {
            previous: self.last_cut.clone(),
            policy: self.policy.clone(),
        }
    }

    pub(super) fn accept_source(
        &mut self,
        pages: Arc<PlacementPages>,
        authority: [u8; 32],
        changes: Changes,
        proof: &Verified,
    ) {
        for [lower, _, upper] in changes.paths {
            if proof.forest_tiers.is_some() {
                self.pending_upper.insert(upper);
            } else {
                self.pending.insert(lower);
            }
        }
        self.last_cut = Some(Cut {
            vfs: Arc::new(pages.source().0.clone()),
            pages,
            authority,
            footprint: changes.footprint,
        });
    }

    #[cfg(test)]
    pub(super) fn published_upper(&self) -> Option<&ForestTierReport> {
        self.upper_report.as_ref()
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
                    Ok(publication) => self.accept_window(publication, worker.cut.authority),
                    Err(RebuildError::Conflict) => {
                        self.issued = false;
                        self.status = "Forest store changed during publication. Reopening".into();
                        return true;
                    }
                    Err(RebuildError::Unavailable(error)) => {
                        self.status = format!("Forest packet update unavailable: {error}");
                        if let Some(root) = worker.upper_root {
                            self.failed_upper.insert(root);
                            self.issued = self.next_upper().is_none();
                        }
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
        let upper = proof
            .forest_tiers
            .as_ref()
            .zip(self.next_upper())
            .map(|(policy, root)| (policy.clone(), root, self.pending_upper.contains(&root)));
        let parents: BTreeSet<_> = if upper.is_none() {
            self.policy
                .startup_parents()
                .iter()
                .copied()
                .chain(self.pending.iter().copied())
                .collect()
        } else {
            BTreeSet::new()
        };
        if parents.is_empty() && upper.is_none() {
            self.status = "No forest packets requested".into();
            return;
        }
        let parents: Vec<_> = parents.into_iter().collect();
        let policy = self.policy.clone();
        let output = self.output.clone();
        let pages = cut.pages.clone();
        self.status = if upper.is_some() {
            "Preparing current forest tiers".into()
        } else {
            "Preparing current forest packets".into()
        };
        self.worker = Some(Worker {
            request,
            cut,
            upper_root: upper.as_ref().map(|(_, root, _)| *root),
            task: AsyncComputeTaskPool::get().spawn(async move {
                let current = || sequence.load(Ordering::Acquire) == request.sequence;
                let verify = || proof.current();
                if let Some((tiers, root, dirty)) = upper {
                    let canopy = if dirty {
                        match pages.source().0.resource_len(FOREST_CANOPY_RECIPE_KEY) {
                            Ok(_) => true,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                            Err(error) => return Err(error.to_string().into()),
                        }
                    } else {
                        false
                    };
                    let result = ForestPreprocess::validate(
                        &pages,
                        &policy,
                        &tiers,
                        &output,
                        ForestPreprocessOptions {
                            canopy,
                            visual: false,
                            host_budget_bytes: 0,
                            selected: Some(root),
                        },
                        &current,
                    )
                    .and_then(|prepare| prepare.generate_for_editor(request, &current, &verify))?;
                    let (prepared, report) = result
                        .window
                        .ok_or_else(|| "current forest tier window is unavailable".to_owned())?;
                    Ok(Publication::Upper {
                        root,
                        prepared: Box::new(prepared),
                        report: Box::new(report),
                        canopy,
                    })
                } else {
                    forest_packets::reconcile(
                        &pages, &policy, &parents, &output, request, current, verify,
                    )
                    .map(Publication::Lower)
                    .map_err(Into::into)
                }
            }),
        });
    }

    fn accept_window(&mut self, publication: Publication, authority: [u8; 32]) {
        let (root, prepared, report, canopy) = match publication {
            Publication::Lower(report) => return self.accept_publication(report, authority),
            Publication::Upper {
                root,
                prepared,
                report,
                canopy,
            } => (root, prepared, report, canopy),
        };
        self.pending_upper.remove(&root);
        if canopy {
            self.canopy_revision = self.canopy_revision.wrapping_add(1);
        }
        let dirty = report.plans.len() - report.warm;
        let remaining = self
            .pending_upper
            .iter()
            .chain(&self.visual_demand)
            .filter(|candidate| {
                **candidate != root
                    && !self.visual_windows.contains(**candidate)
                    && !self.failed_upper.contains(candidate)
            })
            .count();
        self.status = if remaining == 0 {
            format!(
                "Forest tiers current ({dirty} built, {} warm in the last window)",
                report.warm
            )
        } else {
            format!("Updating forest tiers ({remaining} windows remaining)")
        };
        self.issued = remaining == 0;
        info!(
            space = %self.policy.target().space,
            authority = %blake3::Hash::from_bytes(authority).to_hex(),
            request = ?report.request,
            ?root,
            dirty_tiers = dirty,
            warm_tiers = report.warm,
            slab_working_bytes = prepared.working_bytes,
            remaining,
            "editor forest CPU tier window ready"
        );
        if self.visual_demand.contains(&root) {
            self.visual_windows.insert(root, *prepared);
        }
        #[cfg(test)]
        {
            self.upper_report = Some(*report);
        }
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
}

pub(super) struct DiffInput {
    previous: Option<Cut>,
    policy: Arc<ForestPacketPolicy>,
}

pub(super) struct Footprint {
    cells: BTreeSet<[i128; 2]>,
    forest_cells: BTreeSet<[i128; 2]>,
}

pub(super) struct Changes {
    footprint: Arc<BTreeSet<[i128; 2]>>,
    paths: Vec<[HlodNode; 3]>,
}

impl DiffInput {
    pub(super) fn footprint(&self, snapshot: &EditorPlacementSource) -> Footprint {
        Footprint {
            cells: snapshot.move_cells(|_| true).collect(),
            forest_cells: if self.previous.is_none() {
                snapshot
                    .move_cells(|base| self.policy.includes_base(base))
                    .collect()
            } else {
                BTreeSet::new()
            },
        }
    }

    pub(super) fn changes(
        self,
        pages: &PlacementPages,
        footprint: Footprint,
        current: impl Fn() -> bool,
    ) -> Result<Changes, String> {
        let empty = BTreeSet::new();
        let prior = self.previous.as_ref().map_or(&empty, |cut| &cut.footprint);
        let next_world = pages.derived_source().1;
        let before_world = self
            .previous
            .as_ref()
            .map_or(pages.source().1, |cut| cut.pages.derived_source().1);
        let changed_bases: BTreeSet<_> = if Arc::ptr_eq(before_world, next_world) {
            BTreeSet::new()
        } else {
            let before: BTreeMap<_, _> = before_world
                .render_bases()
                .iter()
                .map(|base| (base.id.as_str(), base))
                .collect();
            next_world
                .render_bases()
                .iter()
                .filter(|base| self.policy.includes_base(&base.id))
                .filter(|base| before.get(base.id.as_str()).copied() != Some(*base))
                .map(|base| base.id.as_str())
                .collect()
        };
        let changed_surfaces: BTreeSet<_> = if changed_bases.is_empty() {
            BTreeSet::new()
        } else {
            pages
                .pages()
                .iter()
                .filter(|page| {
                    page.bases
                        .iter()
                        .any(|base| changed_bases.contains(base.as_str()))
                })
                .map(|page| page.id.cell)
                .collect()
        };
        let mut affected: BTreeSet<_> = prior.union(&footprint.cells).copied().collect();
        affected.extend(changed_surfaces.iter().copied());
        let mut paths = Vec::new();
        for cell in affected {
            if !current() {
                return Err("editor forest source request was withdrawn".into());
            }
            let after = cell_pages(pages, cell);
            let before = self
                .previous
                .as_ref()
                .map(|cut| cell_pages(&cut.pages, cell));
            let surface_changed = changed_surfaces.contains(&cell);
            if !surface_changed
                && before.is_some_and(|before| {
                    before
                        .iter()
                        .map(page_identity)
                        .eq(after.iter().map(page_identity))
                })
            {
                continue;
            }
            let forest = surface_changed
                || footprint.forest_cells.contains(&cell)
                || before.unwrap_or_default().iter().chain(after).any(|page| {
                    page.bases
                        .iter()
                        .any(|base| self.policy.includes_base(base))
                });
            if forest {
                paths.push(
                    ForestTierPolicy::affected_tiers(cell).map_err(|error| error.to_string())?,
                );
            }
        }
        Ok(Changes {
            footprint: Arc::new(footprint.cells),
            paths,
        })
    }
}

fn cell_pages(pages: &PlacementPages, cell: [i128; 2]) -> &[PlacementPage] {
    let rows = pages.pages();
    &rows[rows.partition_point(|row| row.id.cell < cell)
        ..rows.partition_point(|row| row.id.cell <= cell)]
}

fn page_identity(row: &PlacementPage) -> (PlacementPageId, u64, &str) {
    (row.id, row.byte_len(), row.payload_digest())
}
