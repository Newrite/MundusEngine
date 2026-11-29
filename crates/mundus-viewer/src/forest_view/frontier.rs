//! Pure coverage selection for one stable 1024 m forest scope and one eye.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bevy::prelude::Entity;
use mundus_world::hlod::node_packet::NodeChildMembership;
use mundus_world::hlod::selection::{
    HlodCoverage, HlodCoverageReadiness, HlodCoverageReceipt, HlodDistance, HlodDistanceBands,
};
use mundus_world::hlod::{HlodLevel, HlodNode};
use mundus_world::{Bounds, WorldError};

use crate::config::forest_lod::RegionalLodBands;
use crate::forest_spatial::ForestTierScope;
use crate::forest_tier_startup::CurrentForestTiers;
use crate::forest_tier_startup::visual::eligible_regional_color_distance;

/// The stable renderer ownership address is (eye, root). The tier stamp fences
/// all geometry and ordinary source receipts used at that address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ForestFrontierScope {
    pub(crate) eye: Entity,
    pub(crate) root: HlodNode,
    pub(crate) tier: ForestTierScope,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ForestFrontierKind {
    Proxy,
    Regional,
    Source,
}

impl ForestFrontierKind {
    pub(crate) fn is_proxy(self) -> bool {
        self != Self::Source
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ForestFrontierMember {
    pub(crate) node: HlodNode,
    pub(crate) kind: ForestFrontierKind,
}

pub(crate) struct ForestFrontierReady<T> {
    pub(crate) scope: ForestFrontierScope,
    pub(crate) member: ForestFrontierMember,
    /// The consumer's current complete draw/source certificate for this node.
    pub(crate) token: Arc<T>,
}

pub(crate) enum ForestFrontierEntry<T> {
    Drawable(ForestFrontierReady<T>),
    Empty(HlodNode),
    /// Keep this unprepared subtree in the ordinary renderer. Its membership
    /// and readiness do not authorize any source suppression.
    Ordinary(HlodNode),
}

impl<T> ForestFrontierEntry<T> {
    fn node(&self) -> HlodNode {
        match self {
            Self::Drawable(draw) => draw.member.node,
            Self::Empty(node) | Self::Ordinary(node) => *node,
        }
    }
}

/// Exactly one nonoverlapping representation per descendant leaf. A coarse
/// entry terminates traversal. A source entry spans a complete 128 m leaf.
pub(crate) struct ForestFrontier<T> {
    scope: ForestFrontierScope,
    entries: Box<[ForestFrontierEntry<T>]>,
    coarse_fallbacks: BTreeSet<HlodNode>,
}

impl<T> ForestFrontier<T> {
    pub(crate) fn scope(&self) -> ForestFrontierScope {
        self.scope
    }

    pub(crate) fn entries(&self) -> &[ForestFrontierEntry<T>] {
        &self.entries
    }

    pub(in crate::forest_view) fn is_coarse_fallback(&self, node: HlodNode) -> bool {
        self.coarse_fallbacks.contains(&node)
    }

    pub(crate) fn same_members(&self, other: &Self) -> bool {
        self.scope == other.scope && same_members(&self.entries, &other.entries)
    }

    pub(crate) fn same_proxies(&self, other: &Self) -> bool {
        fn proxies<T>(cut: &ForestFrontier<T>) -> impl Iterator<Item = ForestFrontierMember> + '_ {
            cut.entries.iter().filter_map(|entry| match entry {
                ForestFrontierEntry::Drawable(draw) if draw.member.kind.is_proxy() => {
                    Some(draw.member)
                }
                _ => None,
            })
        }
        self.scope == other.scope && proxies(self).eq(proxies(other))
    }
}

pub(crate) enum ForestFrontierDecision<T> {
    /// Revalidate the current coverage at application and swap the entire cut.
    Apply(ForestFrontier<T>),
    /// The exact previous cut is still drawable and remains applied.
    Retain,
    /// No complete current receipt. Keep or recover the ordinary renderer path.
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ForestPreparation {
    /// Request exact per-leaf membership and bounds from this canonical slab.
    Slab,
    Proxy,
    Regional,
    Source,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ForestPreparationIntent {
    Current,
    Prefetch,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ForestFrontierDemand {
    pub(crate) node: HlodNode,
    pub(crate) preparation: ForestPreparation,
    pub(crate) intent: ForestPreparationIntent,
    /// Unknown slabs have an address but lack authenticated group bounds.
    pub(crate) bounds: Option<Bounds>,
}

#[cfg(test)]
impl ForestFrontierDemand {
    /// The ordinary source stream handles source demand. The tier cooker owns
    /// proxy data and canonical slabs, with 128 m proxy poses stored in the parent.
    pub(crate) fn cook_node(&self) -> Option<HlodNode> {
        match self.preparation {
            ForestPreparation::Slab => Some(self.node),
            ForestPreparation::Source => None,
            ForestPreparation::Proxy if self.node.level() == HlodLevel::Cell128 => {
                self.node.parent()
            }
            ForestPreparation::Proxy | ForestPreparation::Regional => Some(self.node),
        }
    }
}

pub(crate) struct ForestFrontierSelection<T> {
    pub(crate) decision: ForestFrontierDecision<T>,
    /// Current requests precede advisory prefetch.
    pub(crate) demand: Vec<ForestFrontierDemand>,
}

/// Desired main color selection in one current canonical scope. Ready fallback
/// draws never participate in its hysteresis.
#[derive(Default)]
pub(super) struct ForestColorIntent {
    scope: Option<ForestFrontierScope>,
    spatial_proxy: BTreeSet<HlodNode>,
    members: BTreeSet<ForestFrontierMember>,
}

impl ForestColorIntent {
    pub(super) fn wants_regional(&self, node: HlodNode) -> bool {
        self.members.contains(&ForestFrontierMember {
            node,
            kind: ForestFrontierKind::Regional,
        })
    }

    pub(super) fn members(&self) -> impl Iterator<Item = ForestFrontierMember> + '_ {
        self.members.iter().copied()
    }
}

struct ColorSelection<'a> {
    regional: RegionalLodBands,
    previous: Option<&'a ForestColorIntent>,
    next: ForestColorIntent,
}

#[derive(Clone, Copy)]
enum Footprint {
    Occupied(Bounds),
    Empty,
    Unknown,
}

/// Rebuild on a new authenticated CPU window. The snapshot walks at most 16
/// canonical slabs and their bucket bounds once and never reads pose rows.
pub(crate) struct ForestFrontierFootprints {
    root: HlodNode,
    tier: ForestTierScope,
    nodes: BTreeMap<HlodNode, Footprint>,
}

impl ForestFrontierFootprints {
    pub(super) fn scope_for(&self, eye: Entity) -> ForestFrontierScope {
        ForestFrontierScope {
            eye,
            root: self.root,
            tier: self.tier,
        }
    }

    #[cfg(test)]
    pub(super) fn allows_coarse_fallback(
        &self,
        node: HlodNode,
        position: [f32; 3],
        bands: HlodDistanceBands,
    ) -> bool {
        match self.footprint(node) {
            Footprint::Occupied(bounds) => allows_coarse_fallback(node, position, bounds, bands),
            Footprint::Empty | Footprint::Unknown => true,
        }
    }

    pub(crate) fn from_tiers(
        root: HlodNode,
        tiers: &CurrentForestTiers<'_>,
        prior: Option<&Self>,
    ) -> Result<Self, WorldError> {
        if root.level() != HlodLevel::Cell1024 {
            return Err(WorldError::Invalid(
                "forest frontier ownership requires a 1024 m root".into(),
            ));
        }
        let tier = ForestTierScope {
            room: tiers.room,
            authority: tiers.authority,
            request: tiers.request,
            geometry_manifest: tiers.geometry_manifest,
        };
        let mut snapshot = Self {
            root,
            tier,
            nodes: prior
                .filter(|prior| prior.root == root && prior.tier == tier)
                .map_or_else(BTreeMap::new, |prior| prior.nodes.clone()),
        };
        snapshot.read(root, tiers)?;
        Ok(snapshot)
    }

    fn read(
        &mut self,
        node: HlodNode,
        tiers: &CurrentForestTiers<'_>,
    ) -> Result<Footprint, WorldError> {
        let children = node.children().expect("slab or coarse node");
        let footprints = if node.level() == HlodLevel::Cell256 {
            let Some(slab) = tiers.slabs.get(&node) else {
                return Ok(self.footprint(node));
            };
            let packet = slab.packet();
            if packet.parent() != node
                || slab.receipt().cell != node.xz()
                || !packet.matches_request(tiers.request)
                || packet.members().len() != slab.receipt().rows as usize
            {
                return Err(WorldError::Invalid(
                    "forest frontier slab is foreign or stale".into(),
                ));
            }
            let mut footprints = [Footprint::Unknown; 4];
            for (ordinal, child) in children.into_iter().enumerate() {
                let receipt = &packet.children()[ordinal];
                let bounds = packet
                    .buckets()
                    .iter()
                    .filter_map(|bucket| bucket.children[ordinal].bounds)
                    .reduce(union_bounds);
                let footprint = match (receipt.membership, bounds) {
                    (NodeChildMembership::Empty, None) => Footprint::Empty,
                    (NodeChildMembership::Members { .. }, Some(bounds)) => {
                        Footprint::Occupied(bounds)
                    }
                    _ => {
                        return Err(WorldError::Invalid(
                            "forest frontier leaf bounds disagree with its membership".into(),
                        ));
                    }
                };
                if receipt.node != child {
                    return Err(WorldError::Invalid(
                        "forest frontier contains a foreign leaf".into(),
                    ));
                }
                footprints[ordinal] = footprint;
                self.nodes.insert(child, footprint);
            }
            footprints
        } else {
            [
                self.read(children[0], tiers)?,
                self.read(children[1], tiers)?,
                self.read(children[2], tiers)?,
                self.read(children[3], tiers)?,
            ]
        };
        let footprint = roll_up(footprints);
        self.nodes.insert(node, footprint);
        Ok(footprint)
    }

    fn footprint(&self, node: HlodNode) -> Footprint {
        self.nodes.get(&node).copied().unwrap_or(Footprint::Unknown)
    }

    pub(super) fn bounds(&self, node: HlodNode) -> Option<Bounds> {
        match self.footprint(node) {
            Footprint::Occupied(bounds) => Some(bounds),
            _ => None,
        }
    }

    /// Choose a whole replacement against current complete renderer receipts.
    /// The caller pins the last applied cut and checks drawable tokens against
    /// actual residency. An old cut remains legal while another CPU window is
    /// incomplete as long as the authority and its tokens still match.
    #[cfg(test)]
    fn select<T>(
        &self,
        eye_position: [f32; 3],
        bands: HlodDistanceBands,
        previous: Option<&ForestFrontier<T>>,
        current: impl FnMut(&ForestFrontierReady<T>) -> bool,
        prepare: impl FnMut(ForestFrontierScope, ForestFrontierMember) -> Option<ForestFrontierReady<T>>,
    ) -> Result<ForestFrontierSelection<T>, WorldError> {
        self.select_inner(
            self.scope_for(Entity::PLACEHOLDER),
            eye_position,
            bands,
            previous,
            current,
            prepare,
            false,
            None,
            false,
            |_| true,
            None,
        )
    }

    /// Useful ready subtrees can acquire scoped replacement while unknown or
    /// independently pending siblings stay untouched in ordinary stock.
    pub(crate) fn select_with_ordinary<T>(
        &self,
        eye: Entity,
        eye_position: [f32; 3],
        bands: HlodDistanceBands,
        previous: Option<&ForestFrontier<T>>,
        current: impl FnMut(&ForestFrontierReady<T>) -> bool,
        prepare: impl FnMut(ForestFrontierScope, ForestFrontierMember) -> Option<ForestFrontierReady<T>>,
        coarse_first: bool,
    ) -> Result<ForestFrontierSelection<T>, WorldError> {
        self.select_inner(
            self.scope_for(eye),
            eye_position,
            bands,
            previous,
            current,
            prepare,
            true,
            None,
            coarse_first,
            |_| true,
            None,
        )
    }

    pub(super) fn select_main_color<T>(
        &self,
        eye: Entity,
        eye_position: [f32; 3],
        bands: HlodDistanceBands,
        regional: RegionalLodBands,
        intent: &mut ForestColorIntent,
        previous: Option<&ForestFrontier<T>>,
        current: impl FnMut(&ForestFrontierReady<T>) -> bool,
        prepare: impl FnMut(ForestFrontierScope, ForestFrontierMember) -> Option<ForestFrontierReady<T>>,
    ) -> Result<ForestFrontierSelection<T>, WorldError> {
        self.select_inner(
            self.scope_for(eye),
            eye_position,
            bands,
            previous,
            current,
            prepare,
            true,
            None,
            true,
            |_| true,
            Some((regional, intent)),
        )
    }

    /// Use the same authenticated footprints for another physical eye and its
    /// caster domain. Out-of-domain branches remain in the renderer's ordinary path.
    pub(super) fn select_directional<T>(
        &self,
        eye: Entity,
        eye_position: [f32; 3],
        bands: HlodDistanceBands,
        previous: Option<&ForestFrontier<T>>,
        current: impl FnMut(&ForestFrontierReady<T>) -> bool,
        prepare: impl FnMut(ForestFrontierScope, ForestFrontierMember) -> Option<ForestFrontierReady<T>>,
        max_proxy: HlodLevel,
        visible: impl FnMut(Bounds) -> bool,
    ) -> Result<ForestFrontierSelection<T>, WorldError> {
        let scope = self.scope_for(eye);
        self.select_inner(
            scope,
            eye_position,
            bands,
            previous,
            current,
            prepare,
            true,
            Some(max_proxy),
            false,
            visible,
            None,
        )
    }

    fn select_inner<T>(
        &self,
        scope: ForestFrontierScope,
        eye_position: [f32; 3],
        bands: HlodDistanceBands,
        previous: Option<&ForestFrontier<T>>,
        mut current: impl FnMut(&ForestFrontierReady<T>) -> bool,
        prepare: impl FnMut(ForestFrontierScope, ForestFrontierMember) -> Option<ForestFrontierReady<T>>,
        allow_ordinary: bool,
        directional_max: Option<HlodLevel>,
        coarse_first: bool,
        visible: impl FnMut(Bounds) -> bool,
        color: Option<(RegionalLodBands, &mut ForestColorIntent)>,
    ) -> Result<ForestFrontierSelection<T>, WorldError> {
        if !eye_position.into_iter().all(f32::is_finite) {
            return Err(WorldError::Invalid(
                "invalid forest frontier eye position".into(),
            ));
        }
        let previous = previous.filter(|prior| prior.scope == scope);
        let previous_draws = previous
            .into_iter()
            .flat_map(|prior| prior.entries.iter())
            .filter_map(|entry| match entry {
                ForestFrontierEntry::Drawable(draw) => Some((draw.member, draw)),
                ForestFrontierEntry::Empty(_) | ForestFrontierEntry::Ordinary(_) => None,
            })
            .collect::<BTreeMap<_, _>>();
        let retain = previous.is_some() && previous_draws.values().all(|draw| current(draw));
        let mut solver = Solver {
            footprints: self,
            scope,
            eye_position,
            bands,
            has_outgoing: retain,
            allow_ordinary,
            directional_max,
            coarse_first,
            color: color.as_ref().map(|(regional, history)| ColorSelection {
                regional: *regional,
                previous: (history.scope == Some(scope)).then_some(&**history),
                next: ForestColorIntent {
                    scope: Some(scope),
                    ..Default::default()
                },
            }),
            previous,
            previous_draws,
            prepare,
            visible,
            entries: Vec::new(),
            coarse_fallbacks: BTreeSet::new(),
            demand: BTreeMap::new(),
        };
        let result = solver.cover(scope.root, true)?;
        let decision = if retain
            && (!result.complete
                || (directional_max.is_none() && !coarse_first && !result.preferred)
                || previous.is_some_and(|prior| {
                    prior.coarse_fallbacks == solver.coarse_fallbacks
                        && same_members(&prior.entries, &solver.entries)
                })) {
            ForestFrontierDecision::Retain
        } else if result.complete {
            ForestFrontierDecision::Apply(ForestFrontier {
                scope,
                entries: solver.entries.into_boxed_slice(),
                coarse_fallbacks: solver.coarse_fallbacks,
            })
        } else {
            ForestFrontierDecision::Unavailable
        };
        let mut demand: Vec<_> = solver.demand.into_values().collect();
        demand.sort_unstable_by_key(|entry| (entry.intent, entry.node, entry.preparation));
        if let Some(next) = solver.color.map(|color| color.next)
            && let Some((_, history)) = color
        {
            *history = next;
        }
        Ok(ForestFrontierSelection { decision, demand })
    }
}

fn roll_up(children: [Footprint; 4]) -> Footprint {
    let mut bounds = None;
    for child in children {
        match child {
            Footprint::Occupied(child) => {
                bounds = Some(bounds.map_or(child, |a| union_bounds(a, child)))
            }
            Footprint::Empty => {}
            Footprint::Unknown => return Footprint::Unknown,
        }
    }
    bounds.map_or(Footprint::Empty, Footprint::Occupied)
}

fn union_bounds(a: Bounds, b: Bounds) -> Bounds {
    Bounds {
        min: std::array::from_fn(|axis| a.min[axis].min(b.min[axis])),
        max: std::array::from_fn(|axis| a.max[axis].max(b.max[axis])),
    }
}

fn same_members<T>(a: &[ForestFrontierEntry<T>], b: &[ForestFrontierEntry<T>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| match (a, b) {
            (ForestFrontierEntry::Drawable(a), ForestFrontierEntry::Drawable(b)) => {
                a.member == b.member
            }
            (ForestFrontierEntry::Empty(a), ForestFrontierEntry::Empty(b)) => a == b,
            (ForestFrontierEntry::Ordinary(a), ForestFrontierEntry::Ordinary(b)) => a == b,
            _ => false,
        })
}

fn contains(ancestor: HlodNode, mut node: HlodNode) -> bool {
    while node.level() < ancestor.level() {
        let Some(parent) = node.parent() else {
            return false;
        };
        node = parent;
    }
    ancestor == node
}

struct Solver<'a, T, F, V> {
    footprints: &'a ForestFrontierFootprints,
    scope: ForestFrontierScope,
    eye_position: [f32; 3],
    bands: HlodDistanceBands,
    has_outgoing: bool,
    allow_ordinary: bool,
    directional_max: Option<HlodLevel>,
    coarse_first: bool,
    color: Option<ColorSelection<'a>>,
    previous: Option<&'a ForestFrontier<T>>,
    previous_draws: BTreeMap<ForestFrontierMember, &'a ForestFrontierReady<T>>,
    prepare: F,
    visible: V,
    entries: Vec<ForestFrontierEntry<T>>,
    coarse_fallbacks: BTreeSet<HlodNode>,
    demand: BTreeMap<(HlodNode, ForestPreparation), ForestFrontierDemand>,
}

#[derive(Clone, Copy)]
struct Coverage {
    complete: bool,
    preferred: bool,
}

impl Coverage {
    const READY: Self = Self {
        complete: true,
        preferred: true,
    };
    const PENDING: Self = Self {
        complete: false,
        preferred: false,
    };
    const FALLBACK: Self = Self {
        complete: true,
        preferred: false,
    };
}

impl<T, F, V> Solver<'_, T, F, V>
where
    F: FnMut(ForestFrontierScope, ForestFrontierMember) -> Option<ForestFrontierReady<T>>,
    V: FnMut(Bounds) -> bool,
{
    fn cover(&mut self, node: HlodNode, preferred: bool) -> Result<Coverage, WorldError> {
        use ForestPreparationIntent::{Current, Prefetch};
        let bounds = match self.footprints.footprint(node) {
            Footprint::Empty => {
                self.entries.push(ForestFrontierEntry::Empty(node));
                return Ok(Coverage::READY);
            }
            Footprint::Unknown => {
                if !self.allow_ordinary {
                    self.find_slabs(node, Current);
                    return Ok(Coverage::PENDING);
                }
                if matches!(node.level(), HlodLevel::Cell512 | HlodLevel::Cell1024) {
                    return self
                        .cover_children(node.children().expect("coarse forest node"), preferred);
                }
                self.find_slabs(node, Current);
                return Ok(self.ordinary(node));
            }
            Footprint::Occupied(bounds) if (self.visible)(bounds) => bounds,
            Footprint::Occupied(_) => return Ok(self.ordinary(node)),
        };
        let (proxy, adjacent) = self.policy(node, bounds)?;
        let regional = self.color.as_ref().is_some_and(|color| {
            eligible_regional_color_distance(
                node,
                bounds,
                self.eye_position,
                color.regional,
                color
                    .previous
                    .is_some_and(|history| history.wants_regional(node)),
            )
            .is_some()
        });
        if preferred && let Some(color) = &mut self.color {
            if proxy {
                color.next.spatial_proxy.insert(node);
            }
            let wanted = if regional {
                Some(ForestFrontierKind::Regional)
            } else if proxy {
                Some(ForestFrontierKind::Proxy)
            } else if node.level() == HlodLevel::Cell128 {
                Some(ForestFrontierKind::Source)
            } else {
                None
            };
            if let Some(kind) = wanted {
                color
                    .next
                    .members
                    .insert(ForestFrontierMember { node, kind });
            }
        }
        if regional {
            if self.drawable(node, bounds, ForestFrontierKind::Regional) {
                if adjacent.is_some() {
                    self.prefetch_finer(node, bounds)?;
                }
                return Ok(Coverage::READY);
            }
            if self.retain_branch(node) {
                return Ok(Coverage::FALLBACK);
            }
        }
        if proxy {
            if self.drawable(node, bounds, ForestFrontierKind::Proxy) {
                if adjacent.is_some() {
                    self.prefetch_finer(node, bounds)?;
                }
                return Ok(if regional {
                    Coverage::FALLBACK
                } else {
                    Coverage::READY
                });
            }
            if self.has_outgoing && self.directional_max.is_none() && !self.coarse_first {
                return Ok(self.ordinary(node));
            }
            if self.coarse_first && self.retain_branch(node) {
                return Ok(Coverage::FALLBACK);
            }
        } else if adjacent == Some(HlodCoverage::Proxy) {
            self.demand(node, ForestPreparation::Proxy, Prefetch, Some(bounds));
        }

        let start = self.entries.len();
        let mut finer = if let Some(children) = node.children() {
            self.cover_children(children, preferred && !regional && !proxy)?
        } else if !self.drawable(node, bounds, ForestFrontierKind::Source) {
            self.ordinary(node)
        } else {
            Coverage::READY
        };
        if self.coarse_first
            && !proxy
            && allows_coarse_fallback(node, self.eye_position, bounds, self.bands)
            && (!finer.complete || !finer.preferred)
        {
            // Keep desired detail in demand while a cheaper ready ancestor
            // takes over only the branch that would otherwise fall back to stock.
            let member = ForestFrontierMember {
                node,
                kind: ForestFrontierKind::Proxy,
            };
            self.demand(node, ForestPreparation::Proxy, Prefetch, Some(bounds));
            let ready = self
                .previous_draws
                .get(&member)
                .filter(|_| self.has_outgoing)
                .map(|previous| ForestFrontierReady {
                    scope: self.scope,
                    member,
                    token: previous.token.clone(),
                })
                .or_else(|| {
                    // A cold ancestor is useful over ordinary stock, but must
                    // not replace valid descendants because a sibling is pending.
                    if self.has_outgoing && self.previous_proxy_within(node) {
                        return None;
                    }
                    (self.prepare)(self.scope, member)
                })
                .filter(|ready| ready.scope == self.scope && ready.member == member);
            if let Some(ready) = ready {
                for entry in self.entries.drain(start..) {
                    if let ForestFrontierEntry::Drawable(draw) = entry {
                        self.coarse_fallbacks.remove(&draw.member.node);
                    }
                }
                self.entries.push(ForestFrontierEntry::Drawable(ready));
                self.coarse_fallbacks.insert(node);
                return Ok(Coverage::FALLBACK);
            }
        }
        finer.preferred &= !proxy && !regional;
        Ok(finer)
    }

    fn cover_children(
        &mut self,
        children: [HlodNode; 4],
        preferred: bool,
    ) -> Result<Coverage, WorldError> {
        let mut finer = Coverage::READY;
        for child in children {
            let part = self.cover(child, preferred)?;
            finer.complete &= part.complete;
            finer.preferred &= part.preferred;
        }
        Ok(finer)
    }

    fn previous_proxy_within(&self, node: HlodNode) -> bool {
        self.previous_draws
            .keys()
            .any(|member| member.kind.is_proxy() && contains(node, member.node))
    }

    fn retain_branch(&mut self, node: HlodNode) -> bool {
        if !self.has_outgoing || !self.previous_proxy_within(node) {
            return false;
        }
        let previous = self.previous.expect("current outgoing forest cut");
        // A complete disjoint cut with an entry inside this subtree cannot
        // also have a spanning ancestor. Its contained entries cover the branch.
        self.entries.extend(
            previous
                .entries
                .iter()
                .filter(|entry| contains(node, entry.node()))
                .map(|entry| match entry {
                    ForestFrontierEntry::Drawable(draw) => {
                        ForestFrontierEntry::Drawable(ForestFrontierReady {
                            scope: draw.scope,
                            member: draw.member,
                            token: draw.token.clone(),
                        })
                    }
                    ForestFrontierEntry::Empty(node) => ForestFrontierEntry::Empty(*node),
                    ForestFrontierEntry::Ordinary(node) => ForestFrontierEntry::Ordinary(*node),
                }),
        );
        self.coarse_fallbacks.extend(
            previous
                .coarse_fallbacks
                .iter()
                .copied()
                .filter(|&old| contains(node, old)),
        );
        true
    }

    fn ordinary(&mut self, node: HlodNode) -> Coverage {
        if !self.allow_ordinary
            || (self.has_outgoing
                && self.previous_draws.keys().any(|member| {
                    member.kind.is_proxy()
                        && (contains(node, member.node) || contains(member.node, node))
                }))
        {
            return Coverage::PENDING;
        }
        self.entries.push(ForestFrontierEntry::Ordinary(node));
        Coverage::READY
    }

    fn drawable(&mut self, node: HlodNode, bounds: Bounds, kind: ForestFrontierKind) -> bool {
        let preparation = match kind {
            ForestFrontierKind::Proxy => ForestPreparation::Proxy,
            ForestFrontierKind::Regional => ForestPreparation::Regional,
            ForestFrontierKind::Source => ForestPreparation::Source,
        };
        self.demand(
            node,
            preparation,
            ForestPreparationIntent::Current,
            Some(bounds),
        );
        let scope = self.scope;
        let member = ForestFrontierMember { node, kind };
        if self.has_outgoing
            && let Some(previous) = self.previous_draws.get(&member)
        {
            self.entries
                .push(ForestFrontierEntry::Drawable(ForestFrontierReady {
                    scope,
                    member,
                    token: previous.token.clone(),
                }));
            return true;
        }
        let Some(receipt) = (self.prepare)(scope, member)
            .filter(|receipt| receipt.scope == scope && receipt.member == member)
        else {
            return false;
        };
        self.entries.push(ForestFrontierEntry::Drawable(receipt));
        true
    }

    fn policy(
        &self,
        node: HlodNode,
        bounds: Bounds,
    ) -> Result<(bool, Option<HlodCoverage>), WorldError> {
        if self
            .directional_max
            .is_some_and(|level| node.level() > level)
        {
            return Ok((false, None));
        }
        let was_proxy = if let Some(color) = &self.color {
            color
                .previous
                .is_some_and(|history| history.spatial_proxy.contains(&node))
        } else {
            self.previous_draws.contains_key(&ForestFrontierMember {
                node,
                kind: ForestFrontierKind::Proxy,
            }) && self
                .previous
                .is_none_or(|prior| !prior.coarse_fallbacks.contains(&node))
        };
        let distance = HlodDistance::to_bounds(self.eye_position, bounds)?;
        let proxy = self
            .bands
            .band(node.level())
            .wants_proxy(distance, was_proxy);
        let previous = if was_proxy {
            HlodCoverage::Proxy
        } else {
            HlodCoverage::Source
        };
        let request = self.scope.tier.request;
        // Ask the existing band policy for its geometric prefetch window.
        // Complete here models availability for that advisory result only.
        let adjacent = self
            .bands
            .select(node, distance, previous, |_| HlodCoverageReadiness {
                current: request,
                receipt: Some(HlodCoverageReceipt::Complete(request)),
            })
            .prefetch;
        Ok((proxy, adjacent))
    }

    fn prefetch_finer(&mut self, node: HlodNode, bounds: Bounds) -> Result<(), WorldError> {
        use ForestPreparationIntent::Prefetch;
        let Some(children) = node.children() else {
            self.demand(node, ForestPreparation::Source, Prefetch, Some(bounds));
            return Ok(());
        };
        for child in children {
            match self.footprints.footprint(child) {
                Footprint::Occupied(bounds) if (self.visible)(bounds) => {
                    if self.policy(child, bounds)?.0 {
                        self.demand(child, ForestPreparation::Proxy, Prefetch, Some(bounds));
                    } else {
                        self.prefetch_finer(child, bounds)?;
                    }
                }
                Footprint::Unknown => self.find_slabs(child, Prefetch),
                Footprint::Empty | Footprint::Occupied(_) => {}
            }
        }
        Ok(())
    }

    fn find_slabs(&mut self, node: HlodNode, intent: ForestPreparationIntent) {
        if !matches!(self.footprints.footprint(node), Footprint::Unknown) {
            return;
        }
        if node.level() == HlodLevel::Cell256 {
            self.demand(node, ForestPreparation::Slab, intent, None);
        } else if let Some(children) = node.children() {
            for child in children {
                self.find_slabs(child, intent);
            }
        }
    }

    fn demand(
        &mut self,
        node: HlodNode,
        preparation: ForestPreparation,
        intent: ForestPreparationIntent,
        bounds: Option<Bounds>,
    ) {
        let entry = self
            .demand
            .entry((node, preparation))
            .or_insert(ForestFrontierDemand {
                node,
                preparation,
                intent,
                bounds,
            });
        if intent == ForestPreparationIntent::Current {
            entry.intent = intent;
        }
    }
}

fn allows_coarse_fallback(
    node: HlodNode,
    position: [f32; 3],
    bounds: Bounds,
    bands: HlodDistanceBands,
) -> bool {
    let Some(finer) = node.children().map(|children| children[0].level()) else {
        return false;
    };
    HlodDistance::to_bounds(position, bounds)
        .is_ok_and(|distance| bands.band(finer).wants_proxy(distance, true))
}

#[cfg(test)]
pub(super) use tests::snapshot as test_footprint;

#[cfg(test)]
mod tests {
    use mundus_vfs::ResourceFingerprint;
    use mundus_world::hlod::HlodRequest;

    use super::*;

    fn node(level: HlodLevel, x: i128, z: i128) -> HlodNode {
        HlodNode::new(level, [x, z]).unwrap()
    }

    pub(in crate::forest_view) fn snapshot(missing: Option<HlodNode>) -> ForestFrontierFootprints {
        fn populate(
            nodes: &mut BTreeMap<HlodNode, Footprint>,
            node: HlodNode,
            missing: Option<HlodNode>,
        ) -> Footprint {
            let footprint = if Some(node) == missing {
                Footprint::Unknown
            } else if let Some(children) = node.children() {
                roll_up(children.map(|child| populate(nodes, child, missing)))
            } else {
                let x = match node.xz() {
                    [0, 0] => Some(0.0),
                    [2, 0] => Some(300.0),
                    [5, 0] => Some(700.0),
                    _ => None,
                };
                x.map_or(Footprint::Empty, |x| {
                    Footprint::Occupied(Bounds {
                        min: [x, 0.0, 0.0],
                        max: [x + 1.0, 0.0, 1.0],
                    })
                })
            };
            nodes.insert(node, footprint);
            footprint
        }

        let root = node(HlodLevel::Cell1024, 0, 0);
        let mut nodes = BTreeMap::new();
        populate(&mut nodes, root, missing);
        ForestFrontierFootprints {
            root,
            tier: ForestTierScope {
                room: Entity::PLACEHOLDER,
                authority: [7; 32],
                request: HlodRequest {
                    source_generation: 1,
                    sequence: 1,
                },
                geometry_manifest: ResourceFingerprint {
                    len: 32,
                    digest: [4; 32],
                },
            },
            nodes,
        }
    }

    fn bands() -> HlodDistanceBands {
        HlodDistanceBands::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap()
    }

    fn ready(
        scope: ForestFrontierScope,
        member: ForestFrontierMember,
    ) -> Option<ForestFrontierReady<()>> {
        Some(ForestFrontierReady {
            scope,
            member,
            token: Arc::new(()),
        })
    }

    fn apply(selection: ForestFrontierSelection<()>) -> ForestFrontier<()> {
        let ForestFrontierDecision::Apply(cut) = selection.decision else {
            panic!("expected a complete new cut");
        };
        cut
    }

    fn drawn(cut: &ForestFrontier<()>) -> Vec<ForestFrontierMember> {
        cut.entries
            .iter()
            .filter_map(|entry| match entry {
                ForestFrontierEntry::Drawable(draw) => Some(draw.member),
                ForestFrontierEntry::Empty(_) | ForestFrontierEntry::Ordinary(_) => None,
            })
            .collect()
    }

    #[test]
    fn forest_regional_lod_keeps_desired_hysteresis_before_the_canopy_submits() {
        let map = snapshot(None);
        let spatial = bands();
        let overrides = serde_json::from_str::<crate::config::forest_lod::RegionalLodOverrides>(
            r#"{"cell_256":{"enter_meters":500,"exit_meters":475}}"#,
        )
        .unwrap();
        let regional = overrides.resolve(spatial);
        let target = node(HlodLevel::Cell256, 0, 0);
        let mut intent = ForestColorIntent::default();
        let select = |intent: &mut ForestColorIntent, distance: f32, available: bool| {
            map.select_main_color(
                Entity::PLACEHOLDER,
                [-distance, 0., 0.],
                spatial,
                regional,
                intent,
                None,
                |_| true,
                |scope, member| {
                    (available || member.kind != ForestFrontierKind::Regional)
                        .then(|| ready(scope, member))
                        .flatten()
                },
            )
            .unwrap()
        };

        let pending = select(&mut intent, 501., false);
        assert!(intent.wants_regional(target));
        assert!(pending.demand.iter().any(|d| {
            d.node == target
                && d.preparation == ForestPreparation::Regional
                && d.intent == ForestPreparationIntent::Current
        }));
        assert!(
            !drawn(&apply(pending))
                .iter()
                .any(|member| member.node == target)
        );

        let ready = drawn(&apply(select(&mut intent, 490., true)));
        assert!(intent.wants_regional(target));
        assert!(ready.contains(&ForestFrontierMember {
            node: target,
            kind: ForestFrontierKind::Regional,
        }));
        select(&mut intent, 475., true);
        assert!(!intent.wants_regional(target));
        select(&mut intent, 490., true);
        assert!(!intent.wants_regional(target));
    }

    #[test]
    fn ordinary_and_ready_128_and_256_proxies_share_one_disjoint_cut() {
        use ForestFrontierKind::{Proxy, Source};
        use HlodLevel::{Cell128, Cell256};
        let map = snapshot(None);
        let cut = apply(
            map.select([0.0; 3], bands(), None, |_| true, ready)
                .unwrap(),
        );
        assert_eq!(
            drawn(&cut),
            [
                ForestFrontierMember {
                    node: node(Cell128, 0, 0),
                    kind: Source
                },
                ForestFrontierMember {
                    node: node(Cell128, 2, 0),
                    kind: Proxy
                },
                ForestFrontierMember {
                    node: node(Cell256, 2, 0),
                    kind: Proxy
                },
            ]
        );
        fn ensure_cover<T>(cut: &ForestFrontier<T>, node: HlodNode) -> usize {
            if cut.entries().iter().any(|entry| match entry {
                ForestFrontierEntry::Drawable(draw) => draw.member.node == node,
                ForestFrontierEntry::Empty(empty) | ForestFrontierEntry::Ordinary(empty) => {
                    *empty == node
                }
            }) {
                return 1;
            }
            node.children()
                .expect("every leaf must be accounted for")
                .into_iter()
                .map(|child| ensure_cover(cut, child))
                .sum()
        }
        assert_eq!(ensure_cover(&cut, cut.scope().root), cut.entries().len());
    }

    #[test]
    fn directional_siblings_join_a_live_cut_without_a_whole_root_plan() {
        use ForestFrontierKind::{Proxy, Source};
        let first = node(HlodLevel::Cell512, 0, 0);
        let second = node(HlodLevel::Cell512, 1, 0);
        let incoming_slab = node(HlodLevel::Cell256, 2, 0);
        let partial = snapshot(Some(incoming_slab));
        let map = snapshot(None);
        let eye = Entity::PLACEHOLDER;
        let position = [0., 4500., 0.];
        let choose = |map: &ForestFrontierFootprints,
                      previous,
                      current: fn(&ForestFrontierReady<()>) -> bool,
                      allowed: &[HlodNode]| {
            map.select_directional(
                eye,
                position,
                bands(),
                previous,
                current,
                |scope, member| {
                    (member.kind == Source || allowed.contains(&member.node))
                        .then(|| ready(scope, member))
                        .flatten()
                },
                HlodLevel::Cell512,
                |_| true,
            )
            .unwrap()
        };
        assert!(partial.bounds(second).is_none());
        let cut = apply(choose(&partial, None, |_| true, &[first]));
        assert!(drawn(&cut).contains(&ForestFrontierMember {
            node: first,
            kind: Proxy
        }));
        let both = apply(choose(&map, Some(&cut), |_| true, &[second]));
        let proxies = |cut: &ForestFrontier<()>| {
            drawn(cut)
                .into_iter()
                .filter(|member| member.kind == Proxy)
                .map(|member| member.node)
                .collect::<Vec<_>>()
        };
        assert_eq!(proxies(&both), [first, second]);
        let token = |cut: &ForestFrontier<()>| {
            cut.entries()
                .iter()
                .find_map(|entry| match entry {
                    ForestFrontierEntry::Drawable(draw) if draw.member.node == first => {
                        Some(draw.token.clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert!(Arc::ptr_eq(&token(&cut), &token(&both)));
        let stale = apply(choose(&map, Some(&both), |_| false, &[second]));
        assert_eq!(proxies(&stale), [second]);
    }

    #[test]
    fn promotion_and_refinement_keep_the_entire_outgoing_cut_until_ready() {
        let map = snapshot(None);
        let near = apply(
            map.select([0.0; 3], bands(), None, |_| true, ready)
                .unwrap(),
        );
        let far = [0.0, 4000.0, 0.0];
        let blocked = map
            .select(
                far,
                bands(),
                Some(&near),
                |_| true,
                |_, member| {
                    assert_eq!(member.node, map.root);
                    None
                },
            )
            .unwrap();
        assert!(matches!(blocked.decision, ForestFrontierDecision::Retain));
        assert_eq!(
            blocked.demand,
            [ForestFrontierDemand {
                node: map.root,
                preparation: ForestPreparation::Proxy,
                intent: ForestPreparationIntent::Current,
                bounds: Some(Bounds {
                    min: [0.0; 3],
                    max: [701.0, 0.0, 1.0]
                }),
            }]
        );
        let coarse = apply(
            map.select(far, bands(), Some(&near), |_| true, ready)
                .unwrap(),
        );
        assert_eq!(
            drawn(&coarse),
            [ForestFrontierMember {
                node: map.root,
                kind: ForestFrontierKind::Proxy
            }]
        );

        let overlap = map
            .select(
                [0.0, 3850.0, 0.0],
                bands(),
                Some(&coarse),
                |_| true,
                |_, _| panic!("reuse the current token and only prefetch finer cells"),
            )
            .unwrap();
        assert!(matches!(overlap.decision, ForestFrontierDecision::Retain));
        assert!(
            overlap
                .demand
                .iter()
                .any(|entry| entry.node.level() == HlodLevel::Cell512
                    && entry.preparation == ForestPreparation::Proxy
                    && entry.intent == ForestPreparationIntent::Prefetch)
        );

        let refine = [0.0, 3700.0, 0.0];
        let unavailable = node(HlodLevel::Cell512, 1, 0);
        let pending = map
            .select(
                refine,
                bands(),
                Some(&coarse),
                |_| true,
                |scope, member| (member.node != unavailable).then(|| ready(scope, member).unwrap()),
            )
            .unwrap();
        assert!(matches!(pending.decision, ForestFrontierDecision::Retain));
        let finer = apply(
            map.select(refine, bands(), Some(&coarse), |_| true, ready)
                .unwrap(),
        );
        assert_eq!(drawn(&finer).len(), 2);
        assert!(
            drawn(&finer)
                .iter()
                .all(|draw| draw.node.level() == HlodLevel::Cell512)
        );
    }

    #[test]
    fn a_cold_pending_proxy_can_use_a_complete_finer_cut() {
        let map = snapshot(None);
        let desired = map
            .select(
                [0.0, 4000.0, 0.0],
                bands(),
                None,
                |_| true,
                |scope, member| (member.node != map.root).then(|| ready(scope, member).unwrap()),
            )
            .unwrap();
        assert!(desired.demand.iter().any(
            |entry| entry.node == map.root && entry.intent == ForestPreparationIntent::Current
        ));
        let fallback = apply(desired);
        assert_eq!(drawn(&fallback).len(), 2);
        assert!(
            drawn(&fallback)
                .iter()
                .all(|draw| draw.node.level() == HlodLevel::Cell512)
        );
    }

    #[test]
    fn visual_coverage_uses_a_ready_ancestor_while_requesting_the_desired_children() {
        let map = snapshot(None);
        let position = [0.0, 3850.0, 0.0];
        assert!(!map.allows_coarse_fallback(map.root, [0.0; 3], bands()));
        let cold = map
            .select_with_ordinary(
                Entity::PLACEHOLDER,
                position,
                bands(),
                None,
                |_| true,
                |scope, member| {
                    (member.node == map.root || member.kind == ForestFrontierKind::Source)
                        .then(|| ready(scope, member).unwrap())
                },
                true,
            )
            .unwrap();
        assert!(cold.demand.iter().any(|entry| {
            entry.node.level() == HlodLevel::Cell512
                && entry.preparation == ForestPreparation::Proxy
                && entry.intent == ForestPreparationIntent::Current
        }));
        let coarse = apply(cold);
        assert!(coarse.is_coarse_fallback(map.root));
        assert_eq!(drawn(&coarse).len(), 1);
        let refined = apply(
            map.select_with_ordinary(
                Entity::PLACEHOLDER,
                position,
                bands(),
                Some(&coarse),
                |_| true,
                ready,
                true,
            )
            .unwrap(),
        );
        assert!(
            drawn(&refined)
                .iter()
                .all(|entry| entry.node.level() == HlodLevel::Cell512)
        );
        assert!(refined.coarse_fallbacks.is_empty());

        let preferred = apply(
            map.select_with_ordinary(
                Entity::PLACEHOLDER,
                [0.0, 4000.0, 0.0],
                bands(),
                Some(&coarse),
                |_| true,
                ready,
                true,
            )
            .unwrap(),
        );
        assert!(preferred.same_proxies(&coarse));
        assert!(preferred.coarse_fallbacks.is_empty());
        let reversal = map
            .select_with_ordinary(
                Entity::PLACEHOLDER,
                position,
                bands(),
                Some(&preferred),
                |_| true,
                ready,
                true,
            )
            .unwrap();
        assert!(matches!(reversal.decision, ForestFrontierDecision::Retain));
    }

    #[test]
    fn visual_frontier_coarsens_a_ready_branch_while_its_sibling_waits() {
        let map = snapshot(None);
        let blocked = node(HlodLevel::Cell512, 0, 0);
        let ready_branch = node(HlodLevel::Cell512, 1, 0);
        let near = [0.0, 800.0, 0.0];
        let far = [0.0, 1600.0, 0.0];
        let select = |position, previous: Option<&ForestFrontier<()>>, unavailable| {
            map.select_with_ordinary(
                Entity::PLACEHOLDER,
                position,
                bands(),
                previous,
                |_| true,
                |scope, member| {
                    (Some(member.node) != unavailable).then(|| ready(scope, member).unwrap())
                },
                true,
            )
            .unwrap()
        };
        let finer = apply(select(near, None, None));
        assert_eq!(drawn(&finer).len(), 3);
        assert!(
            drawn(&finer)
                .iter()
                .all(|member| member.node.level() == HlodLevel::Cell256)
        );

        let partial = select(far, Some(&finer), Some(blocked));
        assert!(partial.demand.iter().any(|entry| {
            entry.node == blocked && entry.intent == ForestPreparationIntent::Current
        }));
        let mixed = apply(partial);
        let mut expected: Vec<_> = drawn(&finer)
            .into_iter()
            .filter(|entry| contains(blocked, entry.node))
            .collect();
        expected.push(ForestFrontierMember {
            node: ready_branch,
            kind: ForestFrontierKind::Proxy,
        });
        assert_eq!(drawn(&mixed), expected);
        assert!(matches!(
            select(far, Some(&mixed), Some(blocked)).decision,
            ForestFrontierDecision::Retain
        ));

        let coarser = apply(select(far, Some(&mixed), None));
        assert_eq!(
            drawn(&coarser)
                .into_iter()
                .map(|entry| entry.node)
                .collect::<Vec<_>>(),
            [blocked, ready_branch]
        );
    }

    #[test]
    fn absent_slabs_and_foreign_receipts_never_prove_empty_or_drawable() {
        let missing = node(HlodLevel::Cell256, 3, 3);
        let map = snapshot(Some(missing));
        let unknown = map
            .select([0.0; 3], bands(), None, |_| true, ready)
            .unwrap();
        assert!(matches!(
            unknown.decision,
            ForestFrontierDecision::Unavailable
        ));
        assert!(
            unknown
                .demand
                .iter()
                .any(|item| item.cook_node() == Some(missing)
                    && item.preparation == ForestPreparation::Slab
                    && item.bounds.is_none())
        );

        let mut new = snapshot(None);
        let old = apply(
            new.select([0.0; 3], bands(), None, |_| true, ready)
                .unwrap(),
        );
        new.tier.authority = [8; 32];
        let wrong = new
            .select(
                [0.0; 3],
                bands(),
                Some(&old),
                |_| panic!("a foreign scope must never check old drawable tokens"),
                |_, member| ready(old.scope(), member),
            )
            .unwrap();
        assert!(matches!(
            wrong.decision,
            ForestFrontierDecision::Unavailable
        ));

        let mut empty = snapshot(None);
        empty.nodes.insert(empty.root, Footprint::Empty);
        let empty_cut = apply(
            empty
                .select(
                    [0.0; 3],
                    bands(),
                    None,
                    |_| true,
                    |_, _| panic!("authenticated empty coverage requires no drawable receipt"),
                )
                .unwrap(),
        );
        assert!(
            matches!(empty_cut.entries(), [ForestFrontierEntry::Empty(root)] if *root == empty.root)
        );
    }

    #[test]
    fn ready_proxy_subtrees_can_leave_unknown_siblings_ordinary() {
        let missing = node(HlodLevel::Cell256, 3, 3);
        let map = snapshot(Some(missing));
        let selection = map
            .select_with_ordinary(
                Entity::PLACEHOLDER,
                [0.0; 3],
                bands(),
                None,
                |_| true,
                ready,
                false,
            )
            .unwrap();
        assert!(
            selection
                .demand
                .iter()
                .any(|demand| demand.cook_node() == Some(missing))
        );
        let cut = apply(selection);
        assert!(
            cut.entries().iter().any(
                |entry| matches!(entry, ForestFrontierEntry::Ordinary(node) if *node == missing)
            )
        );
        assert_eq!(
            drawn(&cut)
                .iter()
                .filter(|draw| draw.kind == ForestFrontierKind::Proxy)
                .count(),
            2
        );
    }

    #[test]
    fn an_unprepared_subtree_never_disowns_a_covering_outgoing_proxy() {
        let full = snapshot(None);
        let previous = apply(
            full.select([0.0, 4000.0, 0.0], bands(), None, |_| true, ready)
                .unwrap(),
        );
        let map = snapshot(Some(node(HlodLevel::Cell256, 3, 3)));
        let selection = map
            .select_with_ordinary(
                Entity::PLACEHOLDER,
                [0.0, 3700.0, 0.0],
                bands(),
                Some(&previous),
                |_| true,
                ready,
                false,
            )
            .unwrap();
        assert!(matches!(selection.decision, ForestFrontierDecision::Retain));
    }
}
