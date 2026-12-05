//! Source coverage for a forest packet, using the room's actual published draws.

use std::ops::Range;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use bevy::{
    camera::primitives::{Aabb, Frustum},
    prelude::*,
};
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::node_packet::NodePacket;
use mundus_world::hlod::node_packet::codec::{NodePacketIdentity, identity};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{Placement, PlacementPage, PlacementPageId, PlacementPages, Pose};

use crate::forest_tier_startup::regional::CanopyDonorPage;

use super::placement_pages::PageDraws;
use super::{PageRoom, PlacementDraws, PlacementIndex, Stream};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ForestSourceCoverage {
    Parent,
    /// True for each proxy-selected leaf, in HLOD child order.
    Children([bool; 4]),
}

impl ForestSourceCoverage {
    pub(super) fn includes(self, child: usize) -> bool {
        match self {
            Self::Parent => true,
            Self::Children(selected) => selected[child],
        }
    }

    pub(super) fn same_members(self, other: Self) -> bool {
        (0..4).all(|child| self.includes(child) == other.includes(child))
    }
}

pub(crate) struct ForestShadowAddress {
    pub page: PlacementPageId,
    pub root: Entity,
    pub draw: usize,
    pub entity: Entity,
    pub rows: u32,
    pub poses: blake3::Hash,
}

/// Each whole source and the canonical bucket must have the same transforms at
/// the same multiplicities. Opaque triangles require no draw-order sorting.
pub(crate) fn shadow_pose_stamp(poses: impl Iterator<Item = bevy::math::Affine3A>) -> blake3::Hash {
    let mut keys: Vec<_> = poses.map(|p| p.to_cols_array().map(f32::to_bits)).collect();
    keys.sort_unstable();
    let mut hash = blake3::Hasher::new();
    for key in keys {
        for value in key {
            hash.update(&value.to_le_bytes());
        }
    }
    hash.finalize()
}

pub(crate) struct ForestSourceInput<'a> {
    pub source: &'a Arc<PlacementPages>,
    pub authority: [u8; 32],
    pub request: HlodRequest,
    pub bases: &'a GroupPlacementBases,
}

pub(super) struct EditorForestSource {
    source: Arc<PlacementPages>,
    authority: [u8; 32],
    request: HlodRequest,
    sequence: Arc<AtomicU64>,
}

#[derive(Clone, Debug)]
pub(crate) struct ForestSourceDraw {
    pub entity: Entity,
    pub mesh: Option<AssetId<Mesh>>,
    pub material: AssetId<StandardMaterial>,
    pub instances: u32,
    bounds: Option<[Vec3; 2]>,
    pub(crate) poses: Option<Weak<[bevy::math::Affine3A]>>,
    pub(crate) mesh_slot: Option<usize>,
    pub(super) bucket: usize,
    pub(crate) surface: Option<(usize, mundus_world::BaseAlpha, super::MaterialTextures)>,
}

impl ForestSourceDraw {
    pub(crate) fn stock_ready_for_view(&self, frustum: &Frustum) -> bool {
        self.mesh.is_some()
            || self
                .bounds
                .is_some_and(|bounds| outside_stock_view(bounds, frustum))
    }
}

pub(crate) fn outside_stock_view([min, max]: [Vec3; 2], frustum: &Frustum) -> bool {
    if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
        return false;
    }
    let bounds = Aabb::from_min_max(min, max);
    bounds.center.is_finite()
        && bounds.half_extents.is_finite()
        && !frustum.intersects_obb_identity(&bounds)
}

#[cfg(test)]
#[test]
fn stock_handover_requires_unbound_draws_with_visible_or_unknown_bounds() {
    use bevy::shape::{HalfSpace, ViewFrustum};

    let frustum = Frustum(ViewFrustum {
        half_spaces: [
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
        ]
        .map(|normal| HalfSpace::new(normal.extend(1.0))),
    });
    let mut draw = ForestSourceDraw {
        entity: Entity::PLACEHOLDER,
        mesh: None,
        material: AssetId::default(),
        instances: 1,
        bounds: Some([Vec3::splat(2.0), Vec3::splat(3.0)]),
        poses: None,
        mesh_slot: None,
        bucket: 0,
        surface: None,
    };
    assert!(draw.stock_ready_for_view(&frustum));
    draw.bounds = Some([Vec3::ZERO, Vec3::splat(2.0)]);
    assert!(!draw.stock_ready_for_view(&frustum));
    draw.bounds = Some([Vec3::splat(3.0), Vec3::splat(2.0)]);
    assert!(!draw.stock_ready_for_view(&frustum));
    draw.bounds = Some([Vec3::NAN, Vec3::splat(2.0)]);
    assert!(!draw.stock_ready_for_view(&frustum));
    draw.bounds = None;
    assert!(!draw.stock_ready_for_view(&frustum));
    draw.mesh = Some(AssetId::default());
    assert!(draw.stock_ready_for_view(&frustum));
}

/// A complete physical stock draw and its exact selected rows in the canonical
/// packet. The range order is the canonical row set, not the stock GPU order.
pub(crate) struct ForestCanonicalSourceDraw<'a> {
    pub address: ForestSourceDrawAddress,
    pub entity: Entity,
    pub material: AssetId<StandardMaterial>,
    pub rows: &'a [Range<u32>],
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ForestSourceDrawAddress {
    page: PlacementPageId,
    draw: usize,
}

/// Work and physical roster measured before a view opts into replacement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ForestSourceCensus {
    pub pages: usize,
    pub source_rows: usize,
    pub unpublished_pages: usize,
    pub unpublished_rows: usize,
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
    /// Missing when a mixed draw blocks the frontier, or a strict proof has no stock to replace.
    pub partition: Option<ForestSourcePartition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForestSourceStep {
    WaitingForPage(PlacementPageId),
    NeedsRows(usize),
    More,
    Ready,
}

#[derive(Clone)]
struct ForestSourceOwner {
    room: Entity,
    room_revision: u64,
    space: String,
    source: Weak<PlacementPages>,
    authority: [u8; 32],
    request: HlodRequest,
}

impl ForestSourceOwner {
    fn new(stream: &Stream, input: &ForestSourceInput<'_>) -> Option<Self> {
        let space = &input.source.space().id;
        let room = stream.resident.get(space)?;
        Some(Self {
            room: room.root,
            room_revision: room.revision,
            space: space.clone(),
            source: Arc::downgrade(input.source),
            authority: input.authority,
            request: input.request,
        })
    }

    fn published<'a>(&self, stream: &'a Stream, request: HlodRequest) -> Option<&'a PageRoom> {
        let room = stream.resident.get(&self.space)?;
        if request != self.request || room.revision != self.room_revision {
            return None;
        }
        let source = self.source.upgrade()?;
        stream.forest_coverage_pages(self.room, &source, self.authority, request)
    }
}

fn current_packet_shards<'a>(
    source: &'a PlacementPages,
    request: HlodRequest,
    bases: &GroupPlacementBases,
    packet: &NodePacket,
) -> Result<&'a [PlacementPage], String> {
    if packet.parent().level() != HlodLevel::Cell256 || !packet.matches_request(request) {
        return Err("forest node packet has a foreign level or stale request".into());
    }
    if packet.bases().iter().any(|base| !bases.contains(&base.id)) {
        return Err("forest node packet has an unauthorized base".into());
    }
    let all = source.pages();
    let cell = packet.parent().xz();
    let start = all.partition_point(|page| page.id.cell < cell);
    let end = all.partition_point(|page| page.id.cell <= cell);
    let descriptors = &all[start..end];
    if descriptors.len() != packet.shards().len() {
        return Err("forest node packet lacks the complete current shard roster".into());
    }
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
    }
    Ok(descriptors)
}

fn waits_for_forest_section(
    page: Option<&PageDraws>,
    allow_unpublished: bool,
    packet: &NodePacket,
) -> bool {
    let omission = page.and_then(|page| page.omission.as_ref());
    if omission.is_some_and(|coverage| coverage.visual_identity().is_none()) {
        // Shadow-only omissions can choose a different whole-base cohort.
        return true;
    }
    if page.is_some_and(|page| page.forest_section().is_some()) {
        return false;
    }
    !allow_unpublished
        || page.is_some()
            && omission.is_none_or(|coverage| coverage.visual_identity() != Some(identity(packet)))
}

/// Exact donor membership under the effective packed placement snapshot.
#[derive(Clone)]
pub(crate) struct PackedForestCoverage {
    membership: DonorMembership,
    visual_identity: Option<NodePacketIdentity>,
}

#[derive(Clone)]
enum DonorMembership {
    Packet {
        packet: Arc<NodePacket>,
        bases: Arc<GroupPlacementBases>,
    },
    Catalogue {
        source: Weak<PlacementPages>,
        bases: Arc<[String]>,
    },
    Canopy(CanopyDonorPage),
}

impl PackedForestCoverage {
    pub(super) fn from_packet(packet: Arc<NodePacket>, bases: Arc<GroupPlacementBases>) -> Self {
        Self {
            visual_identity: Some(identity(&packet)),
            membership: DonorMembership::Packet { packet, bases },
        }
    }

    pub(super) fn from_catalogue(
        source: &Arc<PlacementPages>,
        cell: &mundus_cook::hlod::forest_visual::catalogue::VisualForestCell,
    ) -> Self {
        Self {
            visual_identity: Some(cell.identity()),
            membership: DonorMembership::Catalogue {
                source: Arc::downgrade(source),
                bases: Arc::from(cell.donor_bases()),
            },
        }
    }

    pub(super) fn from_canopy(page: CanopyDonorPage) -> Self {
        Self {
            membership: DonorMembership::Canopy(page),
            visual_identity: None,
        }
    }

    pub(super) fn visual_identity(&self) -> Option<NodePacketIdentity> {
        self.visual_identity
    }

    pub(super) fn same_membership(&self, other: &Self) -> bool {
        match (&self.membership, &other.membership) {
            (DonorMembership::Canopy(a), DonorMembership::Canopy(b)) => a.same_membership(b),
            _ => self.visual_identity.is_some() && self.visual_identity == other.visual_identity,
        }
    }

    pub(super) fn donor_bases(&self) -> impl Iterator<Item = &str> + Clone {
        let (packet, catalogue, canopy) = match &self.membership {
            DonorMembership::Packet { packet, .. } => (packet.bases(), &[][..], &[][..]),
            DonorMembership::Catalogue { bases, .. } => (&[][..], bases.as_ref(), &[][..]),
            DonorMembership::Canopy(page) => (&[][..], &[][..], page.bases()),
        };
        packet
            .iter()
            .map(|base| base.id.as_str())
            .chain(catalogue.iter().map(String::as_str))
            .chain(canopy.iter().map(|base| base.id.as_str()))
    }

    pub(super) fn membership(
        &self,
        placements: &[Placement],
        source: &PlacementPages,
        id: PlacementPageId,
    ) -> Result<Vec<bool>, String> {
        match &self.membership {
            DonorMembership::Packet { packet, bases } => {
                current_packet_shards(source, packet.request(), bases, packet)?;
                let rows = packet_rows(packet)?;
                let mut seen = vec![false; rows.len()];
                let mut matched = 0;
                placements
                    .iter()
                    .map(|placement| {
                        match_member(packet, &rows, &mut seen, bases, placement, &mut matched)
                            .map(|member| member.is_some())
                    })
                    .collect()
            }
            DonorMembership::Catalogue {
                source: current,
                bases,
            } => {
                if !std::ptr::eq(current.as_ptr(), source) {
                    return Err("forest visual catalogue source changed".into());
                }
                Ok(placements
                    .iter()
                    .map(|placement| {
                        placement.marker.is_none() && bases.binary_search(&placement.base).is_ok()
                    })
                    .collect())
            }
            DonorMembership::Canopy(page) => {
                if !page.matches_source(source, id) {
                    return Err("forest canopy packed page source changed".into());
                }
                let bases = page.bases();
                Ok(placements
                    .iter()
                    .map(|placement| {
                        placement.marker.is_none()
                            && bases
                                .binary_search_by(|base| base.id.cmp(&placement.base))
                                .is_ok()
                    })
                    .collect())
            }
        }
    }
}

struct PacketRow {
    row: usize,
    child: usize,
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
    rows: Option<Vec<PacketRow>>,
    seen: Vec<bool>,
    matched_rows: usize,
    retain_canonical_rows: bool,
    editor: bool,
    packed_bases: Option<Arc<GroupPlacementBases>>,
    previous: Option<Arc<ForestSourcePartition>>,
}

impl Stream {
    /// Register the verified packed projection of the live Editor source.
    /// Cancellation revokes coverage even while old page handles remain resident.
    pub(crate) fn set_editor_forest_source(
        &mut self,
        source: Arc<PlacementPages>,
        authority: [u8; 32],
        request: HlodRequest,
        sequence: Arc<AtomicU64>,
    ) -> bool {
        if sequence.load(Ordering::Acquire) != request.sequence
            || self.regional_editor_stock(&source.space().id).is_none()
        {
            return false;
        }
        self.editor_forest_source = Some(EditorForestSource {
            source,
            authority,
            request,
            sequence,
        });
        true
    }

    pub(crate) fn forest_coverage_source_current(
        &self,
        room: Entity,
        source: &Arc<PlacementPages>,
        authority: [u8; 32],
        request: HlodRequest,
    ) -> bool {
        self.forest_coverage_pages(room, source, authority, request)
            .is_some()
    }

    /// Find a shard that would block this cut but is outside the main color demand.
    pub(crate) fn forest_source_outside_main_color(
        &self,
        room: Entity,
        input: ForestSourceInput<'_>,
        packet: &NodePacket,
        allow_unpublished: bool,
    ) -> Option<PlacementPageId> {
        let pages =
            self.forest_coverage_pages(room, input.source, input.authority, input.request)?;
        pages.packed_source()?;
        let shards =
            current_packet_shards(input.source, input.request, input.bases, packet).ok()?;
        pages.first_page_outside_main_color(shards.iter().map(|shard| shard.id).filter(|&page| {
            waits_for_forest_section(pages.current_forest_page(page), allow_unpublished, packet)
        }))
    }

    fn forest_coverage_pages(
        &self,
        root: Entity,
        source: &Arc<PlacementPages>,
        authority: [u8; 32],
        request: HlodRequest,
    ) -> Option<&PageRoom> {
        let space = &source.space().id;
        let room = self.resident.get(space)?;
        let pages = room.pages.as_ref()?;
        if room.root != root
            || room.revision != room.requested_revision
            || self.failed.contains_key(space)
        {
            return None;
        }
        if let Some(packed) = pages.packed_source() {
            let (selected, selected_authority) = self.selected_placement_source(space)?;
            return (Arc::ptr_eq(source, packed)
                && Arc::ptr_eq(source, selected)
                && authority == selected_authority)
                .then_some(pages);
        }
        let editor = self.editor_forest_source.as_ref()?;
        (pages.is_authoring()
            && Arc::ptr_eq(source, &editor.source)
            && authority == editor.authority
            && request == editor.request
            && editor.sequence.load(Ordering::Acquire) == request.sequence)
            .then_some(pages)
    }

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
        self.begin_forest_source_partition_with(input, packet, coverage, row_limit, None)
    }

    /// Reconcile the currently published packed stock from immutable CPU rows.
    /// Missing shards have no physical draws. Their exact descriptor and
    /// canonical membership still belong to the independently checked slab.
    pub(crate) fn begin_packed_forest_stock(
        &self,
        input: ForestSourceInput<'_>,
        packet: Arc<NodePacket>,
        row_limit: usize,
    ) -> Result<ForestSourcePartitionBuild, String> {
        let bases = self
            .forest_leaf_bases(input.source)
            .filter(|bases| self.static_mesh_batch_deferred && bases.as_ref() == input.bases)
            .ok_or("deferred packed forest stock enrollment is stale")?;
        self.begin_forest_source_partition_with(
            input,
            packet,
            ForestSourceCoverage::Parent,
            row_limit,
            Some(bases),
        )
        .map(ForestSourcePartitionBuild::with_canonical_rows)
    }

    pub(crate) fn can_prepare_packed_forest_stock(&self, source: &Arc<PlacementPages>) -> bool {
        self.static_mesh_batch_deferred && self.forest_leaf_bases(source).is_some()
    }

    fn begin_forest_source_partition_with(
        &self,
        input: ForestSourceInput<'_>,
        packet: Arc<NodePacket>,
        coverage: ForestSourceCoverage,
        row_limit: usize,
        packed_bases: Option<Arc<GroupPlacementBases>>,
    ) -> Result<ForestSourcePartitionBuild, String> {
        let started = Instant::now();
        let owner = ForestSourceOwner::new(self, &input).ok_or("forest room is not published")?;
        let pages = owner
            .published(self, input.request)
            .ok_or("forest placement source is stale")?;
        let descriptors = current_packet_shards(input.source, input.request, input.bases, &packet)?;
        if packet.members().len() > row_limit {
            return Err("forest packet exceeds the source row grant".into());
        }
        let editor = pages.is_authoring();
        if packed_bases.is_some() && (editor || pages.packed_source().is_none()) {
            return Err("forest stock snapshot requires the current packed page owner".into());
        }
        let shards: Vec<_> = if editor {
            pages
                .authoring_forest_shards(packet.members().iter().map(|row| row.id.as_str()))
                .ok_or("missing authored forest source pages")?
                .into_iter()
                .map(|(id, rows)| SourceShard { id, rows })
                .collect()
        } else {
            descriptors
                .iter()
                .map(|page| SourceShard {
                    id: page.id,
                    rows: page.placement_count,
                })
                .collect()
        };
        let source_rows = shards
            .iter()
            .try_fold(0usize, |total, page| {
                total
                    .checked_add(page.rows)
                    .filter(|&rows| rows <= row_limit)
            })
            .ok_or("forest source node exceeds its row grant")?;

        let rows = packed_bases
            .is_none()
            .then(|| packet_rows(&packet))
            .transpose()?;
        let census = ForestSourceCensus {
            source_rows,
            packet_rows: packet.members().len(),
            selected_rows: rows.as_ref().map_or(packet.members().len(), |rows| {
                rows.iter()
                    .filter(|row| coverage.includes(row.child))
                    .count()
            }),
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
            seen: Vec::new(),
            matched_rows: 0,
            retain_canonical_rows: false,
            editor,
            packed_bases,
            previous: None,
        })
    }
}

impl ForestSourcePartitionBuild {
    pub(crate) fn reuse_packed_routing(mut self, previous: Arc<ForestSourcePartition>) -> Self {
        if self.packed_bases.is_some()
            && previous.is_packed_stock()
            && previous.canonical_rows
            && previous.packet.as_ptr() == Arc::as_ptr(&self.packet)
            && previous.owner.room == self.owner.room
            && previous.owner.room_revision == self.owner.room_revision
            && previous.owner.authority == self.owner.authority
        {
            self.previous = Some(previous);
        }
        self
    }

    /// Retain range endpoints during the existing record/pose reconciliation.
    pub(crate) fn with_canonical_rows(mut self) -> Self {
        self.retain_canonical_rows = true;
        self
    }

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
        let (shard, draws, ordinary_rows, ordinary_draws) = loop {
            let Some(shard) = self.shards.get(self.pages.len()) else {
                return Ok(ForestSourceStep::Ready);
            };
            let page = pages.current_forest_page(shard.id);
            if waits_for_forest_section(page, self.packed_bases.is_some(), &self.packet) {
                return Ok(ForestSourceStep::WaitingForPage(shard.id));
            }
            let (ordinary_rows, ordinary_draws) = page
                .filter(|page| page.omission.is_some())
                .map_or((0, 0), |page| {
                    (page.draws.index.placement_count(), page.draws.assets.len())
                });
            if let Some((draws, _)) = page.and_then(|page| page.forest_section()) {
                break (shard, draws, ordinary_rows, ordinary_draws);
            }
            let unpublished = shard
                .rows
                .checked_sub(ordinary_rows)
                .ok_or("forest residual contains more rows than its packed shard")?;
            self.census.unpublished_pages += 1;
            self.census.unpublished_rows += unpublished;
            self.census.uncovered_rows += ordinary_rows;
            self.census.uncovered_draws += ordinary_draws;
            self.pages.push(ForestSourcePage {
                id: shard.id,
                root: None,
                partition: None,
            });
        };
        let started = Instant::now();
        if draws.index.placement_count().checked_add(ordinary_rows) != Some(shard.rows) {
            return Err(format!(
                "forest actual source row count differs in {:?}",
                shard.id
            ));
        }
        let previous = self
            .previous
            .as_ref()
            .and_then(|previous| previous.pages.get(self.pages.len()))
            .filter(|old| old.id == shard.id && old.root == Some(draws.root));
        if let Some(previous) = previous {
            self.seen.resize(self.packet.members().len(), false);
            let mut whole_rows = 0;
            if let Some(partition) = &previous.partition {
                for run in partition
                    .canonical
                    .as_deref()
                    .ok_or("packed page routing lacks canonical rows")?
                    .iter()
                    .flat_map(|draw| &draw.rows)
                {
                    let span = &mut self.seen[run.start as usize..run.end as usize];
                    if span.contains(&true) {
                        return Err("forest packed pages repeat a canonical row".into());
                    }
                    span.fill(true);
                    whole_rows += span.len();
                }
            }
            let whole_draws = previous
                .partition
                .as_ref()
                .map_or(0, |part| part.replaced.len());
            self.matched_rows += whole_rows;
            self.census.whole_rows += whole_rows;
            self.census.whole_draws += whole_draws;
            self.census.uncovered_rows += shard.rows - whole_rows;
            self.census.uncovered_draws += draws.assets.len() - whole_draws + ordinary_draws;
            self.pages.push(previous.clone());
            self.census.pages += 1;
            self.census.build_time += started.elapsed();
            return Ok(self.progress());
        }
        if shard.rows > row_allowance {
            return Ok(ForestSourceStep::NeedsRows(shard.rows));
        }
        self.seen.resize(self.packet.members().len(), false);
        if self.rows.is_none() {
            self.rows = Some(packet_rows(&self.packet)?);
        }
        let rows = self
            .rows
            .as_ref()
            .expect("classified packet has a row index");
        let mut selected = vec![false; draws.index.len()];
        let mut by_draw = vec![0u32; draws.assets.len()];
        let mut buckets = vec![None; draws.assets.len()];
        let mut canonical = self.retain_canonical_rows.then(Vec::new);
        for row in &draws.mesh_placements {
            if draws.index.draw_range(row.ordinal).len() != 1 {
                continue;
            }
            if self.editor
                && PlacementPageId::cell_for_pose(row.record.pose) != self.packet.parent().xz()
            {
                continue;
            }
            let member = match_member(
                &self.packet,
                rows,
                &mut self.seen,
                &self.bases,
                &row.record,
                &mut self.matched_rows,
            )?;
            let Some((child, bucket, canonical_row)) = member else {
                continue;
            };
            if !self.coverage.includes(child) {
                continue;
            }
            if std::mem::replace(&mut selected[row.subject], true) {
                return Err("forest source draw has a duplicate ordinal".into());
            }
            if buckets[row.draw]
                .replace(bucket)
                .is_some_and(|old| old != bucket)
            {
                return Err("forest source draw spans incompatible packet buckets".into());
            }
            by_draw[row.draw] += 1;
            if let Some(canonical) = &mut canonical {
                canonical.push((row.draw, canonical_row));
            }
        }
        let (replaced, residual) = classify_draws(
            &by_draw,
            |draw| draw_instances(draws, draw),
            &mut self.census,
        )?;
        self.census.uncovered_rows += ordinary_rows;
        self.census.uncovered_draws += ordinary_draws;
        let partition = if !replaced.is_empty() && self.census.mixed_draws == 0 {
            let canonical = canonical
                .map(|rows| canonical_draw_ranges(rows, &replaced, &by_draw))
                .transpose()?;
            let mut partition = partition_page(
                draws, selected, replaced, residual, &buckets, canonical, false,
            );
            if self.packed_bases.is_some() {
                partition.reservation = Some(
                    stream
                        .retain_forest_host(partition.retained_bytes() as u64)
                        .ok_or("packed page routing exceeds the host residency grant")?,
                );
            }
            Some(Arc::new(partition))
        } else {
            None
        };
        self.pages.push(ForestSourcePage {
            id: shard.id,
            root: Some(draws.root),
            partition,
        });
        self.census.pages += 1;
        self.census.build_time += started.elapsed();
        Ok(self.progress())
    }

    fn progress(&self) -> ForestSourceStep {
        if self.pages.len() == self.shards.len() {
            ForestSourceStep::Ready
        } else {
            ForestSourceStep::More
        }
    }

    /// Every shard must either have exact current stock or, in packed mode, be unpublished.
    pub(crate) fn finish(
        self,
        stream: &Stream,
        current: HlodRequest,
    ) -> Result<ForestSourceReport, String> {
        let started = Instant::now();
        let incomplete = self.census.unpublished_pages != 0;
        if (!incomplete && self.matched_rows != self.packet.members().len())
            || self.pages.len() != self.shards.len()
        {
            return Err("forest source does not contain the complete packet roster".into());
        }
        let mut census = self.census;
        let physical_selected = census.whole_rows + census.mixed_selected_rows;
        if census.whole_rows + census.mixed_rows + census.uncovered_rows + census.unpublished_rows
            != census.source_rows
            || physical_selected > census.selected_rows
            || (!incomplete && physical_selected != census.selected_rows)
        {
            return Err("forest physical draw census differs from the source roster".into());
        }
        let plan = ForestSourcePartition {
            owner: self.owner,
            packet: Arc::downgrade(&self.packet),
            generation: Arc::new(()),
            parent: self.packet.parent(),
            identity: identity(&self.packet),
            coverage: self.coverage,
            complete_packed_cell: self.packed_bases.is_some()
                && census.selected_rows == census.source_rows,
            pages: self.pages.into_boxed_slice(),
            validated_placement_revision: AtomicU64::new(0),
            canonical_rows: self.retain_canonical_rows,
            packed_bases: self.packed_bases,
            _projection_reservation: None,
        };
        if !plan.is_current(stream, current) {
            return Err("forest published pages changed during source partition".into());
        }
        let partition = (census.mixed_draws == 0
            && (census.whole_draws != 0 || plan.packed_bases.is_some()))
        .then_some(plan);
        census.retained_bytes = partition
            .as_ref()
            .map_or(0, ForestSourcePartition::retained_bytes);
        census.build_time += started.elapsed();
        Ok(ForestSourceReport { census, partition })
    }
}

fn packet_rows(packet: &NodePacket) -> Result<Vec<PacketRow>, String> {
    let mut rows = Vec::with_capacity(packet.members().len());
    for bucket in packet.buckets() {
        for (child, span) in bucket.children.iter().enumerate() {
            rows.extend(span.rows.clone().map(|row| PacketRow {
                row: row as usize,
                child,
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
    Ok(rows)
}

fn match_member(
    packet: &NodePacket,
    rows: &[PacketRow],
    seen: &mut [bool],
    bases: &GroupPlacementBases,
    placement: &Placement,
    matched_rows: &mut usize,
) -> Result<Option<(usize, usize, u32)>, String> {
    if placement.marker.is_some() || !bases.contains(&placement.base) {
        return Ok(None);
    }
    let found = rows
        .binary_search_by(|row| packet.members()[row.row].id.cmp(&placement.id))
        .map_err(|_| format!("forest packet omits source placement {}", placement.id))?;
    let row = &rows[found];
    let member = &packet.members()[row.row];
    let base = &packet.bases()[member.base as usize];
    if seen[row.row]
        || base.id != placement.base
        || !same_pose(packet.poses()[row.row], placement.pose)
    {
        return Err(format!(
            "forest packet disagrees with source placement {}",
            placement.id
        ));
    }
    seen[row.row] = true;
    *matched_rows += 1;
    Ok(Some((row.child, base.bucket as usize, row.row as u32)))
}

fn canonical_draw_ranges(
    mut rows: Vec<(usize, u32)>,
    replaced: &[usize],
    counts: &[u32],
) -> Result<Box<[CanonicalDrawRanges]>, String> {
    rows.sort_unstable();
    let mut rows = rows.into_iter().peekable();
    let mut out = Vec::with_capacity(replaced.len());
    for &draw in replaced {
        let mut ranges: Vec<Range<u32>> = Vec::new();
        let mut count = 0;
        while let Some(&(_, row)) = rows.peek().filter(|(id, _)| *id == draw) {
            rows.next();
            let end = row
                .checked_add(1)
                .ok_or("canonical forest draw row overflows u32")?;
            match ranges.last_mut() {
                Some(previous) if previous.end == row => previous.end = end,
                Some(previous) if previous.end > row => {
                    return Err("canonical forest draw repeats a row".into());
                }
                _ => ranges.push(row..end),
            }
            count += 1;
        }
        if count != counts[draw] || ranges.is_empty() {
            return Err("canonical forest draw lacks its complete selected row set".into());
        }
        out.push(CanonicalDrawRanges {
            draw,
            rows: ranges.into_boxed_slice(),
        });
    }
    if rows.next().is_some() {
        return Err("canonical forest rows include a non-replaced draw".into());
    }
    Ok(out.into_boxed_slice())
}

#[cfg(test)]
mod canonical_tests {
    use super::canonical_draw_ranges;

    #[test]
    fn source_draws_keep_exact_noncontiguous_canonical_rows() {
        let proof = canonical_draw_ranges(
            vec![(2, 9), (0, 3), (2, 8), (0, 0), (0, 1)],
            &[0, 2],
            &[3, 0, 2],
        )
        .unwrap();
        assert_eq!(proof[0].draw, 0);
        assert_eq!(&*proof[0].rows, &[0..2, 3..4]);
        assert_eq!(proof[1].draw, 2);
        assert_eq!(&*proof[1].rows, &[8..10]);
    }

    #[test]
    fn duplicate_partial_and_unclaimed_rows_cannot_certify_a_stock_draw() {
        assert!(canonical_draw_ranges(vec![(0, 2), (0, 2)], &[0], &[2]).is_err());
        assert!(canonical_draw_ranges(vec![(0, 2)], &[0], &[2]).is_err());
        assert!(canonical_draw_ranges(vec![(0, 2), (1, 3)], &[0], &[1, 1]).is_err());
    }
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
    buckets: &[Option<usize>],
    canonical: Option<Box<[CanonicalDrawRanges]>>,
    projected: bool,
) -> PagePartition {
    let kept = (0..selected.len()).filter(|&ordinal| !selected[ordinal]);
    let ordinals: Box<[_]> = if projected {
        let mut ordinals = Vec::with_capacity(kept.clone().count());
        ordinals.extend(kept);
        ordinals.into_boxed_slice()
    } else {
        kept.collect()
    };
    let index = if projected {
        draws.index.project(&ordinals)
    } else {
        PlacementIndex::new(
            ordinals
                .iter()
                .map(|&ordinal| *draws.index.subject(ordinal))
                .collect(),
        )
    };
    let groups = {
        let mut groups = Vec::with_capacity(draws.mesh_groups.len());
        for (&slot, group) in &draws.mesh_groups {
            let mut remaining = if projected {
                Vec::with_capacity(group.draws.len())
            } else {
                Vec::new()
            };
            let mut spatial_count = 0;
            for (index, &draw) in group.draws.iter().enumerate() {
                if buckets[draw].is_none() {
                    remaining.push(draw);
                    spatial_count += usize::from(index < group.spatial_count);
                }
            }
            if !remaining.is_empty() {
                groups.push((
                    slot,
                    ForestResidualGroup {
                        draws: remaining.into_boxed_slice(),
                        spatial_count,
                    },
                ));
            }
        }
        groups.into_boxed_slice()
    };
    PagePartition {
        replaced: replaced
            .into_iter()
            .map(|draw| (draw, buckets[draw].expect("covered source bucket")))
            .collect(),
        canonical,
        residual: ForestPageResidual {
            ordinals,
            draws: residual.into_boxed_slice(),
            index,
            groups,
        },
        reservation: None,
    }
}

fn project_page(
    draws: &PlacementDraws,
    packet: &NodePacket,
    whole: &PagePartition,
    coverage: ForestSourceCoverage,
) -> Option<Option<PagePartition>> {
    let canonical = whole.canonical.as_deref()?;
    if canonical.len() != whole.replaced.len() {
        return None;
    }
    let mut buckets = vec![None; draws.assets.len()];
    let mut replaced = Vec::with_capacity(whole.replaced.len());
    let mut covered_rows = 0u64;
    for (&(draw, bucket), proof) in whole.replaced.iter().zip(canonical) {
        if draw != proof.draw {
            return None;
        }
        let children = &packet.buckets().get(bucket)?.children;
        let covered: u64 = proof
            .rows
            .iter()
            .flat_map(|run| {
                children
                    .iter()
                    .enumerate()
                    .filter(move |(index, _)| coverage.includes(*index))
                    .map(move |(_, child)| {
                        u64::from(
                            run.end
                                .min(child.rows.end)
                                .saturating_sub(run.start.max(child.rows.start)),
                        )
                    })
            })
            .sum();
        if covered == 0 {
            continue;
        }
        if covered != u64::from(draw_instances(draws, draw)) {
            return None;
        }
        *buckets.get_mut(draw)? = Some(bucket);
        replaced.push(draw);
        covered_rows = covered_rows.checked_add(covered)?;
    }
    if replaced.is_empty() {
        return Some(None);
    }
    let mut selected = vec![false; draws.index.len()];
    for row in &draws.mesh_placements {
        if buckets.get(row.draw)?.is_some() {
            *selected.get_mut(row.subject)? = true;
        }
    }
    if selected.iter().filter(|&&is_selected| is_selected).count() as u64 != covered_rows {
        return None;
    }
    let mut remaining = Vec::with_capacity(buckets.len() - replaced.len());
    remaining.extend((0..buckets.len()).filter(|&draw| buckets[draw].is_none()));
    Some(Some(partition_page(
        draws, selected, replaced, remaining, &buckets, None, true,
    )))
}

fn page_projection_peak(draws: &PlacementDraws) -> Option<usize> {
    let grouped = draws
        .mesh_groups
        .values()
        .try_fold(0usize, |count, group| count.checked_add(group.draws.len()))?;
    // Coverage flags, original ordinals, binding table, replaced/remaining
    // lists and final replacement pairs. Include both capacities where a Vec
    // may be copied while converting the projected lists to boxed slices.
    draws
        .index
        .projection_peak_bytes()?
        .checked_add(
            draws
                .index
                .len()
                .checked_mul(size_of::<bool>() + size_of::<usize>())?,
        )?
        .checked_add(draws.assets.len().checked_mul(
            size_of::<Option<usize>>() + 3 * size_of::<usize>() + size_of::<(usize, usize)>(),
        )?)?
        .checked_add(
            draws
                .mesh_groups
                .len()
                .checked_mul(2 * size_of::<(usize, ForestResidualGroup)>())?,
        )?
        .checked_add(grouped.checked_mul(2 * size_of::<usize>())?)
}

#[derive(Clone)]
struct ForestSourcePage {
    id: PlacementPageId,
    root: Option<Entity>,
    partition: Option<Arc<PagePartition>>,
}

/// Page and binding identity without owning a source proof, rows, or reservation.
pub(crate) struct ForestSourceBindings {
    owner: ForestSourceOwner,
    identity: NodePacketIdentity,
    packed: bool,
    pages: Box<[(PlacementPageId, Option<Entity>, Option<u64>)]>,
}

impl ForestSourceBindings {
    pub(crate) fn current(&self, stream: &Stream, request: HlodRequest) -> bool {
        self.owner.published(stream, request).is_some_and(|room| {
            self.pages.iter().all(|&(id, root, revision)| {
                forest_page_binding(room, id, root, self.packed, self.identity).is_some_and(
                    |draws| {
                        revision.is_none_or(|revision| {
                            draws.is_some_and(|draws| draws.mesh_binding_revision == revision)
                        })
                    },
                )
            })
        })
    }
}

fn forest_page_binding(
    room: &PageRoom,
    id: PlacementPageId,
    root: Option<Entity>,
    packed: bool,
    identity: NodePacketIdentity,
) -> Option<Option<&PlacementDraws>> {
    match (root, room.current_forest_page(id)) {
        (None, None) => Some(None),
        (None, Some(resident)) => (packed
            && resident.donor.is_none()
            && resident
                .omission
                .as_ref()
                .is_some_and(|coverage| coverage.visual_identity() == Some(identity)))
        .then_some(None),
        (Some(root), Some(resident)) => {
            let (draws, _) = resident.forest_section()?;
            (draws.root == root).then_some(Some(draws))
        }
        _ => None,
    }
}

struct PagePartition {
    replaced: Box<[(usize, usize)]>,
    canonical: Option<Box<[CanonicalDrawRanges]>>,
    residual: ForestPageResidual,
    reservation: Option<crate::memory::Lease>,
}

impl PagePartition {
    fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + std::mem::size_of_val(self.replaced.as_ref())
            + self.canonical.as_deref().map_or(0, |draws| {
                std::mem::size_of_val(draws)
                    + draws
                        .iter()
                        .map(|draw| std::mem::size_of_val(draw.rows.as_ref()))
                        .sum::<usize>()
            })
            + (self.residual.ordinals.len() + self.residual.draws.len()) * size_of::<usize>()
            + std::mem::size_of_val(self.residual.groups.as_ref())
            + self
                .residual
                .groups
                .iter()
                .map(|(_, group)| std::mem::size_of_val(group.draws.as_ref()))
                .sum::<usize>()
            + self.residual.index.retained_bytes()
    }
}

struct CanonicalDrawRanges {
    draw: usize,
    rows: Box<[Range<u32>]>,
}

/// Residual draw indices and placement ordinals for any view with current coverage.
pub(crate) struct ForestPageResidual {
    pub ordinals: Box<[usize]>,
    pub draws: Box<[usize]>,
    pub index: PlacementIndex,
    groups: Box<[(usize, ForestResidualGroup)]>,
}

impl ForestPageResidual {
    pub(crate) fn group(&self, slot: usize) -> Option<&ForestResidualGroup> {
        let index = self
            .groups
            .binary_search_by_key(&slot, |(slot, _)| *slot)
            .ok()?;
        Some(&self.groups[index].1)
    }
}

pub(crate) struct ForestResidualGroup {
    draws: Box<[usize]>,
    spatial_count: usize,
}

impl ForestResidualGroup {
    pub(crate) fn spatial(&self) -> &[usize] {
        &self.draws[..self.spatial_count]
    }

    pub(crate) fn nonspatial(&self) -> &[usize] {
        &self.draws[self.spatial_count..]
    }
}

pub(crate) struct ForestSourcePartition {
    owner: ForestSourceOwner,
    packet: Weak<NodePacket>,
    generation: Arc<()>,
    pub parent: HlodNode,
    pub identity: NodePacketIdentity,
    pub coverage: ForestSourceCoverage,
    complete_packed_cell: bool,
    pages: Box<[ForestSourcePage]>,
    // A successful publication check, encoded as revision + 1. Check the
    // authority separately on every use because the editor can revoke it
    // without a placement publication.
    validated_placement_revision: AtomicU64,
    canonical_rows: bool,
    packed_bases: Option<Arc<GroupPlacementBases>>,
    _projection_reservation: Option<crate::memory::Lease>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForestProjectionRejection {
    Invalid,
    Budget(u64),
}

impl ForestSourcePartition {
    /// Derive a residual from an already authenticated whole-slab draw proof.
    /// Only used for a changed cut. The original published pages and their
    /// placements remain available to stock recovery and secondary views.
    pub(super) fn project_children(
        &self,
        stream: &Stream,
        packet: &Arc<NodePacket>,
        coverage: ForestSourceCoverage,
    ) -> Result<Arc<Self>, ForestProjectionRejection> {
        use ForestProjectionRejection::{Budget, Invalid};
        if !self.canonical_rows
            || self.coverage != ForestSourceCoverage::Parent
            || !matches!(coverage, ForestSourceCoverage::Children(_))
            || self.packet.as_ptr() != Arc::as_ptr(packet)
        {
            return Err(Invalid);
        }
        let peak = self
            .projection_peak_bytes(stream, packet.request())
            .ok_or(Invalid)?;
        let mut reservation = stream.reserve_forest_host(peak).ok_or(Budget(peak))?;
        let mut projected = self
            .build_projection(stream, packet, coverage)
            .ok_or(Invalid)?;
        let retained = projected
            .retained_bytes()
            .checked_add(Self::PROJECTION_OVERHEAD)
            .and_then(|bytes| u64::try_from(bytes).ok())
            .ok_or(Invalid)?;
        if retained == 0 || retained > peak {
            return Err(Invalid);
        }
        reservation.confirm_upload(retained, 0);
        projected._projection_reservation = Some(reservation);
        Ok(Arc::new(projected))
    }

    // The projected partition and generation each have two Arc reference counts.
    const PROJECTION_OVERHEAD: usize = size_of::<Self>() + 4 * size_of::<usize>();

    fn projection_peak_bytes(&self, stream: &Stream, request: HlodRequest) -> Option<u64> {
        let published = self.published(stream, request)?;
        let base = Self::PROJECTION_OVERHEAD
            .checked_add(self.owner.space.capacity())?
            .checked_add(
                self.pages
                    .len()
                    .checked_mul(size_of::<ForestSourcePage>())?,
            )?;
        let bytes = self
            .pages
            .iter()
            .filter(|page| page.partition.is_some())
            .try_fold(base, |bytes, page| {
                let (draws, _) = published.resident.get(&page.id)?.forest_section()?;
                bytes
                    .checked_add(page_projection_peak(draws)?)?
                    .checked_add(size_of::<PagePartition>() + 2 * size_of::<usize>())
            })?;
        u64::try_from(bytes).ok()
    }

    fn build_projection(
        &self,
        stream: &Stream,
        packet: &Arc<NodePacket>,
        coverage: ForestSourceCoverage,
    ) -> Option<Self> {
        let published = self.published(stream, packet.request())?;
        let mut pages = Vec::with_capacity(self.pages.len());
        for page in self.pages.iter() {
            let partition = match &page.partition {
                Some(proof) => {
                    let (draws, _) = published.resident.get(&page.id)?.forest_section()?;
                    project_page(draws, packet, proof, coverage)?.map(Arc::new)
                }
                None => None,
            };
            pages.push(ForestSourcePage {
                id: page.id,
                root: page.root,
                partition,
            });
        }
        if pages.iter().all(|page| page.partition.is_none()) {
            return None;
        }
        Some(Self {
            owner: self.owner.clone(),
            packet: self.packet.clone(),
            generation: Arc::new(()),
            parent: self.parent,
            identity: self.identity,
            coverage,
            complete_packed_cell: false,
            pages: pages.into_boxed_slice(),
            validated_placement_revision: AtomicU64::new(0),
            canonical_rows: false,
            packed_bases: self.packed_bases.clone(),
            _projection_reservation: None,
        })
    }

    /// Stable packed slots for precisely one complete canonical geometry bucket.
    /// The caller retains these only while this partition generation is current.
    pub(crate) fn shadow_bucket(
        &self,
        stream: &Stream,
        request: HlodRequest,
        bucket: usize,
        limit: usize,
    ) -> Option<Vec<ForestShadowAddress>> {
        let room = self.published(stream, request)?;
        let mut out = Vec::new();
        for page in &self.pages {
            let Some(part) = &page.partition else {
                continue;
            };
            let draws = &room.resident.get(&page.id)?.draws;
            let mut selected = std::collections::BTreeMap::new();
            for &(draw, member_bucket) in &part.replaced {
                if member_bucket != bucket {
                    continue;
                }
                if out.len().checked_add(selected.len())? >= limit {
                    return None;
                }
                selected.insert(draw, Vec::new());
            }
            if selected.is_empty() {
                continue;
            }
            for row in &draws.mesh_placements {
                if let Some(rows) = selected.get_mut(&row.draw) {
                    rows.push(crate::transform(row.record.pose).compute_affine());
                }
            }
            for (draw, poses) in selected {
                let rows = draw_instances(draws, draw);
                if poses.len() != rows as usize {
                    return None;
                }
                out.push(ForestShadowAddress {
                    page: page.id,
                    root: draws.root,
                    draw,
                    entity: draws.assets.get(draw)?.0,
                    rows,
                    poses: shadow_pose_stamp(poses.into_iter()),
                });
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub(crate) fn generation(&self) -> &Arc<()> {
        &self.generation
    }

    /// Revalidate page-generation anchors without visiting placement rows or draws.
    pub(crate) fn is_current(&self, stream: &Stream, current: HlodRequest) -> bool {
        self.stock_is_current(stream, current)
    }

    pub(crate) fn stock_is_current(&self, stream: &Stream, current: HlodRequest) -> bool {
        self.published(stream, current).is_some()
    }

    pub(crate) fn is_packed_stock(&self) -> bool {
        self.packed_bases.is_some()
    }

    /// A checked packet's unique members exhaust all current shard records in
    /// this cell. This fact depends on the packed winner, never on draw rows.
    pub(crate) fn covers_complete_packed_cell(&self) -> bool {
        self.complete_packed_cell
    }

    pub(crate) fn packed_coverage(&self) -> Option<PackedForestCoverage> {
        (self.coverage == ForestSourceCoverage::Parent).then_some(())?;
        Some(PackedForestCoverage {
            membership: DonorMembership::Packet {
                packet: self.packet.upgrade()?,
                bases: self.packed_bases.clone()?,
            },
            visual_identity: Some(self.identity),
        })
    }

    /// Validate that all changed roots remain covered by the incumbent while the
    /// renderer checks the new physical routing. Ordinary residual roots stay fixed.
    pub(crate) fn retains_routed_stock(
        &self,
        stream: &Stream,
        request: HlodRequest,
        incumbent: std::num::NonZeroU64,
    ) -> bool {
        self.published_source(stream, request).is_some_and(|room| {
            self.pages.iter().all(
                |page| match (page.root, room.current_forest_page(page.id)) {
                    (None, Some(resident)) => {
                        resident
                            .omission
                            .as_ref()
                            .is_some_and(|grant| grant.visual_identity() == Some(self.identity))
                            && resident
                                .donor
                                .as_ref()
                                .is_none_or(|donor| donor.protected_by == Some(incumbent))
                    }
                    (None, None) => true,
                    (Some(root), Some(resident)) => match resident.forest_section() {
                        Some((draws, _)) => draws.root == root,
                        None => {
                            self.coverage == ForestSourceCoverage::Parent
                                && resident.omission.as_ref().is_some_and(|omission| {
                                    omission.visual_identity() == Some(self.identity)
                                        && room
                                            .retired_donor_was_covered(page.id, omission, incumbent)
                                })
                        }
                    },
                    (Some(_), None) => false,
                },
            )
        })
    }

    pub(crate) fn routed_packed_roots(
        &self,
    ) -> impl Iterator<Item = (PlacementPageId, Entity)> + '_ {
        self.pages.iter().filter_map(|page| {
            (self.packed_bases.is_some() && self.coverage == ForestSourceCoverage::Parent)
                .then_some((page.id, page.root?))
        })
    }

    pub(crate) fn packed_stock_complete(&self) -> bool {
        self.is_packed_stock() && self.pages.iter().all(|page| page.root.is_some())
    }

    /// An unpublished shard can be absent from stock handover only when the
    /// authenticated bounds of its entire placement page miss the live eye.
    pub(crate) fn unpublished_stock_outside_view(
        &self,
        stream: &Stream,
        request: HlodRequest,
        frustum: &Frustum,
    ) -> bool {
        let Some(room) = self.published(stream, request) else {
            return false;
        };
        self.pages
            .iter()
            .filter(|page| page.root.is_none())
            .all(|page| {
                let Some(descriptors) = room.packed_source().map(|source| source.pages()) else {
                    return false;
                };
                let Ok(index) =
                    descriptors.binary_search_by_key(&page.id, |descriptor| descriptor.id)
                else {
                    return false;
                };
                let bounds = descriptors[index].bounds;
                outside_stock_view([bounds.min.into(), bounds.max.into()], frustum)
            })
    }

    /// The immutable placement authority survives publication of new stock shards.
    pub(crate) fn source_is_current(&self, stream: &Stream, current: HlodRequest) -> bool {
        self.published_source(stream, current).is_some()
    }

    fn published_source<'a>(
        &self,
        stream: &'a Stream,
        current: HlodRequest,
    ) -> Option<&'a PageRoom> {
        let room = self.owner.published(stream, current)?;
        if let Some(bases) = &self.packed_bases {
            if !stream.static_mesh_batch_deferred
                || !stream
                    .forest_leaf_bases(room.packed_source()?)
                    .is_some_and(|current| Arc::ptr_eq(&current, bases))
            {
                return None;
            }
        }
        Some(room)
    }

    fn published<'a>(&self, stream: &'a Stream, current: HlodRequest) -> Option<&'a PageRoom> {
        let room = self.published_source(stream, current)?;
        let revision = stream.placement_revision.wrapping_add(1);
        if revision != 0 && self.validated_placement_revision.load(Ordering::Relaxed) == revision {
            return Some(room);
        }
        if !self.page_bindings_current(room, |_, _| true) {
            return None;
        }
        self.validated_placement_revision
            .store(revision, Ordering::Relaxed);
        Some(room)
    }

    /// Visit current source page roots and mutable draw bindings in partition order.
    /// Sources and placement rows remain owned by the ordinary page publisher.
    pub(crate) fn visit_binding_revisions(
        &self,
        stream: &Stream,
        request: HlodRequest,
        visit: &mut impl FnMut(Entity, u64) -> bool,
    ) -> bool {
        self.published_source(stream, request)
            .is_some_and(|room| self.page_bindings_current(room, visit))
    }

    pub(crate) fn binding_witness(
        &self,
        stream: &Stream,
        request: HlodRequest,
    ) -> Option<ForestSourceBindings> {
        let room = self.published_source(stream, request)?;
        let packed = self.is_packed_stock();
        let pages = self
            .pages
            .iter()
            .map(|page| {
                let draws = forest_page_binding(room, page.id, page.root, packed, self.identity)?;
                let revision = draws
                    .filter(|_| page.partition.is_some())
                    .map(|draws| draws.mesh_binding_revision);
                Some((page.id, page.root, revision))
            })
            .collect::<Option<Box<[_]>>>()?;
        Some(ForestSourceBindings {
            owner: self.owner.clone(),
            identity: self.identity,
            packed,
            pages,
        })
    }

    fn page_bindings_current(
        &self,
        room: &PageRoom,
        mut visit: impl FnMut(Entity, u64) -> bool,
    ) -> bool {
        self.pages.iter().all(|page| {
            forest_page_binding(
                room,
                page.id,
                page.root,
                self.is_packed_stock(),
                self.identity,
            )
            .is_some_and(|draws| {
                draws.is_none_or(|draws| {
                    page.partition.is_none() || visit(draws.root, draws.mesh_binding_revision)
                })
            })
        })
    }

    /// Resolve current source bindings once at transition time. Dropping this plan
    /// restores the original inventories, which also serve all other consumers.
    pub(crate) fn replaced_draws<'a>(
        &'a self,
        stream: &'a Stream,
        current: HlodRequest,
    ) -> Option<impl Iterator<Item = ForestSourceDraw> + 'a> {
        let published = self.published(stream, current)?;
        Some(self.replaced_in(published))
    }

    /// Resolve exact accepted original draw identities on the same published
    /// pages. This borrows endpoints already captured at reconciliation.
    pub(crate) fn canonical_draws<'a>(
        &'a self,
        stream: &'a Stream,
        current: HlodRequest,
    ) -> Option<impl Iterator<Item = ForestCanonicalSourceDraw<'a>> + 'a> {
        if !self.canonical_rows {
            return None;
        }
        let published = self.published(stream, current)?;
        Some(
            self.pages
                .iter()
                .filter_map(|page| {
                    let subset = page.partition.as_ref()?.canonical.as_ref()?;
                    let (draws, _) = published.resident.get(&page.id)?.forest_section()?;
                    Some((draws, subset, page.id))
                })
                .flat_map(|(draws, subset, page)| {
                    subset.iter().map(move |covered| {
                        let (entity, _, material) = draws.assets[covered.draw];
                        ForestCanonicalSourceDraw {
                            address: ForestSourceDrawAddress {
                                page,
                                draw: covered.draw,
                            },
                            entity,
                            material,
                            rows: &covered.rows,
                        }
                    })
                }),
        )
    }

    /// Resolve one already proved original draw for an incremental transaction.
    /// No placement rows or unrelated source bindings are walked.
    pub(crate) fn canonical_binding(
        &self,
        stream: &Stream,
        current: HlodRequest,
        address: ForestSourceDrawAddress,
    ) -> Option<ForestSourceDraw> {
        if !self.canonical_rows {
            return None;
        }
        let published = self.published(stream, current)?;
        let slot = self
            .pages
            .binary_search_by_key(&address.page, |page| page.id)
            .ok()?;
        let partition = self.pages[slot].partition.as_ref()?;
        let index = partition
            .replaced
            .binary_search_by_key(&address.draw, |&(draw, _)| draw)
            .ok()?;
        let (_, bucket) = partition.replaced[index];
        let (draws, _) = published.resident.get(&address.page)?.forest_section()?;
        let &(entity, mesh, material) = draws.assets.get(address.draw)?;
        Some(ForestSourceDraw {
            entity,
            mesh,
            material,
            bucket,
            instances: draw_instances(draws, address.draw),
            bounds: draws.static_draws.lod(address.draw).map(|draw| draw.bounds),
            poses: draws.static_draws.poses(address.draw).cloned(),
            mesh_slot: draws.static_draws.mesh_slot(address.draw),
            surface: draws
                .material_lod_draws
                .get(&address.draw)
                .and_then(|draw| draw.active_surface(material)),
        })
    }

    fn replaced_in<'a>(
        &'a self,
        published: &'a PageRoom,
    ) -> impl Iterator<Item = ForestSourceDraw> + 'a {
        self.pages
            .iter()
            .filter_map(|page| {
                Some((
                    published.resident.get(&page.id)?.forest_section()?.0,
                    page.partition.as_ref()?,
                ))
            })
            .flat_map(|(draws, partition)| {
                partition.replaced.iter().map(move |&(draw, bucket)| {
                    let (entity, mesh, material) = draws.assets[draw];
                    ForestSourceDraw {
                        entity,
                        mesh,
                        material,
                        instances: draw_instances(draws, draw),
                        bounds: draws.static_draws.lod(draw).map(|draw| draw.bounds),
                        poses: draws.static_draws.poses(draw).cloned(),
                        mesh_slot: draws.static_draws.mesh_slot(draw),
                        bucket,
                        surface: draws
                            .material_lod_draws
                            .get(&draw)
                            .and_then(|draw| draw.active_surface(material)),
                    }
                })
            })
    }

    /// A missing or stale page partition leaves the original draw ordinals and index active.
    pub(crate) fn residual(
        &self,
        stream: &Stream,
        current: HlodRequest,
        id: PlacementPageId,
    ) -> Option<&ForestPageResidual> {
        self.published(stream, current)?;
        self.page_residual(id)
    }

    fn page_residual(&self, id: PlacementPageId) -> Option<&ForestPageResidual> {
        let slot = self.pages.binary_search_by_key(&id, |page| page.id).ok()?;
        Some(&self.pages[slot].partition.as_ref()?.residual)
    }

    pub(super) fn projected_pages(&self) -> impl Iterator<Item = PlacementPageId> + '_ {
        self.pages
            .iter()
            .filter_map(|page| page.partition.as_ref().map(|_| page.id))
    }

    pub(super) fn page_at(&self, id: PlacementPageId, root: Entity) -> Option<&ForestPageResidual> {
        let slot = self.pages.binary_search_by_key(&id, |page| page.id).ok()?;
        let page = &self.pages[slot];
        if page.root != Some(root) {
            return None;
        }
        Some(&page.partition.as_ref()?.residual)
    }

    /// Check the owning room and all published page roots once for this Update.
    pub(super) fn current<'a>(
        &'a self,
        stream: &Stream,
        packet: &Arc<NodePacket>,
        room: Entity,
        space: &str,
    ) -> Option<CurrentForestSource<'a>> {
        if self.owner.room != room
            || self.owner.space != space
            || self.packet.as_ptr() != Arc::as_ptr(packet)
        {
            return None;
        }
        self.published(stream, packet.request())?;
        Some(CurrentForestSource {
            partition: self,
            placement_revision: stream.placement_revision,
        })
    }

    fn retained_bytes(&self) -> usize {
        self.unreserved_bytes()
            + self
                .pages
                .iter()
                .filter_map(|page| page.partition.as_ref())
                .filter(|partition| partition.reservation.is_some())
                .map(|partition| partition.retained_bytes())
                .sum::<usize>()
    }

    pub(crate) fn unreserved_bytes(&self) -> usize {
        self.owner.space.capacity()
            + self.pages.len() * size_of::<ForestSourcePage>()
            + self
                .pages
                .iter()
                .filter_map(|page| page.partition.as_ref())
                .filter(|part| part.reservation.is_none())
                .map(|part| part.retained_bytes())
                .sum::<usize>()
    }
}

pub(super) struct CurrentForestSource<'a> {
    partition: &'a ForestSourcePartition,
    placement_revision: u64,
}

impl<'a> CurrentForestSource<'a> {
    pub(super) fn replaced_draw_count(&self) -> Option<usize> {
        self.partition
            .pages
            .iter()
            .filter_map(|page| page.partition.as_ref())
            .try_fold(0usize, |count, page| count.checked_add(page.replaced.len()))
    }

    pub(super) fn binding_revisions(
        &self,
        stream: &Stream,
        eye: Entity,
    ) -> Option<Vec<(Entity, u64)>> {
        self.binding_revision_entries(stream, eye)?.collect()
    }

    pub(super) fn binding_revisions_match(
        &self,
        stream: &Stream,
        eye: Entity,
        expected: &[(Entity, u64)],
    ) -> bool {
        self.binding_revision_entries(stream, eye)
            .is_some_and(|current| current.eq(expected.iter().copied().map(Some)))
    }

    fn binding_revision_entries<'b>(
        &'b self,
        stream: &'b Stream,
        eye: Entity,
    ) -> Option<impl Iterator<Item = Option<(Entity, u64)>> + 'b> {
        if !self.applies(stream) {
            return None;
        }
        let room = stream.resident.get(&self.partition.owner.space)?;
        let pages = room.pages.as_ref()?;
        Some(
            self.partition
                .pages
                .iter()
                .filter(|page| page.partition.is_some())
                .map(move |page| {
                    let published = pages.resident.get(&page.id)?;
                    let (draws, preparation) = published.forest_section()?;
                    if !matches!(preparation, super::Preparation::Ready(view) if view.camera == eye)
                    {
                        return None;
                    }
                    (Some(draws.root) == page.root)
                        .then_some((draws.root, draws.mesh_binding_revision))
                }),
        )
    }
    pub(super) fn applies(&self, stream: &Stream) -> bool {
        self.placement_revision == stream.placement_revision
    }

    pub(super) fn replaced_draws(
        &self,
        stream: &'a Stream,
    ) -> Option<impl Iterator<Item = ForestSourceDraw> + 'a> {
        if !self.applies(stream) {
            return None;
        }
        let room = stream.resident.get(&self.partition.owner.space)?;
        Some(self.partition.replaced_in(room.pages.as_ref()?))
    }

    /// Only replacement pages under the exact checked stock root expose a residual index.
    pub(super) fn page(&self, id: PlacementPageId, root: Entity) -> Option<&'a ForestPageResidual> {
        self.partition.page_at(id, root)
    }
}
