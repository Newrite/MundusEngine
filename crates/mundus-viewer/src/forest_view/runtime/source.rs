//! Canonical whole-slab stock proofs shared across forest cuts and eyes.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bevy::{
    camera::primitives::{Aabb, Frustum},
    pbr::{StaticMeshCanonicalRows, StaticMeshStockCoverage, StaticMeshStockRoster},
    prelude::*,
};
use mundus_world::{
    PlacementPageId,
    hlod::{
        HlodLevel, HlodNode, HlodRequest, donors::geometry::GroupPlacementBases,
        node_packet::tier::NodeTierSlab,
    },
};

use crate::{
    forest_tier_startup::CurrentForestTiers,
    stream::{
        Stream,
        forest_source::{
            ForestSourceCoverage, ForestSourceDraw, ForestSourceDrawAddress, ForestSourceInput,
            ForestSourcePartition, ForestSourcePartitionBuild, ForestSourceStep,
        },
    },
};

use super::{
    ForestFrontier, ForestFrontierEntry, ForestFrontierKind, PreparedMember,
    canonical::CanonicalSlabs,
};

const ALL_LEAVES: u8 = 0b1111;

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
                ForestFrontierEntry::Drawable(draw)
                    if draw.member.kind == ForestFrontierKind::Proxy =>
                {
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
    ready: BTreeMap<HlodNode, Arc<Proof>>,
    paused: BTreeMap<HlodNode, Instant>,
    building: Option<(
        HlodNode,
        Arc<NodeTierSlab>,
        ForestSourcePartitionBuild,
        Instant,
    )>,
    trace: Option<Mutex<BTreeMap<HlodNode, SourceGate>>>,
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

    fn packed(
        stream: &Stream,
        input: ForestSourceInput<'_>,
        slab: Arc<NodeTierSlab>,
        max_rows: usize,
    ) -> Option<Arc<Self>> {
        let request = input.request;
        let mut build = stream
            .begin_packed_forest_stock(input, slab.packet_arc().clone(), max_rows)
            .ok()?;
        loop {
            match build.advance(stream, request, max_rows).ok()? {
                ForestSourceStep::More => {}
                ForestSourceStep::Ready => break,
                _ => return None,
            }
        }
        let report = build.finish(stream, request).ok()?;
        let partition = Arc::new(report.partition?);
        let reservation = stream.retain_forest_host(report.census.retained_bytes as u64)?;
        Some(Arc::new(Self {
            slab,
            partition,
            _reservation: reservation,
        }))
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
        for section in &roster.sections {
            let proof = &section.proof;
            if proof.partition.is_packed_stock() && !proof.partition.packed_stock_complete() {
                continue;
            }
            self.ready
                .entry(proof.slab.packet().parent())
                .or_insert_with(|| proof.clone());
        }
    }

    /// Spend at most one existing bounded source-shard step. Skip a stalled
    /// candidate for a short retry interval so independent roots can finish.
    pub(super) fn advance(
        &mut self,
        requested: &BTreeSet<HlodNode>,
        shadow_leads: &BTreeSet<HlodNode>,
        preferred: &BTreeSet<HlodNode>,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
    ) -> SourceProgress {
        use SourceProgress::{Complete, MixedOrUnavailable, Waiting};
        let now = Instant::now();
        if let Some(trace) = &mut self.trace {
            trace
                .get_mut()
                .unwrap()
                .retain(|node, _| requested.contains(node));
        }
        self.paused
            .retain(|key, until| requested.contains(key) && *until > now);
        let matches = |node: &HlodNode, old: &NodeTierSlab| {
            requested.contains(node)
                && tiers
                    .slabs
                    .get(node)
                    .is_some_and(|current| current.receipt() == old.receipt())
        };
        self.ready.retain(|node, proof| {
            matches(node, &proof.slab) && proof.current(stream, tiers.request)
        });
        if self
            .building
            .as_ref()
            .is_some_and(|(node, slab, _, _)| !matches(node, slab))
        {
            self.building = None;
        }
        if let Some((key, _, work, since)) = &mut self.building {
            let node = *key;
            return match work.advance(stream, tiers.request, tiers.max_rows) {
                Ok(ForestSourceStep::More) => {
                    *since = now;
                    SourceProgress::Advanced(node)
                }
                Ok(ForestSourceStep::WaitingForPage(page)) => {
                    let stalled = now.duration_since(*since) > Duration::from_millis(250);
                    self.gate(node, SourceGate::PagePending(page));
                    if stalled {
                        self.pause(node, now);
                    }
                    SourceProgress::PagePending(node, page)
                }
                Ok(ForestSourceStep::Ready) => {
                    let (_, slab, work, _) = self.building.take().expect("advanced source proof");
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
                            && report.census.whole_rows == slab.receipt().rows as usize
                            && report.census.whole_draws != 0)
                            .then(|| CompletedProof {
                                slab,
                                partition,
                                retained_bytes: report.census.retained_bytes as u64,
                            })
                    });
                    finished.map_or_else(
                        || {
                            self.pause(node, now);
                            MixedOrUnavailable
                        },
                        SourceProgress::Prepared,
                    )
                }
                Ok(ForestSourceStep::NeedsRows(rows)) => {
                    self.gate(node, SourceGate::RowGrant(rows));
                    self.pause(node, now);
                    MixedOrUnavailable
                }
                Err(_) => {
                    self.gate(node, SourceGate::Invalid);
                    self.pause(node, now);
                    MixedOrUnavailable
                }
            };
        }
        let Some(&node) = shadow_leads
            .iter()
            .chain(preferred)
            .chain(requested)
            .find(|node| !self.ready.contains_key(node) && !self.paused.contains_key(node))
        else {
            return if requested.len() == self.ready.len() {
                Complete
            } else {
                Waiting
            };
        };
        let Some(slab) = tiers.slabs.get(&node) else {
            return MixedOrUnavailable;
        };
        let input = ForestSourceInput {
            source: tiers.source,
            authority: tiers.authority,
            request: tiers.request,
            bases: tiers.bases,
        };
        let Ok(build) = stream.begin_forest_source_partition(
            input,
            slab.packet_arc().clone(),
            ForestSourceCoverage::Parent,
            tiers.max_rows,
        ) else {
            self.gate(node, SourceGate::Invalid);
            self.pause(node, now);
            return MixedOrUnavailable;
        };
        self.building = Some((node, slab.clone(), build.with_canonical_rows(), now));
        SourceProgress::Advanced(node)
    }

    fn pause(&mut self, node: HlodNode, now: Instant) {
        self.building = None;
        self.paused.insert(node, now + Duration::from_secs(1));
    }

    pub(super) fn publish(&mut self, completed: CompletedProof, stream: &mut Stream) -> bool {
        if !completed
            .partition
            .is_current(stream, completed.slab.packet().request())
        {
            return false;
        }
        let node = completed.slab.packet().parent();
        let Some(reservation) = stream.retain_forest_host(completed.retained_bytes) else {
            self.gate(node, SourceGate::Reservation(completed.retained_bytes));
            self.pause(node, Instant::now());
            return false;
        };
        self.ready.insert(
            node,
            Arc::new(Proof {
                slab: completed.slab,
                partition: Arc::new(completed.partition),
                _reservation: reservation,
            }),
        );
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
            self.ready
                .get(&node)
                .filter(|proof| proof.current(stream, tiers.request))
                .cloned()
                .or_else(|| {
                    let slab = tiers.slabs.get(&node)?;
                    Proof::packed(
                        stream,
                        ForestSourceInput {
                            source: tiers.source,
                            authority: tiers.authority,
                            request: tiers.request,
                            bases: tiers.bases,
                        },
                        slab.clone(),
                        tiers.max_rows,
                    )
                })
        })?;
        if roster
            .sections
            .iter()
            .any(|section| section.proof.partition.is_packed_stock())
        {
            roster.packed = Some((tiers.bases.clone(), tiers.max_rows));
        }
        Some(roster)
    }

    pub(super) fn refresh_packed_roster(
        &self,
        old: &SourceRoster,
        basis: &CanonicalSlabs,
        stream: &Stream,
        input: ForestSourceInput<'_>,
    ) -> Option<SourceRoster> {
        let (bases, max_rows) = old.packed.as_ref()?;
        if !old.sections.iter().all(|section| {
            section
                .proof
                .partition
                .source_is_current(stream, input.request)
        }) {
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
        let mut roster = self.roster_inner(&shape, basis, stream, input.request, |node| {
            let section = old
                .sections
                .iter()
                .find(|section| section.proof.slab.packet().parent() == node)?;
            if section.proof.current(stream, input.request) {
                return Some(section.proof.clone());
            }
            Proof::packed(
                stream,
                ForestSourceInput {
                    source: input.source,
                    authority: input.authority,
                    request: input.request,
                    bases,
                },
                section.proof.slab.clone(),
                *max_rows,
            )
        })?;
        roster.packed = old.packed.clone();
        Some(roster)
    }

    fn roster_inner(
        &self,
        shape: &SourceShape,
        basis: &CanonicalSlabs,
        stream: &Stream,
        request: HlodRequest,
        mut proof: impl FnMut(HlodNode) -> Option<Arc<Proof>>,
    ) -> Option<SourceRoster> {
        let mut sections = Vec::new();
        let mut canonical = Vec::new();
        let mut stock = BTreeSet::new();
        let mut covered = BTreeMap::new();
        for (node, (coverage, ranges)) in &shape.slabs {
            let item = proof(*node)?;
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
            packed: None,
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
    packed: Option<(GroupPlacementBases, usize)>,
    sections: Box<[SourceSection]>,
    draws: Box<[CoveredDraw]>,
    pub(super) stock: Box<[Entity]>,
    pub(super) covered: Box<[Entity]>,
    pub(super) residual: Box<[Entity]>,
    pub(super) covered_rows: u64,
}

impl SourceRoster {
    pub(super) fn stock_ready_for_view(
        &self,
        stream: &Stream,
        request: HlodRequest,
        frustum: &Frustum,
    ) -> bool {
        let mut visible = BTreeSet::new();
        for section in &self.sections {
            let packet = section.proof.slab.packet();
            let selected = |ordinal: usize| match section.coverage {
                ForestSourceCoverage::Parent => true,
                ForestSourceCoverage::Children(leaves) => leaves[ordinal],
            };
            if !packet.buckets().iter().any(|bucket| {
                bucket.children.iter().enumerate().any(|(ordinal, child)| {
                    selected(ordinal)
                        && child.bounds.is_some_and(|bounds| {
                            frustum.intersects_obb_identity(&Aabb::from_min_max(
                                Vec3::from_array(bounds.min),
                                Vec3::from_array(bounds.max),
                            ))
                        })
                })
            }) {
                continue;
            }
            let partition = &section.proof.partition;
            if partition.is_packed_stock() && !partition.packed_stock_complete() {
                return false;
            }
            visible.insert(packet.parent());
        }
        self.draws
            .iter()
            .filter(|draw| visible.contains(&draw.proof.slab.packet().parent()))
            .all(|draw| {
                draw.live(stream, request)
                    .is_some_and(|draw| draw.mesh.is_some())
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

    pub(super) fn packed_bases(&self) -> Option<&GroupPlacementBases> {
        self.packed.as_ref().map(|(bases, _)| bases)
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
