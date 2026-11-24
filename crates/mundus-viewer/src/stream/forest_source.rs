//! Source coverage for a forest packet, using the room's actual published draws.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bevy::prelude::*;
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::node_packet::NodePacket;
use mundus_world::hlod::node_packet::codec::{NodePacketIdentity, identity};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{Placement, PlacementPageId, PlacementPages, Pose};

use super::{PageRoom, PlacementDraws, PlacementIndex, Stream};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForestSourceCoverage {
    Parent,
    /// True for each proxy-selected leaf, in HLOD child order.
    Children([bool; 4]),
}

impl ForestSourceCoverage {
    fn includes(self, child: usize) -> bool {
        match self {
            Self::Parent => true,
            Self::Children(selected) => selected[child],
        }
    }
}

pub(crate) struct ForestSourceInput<'a> {
    pub source: &'a Arc<PlacementPages>,
    pub authority: [u8; 32],
    pub request: HlodRequest,
    pub bases: &'a GroupPlacementBases,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ForestSourceDraw {
    pub entity: Entity,
    pub mesh: Option<AssetId<Mesh>>,
    pub material: AssetId<StandardMaterial>,
    pub instances: u32,
}

/// Work and physical roster measured before a view opts into replacement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ForestSourceCensus {
    pub pages: usize,
    pub source_rows: usize,
    pub packet_rows: usize,
    pub selected_rows: usize,
    pub whole_draws: usize,
    pub whole_rows: usize,
    pub mixed_draws: usize,
    pub mixed_rows: usize,
    pub mixed_selected_rows: usize,
    pub uncovered_draws: usize,
    pub uncovered_rows: usize,
    /// Owned heap capacity of an eligible partition, including its residual indexes.
    pub retained_bytes: usize,
    pub build_time: Duration,
}

pub(crate) struct ForestSourceReport {
    pub census: ForestSourceCensus,
    /// Missing when there is no replacement or a mixed draw blocks the whole frontier.
    pub partition: Option<ForestSourcePartition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForestSourceStep {
    WaitingForPage(PlacementPageId),
    NeedsRows(usize),
    More,
    Ready,
}

struct ForestSourceOwner {
    room: Entity,
    space: String,
    source: Weak<PlacementPages>,
    authority: [u8; 32],
    request: HlodRequest,
}

impl ForestSourceOwner {
    fn published<'a>(&self, stream: &'a Stream, request: HlodRequest) -> Option<&'a PageRoom> {
        let (source, authority) = stream.selected_placement_source(&self.space)?;
        let room = stream.resident.get(&self.space)?;
        let pages = room.pages.as_ref()?;
        (request == self.request
            && authority == self.authority
            && room.root == self.room
            && Arc::as_ptr(source) == self.source.as_ptr()
            && Arc::ptr_eq(source, &pages.source)
            && !stream.failed.contains_key(&self.space))
        .then_some(pages)
    }
}

struct PacketRow {
    row: usize,
    child: usize,
    seen: bool,
}

struct SourceShard {
    id: PlacementPageId,
    rows: usize,
}

/// One bounded node proof. The caller advances published shards as they become resident.
pub(crate) struct ForestSourcePartitionBuild {
    owner: ForestSourceOwner,
    packet: Arc<NodePacket>,
    bases: GroupPlacementBases,
    coverage: ForestSourceCoverage,
    census: ForestSourceCensus,
    shards: Vec<SourceShard>,
    pages: Vec<ForestSourcePage>,
    rows: Vec<PacketRow>,
    matched_rows: usize,
}

impl Stream {
    /// Prepare only the named 256 m node. `row_limit` bounds the packet roster and
    /// the total source rows from which retained indexes can be built.
    /// The owner supplies a packet opened against the current donor and source proof.
    pub(crate) fn begin_forest_source_partition(
        &self,
        input: ForestSourceInput<'_>,
        packet: Arc<NodePacket>,
        coverage: ForestSourceCoverage,
        row_limit: usize,
    ) -> Result<ForestSourcePartitionBuild, String> {
        let started = Instant::now();
        let space = input.source.space().id.clone();
        let (room, _) = self
            .placement_page_source(&space)
            .ok_or("forest room is not published")?;
        let owner = ForestSourceOwner {
            room,
            space,
            source: Arc::downgrade(input.source),
            authority: input.authority,
            request: input.request,
        };
        let pages = owner
            .published(self, input.request)
            .ok_or("forest placement source is stale")?;
        if packet.parent().level() != HlodLevel::Cell256 || !packet.matches_request(input.request) {
            return Err("forest node packet has a foreign level or stale request".into());
        }
        if packet.members().len() > row_limit {
            return Err("forest packet exceeds the source row grant".into());
        }
        if packet
            .bases()
            .iter()
            .any(|base| !input.bases.contains(&base.id))
        {
            return Err("forest node packet has an unauthorized base".into());
        }

        let descriptors = pages.source.pages();
        let cell = packet.parent().xz();
        let start = descriptors.partition_point(|page| page.id.cell < cell);
        let end = descriptors.partition_point(|page| page.id.cell <= cell);
        let descriptors = &descriptors[start..end];
        if descriptors.len() != packet.shards().len() {
            return Err("forest node packet lacks the complete current shard roster".into());
        }
        let mut source_rows = 0usize;
        let mut shards = Vec::new();
        for (page, proof) in descriptors.iter().zip(packet.shards()) {
            if page.id != proof.page
                || page.byte_len() != proof.body.len
                || page.payload_digest()
                    != blake3::Hash::from_bytes(proof.body.digest)
                        .to_hex()
                        .as_str()
            {
                return Err(format!(
                    "forest node packet has stale placement shard {:?}",
                    page.id
                ));
            }
            source_rows = source_rows
                .checked_add(page.placement_count)
                .filter(|&rows| rows <= row_limit)
                .ok_or("forest source node exceeds its row grant")?;
            shards.push(SourceShard {
                id: page.id,
                rows: page.placement_count,
            });
        }

        let mut rows = Vec::with_capacity(packet.members().len());
        for bucket in packet.buckets() {
            for (child, span) in bucket.children.iter().enumerate() {
                rows.extend(span.rows.clone().map(|row| PacketRow {
                    row: row as usize,
                    child,
                    seen: false,
                }));
            }
        }
        rows.sort_unstable_by(|a, b| packet.members()[a.row].id.cmp(&packet.members()[b.row].id));
        if rows.len() != packet.members().len()
            || rows.windows(2).any(|adjacent| {
                packet.members()[adjacent[0].row].id >= packet.members()[adjacent[1].row].id
            })
        {
            return Err("forest node packet has an incomplete or duplicate member roster".into());
        }
        let census = ForestSourceCensus {
            source_rows,
            packet_rows: rows.len(),
            selected_rows: rows
                .iter()
                .filter(|row| coverage.includes(row.child))
                .count(),
            build_time: started.elapsed(),
            ..default()
        };
        Ok(ForestSourcePartitionBuild {
            owner,
            packet,
            bases: input.bases.clone(),
            coverage,
            census,
            shards,
            pages: Vec::new(),
            rows,
            matched_rows: 0,
        })
    }
}

impl ForestSourcePartitionBuild {
    /// Classify at most one complete published shard. A caller can schedule the next
    /// shard with its existing page work budget and keep drawing ordinary source meanwhile.
    pub(crate) fn advance(
        &mut self,
        stream: &Stream,
        current: HlodRequest,
        row_allowance: usize,
    ) -> Result<ForestSourceStep, String> {
        let pages = self
            .owner
            .published(stream, current)
            .ok_or("forest source was revoked")?;
        let Some(shard) = self.shards.get(self.pages.len()) else {
            return Ok(ForestSourceStep::Ready);
        };
        let Some(page) = pages.resident.get(&shard.id) else {
            return Ok(ForestSourceStep::WaitingForPage(shard.id));
        };
        if shard.rows > row_allowance {
            return Ok(ForestSourceStep::NeedsRows(shard.rows));
        }
        let started = Instant::now();
        let draws = &page.draws;
        if draws.index.len() != shard.rows {
            return Err(format!(
                "forest actual source row count differs in {:?}",
                shard.id
            ));
        }
        let mut selected = vec![false; shard.rows];
        let mut by_draw = vec![0u32; draws.assets.len()];
        for row in &draws.mesh_placements {
            if match_member(
                &self.packet,
                &mut self.rows,
                &self.bases,
                &row.record,
                &mut self.matched_rows,
            )?
            .is_some_and(|child| self.coverage.includes(child))
            {
                if std::mem::replace(&mut selected[row.ordinal], true) {
                    return Err("forest source draw has a duplicate ordinal".into());
                }
                by_draw[row.draw] += 1;
            }
        }
        let (replaced, residual) = classify_draws(
            &by_draw,
            |draw| draw_instances(draws, draw),
            &mut self.census,
        )?;
        let partition = (!replaced.is_empty() && self.census.mixed_draws == 0)
            .then(|| partition_page(draws, selected, replaced, residual));
        self.pages.push(ForestSourcePage {
            id: shard.id,
            root: draws.root,
            partition,
        });
        self.census.pages += 1;
        self.census.build_time += started.elapsed();
        Ok(if self.pages.len() == self.shards.len() {
            ForestSourceStep::Ready
        } else {
            ForestSourceStep::More
        })
    }

    /// No candidate is published until every packet member and current shard is proved.
    pub(crate) fn finish(
        self,
        stream: &Stream,
        current: HlodRequest,
    ) -> Result<ForestSourceReport, String> {
        let started = Instant::now();
        if self.matched_rows != self.rows.len() || self.pages.len() != self.shards.len() {
            return Err("forest source does not contain the complete packet roster".into());
        }
        let mut census = self.census;
        if census.whole_rows + census.mixed_rows + census.uncovered_rows != census.source_rows
            || census.whole_rows + census.mixed_selected_rows != census.selected_rows
        {
            return Err("forest physical draw census differs from the source roster".into());
        }
        let plan = ForestSourcePartition {
            owner: self.owner,
            parent: self.packet.parent(),
            identity: identity(&self.packet),
            coverage: self.coverage,
            pages: self.pages.into_boxed_slice(),
        };
        if !plan.is_current(stream, current) {
            return Err("forest published pages changed during source partition".into());
        }
        let partition = (census.mixed_draws == 0 && census.whole_draws != 0).then_some(plan);
        census.retained_bytes = partition
            .as_ref()
            .map_or(0, ForestSourcePartition::retained_bytes);
        census.build_time += started.elapsed();
        Ok(ForestSourceReport { census, partition })
    }
}

fn match_member(
    packet: &NodePacket,
    rows: &mut [PacketRow],
    bases: &GroupPlacementBases,
    placement: &Placement,
    matched_rows: &mut usize,
) -> Result<Option<usize>, String> {
    if placement.marker.is_some() || !bases.contains(&placement.base) {
        return Ok(None);
    }
    let found = rows
        .binary_search_by(|row| packet.members()[row.row].id.cmp(&placement.id))
        .map_err(|_| format!("forest packet omits source placement {}", placement.id))?;
    let row = &mut rows[found];
    let member = &packet.members()[row.row];
    let base = &packet.bases()[member.base as usize].id;
    if row.seen || base != &placement.base || !same_pose(packet.poses()[row.row], placement.pose) {
        return Err(format!(
            "forest packet disagrees with source placement {}",
            placement.id
        ));
    }
    row.seen = true;
    *matched_rows += 1;
    Ok(Some(row.child))
}

fn same_pose(left: Pose, right: Pose) -> bool {
    left.translation.map(f32::to_bits) == right.translation.map(f32::to_bits)
        && left.rotation.map(f32::to_bits) == right.rotation.map(f32::to_bits)
}

fn draw_instances(draws: &PlacementDraws, draw: usize) -> u32 {
    draw.checked_sub(draws.static_draws.start)
        .and_then(|index| draws.static_draws.counts.get(index).copied())
        .unwrap_or(1)
}

fn classify_draws(
    selected: &[u32],
    instances: impl Fn(usize) -> u32,
    census: &mut ForestSourceCensus,
) -> Result<(Vec<usize>, Vec<usize>), String> {
    let mut replaced = Vec::new();
    let mut residual = Vec::new();
    for (draw, covered) in selected.iter().copied().enumerate() {
        let rows = instances(draw);
        if covered > rows {
            return Err("forest packet has more selected rows than the published draw".into());
        }
        if covered == rows {
            census.whole_draws += 1;
            census.whole_rows += rows as usize;
            replaced.push(draw);
        } else {
            if covered == 0 {
                census.uncovered_draws += 1;
                census.uncovered_rows += rows as usize;
            } else {
                census.mixed_draws += 1;
                census.mixed_rows += rows as usize;
                census.mixed_selected_rows += covered as usize;
            }
            residual.push(draw);
        }
    }
    Ok((replaced, residual))
}

fn partition_page(
    draws: &PlacementDraws,
    selected: Vec<bool>,
    replaced: Vec<usize>,
    residual: Vec<usize>,
) -> PagePartition {
    let ordinals: Box<[_]> = (0..selected.len())
        .filter(|&ordinal| !selected[ordinal])
        .collect();
    let subjects = ordinals
        .iter()
        .map(|&ordinal| *draws.index.subject(ordinal))
        .collect();
    PagePartition {
        replaced: replaced.into_boxed_slice(),
        residual: ForestPageResidual {
            ordinals,
            draws: residual.into_boxed_slice(),
            index: PlacementIndex::new(subjects),
        },
    }
}

struct ForestSourcePage {
    id: PlacementPageId,
    root: Entity,
    partition: Option<PagePartition>,
}

struct PagePartition {
    replaced: Box<[usize]>,
    residual: ForestPageResidual,
}

/// Primary-only draw indices and the original placement ordinals of this compact index.
pub(crate) struct ForestPageResidual {
    pub ordinals: Box<[usize]>,
    pub draws: Box<[usize]>,
    pub index: PlacementIndex,
}

pub(crate) struct ForestSourcePartition {
    owner: ForestSourceOwner,
    pub parent: HlodNode,
    pub identity: NodePacketIdentity,
    pub coverage: ForestSourceCoverage,
    pages: Box<[ForestSourcePage]>,
}

impl ForestSourcePartition {
    /// Revalidate page-generation anchors without visiting placement rows or draws.
    pub(crate) fn is_current(&self, stream: &Stream, current: HlodRequest) -> bool {
        self.published(stream, current).is_some()
    }

    fn published<'a>(&self, stream: &'a Stream, current: HlodRequest) -> Option<&'a PageRoom> {
        let published = self.owner.published(stream, current)?;
        self.pages
            .iter()
            .all(|page| {
                published
                    .resident
                    .get(&page.id)
                    .is_some_and(|draws| draws.draws.root == page.root)
            })
            .then_some(published)
    }

    /// Resolve current source bindings once at transition time. Dropping this plan
    /// restores the original inventories, which also serve all other consumers.
    pub(crate) fn replaced_draws<'a>(
        &'a self,
        stream: &'a Stream,
        current: HlodRequest,
    ) -> Option<impl Iterator<Item = ForestSourceDraw> + 'a> {
        let published = self.published(stream, current)?;
        Some(
            self.pages
                .iter()
                .filter_map(|page| {
                    Some((
                        &published.resident.get(&page.id)?.draws,
                        page.partition.as_ref()?,
                    ))
                })
                .flat_map(|(draws, partition)| {
                    partition.replaced.iter().map(move |&draw| {
                        let (entity, mesh, material) = draws.assets[draw];
                        ForestSourceDraw {
                            entity,
                            mesh,
                            material,
                            instances: draw_instances(draws, draw),
                        }
                    })
                }),
        )
    }

    /// A missing or stale page partition leaves the original draw ordinals and index active.
    pub(crate) fn residual(
        &self,
        stream: &Stream,
        current: HlodRequest,
        id: PlacementPageId,
    ) -> Option<&ForestPageResidual> {
        self.published(stream, current)?;
        let slot = self.pages.binary_search_by_key(&id, |page| page.id).ok()?;
        Some(&self.pages[slot].partition.as_ref()?.residual)
    }

    fn retained_bytes(&self) -> usize {
        self.owner.space.capacity()
            + self.pages.len() * size_of::<ForestSourcePage>()
            + self
                .pages
                .iter()
                .filter_map(|page| page.partition.as_ref())
                .map(|part| {
                    (part.replaced.len() + part.residual.ordinals.len() + part.residual.draws.len())
                        * size_of::<usize>()
                        + part.residual.index.retained_bytes()
                })
                .sum::<usize>()
    }
}
