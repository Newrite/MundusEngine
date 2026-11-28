//! Exact authored row identities for selectively promoting an already covered
//! footprint. World records and placement IDs are resolved by the caller once.
use super::*;
use core::{num::NonZeroU32, ops::Range};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaticMeshCoverageSlab {
    /// Fingerprint of the authoritative cell, its semantic membership and ordered row layout.
    pub identity: [u8; 32],
    pub rows: core::num::NonZeroU32,
}

/// One shared registry for the current world/room/placement source generation.
/// All plans use its canonical slab numbering. A newly mounted source creates
/// a fresh basis even when some slabs have identical contents.
#[derive(Clone)]
pub struct StaticMeshCoverageBasis(Arc<[StaticMeshCoverageSlab]>);
impl StaticMeshCoverageBasis {
    /// Supply a strictly identity-sorted table. Duplicate physical layouts and
    /// unsorted tables cannot accidentally alias different canonical row indices.
    pub fn new(slabs: Box<[StaticMeshCoverageSlab]>) -> Option<Self> {
        if slabs.is_empty()
            || slabs.len() > u32::MAX as usize
            || slabs.windows(2).any(|a| a[0].identity >= a[1].identity)
        {
            return None;
        }
        Some(Self(slabs.into()))
    }
    pub fn slabs(&self) -> &[StaticMeshCoverageSlab] {
        &self.0
    }
    pub fn same_basis(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticMeshCanonicalRun {
    pub slab: u32,
    pub rows: Range<u32>,
}

/// Ordered mapping of one *actual* source/model range to authored placement rows.
/// Construction verifies disjointness without reordering the physical mapping.
/// The owner creates this from the very same source classification/gather that
/// emitted the actual instances; equal transforms alone cannot identify a row.
#[derive(Clone)]
pub struct StaticMeshCanonicalRows(Arc<CanonicalRows>);
struct CanonicalRows {
    basis: StaticMeshCoverageBasis,
    ordered: Box<[StaticMeshCanonicalRun]>,
    count: u32,
}
impl StaticMeshCanonicalRows {
    pub fn new(
        basis: &StaticMeshCoverageBasis,
        runs: Box<[StaticMeshCanonicalRun]>,
    ) -> Option<Self> {
        if runs.is_empty() {
            return None;
        }
        let mut count = 0u32;
        for run in &runs {
            if run.rows.start >= run.rows.end
                || run.rows.end > basis.0.get(run.slab as usize)?.rows.get()
            {
                return None;
            }
            count = count.checked_add(run.rows.end - run.rows.start)?;
        }
        let mut sorted: Vec<_> = runs.iter().collect();
        sorted.sort_unstable_by_key(|r| (r.slab, r.rows.start));
        if sorted
            .windows(2)
            .any(|w| w[0].slab == w[1].slab && w[0].rows.end > w[1].rows.start)
        {
            return None;
        }
        Some(Self(Arc::new(CanonicalRows {
            basis: basis.clone(),
            ordered: runs,
            count,
        })))
    }
    pub fn row_count(&self) -> u32 {
        self.0.count
    }
    pub fn basis(&self) -> &StaticMeshCoverageBasis {
        &self.0.basis
    }
    pub fn runs(&self) -> &[StaticMeshCanonicalRun] {
        &self.0.ordered
    }
}

/// Captured once from the original draw-to-placement map, while the stream
/// verifies stable ID, base and pose. The entire ordinary draw must be in the
/// requested delta, with the currently bound material.
pub struct StaticMeshStockCoverage {
    pub draw: MainEntity,
    pub material: AssetId<StandardMaterial>,
    pub rows: StaticMeshCanonicalRows,
}

/// One physical draw binding belonging to a regional product.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaticMeshRegionalBinding {
    /// Entity allowed to draw this range for the packet's view.
    pub representative: MainEntity,
    /// Indexed mesh that must have a prepared allocation.
    pub mesh: AssetId<Mesh>,
    /// Material that must have a prepared binding.
    pub material: AssetId<StandardMaterial>,
    /// Number of model rows in the actual GPU draw range.
    pub instance_rows: NonZeroU32,
}

#[derive(PartialEq)]
pub(super) struct RegionalCoverage {
    pub(super) product: [u8; 32],
    pub(super) bindings: Box<[StaticMeshRegionalBinding]>,
    authority: Option<Cover>,
}

impl RegionalCoverage {
    pub(super) fn same_authority(&self, other: &Self) -> bool {
        self.authority
            .as_ref()
            .zip(other.authority.as_ref())
            .is_some_and(|(a, b)| a.same(b))
    }

    pub(super) fn transfers(
        &self,
        other: &Self,
        release: &[StaticMeshStockCoverage],
        absorb: &[StaticMeshStockCoverage],
    ) -> bool {
        self.authority
            .as_ref()
            .zip(other.authority.as_ref())
            .is_some_and(|(old, new)| {
                old.basis.same_basis(&new.basis)
                    && (!release.is_empty() || !absorb.is_empty())
                    && old.difference_matches(new, release)
                    && new.difference_matches(old, absorb)
            })
    }

    pub(super) fn new(
        product: [u8; 32],
        stock: &StaticMeshStockRoster,
        covered: &[StaticMeshCanonicalRows],
        aliases: &[MainEntity],
        bindings: impl IntoIterator<Item = StaticMeshRegionalBinding>,
    ) -> Option<Self> {
        if !stock.matches_row_coverage(covered) {
            return None;
        }
        Self::bind(product, aliases, bindings, None)
    }

    pub(super) fn authoritative(
        product: [u8; 32],
        authoritative_rows: &[StaticMeshCanonicalRows],
        product_rows: &[StaticMeshCanonicalRows],
        aliases: &[MainEntity],
        bindings: Box<[StaticMeshRegionalBinding]>,
    ) -> Option<Self> {
        let basis = authoritative_rows.first()?.basis();
        let material = AssetId::default();
        let authority = Cover::collect(
            basis,
            authoritative_rows.iter().map(|rows| (material, rows)),
        )?;
        let covered = Cover::collect(basis, product_rows.iter().map(|rows| (material, rows)))?;
        if !authority.same(&covered) {
            return None;
        }
        Self::bind(product, aliases, bindings.into_vec(), Some(authority))
    }

    fn bind(
        product: [u8; 32],
        aliases: &[MainEntity],
        bindings: impl IntoIterator<Item = StaticMeshRegionalBinding>,
        authority: Option<Cover>,
    ) -> Option<Self> {
        let mut bindings = bindings
            .into_iter()
            .take(aliases.len().checked_add(1)?)
            .collect::<Box<[_]>>();
        bindings.sort_unstable_by_key(|binding| binding.representative);
        if !bindings
            .iter()
            .map(|binding| binding.representative)
            .eq(aliases.iter().copied())
        {
            return None;
        }
        Some(Self {
            product,
            bindings,
            authority,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MaterialRun {
    material: AssetId<StandardMaterial>,
    run: StaticMeshCanonicalRun,
}

/// Normalized canonical intervals, merged only across contiguous equal material.
/// Reject duplicate physical rows even when two distinct materials claim them.
#[derive(Clone)]
struct Cover {
    basis: StaticMeshCoverageBasis,
    runs: Arc<[MaterialRun]>,
}
impl PartialEq for Cover {
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
    }
}
impl Cover {
    fn collect<'a>(
        basis: &StaticMeshCoverageBasis,
        mappings: impl IntoIterator<Item = (AssetId<StandardMaterial>, &'a StaticMeshCanonicalRows)>,
    ) -> Option<Self> {
        let mut runs = Vec::new();
        for (material, rows) in mappings {
            if !basis.same_basis(rows.basis()) {
                return None;
            }
            runs.extend(
                rows.runs()
                    .iter()
                    .cloned()
                    .map(|run| MaterialRun { material, run }),
            );
        }
        Self::normalize(basis, runs)
    }
    fn normalize(basis: &StaticMeshCoverageBasis, mut runs: Vec<MaterialRun>) -> Option<Self> {
        if runs.is_empty() {
            return None;
        }
        runs.sort_unstable_by_key(|r| (r.run.slab, r.run.rows.start));
        let mut normalized: Vec<MaterialRun> = Vec::with_capacity(runs.len());
        for r in runs {
            if let Some(last) = normalized.last_mut()
                && last.run.slab == r.run.slab
            {
                if last.run.rows.end > r.run.rows.start {
                    return None;
                }
                if last.run.rows.end == r.run.rows.start && last.material == r.material {
                    last.run.rows.end = r.run.rows.end;
                    continue;
                }
            }
            normalized.push(r);
        }
        Some(Self {
            basis: basis.clone(),
            runs: normalized.into(),
        })
    }
    fn difference_matches(&self, other: &Self, draws: &[StaticMeshStockCoverage]) -> bool {
        let mut difference = Vec::new();
        let mut candidates = other.runs.iter().peekable();
        for run in self.runs.iter() {
            let StaticMeshCanonicalRun { slab, rows } = &run.run;
            let mut start = rows.start;
            while let Some(candidate) = candidates.peek() {
                let next = &candidate.run;
                if next.slab > *slab || (next.slab == *slab && next.rows.start >= rows.end) {
                    break;
                }
                if next.slab < *slab || next.rows.end <= start {
                    candidates.next();
                    continue;
                }
                if next.rows.start > start {
                    difference.push(StaticMeshCanonicalRun {
                        slab: *slab,
                        rows: start..next.rows.start,
                    });
                }
                start = next.rows.end;
                if start >= rows.end {
                    break;
                }
                candidates.next();
            }
            if start < rows.end {
                difference.push(StaticMeshCanonicalRun {
                    slab: *slab,
                    rows: start..rows.end,
                });
            }
        }
        if draws.is_empty() {
            return difference.is_empty();
        }
        let material = AssetId::default();
        Cover::collect(&self.basis, draws.iter().map(|draw| (material, &draw.rows)))
            .is_some_and(|cover| cover.runs.iter().map(|run| &run.run).eq(&difference))
    }

    fn union(&self, other: &Self) -> Option<Self> {
        if !self.basis.same_basis(&other.basis) {
            return None;
        }
        Self::normalize(
            &self.basis,
            self.runs.iter().chain(other.runs.iter()).cloned().collect(),
        )
    }
    fn same(&self, other: &Self) -> bool {
        self.basis.same_basis(&other.basis) && self.runs == other.runs
    }
}

/// The authoritative canonical coverage of every complete original draw in
/// one first admission. Share this allocation across packet tier extensions.
#[derive(Clone)]
pub struct StaticMeshStockRoster(Arc<CanonicalStock>);
struct CanonicalStock {
    draws: Box<[StaticMeshStockCoverage]>,
    cover: Cover,
}
impl StaticMeshStockRoster {
    pub fn new(mut draws: Box<[StaticMeshStockCoverage]>) -> Option<Self> {
        draws.sort_unstable_by_key(|d| d.draw);
        if draws.windows(2).any(|w| w[0].draw == w[1].draw) {
            return None;
        }
        let basis = draws.first()?.rows.basis();
        let cover = Cover::collect(basis, draws.iter().map(|d| (d.material, &d.rows)))?;
        Some(Self(Arc::new(CanonicalStock { draws, cover })))
    }
    pub fn draw_count(&self) -> usize {
        self.0.draws.len()
    }
    pub fn draws(&self) -> impl ExactSizeIterator<Item = MainEntity> + '_ {
        self.0.draws.iter().map(|draw| draw.draw)
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Two independently composed cuts must agree on every whole stock draw
    /// as well as its ordered material/row layout in this source generation.
    pub(super) fn same_whole_draws(&self, other: &Self) -> bool {
        self.same(other)
            || (self.0.cover.basis.same_basis(&other.0.cover.basis)
                && self.0.draws.len() == other.0.draws.len()
                && self.0.draws.iter().zip(&other.0.draws).all(|(a, b)| {
                    a.draw == b.draw && a.material == b.material && a.rows.runs() == b.rows.runs()
                }))
    }

    /// Prove identical canonical rows and materials between whole stock draws
    /// and a proposed replacement. Draw order and bucket boundaries may differ.
    pub(crate) fn matches_rows<'a>(
        &self,
        draws: impl IntoIterator<Item = (AssetId<StandardMaterial>, &'a StaticMeshCanonicalRows)>,
    ) -> bool {
        Cover::collect(&self.0.cover.basis, draws).is_some_and(|cover| self.0.cover.same(&cover))
    }
    /// Canopy geometry owns complete canonical rows across material cohorts.
    pub(crate) fn matches_row_coverage(&self, rows: &[StaticMeshCanonicalRows]) -> bool {
        let material = AssetId::default();
        let basis = &self.0.cover.basis;
        let selected = Cover::collect(basis, rows.iter().map(|rows| (material, rows)));
        let stock = Cover::collect(
            basis,
            self.0.draws.iter().map(|draw| (material, &draw.rows)),
        );
        selected
            .zip(stock)
            .is_some_and(|(selected, stock)| selected.same(&stock))
    }

    pub(crate) fn binding(
        &self,
        id: MainEntity,
        material: AssetId<StandardMaterial>,
        count: u32,
    ) -> bool {
        self.0
            .draws
            .binary_search_by_key(&id, |d| d.draw)
            .ok()
            .is_some_and(|i| {
                let d = &self.0.draws[i];
                d.material == material && d.rows.row_count() == count
            })
    }
    pub(crate) fn permits(&self, source: &MainEntityHashSet) -> bool {
        source.len() == self.0.draws.len() && self.0.draws.iter().all(|d| source.contains(&d.draw))
    }
    pub(super) fn certifies(&self, receipt: &StaticMeshSubmittedCover) -> bool {
        self.0.cover.same(&receipt.cover)
    }
}

/// A physical draw receipt and canonical model proof for one actually submitted
/// current exclusive frontier. Retaining it never extends rendering authority.
#[derive(Clone)]
pub struct StaticMeshSubmittedCover {
    pub(super) proof: std::sync::Weak<super::lease::Published>,
    pub(super) packet: StaticMeshPrimaryPacket,
    pub(super) eye: Entity,
    pub(super) frame: u32,
    pub(super) frontier: StaticMeshRangeFrontier,
    cover: Cover,
}
impl StaticMeshSubmittedCover {
    pub fn eye(&self) -> Entity {
        self.eye
    }
    pub fn frame(&self) -> u32 {
        self.frame
    }
    pub fn frontier(&self) -> StaticMeshRangeFrontier {
        self.frontier
    }
    pub fn packet(&self) -> &StaticMeshPrimaryPacket {
        &self.packet
    }
    pub fn basis(&self) -> &StaticMeshCoverageBasis {
        &self.cover.basis
    }
    pub(super) fn from_draws<'a>(
        proof: std::sync::Weak<super::lease::Published>,
        eye: Entity,
        frame: u32,
        frontier: StaticMeshRangeFrontier,
        packet: &StaticMeshPrimaryPacket,
        basis: &StaticMeshCoverageBasis,
        draws: impl IntoIterator<Item = (AssetId<StandardMaterial>, &'a StaticMeshCanonicalRows)>,
    ) -> Option<Self> {
        Some(Self {
            proof,
            packet: packet.clone(),
            eye,
            frame,
            frontier,
            cover: Cover::collect(basis, draws)?,
        })
    }

    pub(super) fn from_regional(
        proof: std::sync::Weak<super::lease::Published>,
        eye: Entity,
        frame: u32,
        frontier: StaticMeshRangeFrontier,
        packet: &StaticMeshPrimaryPacket,
    ) -> Option<Self> {
        let regional = packet.regional_coverage(frontier)?;
        Some(Self {
            proof,
            packet: packet.clone(),
            eye,
            frame,
            frontier,
            cover: regional.authority.clone().or_else(|| {
                packet
                    .0
                    .canonical_stock
                    .as_ref()
                    .map(|stock| stock.0.cover.clone())
            })?,
        })
    }
}

/// Structural proof for adding a strictly nonempty, disjoint group of ordinary
/// draws to a submitted footprint. It grants no visibility change on its own.
/// Its renderer consumer must revalidate the outgoing current lease and the
/// delta's actual stock recipes/visibility before admitting the pending target.
pub struct StaticMeshPromotionCoverage {
    outgoing: StaticMeshSubmittedCover,
    delta: Box<[StaticMeshStockCoverage]>,
    pub(super) delta_ids: MainEntityHashSet,
    target: Cover,
}
impl StaticMeshPromotionCoverage {
    pub fn new(
        outgoing: &StaticMeshSubmittedCover,
        mut delta: Box<[StaticMeshStockCoverage]>,
    ) -> Option<Self> {
        if delta.is_empty()
            || outgoing
                .packet
                .0
                .authority
                .withdrawn
                .load(Ordering::Acquire)
        {
            return None;
        }
        delta.sort_unstable_by_key(|d| d.draw);
        if delta.windows(2).any(|w| w[0].draw == w[1].draw)
            || delta.iter().any(|d| {
                outgoing.packet.0.sources.contains(&d.draw)
                    || outgoing.packet.0.aliases.binary_search(&d.draw).is_ok()
            })
        {
            return None;
        }
        let add = Cover::collect(
            outgoing.basis(),
            delta.iter().map(|d| (d.material, &d.rows)),
        )?;
        let delta_ids = delta.iter().map(|d| d.draw).collect();
        Some(Self {
            outgoing: outgoing.clone(),
            delta_ids,
            delta,
            target: outgoing.cover.union(&add)?,
        })
    }
    pub fn outgoing(&self) -> &StaticMeshSubmittedCover {
        &self.outgoing
    }
    pub fn delta(&self) -> &[StaticMeshStockCoverage] {
        &self.delta
    }
    /// Exact row/material equality across regrouped target bindings; run order
    /// and allocation order may change while every authored row remains unique.
    pub(super) fn matches<'a>(
        &self,
        mappings: impl IntoIterator<Item = (AssetId<StandardMaterial>, &'a StaticMeshCanonicalRows)>,
    ) -> bool {
        Cover::collect(self.outgoing.basis(), mappings)
            .is_some_and(|incoming| self.target.same(&incoming))
    }
}

/// Target-only preparation. Register this in the cut before culling; its
/// aliases are allowed to specialize but cannot emit ordinary physical draws.
#[derive(Clone)]
pub struct StaticMeshPromotionCandidate(pub(super) Arc<PromotionTarget>);
pub(super) struct PromotionTarget {
    pub(super) withdrawn: core::sync::atomic::AtomicBool,
    pub(super) delta_watch: StaticMeshPrimaryPacket,
    pub(super) delta_selection: CpuVisibilitySelection,
    pub(super) remaining: CpuVisibilitySelection,
    pub(super) hint: core::sync::atomic::AtomicBool,
    pub(super) completed: AtomicU64,
    pub(super) proposal: Arc<StaticMeshPromotionCoverage>,
    pub(super) ids: Box<[MainEntity]>,
    pub(super) selection: CpuVisibilitySelection,
}
impl StaticMeshPromotionCandidate {
    /// The last frame in which all promoted commands physically emitted.
    /// Consumers revalidate current placement/view authority before using it.
    pub fn completed_promotion(&self) -> Option<u32> {
        if self.0.withdrawn.load(Ordering::Acquire)
            || self
                .0
                .delta_watch
                .0
                .authority
                .withdrawn
                .load(Ordering::Acquire)
            || self
                .proposal()
                .outgoing
                .packet
                .0
                .authority
                .withdrawn
                .load(Ordering::Acquire)
        {
            return None;
        }
        u32::try_from(self.0.completed.load(Ordering::Acquire).checked_sub(1)?).ok()
    }
    pub(super) fn retire(&self) {
        self.0.withdrawn.store(true, Ordering::Release);
        self.clear();
    }
    pub(super) fn clear(&self) {
        self.0.hint.store(false, Ordering::Release);
        self.0.completed.store(0, Ordering::Release);
    }
    pub fn proposal(&self) -> &StaticMeshPromotionCoverage {
        &self.0.proposal
    }
    pub fn aliases(&self) -> &[MainEntity] {
        &self.0.ids
    }
    pub(super) fn new(
        proposal: Arc<StaticMeshPromotionCoverage>,
        mut ids: Box<[MainEntity]>,
        residual: &CpuVisibilitySelection,
    ) -> Option<Self> {
        ids.sort_unstable();
        if ids.is_empty() || ids.windows(2).any(|w| w[0] == w[1]) {
            return None;
        }
        let selection = CpuVisibilitySelection::new(ids.iter().map(|id| id.id()));
        let mut delta_watch = StaticMeshPrimaryPacket::new(
            proposal.outgoing.packet.generation(),
            proposal.delta_ids.iter().copied(),
            ids.iter().copied(),
        )?;
        Arc::get_mut(&mut delta_watch.0)?.promotion_delta = true;
        if !delta_watch.bind_scope(proposal.outgoing.packet.scope()) {
            return None;
        }
        let delta_selection =
            CpuVisibilitySelection::new(proposal.delta_ids.iter().map(|id| id.id()));
        let remaining = CpuVisibilitySelection::new(
            residual
                .candidates()
                .iter()
                .copied()
                .filter(|&id| !proposal.delta_ids.contains(&MainEntity::from(id))),
        );
        Some(Self(Arc::new(PromotionTarget {
            withdrawn: Default::default(),
            delta_watch,
            delta_selection,
            remaining,
            hint: Default::default(),
            completed: Default::default(),
            proposal,
            ids,
            selection,
        })))
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Observational readiness for the current render phase. The incumbent still
/// emits, and no stock source is omitted by this receipt.
#[derive(Clone, Copy, Debug)]
pub struct StaticMeshPromotionPreparation {
    pub application_frame: u32,
    pub preparing_aliases: usize,
    pub candidate_indices: u64,
    pub visible_stock: usize,
    pub culled_stock: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_core_pipeline::core_3d::Opaque3d;

    #[test]
    fn authoritative_regional_coverage_requires_exact_logical_rows_without_stock_draws() {
        let mut world = World::new();
        let alias: MainEntity = world.spawn_empty().id().into();
        let stock: MainEntity = world.spawn_empty().id().into();
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: NonZeroU32::new(20_001).unwrap(),
        }]))
        .unwrap();
        let rows = |range| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun {
                    slab: 0,
                    rows: range,
                }]),
            )
            .unwrap()
        };
        let binding = StaticMeshRegionalBinding {
            representative: alias,
            mesh: AssetId::default(),
            material: AssetId::default(),
            instance_rows: NonZeroU32::MIN,
        };
        let authoritative = [rows(0..20_001)];
        let packet = |product_rows: &[StaticMeshCanonicalRows]| {
            StaticMeshPrimaryPacket::new_authoritative_regional(
                NonZeroU64::MIN,
                [],
                [2; 32],
                &authoritative,
                product_rows,
                [binding],
            )
        };

        assert!(StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [], [alias]).is_none());
        assert!(packet(&[rows(1..20_001)]).is_none());
        assert!(packet(&[rows(0..10_001), rows(10_000..20_001)]).is_none());
        let regional = packet(&[rows(10_000..20_001), rows(0..10_000)]).unwrap();
        assert!(regional.is_authoritative_regional());
        assert!(regional.source_ids().is_empty());
        assert_eq!(regional.coverage_frame(), None);

        let next = |id| {
            StaticMeshPrimaryPacket::new_authoritative_regional(
                NonZeroU64::new(id).unwrap(),
                [stock],
                [2; 32],
                &authoritative,
                &authoritative,
                [binding],
            )
            .unwrap()
        };
        assert!(!next(2).continue_authoritative_aliases(&regional));
        let key = NonZeroU64::MIN;
        let mut cut = StaticMeshPrimaryCut::default();
        assert!(cut.install(key, regional.clone()));
        regional
            .0
            .regional_coverage_frame
            .store(42, Ordering::Release);
        regional.0.authority.offer_hint.store(2, Ordering::Release);
        let mut successor = next(2);
        assert!(successor.continue_authoritative_aliases(&regional));
        assert!(successor.same_tier(&regional, StaticMeshRangeFrontier::Parent));
        assert_eq!(successor.coverage_frame(), None);
        assert!(cut.install(key, successor.clone()));
        assert_eq!(regional.coverage_frame(), None);
        assert_eq!(successor.coverage_frame(), None);
        assert_eq!(successor.0.authority.offer_hint.load(Ordering::Acquire), 2);
        assert!(!cut.install(key, regional));

        let eye = world.spawn_empty().id();
        let view = RetainedViewEntity::new(eye.into(), None, 0);
        let mut buffers = StaticMeshInstanceBuffers::default();
        let current = |leased: Option<StaticMeshRangeFrontier>| Current {
            view,
            eye,
            packet: successor.clone(),
            overlap: leased.is_none(),
            state: EyeState {
                leased,
                ..Default::default()
            },
        };
        let snapshots = [
            (None, false, false),
            (Some(StaticMeshRangeFrontier::Parent), true, true),
            (Some(StaticMeshRangeFrontier::Parent), true, false),
            (None, false, true),
        ];
        for (leased, claimed, changed) in snapshots {
            successor
                .0
                .regional_coverage_frame
                .store(42, Ordering::Release);
            buffers.primary.begin();
            buffers.primary.update(current(leased));
            buffers.primary.finish();
            assert_eq!(buffers.primary_claims(eye, stock), claimed);
            assert_eq!(buffers.authoritative_source_covered(view, stock), claimed);
            assert!(!buffers.authoritative_source_covered(view, alias));
            assert_eq!(
                buffers.primary_blocks::<Opaque3d>(Some(eye), stock),
                claimed
            );
            assert_eq!(buffers.primary_rebin_contains(view, &stock), changed);
            assert!(!buffers.primary_source_witness(view, stock));
            assert!(buffers.primary_claims(eye, alias));
        }
    }

    #[test]
    fn regional_bindings_prove_source_coverage_independently_of_physical_rows() {
        let mut world = World::new();
        let [source, alias, other] = std::array::from_fn(|_| world.spawn_empty().id().into());
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: NonZeroU32::new(10_001).unwrap(),
        }]))
        .unwrap();
        let span = |rows| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun { slab: 0, rows }]),
            )
            .unwrap()
        };
        let material = AssetId::default();
        let binding = StaticMeshRegionalBinding {
            representative: alias,
            mesh: AssetId::default(),
            material,
            instance_rows: NonZeroU32::MIN,
        };
        let packet = || {
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [source], [alias])
                .unwrap()
                .with_stock_roster(
                    StaticMeshStockRoster::new(Box::new([StaticMeshStockCoverage {
                        draw: source,
                        material,
                        rows: span(0..10_000),
                    }]))
                    .unwrap(),
                )
                .unwrap()
        };
        let parent = StaticMeshRangeFrontier::Parent;
        let product = [2; 32];
        assert!(
            packet()
                .with_regional_coverage(parent, product, &[span(1..10_001)], [binding])
                .is_none()
        );
        assert!(
            packet()
                .with_regional_coverage(
                    parent,
                    product,
                    &[span(0..5_001), span(5_000..10_000)],
                    [binding]
                )
                .is_none()
        );
        assert!(
            packet()
                .with_regional_coverage(parent, product, &[span(0..10_000)], [binding, binding])
                .is_none()
        );
        let foreign = StaticMeshRegionalBinding {
            representative: other,
            ..binding
        };
        assert!(
            packet()
                .with_regional_coverage(parent, product, &[span(0..10_000)], [foreign])
                .is_none()
        );
        let regional = packet()
            .with_regional_coverage(
                parent,
                product,
                &[span(5_000..10_000), span(0..5_000)],
                [binding],
            )
            .unwrap();
        assert_eq!(regional.regional_product(parent), Some(product));
        assert_eq!(
            regional.regional_coverage(parent).unwrap().bindings[0]
                .instance_rows
                .get(),
            1,
        );
        let eye = world.spawn_empty().id();
        let token = StaticMeshSubmittedCover::from_regional(
            std::sync::Weak::new(),
            eye,
            10,
            parent,
            &regional,
        )
        .unwrap();
        assert!(
            regional
                .0
                .canonical_stock
                .as_ref()
                .unwrap()
                .certifies(&token)
        );
        assert!(
            StaticMeshSubmittedCover::from_regional(
                std::sync::Weak::new(),
                eye,
                10,
                parent,
                &packet()
            )
            .is_none()
        );
    }

    #[test]
    fn exact_promotion_prewarm_keeps_incumbent_stock_delta_and_sibling_current() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let [s, d, old, target, other, alias_other] =
            std::array::from_fn(|_| MainEntity::from(world.spawn_empty().id()));
        let basis = StaticMeshCoverageBasis::new(Box::new([StaticMeshCoverageSlab {
            identity: [1; 32],
            rows: core::num::NonZeroU32::new(8).unwrap(),
        }]))
        .unwrap();
        let row = |r: Range<u32>| {
            StaticMeshCanonicalRows::new(
                &basis,
                Box::new([StaticMeshCanonicalRun { slab: 0, rows: r }]),
            )
            .unwrap()
        };
        let material = AssetId::<StandardMaterial>::default();
        let stock = |id, rows| StaticMeshStockCoverage {
            draw: id,
            material,
            rows,
        };
        let outgoing = StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [s], [old])
            .unwrap()
            .with_stock_roster(StaticMeshStockRoster::new(Box::new([stock(s, row(0..4))])).unwrap())
            .unwrap();
        let sibling =
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [other], [alias_other]).unwrap();
        let parent = StaticMeshRangeFrontier::Parent;
        let token = StaticMeshSubmittedCover::from_draws(
            std::sync::Weak::new(),
            eye,
            11,
            parent,
            &outgoing,
            &basis,
            [(material, &row(0..4))],
        )
        .unwrap();
        assert!(
            outgoing
                .0
                .canonical_stock
                .as_ref()
                .unwrap()
                .certifies(&token)
        );
        assert!(
            StaticMeshPromotionCoverage::new(&token, Box::new([stock(d, row(2..6))])).is_none()
        );
        assert!(
            StaticMeshPromotionCoverage::new(&token, Box::new([stock(s, row(4..8))])).is_none()
        );
        let proof = Arc::new(
            StaticMeshPromotionCoverage::new(&token, Box::new([stock(d, row(4..8))])).unwrap(),
        );
        assert!(!proof.matches([(material, &row(0..4)), (material, &row(0..4))]));
        assert!(proof.matches([(material, &row(4..8)), (material, &row(0..4))]));
        let mut cut = StaticMeshPrimaryCut::default();
        let key = NonZeroU64::MIN;
        assert!(cut.install_partial(
            key,
            CpuVisibilitySelection::new([s.id(), d.id()]),
            outgoing.clone()
        ));
        assert!(cut.install(NonZeroU64::new(2).unwrap(), sibling.clone()));
        assert!(
            cut.preview_promotion(key, proof.clone(), Box::new([alias_other]))
                .is_none()
        );
        let preview = cut
            .preview_promotion(key, proof, Box::new([target]))
            .unwrap();
        let mut rows = StaticMeshInstanceBuffers::default();
        let view = RetainedViewEntity::new(eye.into(), None, 0);
        let state = |p: &StaticMeshPrimaryPacket| Current {
            view,
            eye,
            packet: p.clone(),
            overlap: false,
            state: EyeState {
                leased: Some(parent),
                ..default()
            },
        };
        rows.primary.begin();
        rows.primary.update(state(&outgoing));
        rows.primary.update(state(&sibling));
        rows.primary
            .set_preview(outgoing.address(eye), view, Some(&preview));
        rows.primary.finish();
        // The incumbent leases own their source draws. The new ordinary group
        // still emits and the preparing target can never emit its stock path.
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), s));
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), other));
        assert!(!rows.primary_blocks::<Opaque3d>(Some(eye), d));
        assert!(rows.primary_blocks::<Opaque3d>(Some(eye), target));
        rows.observe_primary::<Opaque3d>(Some(eye), d, 90, 4);
        let evidence = rows.promotion_stock_receipt(eye, &preview).unwrap();
        assert_eq!(evidence.draws.iter().sum::<u32>(), 1);
        assert_eq!(evidence.index_references.iter().sum::<u64>(), 360);
        let steady = StaticMeshPrimarySteady::default();
        assert!(!steady.promotion_outgoing_current(preview.proposal()));
        rows.primary.begin();
        rows.primary.update(state(&outgoing));
        rows.primary.update(state(&sibling));
        rows.primary.set_preview(outgoing.address(eye), view, None);
        rows.primary.finish();
        assert!(
            !rows.primary_rebin_contains(view, &s) && !rows.primary_rebin_contains(view, &other)
        );
        assert!(
            rows.primary_rebin_contains(view, &target) && rows.primary_rebin_contains(view, &d)
        );
    }
}
