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
};

use bevy::{
    pbr::{
        StaticMeshCanonicalRows, StaticMeshInstanceBuffers, StaticMeshPrimaryPacket,
        StaticMeshPrimarySteady, StaticMeshRangeFrontier, StaticMeshStockRoster,
        StaticMeshSubmittedCover,
    },
    prelude::*,
};
use mundus_world::{
    PlacementPages,
    hlod::{HlodNode, HlodRequest},
};

use crate::{
    forest_spatial::ForestTierScope,
    forest_tier_startup::CurrentForestTiers,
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
}

pub(crate) struct ActiveForestCut {
    cut: Arc<PreparedCut>,
    packet: StaticMeshPrimaryPacket,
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
}

impl ForestRuntime {
    pub(crate) fn active_cuts(&self) -> impl Iterator<Item = &ActiveForestCut> {
        self.active.values()
    }
    /// Exact regional nodes whose current physical packet has submitted for this eye.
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
                    && active.completed_frame().is_some()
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

    /// Stage only an incoming complete CPU/runtime frontier. On pending work
    /// the previous applied cut remains intact in its own independently pinned
    /// slot. The caller can advance a union of demand one proof at a time.
    pub(super) fn prepare_sources<'a>(
        &mut self,
        incoming: impl IntoIterator<Item = &'a ForestFrontier<PreparedMember>>,
        directional: impl IntoIterator<Item = HlodNode>,
        shadow_leads: BTreeSet<HlodNode>,
        tiers: &CurrentForestTiers<'_>,
        stream: &Stream,
    ) -> SourceProgress {
        let mut preferred = BTreeSet::new();
        for frontier in incoming {
            if !same_tiers(frontier.scope(), tiers) {
                continue;
            }
            let Some(shape) = SourceShape::current(frontier, tiers) else {
                continue;
            };
            preferred.extend(shape.requests());
        }
        let mut requested = preferred.clone();
        requested.extend(directional);
        if !requested.is_empty() {
            for cut in self.active.values() {
                self.source.share(&cut.cut.roster);
            }
        }
        self.source
            .advance(&requested, &shadow_leads, &preferred, tiers, stream)
    }

    pub(super) fn compose(
        &self,
        incoming: Arc<ForestFrontier<PreparedMember>>,
        tiers: &CurrentForestTiers<'_>,
        basis: &CanonicalSlabs,
        stream: &Stream,
    ) -> Option<PreparedCut> {
        if !same_tiers(incoming.scope(), tiers) {
            return None;
        }
        let shape = SourceShape::current(&incoming, tiers)?;
        let roster = self.source.roster(&shape, basis, stream, tiers.request)?;
        let stock_witness = roster.canonical_stock()?;
        PreparedCut::compose(incoming, tiers, basis, roster, stock_witness)
    }

    pub(super) fn admit_source(&mut self, completed: CompletedProof, stream: &mut Stream) -> bool {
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
        let candidate = submitted.cut;
        let scope = candidate.scope();
        let address = scope.into();
        if self.pending.get(&address) != Some(&(scope, submitted.generation))
            || !candidate.current(stream)
        {
            return false;
        }
        self.pending.remove(&address);
        self.active.insert(
            address,
            ActiveForestCut {
                cut: candidate,
                packet: submitted.packet,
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
        }
    }
}

fn same_tiers(scope: ForestFrontierScope, tiers: &CurrentForestTiers<'_>) -> bool {
    scope.tier
        == ForestTierScope {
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
    stock_witness: StaticMeshStockRoster,
    aliases: Box<[Arc<Model>]>,
    cost: [PhaseCost; 2],
    regional: Option<RegionalCoverage>,
}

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
    pub(super) canonical: StaticMeshSubmittedCover,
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
        let canonical = steady.submitted_canonical_cover(render_eye, &self.packet, rows)?;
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
        stock_witness: StaticMeshStockRoster,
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
                (ForestFrontierKind::Proxy, PreparedMember::Proxy(models)) => {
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
            stock_witness,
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

    pub(crate) fn current(&self, stream: &Stream) -> bool {
        let Some(source) = self.source.upgrade() else {
            return false;
        };
        let scope = self.scope().tier;
        stream.forest_coverage_source_current(scope.room, &source, scope.authority, scope.request)
            && self.roster.current(stream, scope.request)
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
    pub(super) fn packet(self: &Arc<Self>, generation: NonZeroU64) -> Option<PendingCut> {
        let packet = StaticMeshPrimaryPacket::new(
            generation,
            self.roster.covered.iter().copied().map(Into::into),
            self.aliases().map(Into::into),
        )?
        .with_stock_roster(self.stock_witness.clone())?;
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

    /// Transition audit only. The accepted path keeps its page tokens and
    /// takes no fresh walk over the root's original draw roster.
    pub(super) fn source_inputs(&self, stream: &Stream) -> Option<Vec<ForestSourceDraw>> {
        self.roster.source_inputs(stream, self.scope().tier.request)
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
        self.alias_receipt(render_eye, steady)
    }

    fn alias_receipt(
        &self,
        render_eye: Entity,
        steady: &StaticMeshPrimarySteady,
    ) -> Option<[PhaseCost; 2]> {
        let mut observed = [PhaseCost::default(); 2];
        for model in &self.aliases {
            let proof = steady.receipt(render_eye, model.representative.into())?;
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
        (observed == self.cost).then_some(observed)
    }
}
