//! Exact stock roster and selected source complement for a stable forest root.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bevy::{
    pbr::{StaticMeshStockCoverage, StaticMeshStockRoster},
    prelude::Entity,
};
use mundus_world::hlod::node_packet::{NodeChildMembership, tier::NodeTierSlab};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};

use crate::forest_tier_startup::CurrentForestTiers;
use crate::stream::{
    Stream,
    forest_source::{
        ForestSourceCoverage, ForestSourceDraw, ForestSourceInput, ForestSourcePartition,
        ForestSourcePartitionBuild, ForestSourceStep,
    },
};

use super::{
    ForestFrontier, ForestFrontierEntry, ForestFrontierKind, PreparedMember,
    canonical::CanonicalSlabs,
};

const ALL_LEAVES: u8 = 0b1111;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct ProofKey {
    slab: HlodNode,
    mask: u8,
}

pub(super) struct SourceShape {
    requested: BTreeSet<ProofKey>,
    selected: BTreeMap<HlodNode, ProofKey>,
    covered_rows: u64,
}

impl SourceShape {
    pub(super) fn current(
        frontier: &ForestFrontier<PreparedMember>,
        tiers: &CurrentForestTiers<'_>,
    ) -> Option<Self> {
        let mut masks = BTreeMap::new();
        for entry in frontier.entries() {
            if let ForestFrontierEntry::Drawable(draw) = entry
                && draw.member.kind == ForestFrontierKind::Proxy
            {
                mark_leaves(draw.member.node, &mut masks)?;
            }
        }
        let root = frontier.scope().root;
        let mut requested = BTreeSet::new();
        let mut selected = BTreeMap::new();
        let mut covered_rows = 0u64;
        for coarse in root.children()? {
            for slab_node in coarse.children()? {
                let slab = tiers.slabs.get(&slab_node)?;
                if slab.packet().parent() != slab_node
                    || !slab.packet().matches_request(tiers.request)
                {
                    return None;
                }
                let rows = slab_mask_rows(slab, ALL_LEAVES)?;
                let mask = masks.remove(&slab_node).unwrap_or(0);
                let covered = slab_mask_rows(slab, mask)?;
                covered_rows = covered_rows.checked_add(covered)?;
                if rows == 0 {
                    continue;
                }
                let whole = ProofKey {
                    slab: slab_node,
                    mask: ALL_LEAVES,
                };
                requested.insert(whole);
                if covered == 0 {
                    continue;
                }
                let covered = if covered == rows {
                    whole
                } else {
                    ProofKey {
                        slab: slab_node,
                        mask,
                    }
                };
                requested.insert(covered);
                selected.insert(slab_node, covered);
            }
        }
        masks.is_empty().then_some(Self {
            requested,
            selected,
            covered_rows,
        })
    }

    pub(super) fn requests(&self) -> &BTreeSet<ProofKey> {
        &self.requested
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

fn slab_mask_rows(slab: &NodeTierSlab, mask: u8) -> Option<u64> {
    let packet = slab.packet();
    let mut rows = 0u64;
    for (ordinal, receipt) in packet.children().iter().enumerate() {
        if mask & (1 << ordinal) != 0
            && let NodeChildMembership::Members { rows: count, .. } = receipt.membership
        {
            rows = rows.checked_add(u64::from(count.get()))?;
        }
    }
    Some(rows)
}

pub(super) fn member_rows(tiers: &CurrentForestTiers<'_>, node: HlodNode) -> Option<u64> {
    let mut masks = BTreeMap::new();
    mark_leaves(node, &mut masks)?;
    masks.into_iter().try_fold(0u64, |rows, (slab, mask)| {
        rows.checked_add(slab_mask_rows(tiers.slabs.get(&slab)?, mask)?)
    })
}

/// One current Stream proof per authored slab and selected leaf mask. Multiple
/// eyes can borrow the same proof. Do not enqueue a new scan on an accepted cut.
#[derive(Default)]
pub(super) struct SourceProofs {
    ready: BTreeMap<ProofKey, Arc<Proof>>,
    paused: BTreeMap<ProofKey, Instant>,
    building: Option<(
        ProofKey,
        Arc<NodeTierSlab>,
        ForestSourcePartitionBuild,
        Instant,
    )>,
}

struct Proof {
    slab: Arc<NodeTierSlab>,
    partition: ForestSourcePartition,
    _reservation: Arc<()>,
}

impl Proof {
    fn current(&self, stream: &Stream, request: HlodRequest) -> bool {
        self.partition.is_current(stream, request)
    }
}

pub(in crate::forest_view) enum SourceProgress {
    Complete,
    Waiting,
    MixedOrUnavailable,
    Prepared(CompletedProof),
}

pub(in crate::forest_view) struct CompletedProof {
    key: ProofKey,
    slab: Arc<NodeTierSlab>,
    partition: ForestSourcePartition,
    retained_bytes: u64,
}

impl SourceProofs {
    /// Spend at most one existing bounded source shard step. A mixed original
    /// draw yields no proof, so its rows cannot be admitted through any alias.
    pub(super) fn advance(
        &mut self,
        requested: &BTreeSet<ProofKey>,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
    ) -> SourceProgress {
        use SourceProgress::{Complete, MixedOrUnavailable, Waiting};
        let now = Instant::now();
        self.paused
            .retain(|key, until| requested.contains(key) && *until > now);
        self.ready.retain(|key, proof| {
            requested.contains(key)
                && tiers
                    .slabs
                    .get(&key.slab)
                    .is_some_and(|slab| slab.receipt() == proof.slab.receipt())
                && proof.current(stream, tiers.request)
        });
        if self.building.as_ref().is_some_and(|(key, slab, _, _)| {
            !requested.contains(key)
                || tiers
                    .slabs
                    .get(&key.slab)
                    .is_none_or(|current| current.receipt() != slab.receipt())
        }) {
            self.building = None;
        }
        if let Some((key, _, work, since)) = &mut self.building {
            let key = *key;
            return match work.advance(stream, tiers.request, tiers.max_rows) {
                Ok(ForestSourceStep::More) => {
                    *since = now;
                    Waiting
                }
                Ok(ForestSourceStep::WaitingForPage(_)) => {
                    if now.duration_since(*since) > Duration::from_millis(250) {
                        self.pause(key, now);
                    }
                    Waiting
                }
                Ok(ForestSourceStep::Ready) => {
                    let (key, slab, work, _) = self.building.take().expect("advanced source proof");
                    let Ok(report) = work.finish(stream, tiers.request) else {
                        self.pause(key, now);
                        return MixedOrUnavailable;
                    };
                    let Some(partition) = report.partition else {
                        self.pause(key, now);
                        return MixedOrUnavailable;
                    };
                    if report.census.mixed_draws != 0
                        || slab_mask_rows(&slab, key.mask) != Some(report.census.whole_rows as u64)
                        || report.census.whole_draws == 0
                    {
                        self.pause(key, now);
                        return MixedOrUnavailable;
                    }
                    SourceProgress::Prepared(CompletedProof {
                        key,
                        slab,
                        partition,
                        retained_bytes: report.census.retained_bytes as u64,
                    })
                }
                Ok(ForestSourceStep::NeedsRows(_)) | Err(_) => {
                    self.pause(key, now);
                    MixedOrUnavailable
                }
            };
        }
        let Some(&key) = requested
            .iter()
            .find(|key| !self.ready.contains_key(key) && !self.paused.contains_key(key))
        else {
            return if requested.len() == self.ready.len() {
                Complete
            } else {
                Waiting
            };
        };
        let Some(slab) = tiers.slabs.get(&key.slab) else {
            return MixedOrUnavailable;
        };
        let coverage = if key.mask == ALL_LEAVES {
            ForestSourceCoverage::Parent
        } else {
            ForestSourceCoverage::Children(std::array::from_fn(|ordinal| {
                key.mask & (1 << ordinal) != 0
            }))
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
            coverage,
            tiers.max_rows,
        ) else {
            self.pause(key, now);
            return MixedOrUnavailable;
        };
        self.building = Some((key, slab.clone(), build.with_canonical_rows(), now));
        Waiting
    }

    fn pause(&mut self, key: ProofKey, now: Instant) {
        self.building = None;
        self.paused.insert(key, now + Duration::from_secs(1));
    }

    pub(super) fn publish(&mut self, completed: CompletedProof, stream: &mut Stream) -> bool {
        if !completed
            .partition
            .is_current(stream, completed.slab.packet().request())
        {
            return false;
        }
        let Some(reservation) = stream.reserve_forest_model_bytes(completed.retained_bytes) else {
            self.pause(completed.key, Instant::now());
            return false;
        };
        self.ready.insert(
            completed.key,
            Arc::new(Proof {
                slab: completed.slab,
                partition: completed.partition,
                _reservation: reservation,
            }),
        );
        true
    }

    /// Build the original and covered lists once for the new candidate. The
    /// remainder stays stock; there is no scan to rediscover it on steady frames.
    pub(super) fn roster(
        &self,
        shape: &SourceShape,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<SourceRoster> {
        if !shape
            .requested
            .iter()
            .all(|key| self.ready.contains_key(key))
        {
            return None;
        }
        let mut proof = Vec::new();
        let mut stock = BTreeSet::new();
        let mut covered = BTreeSet::new();
        let mut selected = Vec::new();
        let mut selected_rows = 0u64;
        for &key in &shape.requested {
            let item = self.ready.get(&key)?;
            let mut draws = item.partition.replaced_draws(stream, request)?;
            if key.mask == ALL_LEAVES && !draws.all(|draw| stock.insert(draw.entity)) {
                return None;
            }
            if shape.selected.get(&key.slab) == Some(&key) {
                for draw in item.partition.replaced_draws(stream, request)? {
                    if !covered.insert(draw.entity) {
                        return None;
                    }
                    selected_rows = selected_rows.checked_add(u64::from(draw.instances))?;
                }
                selected.push(item.clone());
            }
            proof.push(item.clone());
        }
        if selected_rows != shape.covered_rows || !covered.is_subset(&stock) {
            return None;
        }
        let residual = stock.difference(&covered).copied().collect();
        Some(SourceRoster {
            proof: proof.into_boxed_slice(),
            selected: selected.into_boxed_slice(),
            stock: stock.into_iter().collect(),
            covered: covered.into_iter().collect(),
            residual,
            covered_rows: selected_rows,
        })
    }
}

pub(super) struct SourceRoster {
    proof: Box<[Arc<Proof>]>,
    selected: Box<[Arc<Proof>]>,
    pub(super) stock: Box<[Entity]>,
    pub(super) covered: Box<[Entity]>,
    pub(super) residual: Box<[Entity]>,
    pub(super) covered_rows: u64,
}

impl SourceRoster {
    pub(super) fn current(&self, stream: &Stream, request: HlodRequest) -> bool {
        self.proof
            .iter()
            .all(|proof| proof.current(stream, request))
    }

    /// Resolve today's exact covered bindings during overlap only.
    pub(super) fn source_inputs(
        &self,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<Vec<ForestSourceDraw>> {
        let mut out = Vec::with_capacity(self.covered.len());
        for proof in &self.selected {
            out.extend(proof.partition.replaced_draws(stream, request)?);
        }
        (out.len() == self.covered.len()).then_some(out)
    }

    pub(super) fn canonical_stock(
        &self,
        basis: &CanonicalSlabs,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<StaticMeshStockRoster> {
        StaticMeshStockRoster::new(self.coverage(basis, stream, request, |_| true)?)
    }

    pub(super) fn coverage(
        &self,
        basis: &CanonicalSlabs,
        stream: &Stream,
        request: HlodRequest,
        select: impl Fn(Entity) -> bool,
    ) -> Option<Box<[StaticMeshStockCoverage]>> {
        let mut result = Vec::new();
        for proof in &self.selected {
            for draw in proof.partition.canonical_draws(stream, request)? {
                if select(draw.entity) {
                    let rows = basis.rows(
                        draw.rows
                            .iter()
                            .cloned()
                            .map(|rows| (proof.slab.receipt(), rows)),
                    )?;
                    result.push(StaticMeshStockCoverage {
                        draw: draw.entity.into(),
                        material: draw.material,
                        rows,
                    });
                }
            }
        }
        Some(result.into_boxed_slice())
    }
}
