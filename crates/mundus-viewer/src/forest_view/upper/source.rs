//! Exact, disjoint source partitions for an upper node's canonical slabs.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use mundus_world::hlod::{HlodNode, HlodRequest, node_packet::tier::NodeTierSlab};

use crate::{
    forest_tier_startup::CurrentForestTiers,
    stream::{
        Stream,
        forest_source::{
            ForestSourceCensus, ForestSourceCoverage, ForestSourceDraw, ForestSourceInput,
            ForestSourcePartition, ForestSourcePartitionBuild, ForestSourceStep,
        },
    },
};

use super::Layout;

#[derive(Default)]
pub(super) struct SlabPartitions {
    ready: BTreeMap<HlodNode, Arc<SlabPartition>>,
    blocked: BTreeSet<HlodNode>,
    building: Option<(HlodNode, ForestSourcePartitionBuild)>,
}

struct SlabPartition {
    slab: Arc<NodeTierSlab>,
    proof: ForestSourcePartition,
    census: ForestSourceCensus,
    _reservation: crate::memory::Lease,
}

pub(super) struct SourceUnion {
    slabs: Box<[Arc<SlabPartition>]>,
    pub(super) rows: usize,
    pub(super) draws: usize,
    pub(super) bytes: usize,
}

impl SourceUnion {
    pub(super) fn current(&self, stream: &Stream, request: HlodRequest) -> bool {
        self.slabs
            .iter()
            .all(|slab| slab.proof.is_current(stream, request))
    }

    pub(super) fn draws(
        &self,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<Vec<ForestSourceDraw>> {
        let mut out = Vec::with_capacity(self.draws);
        for slab in &self.slabs {
            out.extend(slab.proof.replaced_draws(stream, request)?);
        }
        (out.len() == self.draws
            && out
                .iter()
                .map(|draw| draw.instances as usize)
                .sum::<usize>()
                == self.rows)
            .then_some(out)
    }
}

impl SlabPartitions {
    pub(super) fn retain(
        &mut self,
        target: &Layout,
        fallback: Option<&Layout>,
        stream: &Stream,
        request: HlodRequest,
    ) {
        let wanted = |node| {
            target
                .slabs
                .iter()
                .chain(fallback.into_iter().flat_map(|layout| &layout.slabs))
                .any(|slab| slab.packet().parent() == node)
        };
        self.ready
            .retain(|&node, slab| wanted(node) && slab.proof.is_current(stream, request));
        self.blocked.retain(|&node| wanted(node));
        if self
            .building
            .as_ref()
            .is_some_and(|(node, _)| !wanted(*node))
        {
            self.building = None;
        }
    }

    /// One existing bounded shard step or one begin per update. The
    /// authenticated empty slabs need no physical source partition.
    pub(super) fn advance(
        &mut self,
        target: &Layout,
        input: &CurrentForestTiers<'_>,
        stream: &Stream,
    ) -> Option<CompletedSlab> {
        if let Some((node, work)) = &mut self.building {
            let slab = target
                .slabs
                .iter()
                .find(|slab| slab.packet().parent() == *node)
                .cloned();
            if let Some(slab) = slab {
                match work.advance(stream, input.request, input.max_rows) {
                    Ok(ForestSourceStep::Ready) => {
                        let (node, work) = self.building.take()?;
                        match work.finish(stream, input.request) {
                            Ok(report) => {
                                if let Some(proof) = report.partition
                                    && report.census.whole_rows == slab.packet().members().len()
                                    && report.census.whole_draws != 0
                                {
                                    return Some(CompletedSlab {
                                        slab,
                                        proof,
                                        census: report.census,
                                    });
                                }
                                self.blocked.insert(node);
                                bevy::log::warn!(?node, census = ?report.census, "forest upper source slab differs from its packet");
                            }
                            Err(error) => {
                                bevy::log::debug!(?node, %error, "forest upper source slab publication changed");
                            }
                        }
                    }
                    Ok(ForestSourceStep::WaitingForPage(_) | ForestSourceStep::More) => {}
                    Ok(ForestSourceStep::NeedsRows(rows)) => {
                        let node = *node;
                        self.building = None;
                        self.blocked.insert(node);
                        bevy::log::warn!(
                            ?node,
                            rows,
                            "forest upper source slab exceeds its row grant"
                        );
                    }
                    Err(error) => {
                        self.building = None;
                        bevy::log::debug!(%error, "forest upper source slab changed during preparation");
                    }
                }
                return None;
            }
            self.building = None;
        }
        let slab = target.slabs.iter().find(|slab| {
            let packet = slab.packet();
            !packet.members().is_empty()
                && !self.ready.contains_key(&packet.parent())
                && !self.blocked.contains(&packet.parent())
        })?;
        let packet = Arc::clone(slab.packet_arc());
        let node = packet.parent();
        match stream.begin_forest_source_partition(
            ForestSourceInput {
                source: input.source,
                authority: input.authority,
                request: input.request,
                bases: input.bases,
            },
            packet,
            ForestSourceCoverage::Parent,
            input.max_rows,
        ) {
            Ok(work) => self.building = Some((node, work)),
            Err(error) => {
                self.blocked.insert(node);
                bevy::log::warn!(?node, %error, "forest upper source slab unavailable");
            }
        }
        None
    }

    pub(super) fn publish(&mut self, completed: CompletedSlab, stream: &mut Stream) {
        let CompletedSlab {
            slab,
            proof,
            census,
        } = completed;
        let parent = slab.packet().parent();
        let Some(reservation) = stream.retain_forest_host(census.retained_bytes as u64)
        else {
            self.blocked.insert(parent);
            bevy::log::debug!(
                ?parent,
                bytes = census.retained_bytes,
                "forest upper source metadata awaits a budget"
            );
            return;
        };
        self.ready.insert(
            parent,
            Arc::new(SlabPartition {
                slab,
                proof,
                census,
                _reservation: reservation,
            }),
        );
    }

    pub(super) fn whole(&self, layout: &Layout) -> Option<SourceUnion> {
        let mut rows = 0usize;
        let mut draws = 0usize;
        let mut bytes = 0usize;
        let mut slabs = Vec::with_capacity(layout.slabs.len());
        for slab in &layout.slabs {
            if slab.packet().members().is_empty() {
                continue;
            }
            let partition = self.ready.get(&slab.packet().parent())?;
            if !Arc::ptr_eq(&partition.slab, slab) {
                return None;
            }
            rows = rows.checked_add(partition.census.whole_rows)?;
            draws = draws.checked_add(partition.census.whole_draws)?;
            bytes = bytes.checked_add(partition.census.retained_bytes)?;
            slabs.push(partition.clone());
        }
        let planned = layout
            .draws
            .values()
            .map(|draw| draw.rows as usize)
            .sum::<usize>();
        (!slabs.is_empty() && rows == planned).then_some(SourceUnion {
            slabs: slabs.into_boxed_slice(),
            rows,
            draws,
            bytes,
        })
    }
}

pub(super) struct CompletedSlab {
    slab: Arc<NodeTierSlab>,
    proof: ForestSourcePartition,
    census: ForestSourceCensus,
}
