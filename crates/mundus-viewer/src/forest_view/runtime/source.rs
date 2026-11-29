//! Canonical whole-slab stock proofs shared across forest cuts and eyes.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bevy::{
    camera::primitives::Frustum,
    pbr::{StaticMeshCanonicalRows, StaticMeshStockCoverage, StaticMeshStockRoster},
    prelude::*,
};
use mundus_world::{
    PlacementPageId,
    hlod::{
        HlodLevel, HlodNode, HlodRequest,
        node_packet::tier::{NodeTierPlan, NodeTierSlab, NodeTierSlabReceipt},
    },
};

use crate::{
    forest_spatial::ForestTierScope,
    forest_tier_startup::CurrentForestTiers,
    frame_budget::{FrameBudget, StreamingPhase},
    stream::{
        Stream,
        forest_source::{
            ForestSourceBindings, ForestSourceCoverage, ForestSourceDraw, ForestSourceDrawAddress,
            ForestSourceInput, ForestSourcePartition, ForestSourcePartitionBuild, ForestSourceStep,
            outside_stock_view,
        },
    },
};

use super::{ForestFrontier, ForestFrontierEntry, PreparedMember, canonical::CanonicalSlabs};

const ALL_LEAVES: u8 = 0b1111;
const SOURCE_PROOF_BUDGET: Duration = Duration::from_micros(400);
const MAX_SOURCE_STEPS: usize = 16;

pub(super) struct SourceShape {
    slabs: BTreeMap<HlodNode, (ForestSourceCoverage, Vec<Range<u32>>)>,
    covered_rows: u64,
}

impl SourceShape {
    pub(super) fn current(
        frontier: &ForestFrontier<PreparedMember>,
        tiers: &CurrentForestTiers<'_>,
    ) -> Option<Self> {
        Self::proxies(
            frontier.scope().root,
            frontier.entries().iter().filter_map(|entry| match entry {
                ForestFrontierEntry::Drawable(draw) if draw.member.kind.is_proxy() => {
                    Some(draw.member.node)
                }
                _ => None,
            }),
            tiers,
        )
    }

    pub(super) fn proxies(
        root: HlodNode,
        nodes: impl IntoIterator<Item = HlodNode>,
        tiers: &CurrentForestTiers<'_>,
    ) -> Option<Self> {
        let mut masks = BTreeMap::new();
        for node in nodes {
            mark_leaves(node, &mut masks)?;
        }
        let mut slabs = BTreeMap::new();
        let mut covered_rows = 0u64;
        for (node, mask) in masks {
            if node.parent()?.parent()? != root {
                return None;
            }
            let slab = tiers.slabs.get(&node)?;
            if slab.packet().parent() != node || !slab.packet().matches_request(tiers.request) {
                return None;
            }
            let ranges = leaf_ranges(slab, mask);
            let rows = range_rows(&ranges);
            if rows == 0 {
                continue;
            }
            covered_rows = covered_rows.checked_add(rows)?;
            let coverage = if rows == u64::from(slab.receipt().rows) {
                ForestSourceCoverage::Parent
            } else {
                ForestSourceCoverage::Children(std::array::from_fn(|i| mask & (1 << i) != 0))
            };
            slabs.insert(node, (coverage, ranges));
        }
        Some(Self {
            slabs,
            covered_rows,
        })
    }

    pub(super) fn requests(&self) -> impl Iterator<Item = HlodNode> + '_ {
        self.slabs.keys().copied()
    }
}

fn mark_leaves(node: HlodNode, masks: &mut BTreeMap<HlodNode, u8>) -> Option<()> {
    if node.level() == HlodLevel::Cell128 {
        let slab = node.parent()?;
        let ordinal = slab.children()?.iter().position(|child| *child == node)?;
        let previous = masks.entry(slab).or_default();
        let bit = 1 << ordinal;
        if *previous & bit != 0 {
            return None;
        }
        *previous |= bit;
    } else if node.level() == HlodLevel::Cell256 {
        if masks.insert(node, ALL_LEAVES).is_some() {
            return None;
        }
    } else {
        for child in node.children()? {
            mark_leaves(child, masks)?;
        }
    }
    Some(())
}

fn leaf_ranges(slab: &NodeTierSlab, mask: u8) -> Vec<Range<u32>> {
    slab.packet()
        .buckets()
        .iter()
        .flat_map(|bucket| {
            bucket
                .children
                .iter()
                .enumerate()
                .filter_map(move |(i, child)| {
                    (mask & (1 << i) != 0 && !child.rows.is_empty()).then(|| child.rows.clone())
                })
        })
        .collect()
}

fn range_rows(ranges: &[Range<u32>]) -> u64 {
    ranges.iter().map(|r| u64::from(r.end - r.start)).sum()
}

pub(super) fn member_rows(tiers: &CurrentForestTiers<'_>, node: HlodNode) -> Option<u64> {
    let mut masks = BTreeMap::new();
    mark_leaves(node, &mut masks)?;
    masks.into_iter().try_fold(0u64, |rows, (slab, mask)| {
        rows.checked_add(range_rows(&leaf_ranges(tiers.slabs.get(&slab)?, mask)))
    })
}

pub(super) fn member_mapping(
    tiers: &CurrentForestTiers<'_>,
    basis: &CanonicalSlabs,
    node: HlodNode,
) -> Option<StaticMeshCanonicalRows> {
    let mut masks = BTreeMap::new();
    mark_leaves(node, &mut masks)?;
    let mut ranges = Vec::new();
    for (slab, mask) in masks {
        let slab = tiers.slabs.get(&slab)?;
        ranges.extend(
            leaf_ranges(slab, mask)
                .into_iter()
                .map(|rows| (slab.receipt(), rows)),
        );
    }
    basis.rows(ranges)
}

fn intersection_rows(draw: &[Range<u32>], selection: &[Range<u32>]) -> u64 {
    draw.iter()
        .map(|run| {
            let first = selection.partition_point(|selected| selected.end <= run.start);
            selection[first..]
                .iter()
                .take_while(|selected| selected.start < run.end)
                .map(|selected| {
                    u64::from(selected.end.min(run.end) - selected.start.max(run.start))
                })
                .sum::<u64>()
        })
        .sum()
}

/// One bounded exact stock classification per canonical slab. Changed leaf
/// masks compare the stored intervals and never rescan placement rows.
#[derive(Default)]
pub(super) struct SourceProofs {
    pub(super) preparation_signals: Vec<(HlodNode, Option<u64>)>,
    ready: BTreeMap<HlodNode, Arc<Proof>>,
    packed: BTreeMap<HlodNode, Arc<Proof>>,
    paused: BTreeMap<(HlodNode, bool), Instant>,
    building: [Option<SourceBuild>; 2],
    revision: u64,
    prefer_packed: bool,
    startup_waiting_pages: BTreeMap<(HlodNode, bool), StartupWaitingPage>,
    trace: Option<Mutex<BTreeMap<HlodNode, SourceGate>>>,
}

struct StartupWaitingPage {
    scope: ForestTierScope,
    slab: NodeTierSlabReceipt,
    page: PlacementPageId,
}

struct SourceBuild {
    node: HlodNode,
    slab: Arc<NodeTierSlab>,
    work: ForestSourcePartitionBuild,
    last_progress: Instant,
}

#[derive(Debug, Eq, PartialEq)]
enum SourceGate {
    PagePending(PlacementPageId),
    MixedSource {
        draws: usize,
        rows: usize,
    },
    MixedCut {
        draw: Entity,
        covered: u64,
        total: u64,
    },
    RowGrant(usize),
    Reservation(u64),
    Invalid,
    Ready,
}

struct Proof {
    slab: Arc<NodeTierSlab>,
    partition: Arc<ForestSourcePartition>,
    _reservation: crate::memory::Lease,
}

impl Proof {
    fn current(&self, stream: &Stream, request: HlodRequest) -> bool {
        self.partition.is_current(stream, request)
    }
}

pub(in crate::forest_view) enum SourceProgress {
    Complete,
    Waiting,
    Advanced(HlodNode),
    PagePending(HlodNode, PlacementPageId),
    MixedOrUnavailable,
    Prepared(CompletedProof),
}

pub(in crate::forest_view) struct CompletedProof {
    slab: Arc<NodeTierSlab>,
    partition: ForestSourcePartition,
    retained_bytes: u64,
    packed: bool,
}

impl CompletedProof {
    pub(super) fn node(&self) -> HlodNode {
        self.slab.packet().parent()
    }

    pub(super) fn needed_bytes(&self) -> u64 {
        self.retained_bytes
    }
}

impl SourceProofs {
    pub(super) fn new(trace: bool) -> Self {
        Self {
            trace: trace.then(Mutex::default),
            ..Default::default()
        }
    }

    fn gate(&self, node: HlodNode, gate: SourceGate) {
        let Some(trace) = &self.trace else { return };
        let mut trace = trace.lock().unwrap();
        if trace.get(&node) != Some(&gate) {
            info!(?node, ?gate, "forest runtime stock preparation gate");
            trace.insert(node, gate);
        }
    }

    pub(super) fn share(&mut self, roster: &SourceRoster) {
        let before = (self.ready.len(), self.packed.len());
        for section in &roster.sections {
            let proof = &section.proof;
            let node = proof.slab.packet().parent();
            if proof.partition.is_packed_stock() {
                self.packed.entry(node).or_insert_with(|| proof.clone());
                if !proof.partition.packed_stock_complete() {
                    continue;
                }
            }
            self.ready.entry(node).or_insert_with(|| proof.clone());
        }
        if before != (self.ready.len(), self.packed.len()) {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn startup_outside_page(
        &self,
        plan: &NodeTierPlan,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
        packed: bool,
    ) -> Option<PlacementPageId> {
        let scope = super::tier_scope(tiers);
        plan.slabs().iter().find_map(|slab| {
            let node = HlodNode::new(HlodLevel::Cell256, slab.cell).ok()?;
            let waiting = self.startup_waiting_pages.get(&(node, packed))?;
            if waiting.scope != scope || waiting.slab != *slab {
                return None;
            }
            stream
                .forest_page_outside_main_color(
                    tiers.room,
                    tiers.source,
                    tiers.authority,
                    tiers.request,
                    waiting.page,
                )
                .then_some(waiting.page)
        })
    }

    /// Advance all consumers under the same allowance. A published shard is
    /// indivisible, so its existing row grant still bounds one overrun.
    pub(super) fn advance(
        &mut self,
        requested: &BTreeSet<HlodNode>,
        shadow_leads: &BTreeSet<HlodNode>,
        preferred: &BTreeSet<HlodNode>,
        packed: &BTreeSet<HlodNode>,
        installed: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        retained: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
        phase: StreamingPhase,
    ) -> SourceProgress {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.forest.source_proof_step").entered();
        let now = Instant::now();
        let wanted = |node: &HlodNode| {
            packed.contains(node)
                || requested.contains(node)
                || installed.contains_key(node)
                || retained.contains_key(node)
        };
        if let Some(trace) = &mut self.trace {
            trace.get_mut().unwrap().retain(|node, _| wanted(node));
        }
        self.paused
            .retain(|(node, _), until| wanted(node) && *until > now);
        let matches = |node: &HlodNode, old: &NodeTierSlab| {
            wanted(node)
                && tiers
                    .slabs
                    .get(node)
                    .or_else(|| installed.get(node))
                    .or_else(|| retained.get(node))
                    .is_some_and(|current| current.receipt() == old.receipt())
        };
        let loading = phase.is_initial_loading();
        self.startup_waiting_pages
            .retain(|(node, packed), waiting| {
                loading
                    && waiting.scope == super::tier_scope(tiers)
                    && (if *packed {
                        wanted(node)
                    } else {
                        preferred.contains(node)
                    })
                    && tiers
                        .slabs
                        .get(node)
                        .is_some_and(|slab| slab.receipt() == &waiting.slab)
            });
        let previous_proofs = (self.ready.len(), self.packed.len());
        self.ready.retain(|node, proof| {
            matches(node, &proof.slab) && proof.current(stream, tiers.request)
        });
        let mut stale_packed = BTreeSet::new();
        self.packed.retain(|node, proof| {
            if !matches(node, &proof.slab) {
                return false;
            }
            if proof.current(stream, tiers.request) {
                return true;
            }
            proof.partition.source_is_current(stream, tiers.request) && stale_packed.insert(*node)
        });
        if previous_proofs != (self.ready.len(), self.packed.len()) {
            self.revision = self.revision.wrapping_add(1);
        }
        for build in &mut self.building {
            if build
                .as_ref()
                .is_some_and(|job| !matches(&job.node, &job.slab))
            {
                *build = None;
            }
        }
        let mut budget = FrameBudget::new(phase.allowance(SOURCE_PROOF_BUDGET), Instant::now);
        let mut strict_progress = None;
        let mut packed_waiting = false;
        let prefer_packed = self.prefer_packed;
        self.prefer_packed = !prefer_packed;
        let max_steps = if loading {
            usize::MAX
        } else {
            MAX_SOURCE_STEPS
        };
        for _ in 0..max_steps {
            let Some((is_packed, progress)) = budget.run(|| {
                let strict_node = || {
                    self.building[0].as_ref().map(|job| job.node).or_else(|| {
                        shadow_leads
                            .iter()
                            .chain(preferred)
                            .chain(requested)
                            .copied()
                            .find(|&node| {
                                !self.ready.contains_key(&node)
                                    && !self.paused.contains_key(&(node, false))
                            })
                    })
                };
                let packed_node = || {
                    self.building[1].as_ref().map(|job| job.node).or_else(|| {
                        installed.keys().chain(packed).copied().find(|&node| {
                            !self.packed_is_ready(&node, &stale_packed)
                                && !self.paused.contains_key(&(node, true))
                        })
                    })
                };
                let strict = || {
                    (strict_progress.is_none()
                        || (loading
                            && !matches!(strict_progress, Some(SourceProgress::PagePending(..)))))
                    .then(strict_node)
                    .flatten()
                    .map(|node| (node, false))
                };
                let packed_job = || {
                    (!packed_waiting)
                        .then(packed_node)
                        .flatten()
                        .map(|node| (node, true))
                };
                let (node, is_packed) = if prefer_packed {
                    packed_job().or_else(strict)
                } else {
                    strict().or_else(packed_job)
                }?;
                let lane = usize::from(is_packed);
                if self.building[lane].is_none() {
                    let slab = tiers
                        .slabs
                        .get(&node)
                        .or_else(|| is_packed.then(|| installed.get(&node)).flatten());
                    if !self.begin(node, is_packed, slab, tiers, stream, now) {
                        return Some((is_packed, SourceProgress::MixedOrUnavailable));
                    }
                }
                let progress = match self.step(is_packed, tiers, stream, now) {
                    SourceProgress::Prepared(proof) if loading || is_packed => {
                        if self.publish(proof, stream) {
                            if is_packed {
                                stale_packed.remove(&node);
                            }
                        } else if loading {
                            self.pause(node, is_packed, now);
                            return Some((is_packed, SourceProgress::MixedOrUnavailable));
                        }
                        SourceProgress::Advanced(node)
                    }
                    progress => progress,
                };
                if loading {
                    let key = (node, is_packed);
                    if let SourceProgress::PagePending(_, page) = &progress
                        && let Some(slab) = tiers.slabs.get(&node)
                    {
                        self.startup_waiting_pages.insert(
                            key,
                            StartupWaitingPage {
                                scope: super::tier_scope(tiers),
                                slab: *slab.receipt(),
                                page: *page,
                            },
                        );
                    } else {
                        self.startup_waiting_pages.remove(&key);
                    }
                }
                Some((is_packed, progress))
            }) else {
                break;
            };
            if is_packed {
                packed_waiting = loading && matches!(progress, SourceProgress::PagePending(..));
            } else {
                strict_progress = Some(progress);
            }
        }
        if let Some(progress) = strict_progress {
            return progress;
        }
        if self.building.iter().all(Option::is_none)
            && self.paused.is_empty()
            && requested.iter().all(|node| self.ready.contains_key(node))
            && installed
                .keys()
                .chain(packed)
                .all(|node| self.packed_is_ready(node, &stale_packed))
        {
            SourceProgress::Complete
        } else {
            SourceProgress::Waiting
        }
    }

    fn packed_is_ready(&self, node: &HlodNode, stale_packed: &BTreeSet<HlodNode>) -> bool {
        self.ready.contains_key(node)
            || (self.packed.contains_key(node) && !stale_packed.contains(node))
    }

    fn step(
        &mut self,
        is_packed: bool,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
        now: Instant,
    ) -> SourceProgress {
        use SourceProgress::MixedOrUnavailable;
        let lane = usize::from(is_packed);
        let job = self.building[lane].as_mut().expect("selected source proof");
        let node = job.node;
        match job.work.advance(stream, tiers.request, tiers.max_rows) {
            Ok(ForestSourceStep::More) => {
                job.last_progress = now;
                self.preparation_signals.push((node, None));
                SourceProgress::Advanced(node)
            }
            Ok(ForestSourceStep::WaitingForPage(page)) => {
                let stalled = now.duration_since(job.last_progress) > Duration::from_millis(250);
                self.gate(node, SourceGate::PagePending(page));
                if stalled {
                    self.pause(node, is_packed, now);
                }
                SourceProgress::PagePending(node, page)
            }
            Ok(ForestSourceStep::Ready) => {
                let SourceBuild { slab, work, .. } =
                    self.building[lane].take().expect("advanced source proof");
                let finished = work.finish(stream, tiers.request).ok().and_then(|report| {
                    if report.census.mixed_draws != 0 {
                        self.gate(
                            node,
                            SourceGate::MixedSource {
                                draws: report.census.mixed_draws,
                                rows: report.census.mixed_rows,
                            },
                        );
                    }
                    let partition = report.partition?;
                    (report.census.mixed_draws == 0
                        && (is_packed
                            || (report.census.whole_rows == slab.receipt().rows as usize
                                && report.census.whole_draws != 0)))
                        .then(|| CompletedProof {
                            slab,
                            retained_bytes: partition.unreserved_bytes() as u64,
                            partition,
                            packed: is_packed,
                        })
                });
                finished.map_or_else(
                    || {
                        self.pause(node, is_packed, now);
                        MixedOrUnavailable
                    },
                    SourceProgress::Prepared,
                )
            }
            Ok(ForestSourceStep::NeedsRows(rows)) => {
                self.gate(node, SourceGate::RowGrant(rows));
                self.pause(node, is_packed, now);
                MixedOrUnavailable
            }
            Err(_) => {
                self.gate(node, SourceGate::Invalid);
                self.pause(node, is_packed, now);
                MixedOrUnavailable
            }
        }
    }

    fn begin(
        &mut self,
        node: HlodNode,
        is_packed: bool,
        slab: Option<&Arc<NodeTierSlab>>,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
        now: Instant,
    ) -> bool {
        let Some(slab) = slab else {
            self.pause(node, is_packed, now);
            return false;
        };
        let input = ForestSourceInput {
            source: tiers.source,
            authority: tiers.authority,
            request: tiers.request,
            bases: tiers.bases,
        };
        let packet = slab.packet_arc().clone();
        let build = if is_packed {
            stream.begin_packed_forest_stock(input, packet, tiers.max_rows)
        } else {
            stream.begin_forest_source_partition(
                input,
                packet,
                ForestSourceCoverage::Parent,
                tiers.max_rows,
            )
        };
        let Ok(mut build) = build else {
            self.gate(node, SourceGate::Invalid);
            self.pause(node, is_packed, now);
            return false;
        };
        if is_packed && let Some(previous) = self.packed.get(&node) {
            build = build.reuse_packed_routing(previous.partition.clone());
        }
        self.building[usize::from(is_packed)] = Some(SourceBuild {
            node,
            slab: slab.clone(),
            work: build.with_canonical_rows(),
            last_progress: now,
        });
        true
    }

    fn pause(&mut self, node: HlodNode, packed: bool, now: Instant) {
        self.building[usize::from(packed)] = None;
        self.paused
            .insert((node, packed), now + Duration::from_secs(1));
    }

    pub(super) fn publish(&mut self, completed: CompletedProof, stream: &Stream) -> bool {
        if !completed
            .partition
            .is_current(stream, completed.slab.packet().request())
        {
            return false;
        }
        let node = completed.slab.packet().parent();
        let Some(reservation) = stream.retain_forest_host(completed.retained_bytes) else {
            self.preparation_signals
                .push((node, Some(completed.retained_bytes)));
            self.gate(node, SourceGate::Reservation(completed.retained_bytes));
            self.pause(node, completed.packed, Instant::now());
            return false;
        };
        let proof = Arc::new(Proof {
            slab: completed.slab,
            partition: Arc::new(completed.partition),
            _reservation: reservation,
        });
        if completed.packed {
            self.packed.insert(node, proof.clone());
        }
        if !completed.packed || proof.partition.packed_stock_complete() {
            self.ready.insert(node, proof);
        }
        self.revision = self.revision.wrapping_add(1);
        self.preparation_signals.push((node, None));
        self.gate(node, SourceGate::Ready);
        true
    }

    pub(super) fn roster(
        &self,
        shape: &SourceShape,
        basis: &CanonicalSlabs,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<SourceRoster> {
        self.roster_inner(shape, basis, stream, request, |node| {
            self.ready.get(&node).cloned()
        })
    }

    pub(super) fn regional_roster(
        &self,
        shape: &SourceShape,
        basis: &CanonicalSlabs,
        stream: &Stream,
        tiers: &CurrentForestTiers<'_>,
    ) -> Option<SourceRoster> {
        let mut roster = self.roster_inner(shape, basis, stream, tiers.request, |node| {
            let slab = tiers.slabs.get(&node)?;
            self.regional_proof(node, slab, stream, tiers.request)
        })?;
        roster.packed = stream.can_prepare_packed_forest_stock(tiers.source);
        Some(roster)
    }

    pub(super) fn refresh_packed_roster(
        &self,
        old: &SourceRoster,
        basis: &CanonicalSlabs,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<SourceRoster> {
        if !old.packed
            || !old
                .sections
                .iter()
                .all(|section| section.proof.partition.source_is_current(stream, request))
        {
            return None;
        }
        let shape = SourceShape {
            slabs: old
                .sections
                .iter()
                .map(|section| {
                    (
                        section.proof.slab.packet().parent(),
                        (section.coverage, section.ranges.to_vec()),
                    )
                })
                .collect(),
            covered_rows: old.covered_rows,
        };
        let mut roster = self.roster_inner(&shape, basis, stream, request, |node| {
            let section = old
                .sections
                .iter()
                .find(|section| section.proof.slab.packet().parent() == node)?;
            if section.proof.current(stream, request) {
                return Some(section.proof.clone());
            }
            self.regional_proof(node, &section.proof.slab, stream, request)
        })?;
        roster.packed = true;
        Some(roster)
    }

    fn regional_proof(
        &self,
        node: HlodNode,
        slab: &NodeTierSlab,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<Arc<Proof>> {
        self.ready
            .get(&node)
            .into_iter()
            .chain(self.packed.get(&node))
            .find(|proof| proof.slab.receipt() == slab.receipt() && proof.current(stream, request))
            .cloned()
    }

    fn roster_inner(
        &self,
        shape: &SourceShape,
        basis: &CanonicalSlabs,
        stream: &Stream,
        request: HlodRequest,
        mut proof: impl FnMut(HlodNode) -> Option<Arc<Proof>>,
    ) -> Option<SourceRoster> {
        // A missing slab should leave the candidate pending before any of the
        // ready slabs' canonical ranges or draw witnesses are assembled.
        let proofs: Vec<_> = shape
            .slabs
            .keys()
            .map(|&node| proof(node))
            .collect::<Option<_>>()?;
        let mut sections = Vec::new();
        let mut canonical = Vec::new();
        let mut stock = BTreeSet::new();
        let mut covered = BTreeMap::new();
        for ((node, (coverage, ranges)), item) in shape.slabs.iter().zip(proofs) {
            let logical = basis.rows(
                ranges
                    .iter()
                    .cloned()
                    .map(|rows| (item.slab.receipt(), rows)),
            )?;
            let mut selected_rows = 0u64;
            for draw in item.partition.canonical_draws(stream, request)? {
                if !stock.insert(draw.entity) {
                    return None;
                }
                let included = intersection_rows(draw.rows, ranges);
                if included == 0 {
                    continue;
                }
                // Do not include any proxy row of an original draw that would
                // still have to emit a nonselected instance.
                let total = range_rows(draw.rows);
                if included != total {
                    self.gate(
                        *node,
                        SourceGate::MixedCut {
                            draw: draw.entity,
                            covered: included,
                            total,
                        },
                    );
                    return None;
                }
                let rows = basis.rows(
                    draw.rows
                        .iter()
                        .cloned()
                        .map(|range| (item.slab.receipt(), range)),
                )?;
                selected_rows = selected_rows.checked_add(u64::from(rows.row_count()))?;
                covered.insert(
                    draw.entity,
                    CoveredDraw {
                        proof: item.clone(),
                        address: draw.address,
                        entity: draw.entity,
                        material: draw.material,
                        rows,
                    },
                );
            }
            sections.push(SourceSection {
                proof: item.clone(),
                coverage: *coverage,
                ranges: ranges.clone().into_boxed_slice(),
            });
            if selected_rows > u64::from(logical.row_count())
                || ((!item.partition.is_packed_stock() || item.partition.packed_stock_complete())
                    && selected_rows != u64::from(logical.row_count()))
            {
                return None;
            }
            canonical.push(logical);
        }
        let ids = covered.keys().copied().collect();
        let residual = stock
            .iter()
            .copied()
            .filter(|draw| !covered.contains_key(draw))
            .collect();
        Some(SourceRoster {
            canonical: canonical.into_boxed_slice(),
            packed: false,
            sections: sections.into_boxed_slice(),
            draws: covered.into_values().collect(),
            stock: stock.into_iter().collect(),
            covered: ids,
            residual,
            covered_rows: shape.covered_rows,
        })
    }
}

#[derive(Clone)]
struct CoveredDraw {
    proof: Arc<Proof>,
    address: ForestSourceDrawAddress,
    entity: Entity,
    material: AssetId<StandardMaterial>,
    rows: StaticMeshCanonicalRows,
}

impl CoveredDraw {
    fn live(&self, stream: &Stream, request: HlodRequest) -> Option<ForestSourceDraw> {
        let draw = self
            .proof
            .partition
            .canonical_binding(stream, request, self.address)?;
        (draw.entity == self.entity
            && draw.material == self.material
            && draw.instances == self.rows.row_count())
        .then_some(draw)
    }

    fn witness(&self) -> StaticMeshStockCoverage {
        StaticMeshStockCoverage {
            draw: self.entity.into(),
            material: self.material,
            rows: self.rows.clone(),
        }
    }
}

struct SourceSection {
    proof: Arc<Proof>,
    coverage: ForestSourceCoverage,
    ranges: Box<[Range<u32>]>,
}

pub(super) struct SourceRoster {
    canonical: Box<[StaticMeshCanonicalRows]>,
    packed: bool,
    sections: Box<[SourceSection]>,
    draws: Box<[CoveredDraw]>,
    pub(super) stock: Box<[Entity]>,
    pub(super) covered: Box<[Entity]>,
    pub(super) residual: Box<[Entity]>,
    pub(super) covered_rows: u64,
}

pub(super) struct SourceBindings(Box<[(HlodNode, NodeTierSlabReceipt, ForestSourceBindings)]>);

impl SourceBindings {
    pub(super) fn current(&self, stream: &Stream, tiers: &CurrentForestTiers<'_>) -> bool {
        self.0.iter().all(|(node, receipt, binding)| {
            tiers
                .slabs
                .get(node)
                .is_none_or(|slab| slab.receipt() == receipt)
                && binding.current(stream, tiers.request)
        })
    }
}

pub(super) struct RegionalStockDelta {
    pub(super) release: Box<[StaticMeshStockCoverage]>,
    pub(super) absorb: Box<[StaticMeshStockCoverage]>,
}

impl SourceRoster {
    pub(super) fn binding_witness(
        &self,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<SourceBindings> {
        self.sections
            .iter()
            .map(|section| {
                let proof = &section.proof;
                Some((
                    proof.slab.packet().parent(),
                    *proof.slab.receipt(),
                    proof.partition.binding_witness(stream, request)?,
                ))
            })
            .collect::<Option<Box<[_]>>>()
            .map(SourceBindings)
    }

    pub(super) fn same_canonical_cover(&self, other: &Self) -> bool {
        self.sections.len() == other.sections.len()
            && self
                .sections
                .iter()
                .zip(&other.sections)
                .all(|(left, right)| {
                    left.proof.slab.receipt() == right.proof.slab.receipt()
                        && left.ranges == right.ranges
                })
    }

    pub(super) fn routed_packed_roots(
        &self,
    ) -> impl Iterator<Item = (PlacementPageId, Entity)> + '_ {
        self.sections
            .iter()
            .flat_map(|section| section.proof.partition.routed_packed_roots())
    }

    pub(super) fn released_cells(&self, next: &Self) -> BTreeSet<HlodNode> {
        self.sections
            .iter()
            .filter_map(|section| {
                let node = section.proof.slab.packet().parent();
                (section.coverage == ForestSourceCoverage::Parent
                    && !next.sections.iter().any(|candidate| {
                        candidate.proof.slab.packet().parent() == node
                            && candidate.coverage == ForestSourceCoverage::Parent
                    }))
                .then_some(node)
            })
            .collect()
    }

    pub(super) fn regional_delta(&self, outgoing: &Self) -> Option<RegionalStockDelta> {
        if !self.packed
            || !outgoing.packed
            || !self
                .canonical
                .first()?
                .basis()
                .same_basis(outgoing.canonical.first()?.basis())
        {
            return None;
        }
        let release = outgoing.residual_witness(self)?;
        let absorb = self.residual_witness(outgoing)?;
        (!release.is_empty() || !absorb.is_empty())
            .then_some(RegionalStockDelta { release, absorb })
    }

    /// Supply whole draws whose authored intervals leave this regional cover.
    /// The renderer checks their exact union and current physical bindings.
    fn residual_witness(&self, other: &Self) -> Option<Box<[StaticMeshStockCoverage]>> {
        let mut retained = BTreeMap::<u32, Vec<Range<u32>>>::new();
        for run in other
            .canonical
            .iter()
            .flat_map(StaticMeshCanonicalRows::runs)
        {
            retained.entry(run.slab).or_default().push(run.rows.clone());
        }
        for ranges in retained.values_mut() {
            ranges.sort_unstable_by_key(|range| range.start);
        }
        let retained_rows = |rows: &StaticMeshCanonicalRows| {
            rows.runs()
                .iter()
                .map(|run| {
                    retained.get(&run.slab).map_or(0, |ranges| {
                        intersection_rows(std::slice::from_ref(&run.rows), ranges)
                    })
                })
                .sum::<u64>()
        };
        let remaining = self
            .canonical
            .iter()
            .map(|rows| u64::from(rows.row_count()) - retained_rows(rows))
            .sum::<u64>();
        if remaining == 0 {
            return Some(Box::new([]));
        }
        let mut draws = Vec::new();
        let mut witnessed = 0;
        for draw in &self.draws {
            if other.covered.binary_search(&draw.entity).is_ok() {
                continue;
            }
            let kept = retained_rows(&draw.rows);
            if kept == 0 {
                witnessed += u64::from(draw.rows.row_count());
                draws.push(draw.witness());
            }
        }
        (witnessed == remaining).then(|| draws.into_boxed_slice())
    }

    pub(super) fn packed_donor_coverage(
        &self,
    ) -> impl Iterator<
        Item = (
            HlodNode,
            bool,
            crate::stream::forest_source::PackedForestCoverage,
        ),
    > + '_ {
        self.sections.iter().filter_map(|section| {
            (section.coverage == ForestSourceCoverage::Parent).then_some(())?;
            let partition = &section.proof.partition;
            Some((
                partition.parent,
                partition.covers_complete_packed_cell(),
                partition.packed_coverage()?,
            ))
        })
    }

    pub(super) fn retains_routed_stock(
        &self,
        stream: &Stream,
        request: HlodRequest,
        incumbent: std::num::NonZeroU64,
    ) -> bool {
        self.packed
            && self.sections.iter().all(|section| {
                section
                    .proof
                    .partition
                    .retains_routed_stock(stream, request, incumbent)
            })
    }

    pub(super) fn stock_ready_for_view(
        &self,
        stream: &Stream,
        request: HlodRequest,
        frustum: &Frustum,
    ) -> bool {
        let mut visible = BTreeSet::new();
        for section in &self.sections {
            let packet = section.proof.slab.packet();
            // Whole-page and whole-draw bounds may also contain ordinary
            // placements unrelated to this cut. Exclude a section only when
            // its authenticated covered rows provably miss the eye.
            let outside = packet.buckets().iter().all(|bucket| {
                bucket.children.iter().enumerate().all(|(ordinal, child)| {
                    let selected = match section.coverage {
                        ForestSourceCoverage::Parent => true,
                        ForestSourceCoverage::Children(leaves) => leaves[ordinal],
                    };
                    !selected
                        || child.rows.is_empty()
                        || child.bounds.is_some_and(|bounds| {
                            outside_stock_view([bounds.min.into(), bounds.max.into()], frustum)
                        })
                })
            });
            if outside {
                continue;
            }
            if !section
                .proof
                .partition
                .unpublished_stock_outside_view(stream, request, frustum)
            {
                return false;
            }
            visible.insert(packet.parent());
        }
        self.draws
            .iter()
            .filter(|draw| visible.contains(&draw.proof.slab.packet().parent()))
            .all(|draw| {
                draw.live(stream, request)
                    .is_some_and(|draw| draw.stock_ready_for_view(frustum))
            })
    }

    pub(super) fn stock_rows(&self) -> u64 {
        self.draws
            .iter()
            .map(|draw| u64::from(draw.rows.row_count()))
            .sum()
    }

    pub(super) fn full_stock(&self) -> bool {
        self.sections.iter().all(|section| {
            let partition = &section.proof.partition;
            !partition.is_packed_stock() || partition.packed_stock_complete()
        })
    }

    pub(super) fn retain_packed(&self, demanded: &mut BTreeMap<HlodNode, Arc<NodeTierSlab>>) {
        if self.packed {
            self.retain_slabs(demanded);
        }
    }

    pub(super) fn retain_slabs(&self, retained: &mut BTreeMap<HlodNode, Arc<NodeTierSlab>>) {
        retained.extend(self.sections.iter().map(|section| {
            (
                section.proof.slab.packet().parent(),
                section.proof.slab.clone(),
            )
        }));
    }

    pub(super) fn canonical_rows(&self) -> &[StaticMeshCanonicalRows] {
        &self.canonical
    }

    pub(super) fn source_materials(&self) -> impl Iterator<Item = AssetId<StandardMaterial>> + '_ {
        self.draws.iter().map(|draw| draw.material)
    }

    /// A rolling window can omit an incumbent's slab. When it supplies that
    /// cell again, an incompatible receipt revokes the old roster.
    pub(super) fn matches_window(&self, tiers: &CurrentForestTiers<'_>) -> bool {
        self.sections.iter().all(|section| {
            let slab = &section.proof.slab;
            tiers
                .slabs
                .get(&slab.packet().parent())
                .is_none_or(|current| current.receipt() == slab.receipt())
        })
    }

    pub(super) fn source_sections(
        &self,
    ) -> impl Iterator<
        Item = (
            &Arc<mundus_world::hlod::node_packet::NodePacket>,
            &Arc<ForestSourcePartition>,
            ForestSourceCoverage,
        ),
    > {
        self.sections.iter().map(|section| {
            let proof = &section.proof;
            (proof.slab.packet_arc(), &proof.partition, section.coverage)
        })
    }
    pub(super) fn current(&self, stream: &Stream, request: HlodRequest) -> bool {
        self.sections
            .iter()
            .all(|section| section.proof.current(stream, request))
    }

    /// Resolve the exact covered binds during initial overlap or stock return.
    pub(super) fn source_inputs(
        &self,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<Vec<ForestSourceDraw>> {
        if !self.full_stock() {
            return None;
        }
        self.source_inputs_where(stream, request, |_| true)
    }

    pub(super) fn canonical_stock(&self) -> Option<StaticMeshStockRoster> {
        if !self.full_stock() {
            return None;
        }
        self.canonical_stock_where(|_| true)
    }

    pub(super) fn canonical_stock_where(
        &self,
        material: impl Fn(AssetId<StandardMaterial>) -> bool,
    ) -> Option<StaticMeshStockRoster> {
        StaticMeshStockRoster::new(
            self.draws
                .iter()
                .filter(|draw| material(draw.material))
                .map(CoveredDraw::witness)
                .collect(),
        )
    }

    pub(super) fn canopy_stock(
        &self,
        logical: &[StaticMeshCanonicalRows],
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<(StaticMeshStockRoster, Vec<(ForestSourceDraw, usize)>)> {
        let basis = logical.first()?.basis();
        let mut selected = BTreeMap::<_, Vec<(Range<u32>, usize)>>::new();
        for (index, rows) in logical.iter().enumerate() {
            if !basis.same_basis(rows.basis()) {
                return None;
            }
            for run in rows.runs() {
                selected
                    .entry(run.slab)
                    .or_default()
                    .push((run.rows.clone(), index));
            }
        }
        for runs in selected.values_mut() {
            runs.sort_unstable_by_key(|(run, _)| run.start);
            if runs.windows(2).any(|pair| pair[0].0.end > pair[1].0.start) {
                return None;
            }
        }
        let mut current = bevy::ecs::entity::EntityHashMap::default();
        for section in &self.sections {
            for binding in section.proof.partition.replaced_draws(stream, request)? {
                if current.insert(binding.entity, binding).is_some() {
                    return None;
                }
            }
        }
        let mut stock = Vec::new();
        let mut bindings = Vec::new();
        for draw in &self.draws {
            if !basis.same_basis(draw.rows.basis()) {
                return None;
            }
            let mut ordinal = None;
            for run in draw.rows.runs() {
                let Some(ranges) = selected.get(&run.slab) else {
                    continue;
                };
                let start = ranges.partition_point(|(range, _)| range.end <= run.rows.start);
                for (range, index) in &ranges[start..] {
                    if range.start >= run.rows.end {
                        break;
                    }
                    ordinal.get_or_insert(*index);
                }
            }
            if let Some(ordinal) = ordinal {
                let active = current.remove(&draw.entity)?;
                if active.instances != draw.rows.row_count() {
                    return None;
                }
                let mut witness = draw.witness();
                witness.material = active.material;
                stock.push(witness);
                bindings.push((active, ordinal));
            }
        }
        Some((
            StaticMeshStockRoster::new(stock.into_boxed_slice())?,
            bindings,
        ))
    }

    pub(super) fn visit_binding_revisions(
        &self,
        stream: &Stream,
        request: HlodRequest,
        mut visit: impl FnMut(Entity, u64) -> bool,
    ) -> bool {
        self.sections.iter().all(|section| {
            section
                .proof
                .partition
                .visit_binding_revisions(stream, request, &mut visit)
        })
    }

    pub(super) fn source_inputs_where(
        &self,
        stream: &Stream,
        request: HlodRequest,
        material: impl Fn(AssetId<StandardMaterial>) -> bool,
    ) -> Option<Vec<ForestSourceDraw>> {
        self.draws
            .iter()
            .filter(|draw| material(draw.material))
            .map(|draw| draw.live(stream, request))
            .collect()
    }

    pub(super) fn delta(&self, outgoing: &Self) -> Option<SourceDelta> {
        if !outgoing
            .stock
            .iter()
            .all(|draw| self.stock.binary_search(draw).is_ok())
            || outgoing.covered.len() >= self.covered.len()
            || !outgoing
                .covered
                .iter()
                .all(|draw| self.covered.binary_search(draw).is_ok())
        {
            return None;
        }
        let draws = self
            .draws
            .iter()
            .filter(|draw| outgoing.covered.binary_search(&draw.entity).is_err())
            .cloned()
            .collect();
        Some(SourceDelta { draws })
    }
}

pub(super) struct SourceDelta {
    draws: Box<[CoveredDraw]>,
}

impl SourceDelta {
    pub(super) fn witness(&self) -> Box<[StaticMeshStockCoverage]> {
        self.draws.iter().map(CoveredDraw::witness).collect()
    }

    pub(super) fn inputs(
        &self,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<Vec<ForestSourceDraw>> {
        self.draws
            .iter()
            .map(|draw| draw.live(stream, request))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::intersection_rows;

    #[test]
    fn selected_leaf_intervals_detect_exact_whole_and_mixed_draws() {
        let selected = [1..3, 5..9, 11..12];
        assert_eq!(intersection_rows(&[0..1, 9..11], &selected), 0);
        assert_eq!(intersection_rows(&[1..3, 5..7, 11..12], &selected), 5);
        assert_eq!(intersection_rows(&[0..2, 7..11], &selected), 3);
    }
}
