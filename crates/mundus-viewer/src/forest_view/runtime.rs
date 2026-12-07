//! Compose current forest model and stock-range proofs into one eye's whole cut.

mod canonical;
mod cpu_receipt;
mod directional;
mod driver;
mod editor_proof;
mod grazing;
mod mirror;
mod models;
mod projection;
mod promotion;
mod source;

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use bevy::{
    material::OpaqueRendererMethod,
    pbr::{
        StaticMeshCanonicalRows, StaticMeshInstanceBuffers, StaticMeshPrimaryPacket,
        StaticMeshPrimarySteady, StaticMeshRangeFrontier, StaticMeshSubmittedCover,
    },
    prelude::*,
};
use mundus_world::{
    PlacementPageId, PlacementPages,
    hlod::{HlodLevel, HlodNode, HlodRequest},
};

use crate::{
    forest_spatial::ForestTierScope,
    forest_tier_startup::{CurrentForestTiers, ForestTierPublication, ForestTierWindow},
    frame_budget::StreamingPhase,
    geometry::MeshStream,
    stream::{Stream, forest_source::ForestSourceDraw},
    texture::TextureStream,
};

use super::{
    frontier::{ForestFrontier, ForestFrontierEntry, ForestFrontierKind, ForestFrontierScope},
    upper::models::Model,
};
use canonical::CanonicalSlabs;
pub(super) use source::{CompletedProof, SourceProgress};
use source::{SourceDelta, SourceProofs, SourceRoster, SourceShape};

pub(crate) fn install(app: &mut App) {
    if app.world().contains_resource::<ForestRuntime>()
        || app.world().contains_resource::<super::ForestView>()
        || super::upper::draw_requested()
    {
        return;
    }
    if bevy::pbr::install_static_mesh_primary_steady(app) {
        let trace = std::env::var("MUNDUS_FOREST_MAIN_RECEIPTS").as_deref() == Ok("1");
        app.insert_resource(ForestRuntime {
            source: SourceProofs::new(trace),
            ..Default::default()
        });
        crate::forest_tier_startup::visual::install(app);
        driver::install(app, trace);
        if app
            .world()
            .contains_resource::<crate::forest_tier_startup::ForestTierStartup>()
        {
            projection::install(app);
        }
        cpu_receipt::install(app);
        editor_proof::install(app);
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Address {
    eye: Entity,
    root: HlodNode,
}

impl From<ForestFrontierScope> for Address {
    fn from(scope: ForestFrontierScope) -> Self {
        Self {
            eye: scope.eye,
            root: scope.root,
        }
    }
}

/// The consumer nominates only currently prepared material/model owners.
/// Source still requires a whole current roster and the renderer overlap proof.
pub(super) enum PreparedMember {
    Source,
    Proxy(Box<[Arc<Model>]>),
}

#[derive(Resource, Default)]
pub(crate) struct ForestRuntime {
    source: SourceProofs,
    active: BTreeMap<Address, ActiveForestCut>,
    pending: BTreeMap<Address, (ForestFrontierScope, NonZeroU64)>,
    settled_sources: Option<SettledSources>,
    preparation_signals: PreparationSignals,
    startup_required: bool,
    startup_ready: Option<(Entity, Entity)>,
    startup_progress: Option<driver::StartupRegionalProgress>,
}

#[derive(Default)]
struct PreparationSignals {
    nodes: BTreeMap<HlodNode, PreparationSignal>,
    prune_after: Option<Instant>,
}

struct PreparationSignal {
    updated: Instant,
    progress: Option<Instant>,
    need: Option<(u64, u64)>,
}

impl PreparationSignals {
    fn update(&mut self, node: HlodNode, need: Option<(u64, u64)>) {
        let now = Instant::now();
        if self.prune_after.is_none_or(|deadline| now >= deadline) {
            self.nodes
                .retain(|_, signal| now.duration_since(signal.updated) < Duration::from_secs(2));
            self.prune_after = Some(now + Duration::from_secs(1));
        }
        for node in std::iter::successors(Some(node), |node| node.parent()) {
            let signal = self.nodes.entry(node).or_insert(PreparationSignal {
                updated: now,
                progress: None,
                need: None,
            });
            signal.updated = now;
            signal.need = need;
            if need.is_none() {
                signal.progress = Some(now);
            }
        }
    }
}

pub(super) struct SourceWindows<'a> {
    pub(super) admitted: Option<&'a ForestTierWindow>,
    pub(super) early: Option<&'a ForestTierWindow>,
}

#[derive(PartialEq, Eq)]
struct SourcePublication {
    scope: ForestTierScope,
    placement: u64,
    room: u64,
    proof: u64,
    packed: bool,
}

struct SettledSources {
    publication: SourcePublication,
    admitted: Option<ForestTierPublication>,
    early: Option<ForestTierPublication>,
    incoming: Box<[(Weak<ForestFrontier<PreparedMember>>, bool)]>,
    directional: BTreeSet<HlodNode>,
    retained_directional: Box<[Weak<directional::Group>]>,
    shadow_leads: BTreeSet<HlodNode>,
}

impl SettledSources {
    fn matches_windows(&self, windows: &SourceWindows<'_>) -> bool {
        fn same(window: Option<&ForestTierWindow>, stamp: Option<&ForestTierPublication>) -> bool {
            match (window, stamp) {
                (Some(window), Some(stamp)) => window.matches_publication(stamp),
                (None, None) => true,
                _ => false,
            }
        }
        same(windows.admitted, self.admitted.as_ref()) && same(windows.early, self.early.as_ref())
    }
}

pub(crate) struct ActiveForestCut {
    cut: Arc<PreparedCut>,
    packet: StaticMeshPrimaryPacket,
    stock_needed: bool,
    stock_cells: BTreeSet<HlodNode>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PlacementCutSnapshot(Box<[PlacementCut]>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlacementCut {
    root: HlodNode,
    generation: NonZeroU64,
    coverage: Option<PlacementCutCoverage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlacementCutCoverage {
    PerTree(StaticMeshRangeFrontier),
    Regional,
}

impl ActiveForestCut {
    pub(crate) fn cut(&self) -> &PreparedCut {
        &self.cut
    }

    fn cut_handle(&self) -> &Arc<PreparedCut> {
        &self.cut
    }

    pub(crate) fn packet(&self) -> &StaticMeshPrimaryPacket {
        &self.packet
    }

    pub(crate) fn completed_frame(&self) -> Option<u32> {
        let (frame, tier) = self.packet.completed_frontier()?;
        (tier == StaticMeshRangeFrontier::Parent).then_some(frame)
    }

    fn coverage_frame(&self) -> Option<u32> {
        if self.packet.is_authoritative_regional() {
            self.packet.coverage_frame()
        } else {
            self.completed_frame()
        }
    }
}

#[derive(Clone)]
pub(crate) struct RegionalDonorCoverage {
    pub(crate) coverage: crate::stream::forest_source::PackedForestCoverage,
    pub(crate) packet: StaticMeshPrimaryPacket,
    pub(crate) eye: Entity,
    pub(crate) complete: bool,
    pub(crate) stock_needed: bool,
}

impl PartialEq for RegionalDonorCoverage {
    fn eq(&self, other: &Self) -> bool {
        self.eye == other.eye
            && self.packet.generation() == other.packet.generation()
            && self.stock_needed == other.stock_needed
    }
}

impl ForestRuntime {
    pub(crate) fn forest_preparation_progress(&self, node: HlodNode) -> Option<Instant> {
        self.preparation_signals.nodes.get(&node)?.progress
    }

    pub(crate) fn forest_preparation_need(&self, node: HlodNode) -> Option<(u64, u64)> {
        let signal = self.preparation_signals.nodes.get(&node)?;
        (signal.updated.elapsed() < Duration::from_secs(2))
            .then_some(signal.need)
            .flatten()
    }

    pub(super) fn note_forest_preparation(&mut self, node: HlodNode, need: Option<(u64, u64)>) {
        self.preparation_signals.update(node, need);
    }

    pub(super) fn reset_preparation_signals(&mut self) {
        self.preparation_signals = PreparationSignals::default();
    }

    pub(super) fn take_source_preparation_need(&mut self) -> Option<u64> {
        let mut need = None;
        for (node, host) in self.source.preparation_signals.drain(..) {
            self.preparation_signals
                .update(node, host.map(|host| (0, host)));
            if let Some(host) = host {
                need = need.max(Some(host));
            }
        }
        need
    }

    pub(crate) fn active_cuts(&self) -> impl Iterator<Item = &ActiveForestCut> {
        self.active.values()
    }

    #[cfg(feature = "render-debug")]
    pub(crate) fn diagnostic_regional_bounds(
        &self,
        eye: Entity,
    ) -> impl Iterator<Item = (Entity, AssetId<Mesh>, u64, u32, u32, [[f32; 3]; 2])> + '_ {
        self.active
            .iter()
            .filter(move |(address, _)| address.eye == eye)
            .flat_map(|(_, active)| {
                active.cut.models().iter().filter_map(|model| {
                    let bounds = model.diagnostic_regional_bounds()?;
                    Some((
                        model.storage(),
                        model.binding_receipt().0,
                        active.packet.generation().get(),
                        model.indices_per_instance,
                        model.node.level().width_meters(),
                        bounds,
                    ))
                })
            })
    }

    pub(crate) fn outline_rows(
        &self,
        room: Entity,
        eye: Entity,
        position: [f32; 3],
        tag: u32,
        draws: &mut Vec<bevy::pbr::SelectionDepthDraw>,
    ) {
        let Ok(leaf) = HlodNode::from_world_xz(HlodLevel::Cell128, [position[0], position[2]]) else {
            return;
        };
        let mut node = Some(leaf);
        while let Some(root) = node {
            if let Some(active) = self.active.get(&Address { eye, root })
                && active.cut.scope().tier.room == room
            {
                for model in active.cut.models().iter().filter(|model| model.node.contains(leaf)) {
                    draws.extend(model.selected_rows(tag));
                }
            }
            node = root.parent();
        }
    }

    /// Capture the active color ownership for an Editor click. Packet generations
    /// and coverage changes invalidate a pending result, while advancing frame
    /// receipts of the same cut do not.
    pub(crate) fn placement_cut_snapshot(
        &self,
        room: Entity,
        camera: Entity,
    ) -> PlacementCutSnapshot {
        PlacementCutSnapshot(self.placement_cuts(room, camera).collect())
    }

    pub(crate) fn placement_cut_snapshot_is_current(
        &self,
        room: Entity,
        camera: Entity,
        snapshot: &PlacementCutSnapshot,
    ) -> bool {
        self.placement_cuts(room, camera)
            .eq(snapshot.0.iter().copied())
    }

    fn placement_cuts(&self, room: Entity, camera: Entity) -> impl Iterator<Item = PlacementCut> {
        // Address is ordered by camera first. Secondary color views and the
        // independent directional caster roster cannot affect this snapshot.
        let first = HlodNode::new(HlodLevel::Cell128, [i128::MIN; 2])
            .expect("the leaf grid spans all i128 coordinates");
        self.active
            .range(
                Address {
                    eye: camera,
                    root: first,
                }..,
            )
            .take_while(move |(address, _)| address.eye == camera)
            .filter_map(move |(address, active)| {
                if active.cut.scope().tier.room != room {
                    return None;
                }
                let packet = &active.packet;
                let coverage = if packet.is_authoritative_regional() {
                    packet
                        .coverage_frame()
                        .map(|_| PlacementCutCoverage::Regional)
                } else {
                    packet.completed_frontier().map(|(_, tier)| {
                        if packet.regional_product(tier).is_some() {
                            PlacementCutCoverage::Regional
                        } else {
                            PlacementCutCoverage::PerTree(tier)
                        }
                    })
                };
                Some(PlacementCut {
                    root: address.root,
                    generation: packet.generation(),
                    coverage,
                })
            })
    }

    /// Exact main-eye donor membership independently of current physical placement draws.
    pub(crate) fn regional_donor_cells(
        &self,
        eye: Entity,
        room: Entity,
        stream: &Stream,
    ) -> BTreeMap<[i128; 2], RegionalDonorCoverage> {
        self.active
            .values()
            .filter(|active| {
                let scope = active.cut.scope();
                scope.eye == eye
                    && scope.tier.room == room
                    && active.packet.is_authoritative_regional()
                    && active.coverage_frame().is_some()
                    && active.cut.current_source(stream)
            })
            .flat_map(|active| {
                active.cut.roster.packed_donor_coverage().filter_map(
                    |(cell, complete, coverage)| {
                        let parent = cell.parent();
                        let root = parent.and_then(HlodNode::parent);
                        active
                            .cut
                            .aliases
                            .iter()
                            .any(|model| {
                                (model.node == cell
                                    || Some(model.node) == parent
                                    || Some(model.node) == root)
                                    && model
                                        .regional_product()
                                        .is_some_and(|product| product.current())
                            })
                            .then(|| {
                                (
                                    cell.xz(),
                                    RegionalDonorCoverage {
                                        coverage,
                                        packet: active.packet.clone(),
                                        eye,
                                        complete,
                                        stock_needed: active.stock_needed
                                            || active.stock_cells.contains(&cell),
                                    },
                                )
                            })
                    },
                )
            })
            .collect()
    }

    pub(crate) fn startup_ready(&self, camera: Entity, room: Entity) -> bool {
        !self.startup_required || self.startup_ready == Some((camera, room))
    }

    /// Current regional nodes with renderer-validated coverage for this eye.
    pub(crate) fn submitted_regional_nodes(
        &self,
        eye: Entity,
        room: Entity,
        authority: [u8; 32],
        request: HlodRequest,
    ) -> impl Iterator<Item = HlodNode> + '_ {
        self.active
            .values()
            .filter(move |active| {
                let scope = active.cut.scope();
                scope.eye == eye
                    && scope.tier.room == room
                    && scope.tier.authority == authority
                    && scope.tier.request == request
                    && active.coverage_frame().is_some()
            })
            .flat_map(|active| {
                active.cut.models().iter().filter_map(|model| {
                    model
                        .regional_product()
                        .is_some_and(|product| product.current())
                        .then_some(model.node)
                })
            })
    }

    pub(super) fn applied(&self, scope: ForestFrontierScope) -> Option<&Arc<PreparedCut>> {
        self.active
            .get(&scope.into())
            .filter(|active| active.cut.scope() == scope)
            .map(|active| &active.cut)
    }

    pub(super) fn need_stock(&mut self, scope: ForestFrontierScope, needed: bool) {
        if let Some(active) = self.active.get_mut(&scope.into())
            && active.cut.scope() == scope
        {
            active.stock_needed = needed;
            active.stock_cells.clear();
        }
    }

    pub(super) fn need_stock_cells(
        &mut self,
        scope: ForestFrontierScope,
        cells: BTreeSet<HlodNode>,
    ) {
        if let Some(active) = self.active.get_mut(&scope.into())
            && active.cut.scope() == scope
        {
            active.stock_needed = false;
            active.stock_cells = cells;
        }
    }

    /// Stage only an incoming complete CPU/runtime frontier. On pending work
    /// the previous applied cut remains intact in its own independently pinned
    /// slot. Renew installed stock rosters before evaluating their physical handoff.
    pub(super) fn prepare_sources<'a>(
        &mut self,
        incoming: impl IntoIterator<Item = (&'a Arc<ForestFrontier<PreparedMember>>, bool)>,
        directional: &BTreeSet<HlodNode>,
        directional_groups: impl Iterator<Item = &'a Arc<directional::Group>> + Clone,
        shadow_leads: BTreeSet<HlodNode>,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
        windows: SourceWindows<'_>,
        phase: StreamingPhase,
    ) -> SourceProgress {
        let incoming: Vec<_> = incoming.into_iter().collect();
        let can_prepare_packed = stream.can_prepare_packed_forest_stock(tiers.source);
        let publication = (tiers.editor_sequence.is_none()
            && (windows.admitted.is_some() || windows.early.is_some())
            && stream.forest_coverage_source_current(
                tiers.room,
                tiers.source,
                tiers.authority,
                tiers.request,
            ))
        .then(|| SourcePublication {
            scope: tier_scope(tiers),
            // This is Stream's placement publication revision, also used by
            // ForestSourcePartition to retain its checked page-root roster.
            placement: stream.texture_binding_revision(),
            room: stream.room_revision(tiers.space),
            proof: self.source.revision(),
            packed: can_prepare_packed,
        });
        if let Some(settled) = &self.settled_sources
            && publication.as_ref() == Some(&settled.publication)
            && settled.matches_windows(&windows)
            && &settled.directional == directional
            && settled
                .retained_directional
                .iter()
                .map(Weak::as_ptr)
                .eq(directional_groups.clone().map(Arc::as_ptr))
            && settled.shadow_leads == shadow_leads
            && settled.incoming.len() == incoming.len()
            && settled.incoming.iter().zip(&incoming).all(
                |((proof, expected), (frontier, allow))| {
                    expected == allow && std::ptr::eq(proof.as_ptr(), Arc::as_ptr(frontier))
                },
            )
        {
            return SourceProgress::Complete;
        }
        self.settled_sources = None;

        let mut retained_directional = BTreeMap::new();
        for group in directional_groups.clone() {
            let roster = group.source();
            if roster.matches_window(tiers) && roster.current(stream, tiers.request) {
                self.source.share(roster);
                roster.retain_slabs(&mut retained_directional);
            }
        }

        let mut preferred = BTreeSet::new();
        let mut packed = BTreeSet::new();
        for &(frontier, allow_absent) in &incoming {
            if !same_tiers(frontier.scope(), tiers) {
                continue;
            }
            let Some(shape) = SourceShape::current(frontier, tiers) else {
                continue;
            };
            if allow_absent && can_prepare_packed && has_regional_models(frontier) {
                packed.extend(shape.requests());
            } else {
                preferred.extend(shape.requests());
            }
        }
        let mut requested = preferred.clone();
        requested.extend(directional.iter().copied());
        let mut installed = BTreeMap::new();
        for cut in self
            .active
            .values()
            .filter(|cut| same_tiers(cut.cut.scope(), tiers))
        {
            self.source.share(&cut.cut.roster);
            cut.cut.roster.retain_packed(&mut installed);
        }
        let progress = self.source.advance(
            &requested,
            &shadow_leads,
            &preferred,
            &packed,
            &installed,
            &retained_directional,
            tiers,
            stream,
            phase,
        );
        if matches!(progress, SourceProgress::Complete)
            && let Some(mut publication) = publication
        {
            publication.proof = self.source.revision();
            self.settled_sources = Some(SettledSources {
                publication,
                admitted: windows.admitted.map(ForestTierWindow::publication),
                early: windows.early.map(ForestTierWindow::publication),
                incoming: incoming
                    .into_iter()
                    .map(|(frontier, allow)| (Arc::downgrade(frontier), allow))
                    .collect(),
                directional: directional.clone(),
                retained_directional: directional_groups.map(Arc::downgrade).collect(),
                shadow_leads,
            });
        }
        progress
    }

    pub(super) fn compose(
        &self,
        incoming: Arc<ForestFrontier<PreparedMember>>,
        tiers: &CurrentForestTiers<'_>,
        basis: &CanonicalSlabs,
        stream: &Stream,
        allow_absent_stock: bool,
    ) -> Option<PreparedCut> {
        if !same_tiers(incoming.scope(), tiers) {
            return None;
        }
        let shape = SourceShape::current(&incoming, tiers)?;
        let roster = if allow_absent_stock && has_regional_models(&incoming) {
            self.source.regional_roster(&shape, basis, stream, tiers)?
        } else {
            self.source.roster(&shape, basis, stream, tiers.request)?
        };
        PreparedCut::compose(incoming, tiers, basis, roster)
    }

    pub(super) fn refresh_packed_stock(
        &self,
        old: &PreparedCut,
        basis: &CanonicalSlabs,
        stream: &Stream,
    ) -> Option<Arc<PreparedCut>> {
        let source = old.source.upgrade()?;
        let scope = old.scope().tier;
        if !stream.forest_coverage_source_current(
            scope.room,
            &source,
            scope.authority,
            scope.request,
        ) {
            return None;
        }
        let roster =
            self.source
                .refresh_packed_roster(&old.roster, basis, stream, scope.request)?;
        Some(Arc::new(PreparedCut {
            frontier: old.frontier.clone(),
            source: old.source.clone(),
            roster,
            aliases: old.aliases.clone(),
            cost: old.cost,
            regional: old.regional.clone(),
        }))
    }

    pub(super) fn admit_source(&mut self, completed: CompletedProof, stream: &Stream) -> bool {
        self.settled_sources = None;
        self.source.publish(completed, stream)
    }

    pub(super) fn nominate(&mut self, candidate: &PendingCut) {
        let scope = candidate.cut.scope();
        self.pending
            .insert(scope.into(), (scope, candidate.generation));
    }

    /// Record the render-world acknowledgement of this exact pending cut.
    /// Readiness alone never becomes applied hysteresis history.
    pub(super) fn apply(&mut self, submitted: SubmittedCut, stream: &Stream) -> bool {
        self.accept(
            submitted.cut,
            submitted.packet,
            submitted.generation,
            stream,
        )
    }

    pub(super) fn accept_authoritative(&mut self, pending: &PendingCut, stream: &Stream) -> bool {
        pending.packet.coverage_frame().is_some()
            && self.accept(
                pending.cut.clone(),
                pending.packet.clone(),
                pending.generation,
                stream,
            )
    }

    fn accept(
        &mut self,
        candidate: Arc<PreparedCut>,
        packet: StaticMeshPrimaryPacket,
        generation: NonZeroU64,
        stream: &Stream,
    ) -> bool {
        let scope = candidate.scope();
        let address = scope.into();
        if self.pending.get(&address) != Some(&(scope, generation)) || !candidate.current(stream) {
            return false;
        }
        self.pending.remove(&address);
        self.settled_sources = None;
        self.active.insert(
            address,
            ActiveForestCut {
                cut: candidate,
                packet,
                stock_needed: false,
                stock_cells: BTreeSet::new(),
            },
        );
        true
    }

    pub(super) fn retire(&mut self, scope: ForestFrontierScope) {
        let address = scope.into();
        if self
            .pending
            .get(&address)
            .is_some_and(|(pending, _)| *pending == scope)
        {
            self.pending.remove(&address);
        }
        if self
            .active
            .get(&address)
            .is_some_and(|active| active.cut.scope() == scope)
        {
            self.active.remove(&address);
            self.settled_sources = None;
        }
    }
}

fn has_regional_models(frontier: &ForestFrontier<PreparedMember>) -> bool {
    frontier.entries().iter().any(|entry| {
        matches!(entry, ForestFrontierEntry::Drawable(draw)
            if matches!(&*draw.token, PreparedMember::Proxy(models)
                if models.iter().any(|model| model.regional_product().is_some())))
    })
}

fn same_tiers(scope: ForestFrontierScope, tiers: &CurrentForestTiers<'_>) -> bool {
    scope.tier == tier_scope(tiers)
}

fn tier_scope(tiers: &CurrentForestTiers<'_>) -> ForestTierScope {
    ForestTierScope {
        room: tiers.room,
        authority: tiers.authority,
        request: tiers.request,
        geometry_manifest: tiers.geometry_manifest,
    }
}

pub(crate) struct PreparedCut {
    frontier: Arc<ForestFrontier<PreparedMember>>,
    source: Weak<PlacementPages>,
    roster: SourceRoster,
    aliases: Box<[Arc<Model>]>,
    cost: [PhaseCost; 2],
    regional: Option<RegionalCoverage>,
}

#[derive(Clone)]
struct RegionalCoverage {
    identity: [u8; 32],
    rows: Box<[StaticMeshCanonicalRows]>,
    source_rows: u64,
}

pub(super) struct PendingCut {
    cut: Arc<PreparedCut>,
    generation: NonZeroU64,
    pub(super) packet: StaticMeshPrimaryPacket,
}

pub(super) struct SubmittedCut {
    cut: Arc<PreparedCut>,
    packet: StaticMeshPrimaryPacket,
    generation: NonZeroU64,
    pub(super) phase_cost: [PhaseCost; 2],
    pub(super) canonical: Option<StaticMeshSubmittedCover>,
}

impl PendingCut {
    pub(super) fn cut(&self) -> &Arc<PreparedCut> {
        &self.cut
    }

    pub(super) fn observe(
        &self,
        render_eye: Entity,
        rows: &StaticMeshInstanceBuffers,
        steady: &StaticMeshPrimarySteady,
    ) -> Option<SubmittedCut> {
        let phase_cost = self.cut.submitted(&self.packet, render_eye, rows, steady)?;
        let canonical = if self.packet.is_authoritative_regional() {
            None
        } else {
            Some(steady.submitted_canonical_cover(render_eye, &self.packet, rows)?)
        };
        Some(SubmittedCut {
            cut: self.cut.clone(),
            packet: self.packet.clone(),
            generation: self.generation,
            phase_cost,
            canonical,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct PhaseCost {
    pub(super) commands: u32,
    pub(super) instances: u64,
    pub(super) indices: u64,
}

impl PhaseCost {
    fn add(&mut self, alias: &Model) -> Option<()> {
        self.commands = self.commands.checked_add(1)?;
        self.instances = self.instances.checked_add(u64::from(alias.rows))?;
        self.indices = self
            .indices
            .checked_add(u64::from(alias.rows) * u64::from(alias.indices_per_instance))?;
        Some(())
    }
}

impl PreparedCut {
    pub(super) fn color_cost(&self) -> [PhaseCost; 2] {
        self.cost
    }

    fn compose(
        frontier: Arc<ForestFrontier<PreparedMember>>,
        tiers: &CurrentForestTiers<'_>,
        basis: &CanonicalSlabs,
        roster: SourceRoster,
    ) -> Option<Self> {
        let mut aliases = Vec::new();
        let mut entities = BTreeSet::new();
        let mut cost = [PhaseCost::default(); 2];
        let mut total_rows = 0u64;
        let mut regional_rows = 0u64;
        let mut regional = None;
        let mut proxies = Vec::new();
        for entry in frontier.entries() {
            let ForestFrontierEntry::Drawable(member) = entry else {
                continue;
            };
            if member.scope != frontier.scope() {
                return None;
            }
            match (member.member.kind, &*member.token) {
                (ForestFrontierKind::Source, PreparedMember::Source) => {}
                (
                    ForestFrontierKind::Proxy | ForestFrontierKind::Regional,
                    PreparedMember::Proxy(models),
                ) => {
                    let node = member.member.node;
                    let source_rows = source::member_rows(tiers, node)?;
                    let mut product = None;
                    let mut rows = 0u64;
                    for model in models {
                        if model.node != node
                            || model.eye != frontier.scope().eye
                            || !entities.insert(model.representative)
                            || roster.stock.binary_search(&model.representative).is_ok()
                        {
                            return None;
                        }
                        let phase = model.deferred_phase().checked_sub(2)?;
                        cost.get_mut(phase)?.add(model)?;
                        rows = rows.checked_add(u64::from(model.rows))?;
                        if let Some(current) = model.regional_product() {
                            if models.len() != 1 || !current.current() {
                                return None;
                            }
                            product = Some(current.draws.clone());
                            regional
                                .get_or_insert_with(|| {
                                    blake3::Hasher::new_derive_key("mundus regional visual cut v1")
                                })
                                .update(&current.identity);
                            if u64::from(current.source_rows) != source_rows {
                                return None;
                            }
                            regional_rows = regional_rows.checked_add(source_rows)?;
                        }
                        aliases.push(model.clone());
                    }
                    if rows == 0 || (product.is_none() && rows != source_rows) {
                        return None;
                    }
                    total_rows = total_rows.checked_add(source_rows)?;
                    proxies.push((node, product));
                }
                _ => return None,
            }
        }
        let regional = if let Some(identity) = regional {
            let rows = proxies
                .into_iter()
                .map(|(node, product)| {
                    if let Some(draws) = product {
                        let plan = tiers.plans.get(&node)?;
                        let mut ranges = Vec::new();
                        for &draw in draws.iter() {
                            for run in &plan.draws().get(draw)?.runs {
                                ranges.push((
                                    plan.slabs().get(usize::from(run.slab))?,
                                    run.rows.clone(),
                                ));
                            }
                        }
                        basis.rows(ranges)
                    } else {
                        source::member_mapping(tiers, basis, node)
                    }
                })
                .collect::<Option<Box<[_]>>>()?;
            Some(RegionalCoverage {
                identity: *identity.finalize().as_bytes(),
                rows,
                source_rows: regional_rows,
            })
        } else {
            None
        };
        (total_rows == roster.covered_rows).then(|| Self {
            frontier,
            source: Arc::downgrade(tiers.source),
            roster,
            aliases: aliases.into_boxed_slice(),
            cost,
            regional,
        })
    }

    pub(crate) fn scope(&self) -> ForestFrontierScope {
        self.frontier.scope()
    }

    pub(super) fn frontier(&self) -> &ForestFrontier<PreparedMember> {
        &self.frontier
    }

    pub(super) fn stock(&self) -> &[Entity] {
        &self.roster.stock
    }

    pub(super) fn residual(&self) -> &[Entity] {
        &self.roster.residual
    }

    pub(super) fn delta(&self, outgoing: &Self) -> Option<SourceDelta> {
        if self.scope() != outgoing.scope() {
            return None;
        }
        self.roster.delta(&outgoing.roster)
    }

    pub(super) fn regional_stock_delta(
        &self,
        outgoing: &Self,
    ) -> Option<source::RegionalStockDelta> {
        if self.scope() != outgoing.scope() || !Weak::ptr_eq(&self.source, &outgoing.source) {
            return None;
        }
        self.roster.regional_delta(&outgoing.roster)
    }

    pub(super) fn same_stock_routing(&self, other: &Self) -> bool {
        self.scope() == other.scope()
            && Weak::ptr_eq(&self.source, &other.source)
            && self.stock() == other.stock()
            && self.roster.same_canonical_cover(&other.roster)
    }

    pub(super) fn released_donor_cells(&self, next: &Self) -> BTreeSet<HlodNode> {
        self.roster.released_cells(&next.roster)
    }

    pub(super) fn routed_packed_roots(
        &self,
    ) -> impl Iterator<Item = (PlacementPageId, Entity)> + '_ {
        self.roster.routed_packed_roots()
    }

    pub(super) fn aliases(&self) -> impl Iterator<Item = Entity> + '_ {
        self.aliases.iter().map(|model| model.representative)
    }

    pub(super) fn models(&self) -> &[Arc<Model>] {
        &self.aliases
    }

    pub(super) fn is_regional(&self) -> bool {
        self.regional.is_some()
    }

    fn same_models(&self, next: &ForestFrontier<PreparedMember>) -> bool {
        let aliases = next.entries().iter().flat_map(|entry| {
            let ForestFrontierEntry::Drawable(draw) = entry else {
                return [].iter();
            };
            match draw.token.as_ref() {
                PreparedMember::Source => [].iter(),
                PreparedMember::Proxy(models) => models.iter(),
            }
        });
        self.aliases
            .iter()
            .map(|model| model.representative)
            .eq(aliases.map(|model| model.representative))
    }

    fn covered_rows(&self) -> u64 {
        self.roster.covered_rows
    }

    fn regional_rows(&self) -> u64 {
        self.regional
            .as_ref()
            .map_or(0, |coverage| coverage.source_rows)
    }

    fn stock_rows(&self) -> u64 {
        self.roster.stock_rows()
    }

    pub(crate) fn current(&self, stream: &Stream) -> bool {
        self.current_source(stream) && self.roster.current(stream, self.scope().tier.request)
    }

    fn retains_routed_stock(&self, stream: &Stream, incumbent: NonZeroU64) -> bool {
        self.current_source(stream)
            && self
                .roster
                .retains_routed_stock(stream, self.scope().tier.request, incumbent)
    }

    fn current_source(&self, stream: &Stream) -> bool {
        let Some(source) = self.source.upgrade() else {
            return false;
        };
        let scope = self.scope().tier;
        stream.forest_coverage_source_current(scope.room, &source, scope.authority, scope.request)
    }

    fn source_sections(
        &self,
    ) -> impl Iterator<Item = crate::stream::forest_projection::scoped::ScopedForestSection<'_>>
    {
        self.roster.source_sections()
    }

    pub(crate) fn proxy_meshes_current(&self, geometry: &MeshStream) -> bool {
        self.aliases
            .iter()
            .all(|model| model.mesh_current(geometry))
    }

    pub(crate) fn proxy_bindings_current(
        &self,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> bool {
        self.aliases.iter().all(|model| {
            model
                .confirmed_image(geometry, textures, materials)
                .is_some()
        })
    }

    /// Source-only selections return no replacement packet. The stable owner
    /// restores its complete original roster through the renderer's stock path.
    pub(super) fn packet(
        self: &Arc<Self>,
        generation: NonZeroU64,
        authoritative: bool,
    ) -> Option<PendingCut> {
        if authoritative {
            let regional = self.regional.as_ref()?;
            let bindings = self
                .aliases
                .iter()
                .map(|model| model.regional_binding())
                .collect::<Option<Vec<_>>>()?;
            let packet = StaticMeshPrimaryPacket::new_authoritative_regional(
                generation,
                self.roster.covered.iter().copied().map(Into::into),
                regional.identity,
                self.roster.canonical_rows(),
                &regional.rows,
                bindings,
            )?;
            return Some(PendingCut {
                cut: self.clone(),
                generation,
                packet,
            });
        }
        let packet = StaticMeshPrimaryPacket::new(
            generation,
            self.roster.covered.iter().copied().map(Into::into),
            self.aliases().map(Into::into),
        )?
        .with_stock_roster(self.roster.canonical_stock()?)?;
        let packet = if let Some(regional) = &self.regional {
            let bindings = self
                .aliases
                .iter()
                .map(|model| model.regional_binding())
                .collect::<Option<Vec<_>>>()?;
            packet.with_regional_coverage(
                StaticMeshRangeFrontier::Parent,
                regional.identity,
                &regional.rows,
                bindings,
            )?
        } else {
            packet
        };
        Some(PendingCut {
            cut: self.clone(),
            generation,
            packet,
        })
    }

    pub(super) fn sources_are_deferred(&self, materials: &Assets<StandardMaterial>) -> bool {
        self.roster.source_materials().all(|id| {
            materials.get(id).is_some_and(|material| {
                material.opaque_render_method == OpaqueRendererMethod::Deferred
                    && matches!(material.alpha_mode, AlphaMode::Opaque | AlphaMode::Mask(_))
            })
        })
    }

    /// Transition audit only. The accepted path keeps its page tokens and
    /// takes no fresh walk over the root's original draw roster.
    pub(super) fn source_inputs(&self, stream: &Stream) -> Option<Vec<ForestSourceDraw>> {
        self.roster.source_inputs(stream, self.scope().tier.request)
    }

    fn stock_ready_for_view(
        &self,
        stream: &Stream,
        frustum: &bevy::camera::primitives::Frustum,
    ) -> bool {
        self.roster
            .stock_ready_for_view(stream, self.scope().tier.request, frustum)
    }

    fn submitted(
        &self,
        packet: &StaticMeshPrimaryPacket,
        render_eye: Entity,
        rows: &StaticMeshInstanceBuffers,
        steady: &StaticMeshPrimarySteady,
    ) -> Option<[PhaseCost; 2]> {
        let source = rows.primary_source_receipt(render_eye, packet)?;
        if source.draws != [0; 6] || self.aliases.is_empty() {
            return None;
        }
        self.alias_phase_cost(render_eye, steady, packet.is_authoritative_regional())
    }

    fn alias_receipt(
        &self,
        render_eye: Entity,
        steady: &StaticMeshPrimarySteady,
    ) -> Option<[PhaseCost; 2]> {
        self.alias_phase_cost(render_eye, steady, false)
    }

    fn alias_phase_cost(
        &self,
        render_eye: Entity,
        steady: &StaticMeshPrimarySteady,
        allow_culled: bool,
    ) -> Option<[PhaseCost; 2]> {
        let mut observed = [PhaseCost::default(); 2];
        for model in &self.aliases {
            let proof = steady.receipt(render_eye, model.representative.into())?;
            if allow_culled && proof.draws == [0; 6] {
                continue;
            }
            let phase = model.deferred_phase();
            let expected = u64::from(model.rows) * u64::from(model.indices_per_instance);
            if proof.draws.iter().sum::<u32>() != 1
                || proof.draws[phase] != 1
                || proof.masks[phase] != 16
                || proof.index_references[phase] != expected
            {
                return None;
            }
            observed[phase - 2].add(model)?;
        }
        (if allow_culled {
            observed.iter().any(|phase| phase.commands != 0)
        } else {
            observed == self.cost
        })
        .then_some(observed)
    }
}
