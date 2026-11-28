use super::*;
use crate::{
    MainPassAlphaMaskDrawFunction, MainPassOpaqueDrawFunction, PrepassOpaqueDepthOnlyDrawFunction,
    SpecializedMaterialPipelineCache, SpecializedPrepassMaterialPipelineCache,
};
use bevy_camera::{Camera, visibility::CpuVisibilitySelection};
use bevy_core_pipeline::{
    core_3d::{AlphaMask3d, Opaque3d, Opaque3dBatchSetKey, Opaque3dBinKey},
    prepass::{AlphaMask3dPrepass, Opaque3dPrepass},
};
use bevy_core_pipeline::{
    deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
    prepass::{OpaqueNoLightmap3dBatchSetKey, OpaqueNoLightmap3dBinKey},
};
use bevy_ecs::{entity::EntityHashMap, system::SystemParam};
use bevy_material::{OpaqueRendererMethod, RenderPhaseType};
use bevy_render::render_phase::ViewBinnedRenderPhases;
use bevy_render::render_phase::{BinnedPhaseItem, BinnedRenderPhase};
use bevy_render::sync_world::RenderEntity;
use bevy_render::view::RenderVisibleEntities;
use bevy_render::view::{NoIndirectDrawing, RenderVisibleEntitiesClass, RetainedViewEntity};
use core::num::NonZeroU64;
mod asset_watch;
mod coverage;
mod cut;
use bevy_camera::visibility::CpuVisibilityScopes;
pub use coverage::{
    StaticMeshCanonicalRows, StaticMeshCanonicalRun, StaticMeshCoverageBasis,
    StaticMeshCoverageSlab, StaticMeshPromotionCandidate, StaticMeshPromotionCoverage,
    StaticMeshPromotionPreparation, StaticMeshRegionalBinding, StaticMeshStockCoverage,
    StaticMeshStockRoster, StaticMeshSubmittedCover,
};
pub use cut::{StaticMeshCutScope, StaticMeshPrimaryCut};
type Address = (Entity, Option<StaticMeshCutScope>);
mod lease;
mod source_watch;
mod stock_support;
pub use lease::{
    RequestStaticMeshPrimary, StaticMeshPrimaryIntent, StaticMeshPrimarySteady,
    StaticMeshPrimaryWork, StaticMeshPromotionStatus, install_static_mesh_primary_steady,
    leased_deferred_mask_material, leased_deferred_opaque_material,
};
pub use stock_support::{
    StaticMeshDeferredWork, StaticMeshStockMotionSupport, StaticMeshStockSupportBlock,
    StaticMeshStockSupportEpoch,
};

/// Immutable membership for one authored footprint in one primary direct eye.
/// Original sources are individually binned in this eye, including singleton meshes.
/// Replace the whole component on changes to the effective source or placement coverage.
#[derive(Clone, Component)]
pub struct StaticMeshPrimaryPacket(Arc<Membership>);

/// A prepared ordinary donor whose main color is supplied by the indicated
/// regional packet while its own bindings and independent passes prepare.
/// Attach this to the new draw before its first extraction. Only a draw whose
/// exact authored rows belong to that packet's cover may use this marker.
#[derive(Component, Clone)]
pub struct StaticMeshRegionalDonor {
    eye: Entity,
    incumbent: StaticMeshPrimaryPacket,
}

impl StaticMeshRegionalDonor {
    /// The hold applies only while this physical eye leases the exact packet.
    /// A replacement or backing loss releases the hold automatically.
    pub fn new(eye: Entity, incumbent: &StaticMeshPrimaryPacket) -> Option<Self> {
        (incumbent.is_authoritative_regional()
            && incumbent.scope().is_some()
            && incumbent.coverage_frame().is_some()
            && incumbent
                .0
                .authority
                .eye
                .get()
                .is_none_or(|&bound| bound == eye))
        .then(|| Self {
            eye,
            incumbent: incumbent.clone(),
        })
    }

    fn matches(&self, packet: &StaticMeshPrimaryPacket) -> bool {
        Arc::ptr_eq(&self.incumbent.0, &packet.0)
    }
}

struct Membership {
    generation: NonZeroU64,
    promotion_delta: bool,
    sources: MainEntityHashSet,
    canonical_stock: Option<StaticMeshStockRoster>,
    authoritative_regional: bool,
    regional_coverage_frame: AtomicU64,
    regional_submitted_frame: AtomicU64,
    per_tree_successor_frame: AtomicU64,
    regional: [Option<coverage::RegionalCoverage>; 2],
    overlap: CpuVisibilitySelection,
    proxy_only: CpuVisibilitySelection,
    recovery: bevy_camera::visibility::CpuVisibilityRecovery,
    authority: Arc<SourceAuthority>,
    aliases: Box<[MainEntity]>,
    tier_aliases: Option<TierAliases>,
    tier_visibility: Option<
        [(
            CpuVisibilitySelection,
            bevy_camera::visibility::CpuVisibilityRecovery,
        ); 2],
    >,
}

#[derive(Default)]
struct SourceAuthority {
    eye: std::sync::OnceLock<Entity>,
    scope: std::sync::OnceLock<Option<StaticMeshCutScope>>,
    extended: core::sync::atomic::AtomicBool,
    // These atomics only carry proposals and completed physical receipts.
    offer_hint: core::sync::atomic::AtomicU8,
    completed: AtomicU64,
    withdrawn: core::sync::atomic::AtomicBool,
}

impl SourceAuthority {
    fn bind_eye(&self, eye: Entity) -> bool {
        *self.eye.get_or_init(|| eye) == eye
    }
}

struct TierAliases {
    children: Box<[MainEntity]>,
    parent: Box<[MainEntity]>,
}

impl StaticMeshRangeFrontier {
    fn slot(self) -> usize {
        match self {
            Self::Children => 0,
            Self::Parent => 1,
        }
    }
    fn hint(self) -> u8 {
        self.slot() as u8 + 1
    }
    fn from_hint(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Children),
            2 => Some(Self::Parent),
            _ => None,
        }
    }
}

impl StaticMeshPrimaryPacket {
    /// Source and alias entity IDs must be unique, disjoint and nonempty.
    pub fn new(
        generation: NonZeroU64,
        sources: impl IntoIterator<Item = MainEntity>,
        aliases: impl IntoIterator<Item = MainEntity>,
    ) -> Option<Self> {
        Self::new_inner(generation, sources, Vec::from_iter(aliases), None, false)
    }

    /// Distinct material/model bindings for the two frontiers of one exact source.
    /// An empty frontier is unavailable. A ready frontier does not need the other
    /// one to have completed preparation. Only one frontier can emit per frame.
    pub fn with_tier_aliases(
        generation: NonZeroU64,
        sources: impl IntoIterator<Item = MainEntity>,
        children: impl IntoIterator<Item = MainEntity>,
        parent: impl IntoIterator<Item = MainEntity>,
    ) -> Option<Self> {
        let mut children = Vec::from_iter(children);
        let mut parent = Vec::from_iter(parent);
        children.sort_unstable();
        parent.sort_unstable();
        let aliases = children.iter().chain(&parent).copied().collect();
        Self::new_inner(
            generation,
            sources,
            aliases,
            Some(TierAliases {
                children: children.into_boxed_slice(),
                parent: parent.into_boxed_slice(),
            }),
            false,
        )
    }

    fn new_inner(
        generation: NonZeroU64,
        sources: impl IntoIterator<Item = MainEntity>,
        mut aliases: Vec<MainEntity>,
        tier_aliases: Option<TierAliases>,
        authoritative_regional: bool,
    ) -> Option<Self> {
        let mut members = MainEntityHashSet::default();
        for entity in sources {
            if !members.insert(entity) {
                return None;
            }
        }
        aliases.sort_unstable();
        if (members.is_empty() && !authoritative_regional)
            || aliases.is_empty()
            || aliases.windows(2).any(|p| p[0] == p[1])
            || aliases.iter().any(|id| members.contains(id))
        {
            return None;
        }
        let proxy_only = CpuVisibilitySelection::new(aliases.iter().map(|e| e.id()));
        let overlap =
            CpuVisibilitySelection::new(members.iter().chain(aliases.iter()).map(|e| e.id()));
        let recovery = bevy_camera::visibility::CpuVisibilityRecovery::new(
            proxy_only.clone(),
            overlap.clone(),
        )?;
        let tier_visibility = if let Some(tiers) = &tier_aliases {
            let make = |ids: &[MainEntity]| {
                let selection = CpuVisibilitySelection::new(ids.iter().map(|e| e.id()));
                let recovery = bevy_camera::visibility::CpuVisibilityRecovery::new(
                    selection.clone(),
                    overlap.clone(),
                )?;
                Some((selection, recovery))
            };
            Some([make(&tiers.children)?, make(&tiers.parent)?])
        } else {
            None
        };
        Some(Self(Arc::new(Membership {
            generation,
            promotion_delta: false,
            overlap,
            proxy_only,
            recovery,
            authority: Arc::default(),
            sources: members,
            canonical_stock: None,
            authoritative_regional,
            regional_coverage_frame: AtomicU64::new(0),
            regional_submitted_frame: AtomicU64::new(0),
            per_tree_successor_frame: AtomicU64::new(0),
            regional: [None, None],
            aliases: aliases.into_boxed_slice(),
            tier_aliases,
            tier_visibility,
        })))
    }

    /// Construct a regional packet from the caller's authenticated current placement
    /// coverage. Ordinary entity IDs list only materialized draws wholly covered
    /// by the product in this eye. The caller revalidates placement and asset
    /// authority before requesting the packet on each frame.
    pub fn new_authoritative_regional(
        generation: NonZeroU64,
        sources: impl IntoIterator<Item = MainEntity>,
        product: [u8; 32],
        authoritative_rows: &[StaticMeshCanonicalRows],
        product_rows: &[StaticMeshCanonicalRows],
        bindings: impl IntoIterator<Item = StaticMeshRegionalBinding>,
    ) -> Option<Self> {
        let bindings = bindings.into_iter().collect::<Box<[_]>>();
        let aliases = bindings.iter().map(|b| b.representative).collect();
        let mut packet = Self::new_inner(generation, sources, aliases, None, true)?;
        let proof = coverage::RegionalCoverage::authoritative(
            product,
            authoritative_rows,
            product_rows,
            &packet.0.aliases,
            bindings,
        )?;
        Arc::get_mut(&mut packet.0)?.regional[0] = Some(proof);
        Some(packet)
    }

    pub fn is_authoritative_regional(&self) -> bool {
        self.0.authoritative_regional
    }

    /// Reuse the same verified alias backing when only the independently
    /// authenticated physical stock roster changed. The continuation still
    /// needs a current intent and its own extraction-guard grant.
    pub fn continue_authoritative_aliases(&mut self, old: &Self) -> bool {
        if !self.is_authoritative_regional()
            || old.coverage_frame().is_none()
            || self.generation() <= old.generation()
            || self.0.regional != old.0.regional
        {
            return false;
        }
        let Some(next) = Arc::get_mut(&mut self.0) else {
            return false;
        };
        next.authority = old.0.authority.clone();
        true
    }

    /// Attach the original physical-draw to canonical-row mapping at initial
    /// authoring, before sharing this packet with cameras/render systems.
    pub fn with_stock_roster(mut self, roster: StaticMeshStockRoster) -> Option<Self> {
        let p = Arc::get_mut(&mut self.0)?;
        if !roster.permits(&p.sources) || p.regional.iter().any(Option::is_some) {
            return None;
        }
        p.canonical_stock = Some(roster);
        Some(self)
    }

    /// Attach a product built from exactly the authoritative stock footprint.
    /// The caller authenticates the product fingerprint and its dependencies
    /// against the current world before issuing intent. Its canonical coverage
    /// describes source members, and its bindings describe physical draw rows.
    pub fn with_regional_coverage(
        mut self,
        frontier: StaticMeshRangeFrontier,
        product: [u8; 32],
        covered: &[StaticMeshCanonicalRows],
        bindings: impl IntoIterator<Item = StaticMeshRegionalBinding>,
    ) -> Option<Self> {
        let ids = self.frontier_aliases(frontier)?;
        let proof = coverage::RegionalCoverage::new(
            product,
            self.0.canonical_stock.as_ref()?,
            covered,
            ids,
            bindings,
        )?;
        let p = Arc::get_mut(&mut self.0)?;
        let slot = if p.tier_aliases.is_some() {
            frontier.slot()
        } else {
            0
        };
        let slot = &mut p.regional[slot];
        if slot.is_some() {
            return None;
        }
        *slot = Some(proof);
        Some(self)
    }

    /// Fingerprint of the immutable regional product for this frontier.
    pub fn regional_product(&self, frontier: StaticMeshRangeFrontier) -> Option<[u8; 32]> {
        self.regional_coverage(frontier)
            .map(|coverage| coverage.product)
    }

    fn regional_coverage(
        &self,
        frontier: StaticMeshRangeFrontier,
    ) -> Option<&coverage::RegionalCoverage> {
        let slot = if self.0.tier_aliases.is_some() {
            frontier.slot()
        } else {
            0
        };
        self.0.regional[slot].as_ref()
    }

    /// The owner may extend a newly constructed packet with the lifetime of
    /// an existing source only when filling a previously empty tier slot.
    /// Existing aliases, source generation and the complete source roster
    /// must match. Any edit/withdrawal revokes every snapshot in this family.
    pub fn continue_with_added_tier(&mut self, old: &Self) -> bool {
        let Some(next) = Arc::get_mut(&mut self.0) else {
            return false;
        };
        let (Some(before), Some(after)) = (&old.0.tier_aliases, &next.tier_aliases) else {
            return false;
        };
        if old.0.authority.withdrawn.load(Ordering::Acquire)
            || next.generation != old.0.generation
            || !match (&next.canonical_stock, &old.0.canonical_stock) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same(b),
                _ => false,
            }
            || !before.children.is_empty() && old.0.regional[0] != next.regional[0]
            || !before.parent.is_empty() && old.0.regional[1] != next.regional[1]
            || next.sources != old.0.sources
            || !((before.children.is_empty()
                && !after.children.is_empty()
                && !before.parent.is_empty()
                && before.parent == after.parent)
                || (before.parent.is_empty()
                    && !after.parent.is_empty()
                    && !before.children.is_empty()
                    && before.children == after.children))
        {
            return false;
        }
        // Two competing filled slots cannot share a receipt cell.
        if old
            .0
            .authority
            .extended
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        next.authority = old.0.authority.clone();
        true
    }

    pub(in crate::render::mesh) fn source_ids(&self) -> &MainEntityHashSet {
        &self.0.sources
    }

    pub(in crate::render::mesh) fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.authority, &other.0.authority)
    }

    pub(in crate::render::mesh) fn planar_coverage_key(
        &self,
    ) -> (Option<StaticMeshCutScope>, bool) {
        (self.scope(), self.0.promotion_delta)
    }

    fn same_tier(&self, other: &Self, tier: StaticMeshRangeFrontier) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || self.same_source(other)
                && (self.is_authoritative_regional() && other.is_authoritative_regional()
                    || self.regional_coverage(tier) == other.regional_coverage(tier)
                        && self
                            .frontier_aliases(tier)
                            .is_some_and(|ids| other.frontier_aliases(tier) == Some(ids)))
    }

    fn frontier_aliases(&self, frontier: StaticMeshRangeFrontier) -> Option<&[MainEntity]> {
        let aliases: &[MainEntity] = match (&self.0.tier_aliases, frontier) {
            (None, _) => &self.0.aliases,
            (Some(tiers), StaticMeshRangeFrontier::Children) => &tiers.children,
            (Some(tiers), StaticMeshRangeFrontier::Parent) => &tiers.parent,
        };
        (!aliases.is_empty()).then_some(aliases)
    }

    fn steady_selection(
        &self,
        active: StaticMeshRangeFrontier,
        requested: StaticMeshRangeFrontier,
    ) -> &CpuVisibilitySelection {
        if let Some(tiers) = &self.0.tier_visibility
            && (active == requested || self.frontier_aliases(requested).is_none())
        {
            &tiers[active.slot()].0
        } else {
            &self.0.proxy_only
        }
    }

    fn steady_recovery(
        &self,
        sel: &CpuVisibilitySelection,
    ) -> Option<&bevy_camera::visibility::CpuVisibilityRecovery> {
        if sel.same_selection(&self.0.proxy_only) {
            return Some(&self.0.recovery);
        }
        self.0
            .tier_visibility
            .as_ref()?
            .iter()
            .find_map(|(s, r)| sel.same_selection(s).then_some(r))
    }

    /// Complete admission list used when both outgoing and incoming representations
    /// must be available in the primary phases. The draw transaction chooses the emitter.
    pub fn overlap_selection(&self) -> CpuVisibilitySelection {
        self.0.overlap.clone()
    }

    pub fn generation(&self) -> NonZeroU64 {
        self.0.generation
    }

    /// Revoke early visibility for this immutable authoring snapshot before
    /// an in-place record, transform or source-membership edit. A replacement
    /// snapshot receives its own packet. Already extracted frames keep their
    /// original snapshot through submission.
    pub fn withdraw_steady(&self) {
        self.0.authority.withdrawn.store(true, Ordering::Release);
        self.0.authority.offer_hint.store(0, Ordering::Release);
        self.clear_receipts();
    }

    fn clear_receipts(&self) {
        self.0.per_tree_successor_frame.store(0, Ordering::Release);
        self.completed_slot().store(0, Ordering::Release);
        if self.is_authoritative_regional() {
            self.0.regional_coverage_frame.store(0, Ordering::Release);
        }
    }

    fn completed_slot(&self) -> &AtomicU64 {
        if self.is_authoritative_regional() {
            &self.0.regional_submitted_frame
        } else {
            &self.0.authority.completed
        }
    }

    /// Latest frame on which the extraction guard granted this authoritative
    /// regional packet coverage. An offscreen packet can own coverage without
    /// issuing a draw. The caller still validates its current world authority.
    pub fn coverage_frame(&self) -> Option<u32> {
        if !self.is_authoritative_regional() || self.0.authority.withdrawn.load(Ordering::Acquire) {
            return None;
        }
        self.0
            .regional_coverage_frame
            .load(Ordering::Acquire)
            .checked_sub(1)
            .map(|frame| frame as u32)
    }

    /// Extraction committed the same-roster swap. Ordinary per-tree
    /// admission still requires a separate physical submission receipt.
    pub fn per_tree_successor_frame(&self) -> Option<u32> {
        if self.0.authority.withdrawn.load(Ordering::Acquire) {
            return None;
        }
        self.0
            .per_tree_successor_frame
            .load(Ordering::Acquire)
            .checked_sub(1)
            .map(|frame| frame as u32)
    }

    /// Advisory submitted frame for this exact packet, encoded only after all
    /// of its selected geometry really emitted. Update owners must still
    /// validate current scope and retain a complete fallback residency grant.
    pub fn completed_frontier(&self) -> Option<(u32, StaticMeshRangeFrontier)> {
        if self.0.authority.withdrawn.load(Ordering::Acquire) {
            return None;
        }
        let v = self.completed_slot().load(Ordering::Acquire);
        let tier = StaticMeshRangeFrontier::from_hint((v & 3) as u8)?;
        self.frontier_aliases(tier)?;
        Some(((v >> 2) as u32, tier))
    }
}

/// Scoped physical counters for stock indexed source commands in the current frame.
/// The six positions are opaque/mask prepass, deferred, and forward respectively.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StaticMeshSourceReceipt {
    pub draws: [u32; 6],
    pub instances: [u64; 6],
    pub index_references: [u64; 6],
}

/// One physically prepared unbatchable stock command under the exact source.
/// The aggregate source receipt still verifies the stock-only submission.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StaticMeshStockWorkItem {
    pub entity: MainEntity,
    pub mesh: AssetId<Mesh>,
    pub phase: usize,
    pub indices: u64,
}

/// Classification of the complete authored source roster, including culled
/// members. Evaluate during overlap or a source-generation change. This is a
/// recipe check; physical admission also needs the current phase and bindings.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct StaticMeshSourceRecipes {
    pub deferred_opaque: usize,
    pub deferred_mask: usize,
    pub forward: usize,
    pub unsupported: usize,
    pub pending: usize,
}

impl StaticMeshSourceRecipes {
    pub fn all_deferred(&self) -> bool {
        self.deferred_opaque + self.deferred_mask > 0
            && self.forward == 0
            && self.unsupported == 0
            && self.pending == 0
    }
}

struct Current {
    view: RetainedViewEntity,
    eye: Entity,
    packet: StaticMeshPrimaryPacket,
    overlap: bool,
    state: EyeState,
}

struct PreparedSuccessor {
    view: RetainedViewEntity,
    packet: StaticMeshPrimaryPacket,
    aliases: CpuVisibilitySelection,
    stock_added: CpuVisibilitySelection,
    stock_removed: CpuVisibilitySelection,
    transfer: Option<Arc<cut::RegionalStockTransfer>>,
}

struct DonorHold {
    view: RetainedViewEntity,
    present: bool,
}

impl Current {
    fn claims_source_draws(&self) -> bool {
        !self.packet.is_authoritative_regional() || self.state.leased.is_some()
    }
}

#[derive(Default)]
struct EyeState {
    selected: Option<StaticMeshRangeFrontier>,
    leased: Option<StaticMeshRangeFrontier>,
    stock: DrawCounters,
    delta: DrawCounters,
}

#[derive(Default)]
struct DrawCounters {
    incomplete_triangle: core::sync::atomic::AtomicBool,
    draws: [core::sync::atomic::AtomicU32; 6],
    instances: [AtomicU64; 6],
    indices: [AtomicU64; 6],
}
impl DrawCounters {
    fn observe(&self, i: usize, count: u32, instances: u32) {
        if count % 3 != 0 {
            self.incomplete_triangle.store(true, Ordering::Relaxed);
        }
        self.draws[i].fetch_add(1, Ordering::Relaxed);
        self.instances[i].fetch_add(instances.into(), Ordering::Relaxed);
        self.indices[i].fetch_add(u64::from(count) * u64::from(instances), Ordering::Relaxed);
    }
    fn read(&self) -> StaticMeshSourceReceipt {
        StaticMeshSourceReceipt {
            draws: core::array::from_fn(|i| self.draws[i].load(Ordering::Relaxed)),
            instances: core::array::from_fn(|i| self.instances[i].load(Ordering::Relaxed)),
            index_references: core::array::from_fn(|i| self.indices[i].load(Ordering::Relaxed)),
        }
    }
}

#[derive(Default)]
pub(super) struct PrimaryFrame {
    eyes: HashMap<Address, Current>,
    present: std::collections::HashSet<Address>,
    previews: HashMap<Address, (RetainedViewEntity, StaticMeshPromotionCandidate)>,
    successors: HashMap<Address, PreparedSuccessor>,
    preview_members: HashMap<(Entity, MainEntity), Address>,
    successor_members: std::collections::HashSet<(Entity, MainEntity)>,
    successor_stock: std::collections::HashSet<(Entity, MainEntity)>,
    pending_donors: HashMap<(Entity, MainEntity), DonorHold>,
    preview_stock: HashMap<(Entity, MainEntity), Address>,
    promoted: std::collections::HashSet<Address>,
    members: EntityHashMap<MainEntityHashMap<Option<StaticMeshCutScope>>>,
    views: HashMap<RetainedViewEntity, Entity>,
    changed: HashMap<RetainedViewEntity, MainEntityHashSet>,
}

impl PrimaryFrame {
    fn begin(&mut self) {
        self.present.clear();
        self.views.clear();
        self.changed.clear();
        for hold in self.pending_donors.values_mut() {
            hold.present = false;
        }
    }

    fn update(&mut self, current: Current) {
        let eye = current.eye;
        let view = current.view;
        let address = current.packet.address(eye);
        self.present.insert(address);
        let old = self.eyes.insert(address, current);
        let new = &self.eyes[&address];
        let regional_swap = self
            .successors
            .get(&address)
            .filter(|pending| old.is_some() && Arc::ptr_eq(&pending.packet.0, &new.packet.0));
        if old
            .as_ref()
            .is_none_or(|o| !Arc::ptr_eq(&o.packet.0, &new.packet.0))
        {
            let members = self.members.entry(eye).or_default();
            if let Some(o) = &old {
                if let Some(pending) = regional_swap {
                    for &id in pending.stock_removed.candidates() {
                        let id = MainEntity::from(id);
                        if members.get(&id) == Some(&address.1) {
                            members.remove(&id);
                        }
                    }
                } else {
                    for id in &o.packet.0.sources {
                        if members.get(id) == Some(&address.1) {
                            members.remove(id);
                        }
                    }
                }
                for id in &o.packet.0.aliases {
                    if members.get(id) == Some(&address.1) {
                        members.remove(id);
                    }
                }
            }
            if let Some(pending) = regional_swap {
                members.extend(
                    pending
                        .stock_added
                        .candidates()
                        .iter()
                        .map(|&id| (id.into(), address.1)),
                );
            } else {
                members.extend(new.packet.0.sources.iter().map(|&id| (id, address.1)));
            }
            members.extend(new.packet.0.aliases.iter().map(|&id| (id, address.1)));
        }
        self.views.insert(view, eye);
        if let Some(old) = &old
            && old.view != view
        {
            Self::changed_members(self.changed.entry(old.view).or_default(), old, None);
        }
        let previous = old.as_ref().filter(|c| c.view == view);
        if !previous.is_some_and(|c| {
            Arc::ptr_eq(&c.packet.0, &new.packet.0)
                && c.claims_source_draws() == new.claims_source_draws()
        }) {
            let ids = self.changed.entry(view).or_default();
            if let Some(pending) = regional_swap
                && let Some(previous) = previous
                && previous.claims_source_draws() == new.claims_source_draws()
            {
                ids.extend(
                    pending
                        .stock_added
                        .candidates()
                        .iter()
                        .chain(pending.stock_removed.candidates())
                        .map(|&id| MainEntity::from(id)),
                );
                for (from, to) in [(previous, new), (new, previous)] {
                    ids.extend(
                        from.packet
                            .0
                            .aliases
                            .iter()
                            .copied()
                            .filter(|id| to.packet.0.aliases.binary_search(id).is_err()),
                    );
                }
            } else {
                if let Some(previous) = previous {
                    Self::changed_members(ids, previous, Some(new));
                }
                Self::changed_members(ids, new, previous);
            }
        }
        let before = previous.and_then(|c| c.state.leased);
        let now = new.state.leased;
        if before.is_some() != now.is_some()
            || (before != now && new.packet.0.tier_aliases.is_some())
        {
            self.changed
                .entry(view)
                .or_default()
                .extend(new.packet.0.aliases.iter().copied());
        }
    }

    fn set_promoted(
        &mut self,
        address: Address,
        view: RetainedViewEntity,
        preview: Option<&StaticMeshPromotionCandidate>,
        active: bool,
    ) {
        let changed = if active {
            self.promoted.insert(address)
        } else {
            self.promoted.remove(&address)
        };
        if changed && let Some(p) = preview {
            self.changed
                .entry(view)
                .or_default()
                .extend(p.aliases().iter().copied());
        }
    }
    fn set_preview(
        &mut self,
        address: Address,
        view: RetainedViewEntity,
        proposed: Option<&StaticMeshPromotionCandidate>,
    ) {
        if self
            .previews
            .get(&address)
            .is_some_and(|(v, p)| *v == view && proposed.is_some_and(|q| p.same(q)))
        {
            return;
        }
        self.clear_preview(address);
        if let Some(p) = proposed {
            for &id in p.aliases() {
                self.preview_members.insert((address.0, id), address);
            }
            for d in p.proposal().delta() {
                self.preview_stock.insert((address.0, d.draw), address);
            }
            self.changed
                .entry(view)
                .or_default()
                .extend(p.proposal().delta().iter().map(|d| d.draw));
            self.changed
                .entry(view)
                .or_default()
                .extend(p.aliases().iter().copied());
            self.previews.insert(address, (view, p.clone()));
        }
    }
    fn clear_preview(&mut self, address: Address) {
        self.promoted.remove(&address);
        if let Some((view, old)) = self.previews.remove(&address) {
            for d in old.proposal().delta() {
                let key = (address.0, d.draw);
                if self.preview_stock.get(&key) == Some(&address) {
                    self.preview_stock.remove(&key);
                }
            }
            self.changed
                .entry(view)
                .or_default()
                .extend(old.proposal().delta().iter().map(|d| d.draw));
            for &id in old.aliases() {
                let key = (address.0, id);
                if self.preview_members.get(&key) == Some(&address) {
                    self.preview_members.remove(&key);
                }
            }
            self.changed
                .entry(view)
                .or_default()
                .extend(old.aliases().iter().copied());
        }
    }
    fn set_successor(
        &mut self,
        address: Address,
        view: RetainedViewEntity,
        staged: Option<&cut::RegionalSuccessor>,
    ) {
        if self.successors.get(&address).is_some_and(|old| {
            old.view == view
                && staged.is_some_and(|p| Arc::ptr_eq(&old.packet.0, &p.intent.packet.0))
        }) {
            return;
        }
        self.clear_successor(address);
        if let Some(staged) = staged {
            for &id in staged.added.candidates() {
                self.successor_members.insert((address.0, id.into()));
                self.changed.entry(view).or_default().insert(id.into());
            }
            let transfer = staged.routing.as_ref().and_then(|r| r.transfer.clone());
            if let Some(stock) = &transfer {
                for &id in &stock.release_ids {
                    self.successor_stock.insert((address.0, id));
                    self.changed.entry(view).or_default().insert(id);
                }
            }
            self.successors.insert(
                address,
                PreparedSuccessor {
                    view,
                    packet: staged.intent.packet.clone(),
                    aliases: staged.added.clone(),
                    stock_added: staged
                        .routing
                        .as_ref()
                        .map(|r| r.covered_added.clone())
                        .unwrap_or_default(),
                    stock_removed: staged
                        .routing
                        .as_ref()
                        .map(|r| r.covered_removed.clone())
                        .unwrap_or_default(),
                    transfer,
                },
            );
        }
    }

    fn clear_successor(&mut self, address: Address) {
        if let Some(pending) = self.successors.remove(&address) {
            if let Some(stock) = pending.transfer {
                for &id in &stock.release_ids {
                    self.successor_stock.remove(&(address.0, id));
                    self.changed.entry(pending.view).or_default().insert(id);
                }
            }
            for &id in pending.aliases.candidates() {
                self.successor_members.remove(&(address.0, id.into()));
                self.changed
                    .entry(pending.view)
                    .or_default()
                    .insert(id.into());
            }
        }
    }

    fn stage_donor(&mut self, donor: MainEntity, proposed: &StaticMeshRegionalDonor) {
        let view = RetainedViewEntity::new(proposed.eye.into(), None, 0);
        let Some(&eye) = self.views.get(&view) else {
            return;
        };
        let Some(current) = self.eyes.get(&proposed.incumbent.address(eye)) else {
            return;
        };
        if !proposed.matches(&current.packet)
            || current.state.leased.is_none()
            || current.packet.coverage_frame().is_none()
        {
            return;
        }
        let hold = self.pending_donors.entry((eye, donor)).or_insert_with(|| {
            self.changed.entry(view).or_default().insert(donor);
            DonorHold {
                view,
                present: false,
            }
        });
        hold.present = true;
    }

    fn previews_alias(&self, eye: Entity, id: MainEntity) -> bool {
        self.preview_members.contains_key(&(eye, id)) || self.successor_members.contains(&(eye, id))
    }
    fn changed_members(ids: &mut MainEntityHashSet, from: &Current, other: Option<&Current>) {
        if from.claims_source_draws() {
            ids.extend(from.packet.0.sources.iter().copied().filter(|id| {
                other.is_none_or(|p| {
                    !p.claims_source_draws()
                        || !p.packet.0.sources.contains(id)
                        || p.packet.is_authoritative_regional()
                            != from.packet.is_authoritative_regional()
                })
            }));
        }
        ids.extend(
            from.packet
                .0
                .aliases
                .iter()
                .filter(|id| other.is_none_or(|p| p.packet.0.aliases.binary_search(id).is_err()))
                .copied(),
        );
    }

    fn finish(&mut self) {
        self.pending_donors.retain(|&(_, donor), hold| {
            if !hold.present {
                self.changed.entry(hold.view).or_default().insert(donor);
            }
            hold.present
        });
        let stale: Vec<_> = self
            .previews
            .keys()
            .filter(|key| !self.present.contains(*key))
            .copied()
            .collect();
        for key in stale {
            self.clear_preview(key);
        }

        let stale: Vec<_> = self
            .successors
            .keys()
            .filter(|key| !self.present.contains(*key))
            .copied()
            .collect();
        for key in stale {
            self.clear_successor(key);
        }

        self.eyes.retain(|eye, old| {
            let present = self.present.contains(eye);
            if !present {
                if let Some(members) = self.members.get_mut(&eye.0) {
                    for id in old.packet.0.overlap.candidates() {
                        let id = MainEntity::from(*id);
                        if members.get(&id) == Some(&eye.1) {
                            members.remove(&id);
                        }
                    }
                    if members.is_empty() {
                        self.members.remove(&eye.0);
                    }
                }
                Self::changed_members(self.changed.entry(old.view).or_default(), old, None);
            }
            present
        });
    }

    fn for_member(&self, eye: Entity, id: MainEntity) -> Option<&Current> {
        let scope = self.members.get(&eye)?.get(&id)?;
        self.eyes.get(&(eye, *scope))
    }
    fn for_view(&self, view: RetainedViewEntity, id: MainEntity) -> Option<&Current> {
        self.for_member(*self.views.get(&view)?, id)
    }
}

pub(in crate::render::mesh) fn extract_primary(
    cameras: Extract<
        Query<
            (
                Entity,
                RenderEntity,
                &Camera,
                Option<&StaticMeshPrimaryPacket>,
                Option<&CpuVisibilitySelection>,
                Option<&StaticMeshPrimaryCut>,
                Option<&CpuVisibilityScopes>,
            ),
            (
                With<NoIndirectDrawing>,
                Or<(With<StaticMeshPrimaryPacket>, With<StaticMeshPrimaryCut>)>,
            ),
        >,
    >,
    staged_donors: Extract<Query<(Entity, &StaticMeshRegionalDonor)>>,
    mut buffers: ResMut<StaticMeshInstanceBuffers>,
    steady: Option<Res<StaticMeshPrimarySteady>>,
) {
    if cameras.is_empty() && buffers.primary.eyes.is_empty() && buffers.primary.changed.is_empty() {
        return;
    }
    let frame = &mut buffers.primary;
    frame.begin();
    for (main, eye, camera, packet, selection, cut, scopes) in cameras.iter() {
        if !camera.is_active {
            continue;
        }
        let mut add = |packet: &StaticMeshPrimaryPacket,
                       preview: Option<&StaticMeshPromotionCandidate>,
                       successor: Option<&cut::RegionalSuccessor>,
                       selection: Option<&CpuVisibilitySelection>| {
            let view = RetainedViewEntity::new(main.into(), None, 0);
            let address = packet.address(eye);
            frame.update(Current {
                eye,
                view,
                packet: packet.clone(),
                overlap: selection.is_some_and(|s| s.same_selection(&packet.0.overlap)),
                state: EyeState {
                    leased: steady.as_deref().and_then(|s| s.frontier(eye, packet)),
                    ..default()
                },
            });
            frame.set_successor(address, view, successor);
            frame.set_preview(packet.address(eye), view, preview);
            frame.set_promoted(
                packet.address(eye),
                view,
                preview,
                preview.is_some_and(|p| {
                    steady
                        .as_deref()
                        .and_then(|s| s.promotion_status(p))
                        .is_some_and(|s| s.emitting)
                }),
            );
        };
        if let (Some(cut), Some(scopes)) = (cut, scopes) {
            for (&key, slot) in &cut.slots {
                add(
                    &slot.packet,
                    slot.preview.as_ref(),
                    slot.successor.as_ref(),
                    scopes.get(key),
                );
            }
        } else if let Some(packet) = packet.filter(|p| p.bind_scope(None)) {
            add(packet, None, None, selection);
        }
    }
    for (entity, hold) in &staged_donors {
        frame.stage_donor(entity.into(), hold);
    }
    frame.finish();
}

/// Current direct primary deferred phase proof for the initial opaque/masked packet lane.
/// Use it in the same pre-render system as the asset authority and real image checks.
#[derive(SystemParam)]
pub struct StaticMeshPacketPhases<'w, 's> {
    visible: Query<'w, 's, &'static RenderVisibleEntities, With<NoIndirectDrawing>>,
    main_lod_views: Query<'w, 's, (), With<MainViewMeshLodCamera>>,
    main_lods: Query<'w, 's, &'static MainViewMeshLod>,
    planar_lods: Option<Res<'w, StockPlanarLods>>,
    forward_specialized: Res<'w, SpecializedMaterialPipelineCache>,
    forward_opaque: Res<'w, ViewBinnedRenderPhases<Opaque3d>>,
    forward_mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3d>>,
    depth_opaque: Res<'w, ViewBinnedRenderPhases<Opaque3dPrepass>>,
    depth_mask: Res<'w, ViewBinnedRenderPhases<AlphaMask3dPrepass>>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    bindings: Res<'w, bevy_render::material_bind_groups::MaterialBindGroupAllocators>,
    specialized: Res<'w, SpecializedPrepassMaterialPipelineCache>,
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    masked: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    pipelines: Res<'w, PipelineCache>,
    allocator: Res<'w, MeshAllocator>,
    material_instances: Res<'w, RenderMaterialInstances>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    mesh_instances: Res<'w, RenderMeshInstances>,
}

fn prepared_direct<P: BinnedPhaseItem>(
    phase: &BinnedRenderPhase<P>,
    batch: P::BatchSetKey,
    bin: P::BinKey,
    id: MainEntity,
) -> Option<()> {
    phase
        .has_prepared_direct_unbatchable(batch, bin, id)
        .then_some(())
}

fn checked_index_count(geometry: &ShadowDrawGeometry<'_>) -> Option<u32> {
    let RenderMeshBufferInfo::Indexed { count, .. } = geometry.mesh.buffer_info else {
        return None;
    };
    let range = &geometry.index.as_ref()?.range;
    (count != 0 && range.start.checked_add(count)? <= range.end).then_some(count)
}

impl StaticMeshPacketPhases<'_, '_> {
    /// Reads each covered draw once, including members outside the camera. An
    /// incomplete, duplicated or superseded source roster yields no report.
    /// A nonzero pending, forward or unsupported count prevents a deferred-only
    /// handoff even if all *visible* phase items are currently deferred.
    pub fn source_recipes(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> Option<StaticMeshSourceRecipes> {
        let current = rows.primary.eyes.get(&packet.address(eye))?;
        if !current.overlap || !Arc::ptr_eq(&packet.0, &current.packet.0) {
            return None;
        }
        self.recipes_for(&packet.0.sources, sources)
    }

    fn recipes_for(
        &self,
        expected: &MainEntityHashSet,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> Option<StaticMeshSourceRecipes> {
        let mut seen = MainEntityHashSet::default();
        let mut result = StaticMeshSourceRecipes::default();
        for (id, mesh, material, instances) in sources {
            if instances == 0 || !expected.contains(&id) || !seen.insert(id) {
                return None;
            }
            let Some(material) = self.materials.get(material.untyped()) else {
                result.pending += 1;
                continue;
            };
            if material.properties.reads_view_transmission_texture
                || !matches!(
                    (
                        &material.properties.render_phase_type,
                        &material.properties.alpha_mode
                    ),
                    (RenderPhaseType::Opaque, AlphaMode::Opaque)
                        | (RenderPhaseType::AlphaMask, AlphaMode::Mask(_))
                )
            {
                result.unsupported += 1;
                continue;
            }
            if material.properties.render_method != OpaqueRendererMethod::Deferred {
                result.forward += 1;
                continue;
            }
            let Some(geometry) =
                mesh.and_then(|id| ShadowDrawGeometry::get(id, &self.meshes, &self.allocator))
            else {
                result.pending += 1;
                continue;
            };
            let asset = geometry.mesh;
            let RenderMeshBufferInfo::Indexed { count, .. } = asset.buffer_info else {
                result.unsupported += 1;
                continue;
            };
            if count == 0
                || geometry.index.as_ref().is_none_or(|index| {
                    index
                        .range
                        .start
                        .checked_add(count)
                        .is_none_or(|end| end > index.range.end)
                })
            {
                result.pending += 1;
                continue;
            }
            if asset.primitive_topology() != PrimitiveTopology::TriangleList
                || asset.has_morph_targets()
                || asset.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
                || asset.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
            {
                result.unsupported += 1;
            } else if matches!(
                material.properties.render_phase_type,
                RenderPhaseType::Opaque
            ) {
                result.deferred_opaque += 1;
            } else {
                result.deferred_mask += 1;
            }
        }
        (seen.len() == expected.len()).then_some(result)
    }

    /// Revalidate the complete source partition on an inward transition. Culled
    /// sources are counted separately. They must belong to the full CPU overlap
    /// selection; only CPU-visible sources need current stock direct items.
    /// Returns (visible sources, culled sources).
    pub fn source_ready(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> Option<(usize, usize)> {
        let current = rows.primary.eyes.get(&packet.address(eye))?;
        if !current.overlap || !Arc::ptr_eq(&current.packet.0, &packet.0) {
            return None;
        }
        self.ready_for(current, rows, &packet.0.sources, sources, None)
    }

    /// Physical indexed work of the prepared stock deferred footprint. The
    /// caller must still observe that exact work in a stock submission.
    pub fn prepared_deferred_source_work(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
        work_items: &mut Vec<StaticMeshStockWorkItem>,
    ) -> Option<StaticMeshSourceReceipt> {
        let current = rows.primary.eyes.get(&packet.address(eye))?;
        if !current.overlap || !Arc::ptr_eq(&packet.0, &current.packet.0) {
            return None;
        }
        let mut work = StaticMeshSourceReceipt::default();
        self.ready_for(
            current,
            rows,
            &packet.0.sources,
            sources,
            Some((&mut work, work_items)),
        )?;
        Some(work)
    }

    fn ready_for(
        &self,
        current: &Current,
        rows: &StaticMeshInstanceBuffers,
        expected: &MainEntityHashSet,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
        mut deferred_work: Option<(
            &mut StaticMeshSourceReceipt,
            &mut Vec<StaticMeshStockWorkItem>,
        )>,
    ) -> Option<(usize, usize)> {
        let eye = current.eye;
        let visible = self.visible.get(eye).ok()?.get::<Mesh3d>()?;
        let mut seen = MainEntityHashSet::default();
        let mut count = 0;
        for (id, mesh, material, instances) in sources {
            if visible.entities_gpu_culling.contains_key(&id) {
                return None;
            }
            if instances == 0 || !expected.contains(&id) || !seen.insert(id) {
                return None;
            }
            let Ok(visible_index) = visible
                .entities_cpu_culling
                .binary_search_by_key(&id, |(_, main)| *main)
            else {
                continue;
            };
            let mesh = mesh?;
            if self.mesh_instances.mesh_asset_id(id)? != mesh
                || self.material_instances.mesh_material(id)? != material.untyped()
            {
                return None;
            }
            let physical = ShadowDrawGeometry::get(mesh, &self.meshes, &self.allocator)?;
            let indices = checked_index_count(&physical)?;
            let static_group = rows.contains_group(id);
            if static_group {
                if rows.instance_count(id, mesh)? != instances {
                    return None;
                }
            } else if instances != 1 {
                return None;
            }
            let mat = self.materials.get(material.untyped())?;
            self.material_instances
                .bind_group(id, &self.materials, &self.bindings)?;
            let view = current.view;
            let slabs = self.allocator.mesh_slabs(&mesh)?;
            let bin = OpaqueNoLightmap3dBinKey {
                asset_id: mesh.untyped(),
            };
            let opaque = matches!(mat.properties.render_phase_type, RenderPhaseType::Opaque);
            if !opaque && !matches!(mat.properties.render_phase_type, RenderPhaseType::AlphaMask) {
                return None;
            }
            let deferred = mat.properties.render_method == OpaqueRendererMethod::Deferred;
            if !deferred {
                let pipeline = *self.forward_specialized.get(&view)?.get(&id)?;
                self.pipelines.get_render_pipeline(pipeline)?;
                if opaque {
                    let batch = Opaque3dBatchSetKey {
                        pipeline,
                        draw_function: mat
                            .properties
                            .get_draw_function(MainPassOpaqueDrawFunction)?,
                        slabs: slabs.clone(),
                        material_bind_group_index: Some(mat.binding.group.0),
                        lightmap_slab: None,
                    };
                    prepared_direct(
                        self.forward_opaque.get(&view)?,
                        batch,
                        Opaque3dBinKey {
                            asset_id: mesh.untyped(),
                        },
                        id,
                    )?;
                } else {
                    let batch = OpaqueNoLightmap3dBatchSetKey {
                        pipeline,
                        draw_function: mat
                            .properties
                            .get_draw_function(MainPassAlphaMaskDrawFunction)?,
                        slabs: slabs.clone(),
                        material_bind_group_index: Some(mat.binding.group.0),
                    };
                    prepared_direct(self.forward_mask.get(&view)?, batch, bin.clone(), id)?;
                }
            }
            if deferred
                || (opaque && self.depth_opaque.contains_key(&view))
                || (!opaque && self.depth_mask.contains_key(&view))
            {
                let (_, pipeline, draw_function) = *self.specialized.get(&view)?.get(&id)?;
                self.pipelines.get_render_pipeline(pipeline)?;
                let depth_only = !deferred
                    && opaque
                    && Some(draw_function)
                        == mat
                            .properties
                            .get_draw_function(PrepassOpaqueDepthOnlyDrawFunction);
                let batch = OpaqueNoLightmap3dBatchSetKey {
                    pipeline,
                    draw_function,
                    slabs,
                    material_bind_group_index: (!depth_only).then_some(mat.binding.group.0),
                };
                match (deferred, opaque) {
                    (true, true) => prepared_direct(self.opaque.get(&view)?, batch, bin, id)?,
                    (true, false) => prepared_direct(self.masked.get(&view)?, batch, bin, id)?,
                    (false, true) => {
                        prepared_direct(self.depth_opaque.get(&view)?, batch, bin, id)?
                    }
                    (false, false) => prepared_direct(self.depth_mask.get(&view)?, batch, bin, id)?,
                }
            }
            if let Some((work, items)) = &mut deferred_work {
                if !deferred {
                    return None;
                }
                let mut effective = (mesh, indices);
                let main = self
                    .main_lod_views
                    .contains(eye)
                    .then(|| {
                        self.main_lods
                            .get(visible.entities_cpu_culling[visible_index].0)
                            .ok()
                            .filter(|lod| {
                                if static_group {
                                    lod.0.current(id, mesh, rows)
                                } else {
                                    self.mesh_instances
                                        .render_mesh_queue_data(id)
                                        .is_some_and(|mesh| mesh.main_view_singleton_lod())
                                        && lod.singleton_current(mesh, Some(material.untyped()))
                                }
                            })
                    })
                    .flatten();
                let planar = if static_group {
                    self.planar_lods
                        .as_deref()
                        .and_then(|planar| {
                            if opaque {
                                planar.phase::<Opaque3dDeferred>(eye)
                            } else {
                                planar.phase::<AlphaMask3dDeferred>(eye)
                            }
                        })
                        .and_then(|phase| phase.choice(id))
                } else {
                    None
                };
                if let Some(alternate) = DrawMesh::color_geometry_override(
                    mesh,
                    main,
                    planar,
                    &self.meshes,
                    &self.allocator,
                ) {
                    effective = (alternate.id, checked_index_count(&alternate)?);
                }
                let (effective_mesh, effective_indices) = effective;
                let phase = if opaque { 2 } else { 3 };
                let indexed = u64::from(instances) * u64::from(effective_indices);
                work.draws[phase] = work.draws[phase].checked_add(1)?;
                work.instances[phase] = work.instances[phase].checked_add(u64::from(instances))?;
                work.index_references[phase] = work.index_references[phase].checked_add(indexed)?;
                items.push(StaticMeshStockWorkItem {
                    entity: id,
                    mesh: effective_mesh,
                    phase: phase - 2,
                    indices: indexed,
                });
            }
            count += 1;
        }
        (seen.len() == expected.len()).then(|| (count, seen.len() - count))
    }

    fn prepared_alias(
        &self,
        current: &Current,
        buffers: &StaticMeshInstanceBuffers,
        id: MainEntity,
    ) -> Result<(), &'static str> {
        let candidate = buffers
            .ranges
            .get(&id)
            .and_then(Option::as_ref)
            .ok_or("alias model range unavailable")?;
        if candidate.eye != current.eye || !candidate.is_partition() {
            return Err("alias model range has a different owner");
        }
        let mesh = candidate
            .source
            .mesh
            .ok_or("alias range mesh unavailable")?;
        if self.mesh_instances.mesh_asset_id(id) != Some(mesh) {
            return Err("alias extracted mesh differs from range");
        }
        let material_id = candidate
            .source
            .material
            .ok_or("alias range material unavailable")?
            .untyped();
        if self.material_instances.mesh_material(id) != Some(material_id) {
            return Err("alias extracted material differs from range");
        }
        let mat = self
            .materials
            .get(material_id)
            .ok_or("alias material backing unavailable")?;
        if mat.properties.render_method != OpaqueRendererMethod::Deferred {
            return Err("alias material is not deferred");
        }
        let (_, pipeline, draw_function) = *self
            .specialized
            .get(&current.view)
            .and_then(|view| view.get(&id))
            .ok_or("alias specialization unavailable")?;
        self.pipelines
            .get_render_pipeline(pipeline)
            .ok_or("alias pipeline compiling")?;
        let batch = OpaqueNoLightmap3dBatchSetKey {
            draw_function,
            pipeline,
            material_bind_group_index: Some(mat.binding.group.0),
            slabs: self
                .allocator
                .mesh_slabs(&mesh)
                .ok_or("alias mesh allocation unavailable")?,
        };
        let bin = OpaqueNoLightmap3dBinKey {
            asset_id: mesh.untyped(),
        };
        let queued = match mat.properties.render_phase_type {
            RenderPhaseType::Opaque => self
                .opaque
                .get(&current.view)
                .and_then(|view| view.non_mesh_items.get(&(batch, bin)))
                .is_some_and(|item| item.entities.contains_key(&id)),
            RenderPhaseType::AlphaMask => self
                .masked
                .get(&current.view)
                .and_then(|view| view.non_mesh_items.get(&(batch, bin)))
                .is_some_and(|item| item.entities.contains_key(&id)),
            _ => return Err("alias material phase unsupported"),
        };
        queued.then_some(()).ok_or("alias phase item unavailable")
    }
}

impl StaticMeshInstanceBuffers {
    /// Whether a current authoritative cut supplies this source's deferred color.
    pub fn authoritative_source_covered(&self, view: RetainedViewEntity, id: MainEntity) -> bool {
        self.primary
            .views
            .get(&view)
            .is_some_and(|&eye| self.primary.pending_donors.contains_key(&(eye, id)))
            || self.primary.for_view(view, id).is_some_and(|current| {
                current.packet.0.sources.contains(&id)
                    && current.state.leased.is_some()
                    && current.packet.coverage_frame().is_some()
            })
    }

    pub(super) fn reserves_primary_ranges(&self, eye: Entity, ids: &[MainEntity]) -> bool {
        ids.iter().any(|&id| self.primary.previews_alias(eye, id))
            || ids.iter().any(|id| {
                self.primary
                    .for_member(eye, *id)
                    .is_some_and(|s| s.packet.0.aliases.binary_search(id).is_ok())
            })
    }

    /// Whether the primary transaction requires an individually recorded stock draw.
    /// An authoritative product can acquire coverage without a stock draw witness.
    pub(crate) fn primary_source_witness(&self, view: RetainedViewEntity, id: MainEntity) -> bool {
        self.primary.views.get(&view).is_some_and(|&eye| {
            self.primary.preview_stock.contains_key(&(eye, id))
                || self.primary.successor_stock.contains(&(eye, id))
        }) || self.primary.for_view(view, id).is_some_and(|s| {
            !s.packet.is_authoritative_regional() && s.packet.0.sources.contains(&id)
        })
    }

    /// A named deferred alias supplies all model rows itself. Its phase item
    /// still uses the stock pipeline and material but needs no automatic GPU
    /// preprocessing output, including for other entities sharing its bin.
    pub(crate) fn primary_alias(&self, view: RetainedViewEntity, id: MainEntity) -> bool {
        self.primary
            .views
            .get(&view)
            .is_some_and(|&eye| self.primary.previews_alias(eye, id))
            || self
                .primary
                .for_view(view, id)
                .is_some_and(|s| s.packet.0.aliases.binary_search(&id).is_ok())
    }

    pub(in crate::render::mesh) fn admitted_deferred_alias<P: PhaseItem>(
        &self,
        eye: Option<Entity>,
        id: MainEntity,
    ) -> bool {
        let Some(eye) = eye else {
            return false;
        };
        self.primary.for_member(eye, id).is_some_and(|s| {
            s.state
                .selected
                .and_then(|f| s.packet.frontier_aliases(f))
                .is_some_and(|aliases| aliases.binary_search(&id).is_ok())
        }) && matches!(stock_planar_lods::static_color_phase::<P>(), Some(2 | 3))
            && self
                .ranges
                .get(&id)
                .and_then(Option::as_ref)
                .is_some_and(|candidate| {
                    candidate.eye == eye && candidate.ready.is_some() && candidate.admitted()
                })
    }

    pub(crate) fn primary_rebin(
        &self,
        view: RetainedViewEntity,
    ) -> impl Iterator<Item = &MainEntity> {
        self.primary.changed.get(&view).into_iter().flatten()
    }

    pub(crate) fn primary_requeue<'a>(
        &'a self,
        view: RetainedViewEntity,
        visible: &'a RenderVisibleEntitiesClass,
    ) -> impl Iterator<Item = (&'a Entity, &'a MainEntity)> {
        self.primary_rebin(view).filter_map(move |id| {
            let index = visible
                .entities_cpu_culling
                .binary_search_by_key(id, |(_, entity)| *entity)
                .ok()?;
            let (render, main) = &visible.entities_cpu_culling[index];
            Some((render, main))
        })
    }

    pub(crate) fn primary_rebin_contains(&self, view: RetainedViewEntity, id: &MainEntity) -> bool {
        self.primary
            .changed
            .get(&view)
            .is_some_and(|ids| ids.contains(id))
    }

    /// Called after PrepareStaticMeshInstances and the view owner's current phase,
    /// texture, material and source checks. Source is the default on every extraction.
    /// An exact cloned membership authenticates this transaction across world handoff.
    /// A failed or duplicate commit cannot partially activate a packet.
    pub fn commit_primary_ranges(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        frontier: StaticMeshRangeFrontier,
        phases: &StaticMeshPacketPhases,
    ) -> bool {
        if packet.regional_coverage(frontier).is_some() {
            return false;
        }
        self.commit_primary_ranges_checked(eye, packet, frontier, phases)
    }

    fn commit_primary_ranges_checked(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        frontier: StaticMeshRangeFrontier,
        phases: &StaticMeshPacketPhases,
    ) -> bool {
        if packet.scope().is_some() && packet.0.authority.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let Some(aliases) = packet.frontier_aliases(frontier) else {
            return false;
        };
        if !self
            .primary
            .eyes
            .get(&packet.address(eye))
            .is_some_and(|s| {
                s.state.selected.is_none()
                    && s.overlap
                    && Arc::ptr_eq(&s.packet.0, &packet.0)
                    && aliases
                        .iter()
                        .all(|id| phases.prepared_alias(s, self, *id).is_ok())
            })
        {
            return false;
        }
        if !self.set_range_frontier(eye, aliases, frontier) {
            return false;
        }
        self.primary
            .eyes
            .get_mut(&packet.address(eye))
            .unwrap()
            .state
            .selected = Some(frontier);
        true
    }

    pub(in crate::render::mesh) fn primary_blocks<P: PhaseItem>(
        &self,
        eye: Option<Entity>,
        id: MainEntity,
    ) -> bool {
        if stock_planar_lods::static_color_phase::<P>().is_some()
            && eye.is_some_and(|eye| self.primary.pending_donors.contains_key(&(eye, id)))
        {
            return true;
        }
        if eye
            .and_then(|e| self.primary.preview_stock.get(&(e, id)))
            .is_some_and(|key| self.primary.promoted.contains(key))
            && stock_planar_lods::static_color_phase::<P>().is_some()
        {
            return true;
        }
        if eye.is_some_and(|eye| self.primary.previews_alias(eye, id))
            && stock_planar_lods::static_color_phase::<P>().is_some()
        {
            return true;
        }
        let Some(current) = eye.and_then(|eye| self.primary.for_member(eye, id)) else {
            return false;
        };
        if stock_planar_lods::static_color_phase::<P>().is_none() {
            return false;
        }
        if current.state.leased.is_some() {
            // The leased phase item uses its own verified draw callback. A
            // stale ordinary stock item cannot double-emit this footprint.
            return current.packet.0.sources.contains(&id)
                || current.packet.0.aliases.binary_search(&id).is_ok();
        }
        let Some(frontier) = current.state.selected else {
            return current.packet.0.aliases.binary_search(&id).is_ok();
        };
        current.packet.0.sources.contains(&id)
            || (current.packet.0.tier_aliases.is_some()
                && current.packet.0.aliases.binary_search(&id).is_ok()
                && current
                    .packet
                    .frontier_aliases(frontier)
                    .is_none_or(|aliases| aliases.binary_search(&id).is_err()))
    }

    pub(in crate::render::mesh) fn primary_claims(&self, eye: Entity, entity: MainEntity) -> bool {
        self.primary.for_member(eye, entity).is_some_and(|current| {
            current.claims_source_draws() && current.packet.0.sources.contains(&entity)
                || current.packet.0.aliases.binary_search(&entity).is_ok()
        }) || self.primary.pending_donors.contains_key(&(eye, entity))
            || self.primary.preview_stock.contains_key(&(eye, entity))
            || self.primary.previews_alias(eye, entity)
    }

    pub(in crate::render::mesh) fn observe_primary<P: PhaseItem>(
        &self,
        eye: Option<Entity>,
        id: MainEntity,
        count: u32,
        instances: u32,
    ) {
        let Some(eye) = eye else { return };
        let delta = self
            .primary
            .preview_stock
            .get(&(eye, id))
            .and_then(|key| self.primary.eyes.get(key));
        let counters = if let Some(current) = delta {
            &current.state.delta
        } else if let Some(current) = self
            .primary
            .for_member(eye, id)
            .filter(|s| s.packet.0.sources.contains(&id))
        {
            &current.state.stock
        } else {
            return;
        };
        if let Some(i) = stock_planar_lods::static_color_phase::<P>() {
            counters.observe(i, count, instances);
        }
    }

    pub fn primary_source_receipt(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
    ) -> Option<StaticMeshSourceReceipt> {
        let current = self.primary.eyes.get(&packet.address(eye))?;
        Arc::ptr_eq(&current.packet.0, &packet.0).then(|| current.state.stock.read())
    }

    fn promotion_triangle_list(
        &self,
        eye: Entity,
        candidate: &StaticMeshPromotionCandidate,
    ) -> bool {
        let key = candidate.proposal().outgoing().packet.address(eye);
        self.primary
            .eyes
            .get(&key)
            .is_some_and(|c| !c.state.delta.incomplete_triangle.load(Ordering::Relaxed))
    }
    /// Successful actual ordinary indexed draws for the newly claimed stock
    /// group, while it still owns physical output during dark preparation.
    pub fn promotion_stock_receipt(
        &self,
        eye: Entity,
        candidate: &StaticMeshPromotionCandidate,
    ) -> Option<StaticMeshSourceReceipt> {
        let address = candidate.proposal().outgoing().packet.address(eye);
        let (_, p) = self.primary.previews.get(&address)?;
        p.same(candidate)
            .then(|| {
                self.primary
                    .eyes
                    .get(&address)
                    .map(|c| c.state.delta.read())
            })
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Shadow;
    use bevy_core_pipeline::core_3d::Opaque3d;

    #[test]
    fn complete_deferred_recipe_rejects_each_incomplete_or_mixed_roster() {
        let mut recipe = StaticMeshSourceRecipes::default();
        assert!(!recipe.all_deferred());
        recipe.deferred_opaque = 44;
        recipe.deferred_mask = 44;
        assert!(recipe.all_deferred());
        recipe.forward = 6;
        assert!(!recipe.all_deferred());
        recipe.forward = 0;
        recipe.pending = 1;
        assert!(!recipe.all_deferred());
        recipe.pending = 0;
        recipe.unsupported = 1;
        assert!(!recipe.all_deferred());
    }

    #[test]
    fn distinct_tier_membership_spans_are_exclusive_and_can_warm_independently() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let source = MainEntity::from(world.spawn_empty().id());
        let children = MainEntity::from(world.spawn_empty().id());
        let parent = MainEntity::from(world.spawn_empty().id());
        let generation = NonZeroU64::MIN;
        use StaticMeshRangeFrontier::{Children, Parent};

        let cold = StaticMeshPrimaryPacket::with_tier_aliases(generation, [source], [children], [])
            .unwrap();
        assert_eq!(cold.frontier_aliases(Children), Some([children].as_slice()));
        assert_eq!(cold.frontier_aliases(Parent), None);
        assert_eq!(
            cold.steady_selection(Children, Parent).candidates(),
            &[children.id()]
        );
        assert!(
            StaticMeshPrimaryPacket::with_tier_aliases(
                generation,
                [source],
                [children],
                [children]
            )
            .is_none()
        );
        let warm =
            StaticMeshPrimaryPacket::with_tier_aliases(generation, [source], [children], [parent])
                .unwrap();
        assert_eq!(
            warm.steady_selection(Children, Children).candidates(),
            &[children.id()]
        );
        assert_eq!(
            warm.steady_selection(Parent, Parent).candidates(),
            &[parent.id()]
        );
        let prep = warm.steady_selection(Children, Parent);
        assert!(
            prep.candidates().contains(&parent.id()) && prep.candidates().contains(&children.id())
        );
        assert!(!prep.candidates().contains(&source.id()));
        assert!(warm.steady_recovery(prep).is_some());
        assert!(warm.completed_frontier().is_none());
        warm.0
            .authority
            .completed
            .store((42 << 2) | u64::from(Parent.hint()), Ordering::Release);
        assert_eq!(warm.completed_frontier(), Some((42, Parent)));
        warm.withdraw_steady();
        assert!(warm.completed_frontier().is_none());
        let mut buffers = StaticMeshInstanceBuffers::default();
        buffers.primary.update(Current {
            state: default(),
            view: RetainedViewEntity::new(eye.into(), None, 0),
            eye,
            packet: warm,
            overlap: true,
        });
        assert!(!buffers.primary_blocks::<Opaque3d>(Some(eye), source));
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), children));
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), parent));
        buffers
            .primary
            .eyes
            .get_mut(&(eye, None))
            .unwrap()
            .state
            .selected = Some(Children);
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), source));
        assert!(!buffers.primary_blocks::<Opaque3d>(Some(eye), children));
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), parent));
        buffers
            .primary
            .eyes
            .get_mut(&(eye, None))
            .unwrap()
            .state
            .selected = Some(Parent);
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), source));
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), children));
        assert!(!buffers.primary_blocks::<Opaque3d>(Some(eye), parent));
    }

    #[test]
    fn late_tier_add_preserves_only_the_exact_outgoing_authority() {
        use StaticMeshRangeFrontier::{Children, Parent};
        let mut world = World::new();
        let [s, a, b, other] = core::array::from_fn(|_| MainEntity::from(world.spawn_empty().id()));
        let make = |src, child, parent: Option<MainEntity>| {
            StaticMeshPrimaryPacket::with_tier_aliases(NonZeroU64::MIN, [src], [child], parent)
                .unwrap()
        };
        let old = make(s, a, None);
        let mut next = make(s, a, Some(b));
        assert!(!make(other, a, Some(b)).continue_with_added_tier(&old));
        assert!(!make(s, other, Some(b)).continue_with_added_tier(&old));
        assert!(next.continue_with_added_tier(&old));
        assert!(next.same_tier(&old, Children));
        assert!(!next.same_tier(&old, Parent));
        assert!(!make(s, a, Some(other)).continue_with_added_tier(&old));
        next.0
            .authority
            .completed
            .store((45 << 2) | u64::from(Parent.hint()), Ordering::Release);
        assert_eq!(next.completed_frontier(), Some((45, Parent)));
        assert!(old.completed_frontier().is_none());
        old.withdraw_steady();
        assert!(next.0.authority.withdrawn.load(Ordering::Acquire));
    }

    #[test]
    fn two_direct_eyes_choose_and_release_a_shared_source_independently() {
        let mut world = World::new();
        let [main, mirror, source, a, b] = core::array::from_fn(|_| world.spawn_empty().id());
        let source = MainEntity::from(source);
        let packet = |alias: Entity| {
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [source], [alias.into()]).unwrap()
        };
        let (m, r) = (packet(a), packet(b));
        let current = |eye: Entity, p: &StaticMeshPrimaryPacket| Current {
            view: RetainedViewEntity::new(eye.into(), None, 0),
            eye,
            packet: p.clone(),
            overlap: true,
            state: default(),
        };
        let mut rows = StaticMeshInstanceBuffers::default();
        rows.primary.update(current(main, &m));
        rows.primary.update(current(mirror, &r));
        rows.primary.finish();
        rows.primary
            .eyes
            .get_mut(&(main, None))
            .unwrap()
            .state
            .selected = Some(StaticMeshRangeFrontier::Parent);
        assert!(rows.primary_blocks::<Opaque3d>(Some(main), source));
        assert!(!rows.primary_blocks::<Opaque3d>(Some(mirror), source));
        assert!(rows.primary_blocks::<Opaque3d>(Some(mirror), b.into()));
        assert!(!rows.primary_blocks::<Shadow>(Some(main), source));
        rows.observe_primary::<Opaque3d>(Some(mirror), source, 13, 2);
        assert_eq!(
            rows.primary_source_receipt(mirror, &r)
                .unwrap()
                .index_references[4],
            26
        );
        assert_eq!(
            rows.primary_source_receipt(main, &m)
                .unwrap()
                .index_references[4],
            0
        );
        assert!(rows.primary_source_receipt(mirror, &m).is_none());
        let main_view = RetainedViewEntity::new(main.into(), None, 0);
        let mirror_view = RetainedViewEntity::new(mirror.into(), None, 0);
        rows.primary.begin();
        rows.primary.update(current(main, &m));
        rows.primary.finish();
        assert!(rows.primary_source_witness(main_view, source));
        assert!(!rows.primary_source_witness(mirror_view, source));
        assert!(rows.primary_rebin_contains(mirror_view, &source));
        assert!(!rows.primary_rebin_contains(main_view, &source));
    }

    #[test]
    fn one_eye_switches_sources_and_aliases_without_gating_shadow_commands() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let source = MainEntity::from(world.spawn_empty().id());
        let alias = MainEntity::from(world.spawn_empty().id());
        let generation = NonZeroU64::new(1).unwrap();
        assert!(StaticMeshPrimaryPacket::new(generation, [source, source], [alias]).is_none());
        assert!(StaticMeshPrimaryPacket::new(generation, [source], [source]).is_none());
        let packet = StaticMeshPrimaryPacket::new(generation, [source], [alias]).unwrap();
        let invalid = StaticMeshPrimaryPacket::new(generation, [source], [alias]).unwrap();
        assert!(
            packet
                .overlap_selection()
                .same_selection(&packet.overlap_selection())
        );
        assert!(
            !packet
                .overlap_selection()
                .same_selection(&invalid.overlap_selection())
        );
        let mut buffers = StaticMeshInstanceBuffers::default();
        buffers.primary.update(Current {
            state: default(),
            eye,
            view: RetainedViewEntity::new(eye.into(), None, 0),
            packet: packet.clone(),
            overlap: true,
        });
        assert!(!buffers.primary_blocks::<Opaque3d>(Some(eye), source));
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), alias));
        buffers
            .primary
            .eyes
            .get_mut(&(eye, None))
            .unwrap()
            .state
            .selected = Some(StaticMeshRangeFrontier::Children);
        assert!(buffers.primary_blocks::<Opaque3d>(Some(eye), source));
        assert!(!buffers.primary_blocks::<Opaque3d>(Some(eye), alias));
        assert!(!buffers.primary_blocks::<Opaque3d>(Some(other), source));
        assert!(!buffers.primary_blocks::<Shadow>(Some(eye), source));
        assert!(buffers.primary_source_receipt(eye, &invalid).is_none());
        buffers.observe_primary::<Opaque3d>(Some(eye), source, 7, 3);
        buffers.observe_primary::<Opaque3d>(Some(other), source, 9, 4);
        buffers.observe_primary::<Shadow>(Some(eye), source, 10, 2);
        let receipt = buffers.primary_source_receipt(eye, &packet).unwrap();
        assert_eq!(receipt.draws, [0, 0, 0, 0, 1, 0]);
        assert_eq!(receipt.instances[4], 3);
        assert_eq!(receipt.index_references[4], 21);
    }
}
