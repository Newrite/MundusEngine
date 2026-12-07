use super::*;
mod authored;
mod coverage;
mod receipts;
mod retained;
pub(crate) use coverage::Index as CoverageIndex;
pub(crate) mod shadow_visibility;
pub(in crate::stream) use coverage::{MotionSunCoverage, ViewSettings};
use mundus_world::Pose;
use std::{
    cmp::Reverse,
    collections::{HashSet, VecDeque},
    ops::Bound::{Excluded, Unbounded},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use super::forest_source::PackedForestCoverage;
use crate::{
    forest_tier_startup::{
        regional::{CanopyStockCoverage, RegionalCanopies},
        visual::VisualForestProducts,
    },
    forest_view::runtime::RegionalDonorCoverage,
    frame_budget::FrameBudget,
};
use bevy::tasks::{AsyncComputeTaskPool, TaskPool};
use mundus_world::Bounds;
use retained::{RetainedDonorPage, RetainedDonorRows};

const MODEL_RECLAIM_PROBES_PER_ROOM: usize = 8;

/// Host allocation held only for the opt-in packed C3 source.
#[derive(Resource)]
pub(crate) struct PackedShadowProofBudget {
    limit: u64,
    used: Arc<AtomicU64>,
}

impl PackedShadowProofBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn used_bytes(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    fn reserve(&self, draws: usize) -> Option<PackedShadowProofs> {
        let bytes =
            u64::try_from(draws.checked_mul(std::mem::size_of::<PackedShadowWriter>())?).ok()?;
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .ok()?;
        let mut proofs = PackedShadowProofs {
            writers: Vec::new(),
            admitted: draws,
            bytes,
            used: self.used.clone(),
        };
        proofs.writers.try_reserve_exact(draws).ok()?;
        Some(proofs)
    }
}

pub(super) struct PackedShadowProofs {
    writers: Vec<PackedShadowWriter>,
    admitted: usize,
    bytes: u64,
    used: Arc<AtomicU64>,
}

impl PackedShadowProofs {
    pub(super) fn push(&mut self, writer: PackedShadowWriter) -> bool {
        if self.writers.len() == self.admitted {
            return false;
        }
        self.writers.push(writer);
        true
    }
}

impl Drop for PackedShadowProofs {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Release);
    }
}

pub(crate) struct PackedShadowWriter {
    pub(crate) slot: usize,
    pub(crate) alpha: BaseAlpha,
    pub(crate) texture: Option<usize>,
    pub(crate) pose: bevy::math::Affine3A,
    pub(crate) instances: Option<Weak<[bevy::math::Affine3A]>>,
    pub(crate) members: u32,
    pub(crate) group_bounds: Option<bevy::camera::primitives::Aabb>,
}

pub(crate) struct CertifiedPackedShadowDraw<'a> {
    pub(crate) entity: Entity,
    pub(crate) mesh: Option<AssetId<Mesh>>,
    pub(crate) material: AssetId<StandardMaterial>,
    pub(crate) writer: &'a PackedShadowWriter,
}

impl Stream {
    pub(crate) fn cooked_shadow_pages<'a>(
        &'a self,
        space: &str,
        root: Entity,
        source: &Arc<PlacementPages>,
        camera: Entity,
    ) -> Option<CookedShadowPages<'a>> {
        let room = self.resident.get(space)?;
        let pages = room.pages.as_ref()?;
        let packed = pages.packed_source()?;
        let owner = RoomView {
            camera,
            shadows: true,
        };
        if room.root != root
            || !Arc::ptr_eq(source, packed)
            || room.revision != room.requested_revision
            || !room.covered()
            || !matches!(room.preparation, Preparation::Ready(view) if view == owner)
        {
            return None;
        }
        Some(CookedShadowPages {
            pages,
            source: packed,
            owner,
        })
    }

    /// The two raster paths may hold distinct physical material handles.
    pub(crate) fn ray_material_candidates(
        &self,
        textures: MaterialTextures,
        color: [f32; 3],
    ) -> [Option<AssetId<StandardMaterial>>; 2] {
        [false, true].map(|deferred| {
            let key =
                self.placement_assets
                    .material_key(color, BaseAlpha::Opaque {}, textures, deferred);
            Some(
                Handle::<StandardMaterial>::Strong(
                    self.placement_assets.materials.get(&key)?.upgrade()?,
                )
                .id(),
            )
        })
    }

    pub(crate) fn placement_environment(
        &self,
        space: &str,
        root: Entity,
        source: &Arc<PlacementPages>,
    ) -> Option<&Arc<crate::rtgi::environment::Environment>> {
        let room = self.resident.get(space)?;
        let pages = room.pages.as_ref()?;
        if room.root != root || !Arc::ptr_eq(source, pages.packed_source()?) {
            return None;
        }
        pages.environment.as_ref()
    }

    /// Register this exact ready draw lifetime before exposing its raster bindings.
    /// Page identity is independent of the current view's ready phase.
    pub(crate) fn packed_shadow_page_root(
        &self,
        source: &Arc<PlacementPages>,
        room: Entity,
        page: PlacementPageId,
    ) -> Option<Entity> {
        let owner = self.resident.get(&source.space().id)?;
        let pages = owner.pages.as_ref()?;
        if owner.root != room || !Arc::ptr_eq(pages.packed_source()?, source) {
            return None;
        }
        Some(pages.resident.get(&page)?.draws.root)
    }

    /// The current mesh and material assigned by the packed page owner.
    pub(crate) fn packed_shadow_draw(
        &self,
        source: &Arc<PlacementPages>,
        room: Entity,
        page: PlacementPageId,
        root: Entity,
        draw: usize,
        entity: Entity,
    ) -> Option<(Option<AssetId<Mesh>>, AssetId<StandardMaterial>)> {
        if self.packed_shadow_page_root(source, room, page) != Some(root) {
            return None;
        }
        let pages = self.resident.get(&source.space().id)?.pages.as_ref()?;
        let &(owner, mesh, material) = pages.resident.get(&page)?.draws.assets.get(draw)?;
        (owner == entity).then_some((mesh, material))
    }

    pub(crate) fn watch_ray_page(
        &mut self,
        space: &str,
        root: Entity,
        id: PlacementPageId,
        set: &RayPageSet,
        eye: Option<Entity>,
    ) -> Option<RayDraw<'_>> {
        let room = self.resident.get_mut(space)?;
        let pages = room.pages.as_mut()?;
        pages.packed_source()?;
        let page = pages.resident.get_mut(&id)?;
        let Preparation::Ready(view) = page.preparation else {
            return None;
        };
        if room.root != root
            || eye.is_some_and(|eye| eye != view.camera)
            || !set.current()
            || !page.draws.ray_watch.request(view, set)
        {
            return None;
        }
        Some(RayDraw {
            exact_lod0: page
                .draws
                .ray_watch
                .proof
                .as_ref()
                .is_some_and(|ticket| ticket.ready() && ticket.exact_lod0.get() == Some(&true)),
            textures: &page.draws.texture_bindings,
            mask_material: page
                .draws
                .ray_watch
                .proof
                .as_ref()
                .filter(|ticket| ticket.ready())
                .and_then(|ticket| ticket.mask_material.get().copied())
                .unwrap_or(ray_draws::MaterialMatch::Ambiguous),
        })
    }
}

pub(crate) struct CookedShadowPages<'a> {
    pages: &'a PageRoom,
    source: &'a Arc<PlacementPages>,
    owner: RoomView,
}

impl<'a> CookedShadowPages<'a> {
    pub(crate) fn placements(&self) -> &Arc<PlacementPages> {
        self.source
    }

    pub fn revision(&self) -> u64 {
        self.pages.shadow_revision.load(Ordering::Acquire)
    }

    pub fn next_page(&self, after: Option<PlacementPageId>) -> Option<PlacementPageId> {
        use std::ops::Bound::{Excluded, Unbounded};
        let start = after.map_or(Unbounded, Excluded);
        self.pages
            .resident
            .range((start, Unbounded))
            .next()
            .map(|(&id, _)| id)
    }

    pub fn ready_page(&self, id: PlacementPageId) -> Option<CookedShadowPage<'a>> {
        let page = self.pages.resident.get(&id)?;
        matches!(page.preparation, Preparation::Ready(view) if view == self.owner)
            .then_some(CookedShadowPage(page, &self.pages.shadow_revision))
    }

    pub(crate) fn resident_root(&self, id: PlacementPageId) -> Option<Entity> {
        Some(self.pages.resident.get(&id)?.draws.root)
    }

    pub(crate) fn resident_roots(&self) -> impl Iterator<Item = (PlacementPageId, Entity)> + '_ {
        self.pages
            .resident
            .iter()
            .map(|(&id, page)| (id, page.draws.root))
    }
}

pub(crate) struct CookedShadowPage<'a>(&'a PageDraws, &'a Arc<AtomicU64>);

/// The prepared page owns this lease. Dropping it schedules bounded retirement
/// of saved groups without delaying rejection of the expired identity.
pub(crate) struct CookedShadowLease(Arc<AtomicU64>);

impl Drop for CookedShadowLease {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

impl CookedShadowPage<'_> {
    pub(crate) fn root(&self) -> Entity {
        self.0.draws.root
    }

    pub(crate) fn certified_draw_count(&self) -> Option<usize> {
        let draws = &self.0.draws;
        let proofs = draws.packed_shadow_proofs.as_ref()?;
        (proofs.writers.len() == draws.assets.len()).then_some(draws.assets.len())
    }

    pub(crate) fn certified_draw(&self, draw: usize) -> Option<CertifiedPackedShadowDraw<'_>> {
        let draws = &self.0.draws;
        let writer = draws.packed_shadow_proofs.as_ref()?.writers.get(draw)?;
        let &(entity, mesh, material) = draws.assets.get(draw)?;
        Some(CertifiedPackedShadowDraw {
            entity,
            mesh,
            material,
            writer,
        })
    }

    pub fn lease(&self) -> Weak<CookedShadowLease> {
        Arc::downgrade(
            self.0
                .shadow_lease
                .get_or_init(|| Arc::new(CookedShadowLease(self.1.clone()))),
        )
    }

    pub fn member(&self, offset: usize) -> Option<CookedShadowMember<'_>> {
        let draws = &self.0.draws;
        let member = draws.mesh_placements.get(offset)?;
        let (entity, _, material) = draws.assets[member.draw];
        let num_members = member
            .draw
            .checked_sub(draws.static_draws.start)
            .and_then(|offset| draws.static_draws.counts.get(offset).copied())
            .unwrap_or(1);
        Some(CookedShadowMember {
            entity,
            material,
            ordinal: member.ordinal,
            record: &member.record,
            num_members,
        })
    }
}

pub(crate) struct CookedShadowMember<'a> {
    pub entity: Entity,
    pub material: AssetId<StandardMaterial>,
    pub ordinal: usize,
    pub record: &'a Placement,
    /// Grouped physical draws qualify only when all their members match.
    pub num_members: u32,
}

pub(crate) struct RayDraw<'a> {
    pub(crate) exact_lod0: bool,
    textures: &'a [TextureBinding],
    pub(crate) mask_material: ray_draws::MaterialMatch,
}

impl RayDraw<'_> {
    pub fn len(&self) -> usize {
        self.textures.len()
    }
    pub fn material(&self, offset: usize, texture: usize) -> Option<AssetId<StandardMaterial>> {
        let binding = &self.textures[offset];
        (binding.role == TextureFormat::BaseColorSrgb && binding.slot == texture)
            .then_some(binding.material)
    }
}

/// One generation for the selected main-eye pages. A new set always has a fresh
/// identity. The owner and render world can check the entire set in constant time.
#[derive(Clone, Default, Debug)]
pub(crate) struct RayPageSet(Arc<AtomicBool>);

impl RayPageSet {
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(super) fn owns(&self, set: &Weak<AtomicBool>) -> bool {
        set.as_ptr() == Arc::as_ptr(&self.0)
    }
    pub fn current(&self) -> bool {
        !self.0.load(Ordering::Acquire)
    }
    pub fn invalidate(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A page has at most one registration and never keeps withdrawn work alive.
#[derive(Default)]
pub(super) struct RayDrawWatch {
    set: Weak<AtomicBool>,
    acknowledgement: Option<Preparation>,
    proof: Option<Arc<ray_draws::Ticket>>,
}

impl RayDrawWatch {
    fn request(&mut self, view: RoomView, set: &RayPageSet) -> bool {
        if self.set.as_ptr() != Arc::as_ptr(&set.0) {
            self.revoke_set();
            self.set = Arc::downgrade(&set.0);
        }
        if let Some(proof) = &self.proof {
            if proof.ready() {
                self.confirm(view);
            } else if !proof.live() {
                self.proof = None;
                self.acknowledgement = None;
            }
        }
        let state = self.acknowledgement.get_or_insert(Preparation::Unassigned);
        state.assign(view, false);
        state.ready()
    }
    pub(super) fn pending(&self) -> bool {
        self.acknowledgement.is_some_and(|a| !a.ready())
            && self
                .set
                .upgrade()
                .is_some_and(|revoked| !revoked.load(Ordering::Acquire))
    }
    pub(super) fn check(&mut self) -> Option<RoomView> {
        self.acknowledgement.as_mut()?.check()
    }
    pub(super) fn ticket(&mut self) -> Arc<ray_draws::Ticket> {
        self.proof
            .get_or_insert_with(|| Arc::new(ray_draws::Ticket::new(self.set.clone())))
            .clone()
    }
    pub(super) fn confirm(&mut self, view: RoomView) {
        self.acknowledgement = Some(Preparation::Ready(view));
    }
    pub(super) fn invalidate(&mut self) {
        self.revoke_set();
        self.acknowledgement = None;
    }
    fn revoke_set(&mut self) {
        if let Some(proof) = self.proof.take() {
            proof.revoke();
            self.acknowledgement = None;
        }
        let set = std::mem::take(&mut self.set);
        // An as-yet unacknowledged draw has contributed nothing to a scanned
        // prefix. Only an admitted binding can invalidate those earlier pages.
        if self.acknowledgement.is_some_and(Preparation::ready)
            && let Some(set) = set.upgrade()
        {
            set.store(true, Ordering::Release);
        }
    }
}

impl Drop for RayDrawWatch {
    fn drop(&mut self) {
        self.revoke_set();
    }
}

pub(super) struct PreparedPageSource {
    index: coverage::Index,
    source: PageSource,
    sun: Option<Sun>,
    environment: Option<Arc<crate::rtgi::environment::Environment>>,
    packed_editor_picking: bool,
}

impl PreparedPageSource {
    pub(super) fn uses_record_surfaces(&self, changed: &BTreeSet<usize>) -> bool {
        match &self.source {
            // Packed room metadata does not enumerate its bases before decode.
            PageSource::Packed(_) => !changed.is_empty(),
            PageSource::Authoring(catalog) => catalog.uses_record_surfaces(changed),
        }
    }
}

#[derive(Clone, Copy)]
struct PageDescriptor {
    id: PlacementPageId,
    bounds: Bounds,
    input_bytes: u64,
    revision: u64,
}

enum PageSource {
    Packed(Arc<PlacementPages>),
    Authoring(authored::Catalog),
}

impl PageSource {
    fn len(&self) -> usize {
        match self {
            Self::Packed(pages) => pages.pages().len(),
            Self::Authoring(catalog) => catalog.pages.len(),
        }
    }

    fn descriptor(&self, index: usize) -> PageDescriptor {
        match self {
            Self::Packed(pages) => {
                let page = &pages.pages()[index];
                PageDescriptor {
                    id: page.id,
                    bounds: page.bounds,
                    input_bytes: page.byte_len(),
                    revision: 0,
                }
            }
            Self::Authoring(catalog) => catalog.pages[index].descriptor,
        }
    }

    fn index_of(&self, id: PlacementPageId) -> Option<usize> {
        match self {
            Self::Packed(pages) => pages.pages().binary_search_by_key(&id, |page| page.id).ok(),
            Self::Authoring(catalog) => catalog
                .pages
                .binary_search_by_key(&id, |page| page.descriptor.id)
                .ok(),
        }
    }

    fn coverage(&self) -> coverage::Index {
        coverage::Index::new(self.len(), |index| self.descriptor(index).bounds)
    }
}

pub(super) struct PageRoom {
    index: coverage::Index,
    pub(super) spatial: shadow_visibility::PageCasters,
    local_lights: LocalLightDemand,
    local_lights_changed: bool,
    pub(super) sun: Option<Sun>,
    source: PageSource,
    packed_pick: Option<Box<super::packed_picking::PageSections>>,
    environment: Option<Arc<crate::rtgi::environment::Environment>>,
    pub resident: BTreeMap<PlacementPageId, PageDraws>,
    packed_surface_revisions: BTreeMap<PlacementPageId, u64>,
    editor_exclusion: Option<(PlacementPageId, Arc<str>)>,
    retained_donors: BTreeMap<PlacementPageId, RetainedDonorPage>,
    pub announced_view: Option<RoomView>,
    pub(super) main_ready_once: bool,
    shadow_revision: Arc<AtomicU64>,
    regional_color: BTreeSet<[i128; 2]>,
    regional_donors: BTreeMap<[i128; 2], RegionalDonorCoverage>,
    demand: Option<PageDemand>,
    receipts: Option<Box<receipts::Cut>>,
    logged_coverage: bool,
    reclaim_cursor: Option<PlacementPageId>,
}

#[derive(Default, PartialEq)]
pub(super) struct LocalLightDemand {
    pub(super) active: Vec<Bounds>,
    pub(super) pending: Vec<Bounds>,
}

struct PageDemand {
    pose: Pose,
    attempted: Option<Pose>,
    settings: ViewSettings,
    required: Vec<usize>,
    approaching: Vec<usize>,
    pending_sun: Vec<usize>,
    pending_lights: Vec<usize>,
    ranked: Vec<usize>,
    donors: Vec<DonorDemand>,
    canopy: Option<PrimaryCanopyDemand>,
}

#[derive(Clone, Copy, Default)]
struct DonorDemand {
    main_color: bool,
    main_c3: bool,
    independent: bool,
}

pub(super) struct PrimaryCanopyDemand {
    pub(super) before_c3_far: f32,
    pub(super) coverage: Option<CanopyStockCoverage>,
}

impl PageDemand {
    fn donor_stock_needed(
        &self,
        index: usize,
        id: PlacementPageId,
        omission: &PackedForestCoverage,
    ) -> bool {
        let need = self.donors[index];
        need.independent
            || need.main_c3
                && self
                    .canopy
                    .as_ref()
                    .and_then(|canopy| canopy.coverage.as_ref())
                    .is_none_or(|coverage| !coverage.covers_bases(id, omission.donor_bases()))
    }
}

#[derive(Default)]
pub(crate) struct MissingPageCounts {
    pub absent: usize,
    pub stale: usize,
    pub preparing: usize,
}

pub(crate) type MissingPlacementPages = BTreeMap<coverage::PageCoverage, MissingPageCounts>;

enum MissingPage {
    Absent,
    Stale,
    Preparing,
}

/// The room's packed-page draw membership changes on page admission or retirement.
pub(crate) struct RegionalStock<'a>(&'a PageRoom);

impl<'a> RegionalStock<'a> {
    pub(crate) fn revision(&self) -> u64 {
        self.0.shadow_revision.load(Ordering::Acquire)
    }

    pub(crate) fn roots(&self, id: PlacementPageId) -> [Option<Entity>; 2] {
        self.0.current_forest_page(id).map_or([None, None], |page| {
            [
                Some(page.draws.root),
                page.donor.as_ref().map(|donor| donor.draws.root),
            ]
        })
    }

    pub(crate) fn authored_roots(&self) -> BTreeMap<HlodNode, Bounds> {
        match &self.0.source {
            PageSource::Authoring(catalog) => catalog.root_bounds(),
            PageSource::Packed(_) => BTreeMap::new(),
        }
    }

    pub(crate) fn authored_root_revision(&self) -> Option<u64> {
        match &self.0.source {
            PageSource::Authoring(catalog) => Some(catalog.root_revision),
            PageSource::Packed(_) => None,
        }
    }

    /// An entity can batch unrelated placements. Omit it only when every row
    /// belongs to the authenticated cohort. Handles can change independently.
    pub(crate) fn collect(
        &self,
        id: PlacementPageId,
        root: Entity,
        includes_base: impl Fn(&str) -> bool,
        out: &mut Vec<Entity>,
    ) {
        let Some(draws) = self.0.current_forest_page(id).and_then(|page| {
            page.sections()
                .find_map(|(draws, _)| (draws.root == root).then_some(draws))
        }) else {
            return;
        };
        let mut ownership = vec![(false, false); draws.assets.len()];
        for placement in &draws.mesh_placements {
            let flags = &mut ownership[placement.draw];
            if draws.index.draw_range(placement.ordinal).len() == 1
                && placement.record.marker.is_none()
                && includes_base(&placement.record.base)
            {
                flags.0 = true;
            } else {
                flags.1 = true;
            }
        }
        out.extend(draws.assets.iter().zip(ownership).filter_map(
            |(&(entity, _, _), (covered, other))| (covered && !other).then_some(entity),
        ));
    }
}

impl Stream {
    /// Authoring draw batches are page-scoped by the placement's original cell.
    /// The caller authenticates the current packed projection of those authored
    /// rows before using any of these rosters for regional replacement.
    pub(crate) fn regional_editor_stock(&self, space: &str) -> Option<(Entity, RegionalStock<'_>)> {
        let live = self.resident.get(space)?;
        let pages = live.pages.as_ref()?;
        (live.revision == live.requested_revision && pages.is_authoring())
            .then_some((live.root, RegionalStock(pages)))
    }

    pub(crate) fn regional_stock(
        &self,
        room: Entity,
        source: &Arc<PlacementPages>,
    ) -> Option<RegionalStock<'_>> {
        let live = self.resident.get(&source.space().id)?;
        let pages = live.pages.as_ref()?;
        (live.root == room
            && live.revision == live.requested_revision
            && Arc::ptr_eq(pages.packed_source()?, source))
        .then_some(RegionalStock(pages))
    }
}

pub(super) struct PageDraws {
    pub draws: PlacementDraws,
    pub preparation: Preparation,
    pub(super) donor: Option<DonorSection>,
    pub(super) omission: Option<PackedForestCoverage>,
    revision: u64,
    shadow_lease: OnceLock<Arc<CookedShadowLease>>,
    // The complete source follows authored page ownership, independently of
    // the view-specific lease used by the optical sample path.
    _shadow_owner: Option<CookedShadowLease>,
}

pub(super) struct DonorSection {
    pub(super) draws: PlacementDraws,
    pub(super) preparation: Preparation,
    pub(super) protected_by: Option<std::num::NonZeroU64>,
}

impl PageDraws {
    pub(super) fn sections(&self) -> impl Iterator<Item = (&PlacementDraws, Preparation)> {
        std::iter::once((&self.draws, self.preparation)).chain(
            self.donor
                .iter()
                .map(|donor| (&donor.draws, donor.preparation)),
        )
    }

    pub(super) fn sections_mut(
        &mut self,
    ) -> impl Iterator<Item = (&mut PlacementDraws, &mut Preparation)> {
        std::iter::once((&mut self.draws, &mut self.preparation)).chain(
            self.donor
                .iter_mut()
                .map(|donor| (&mut donor.draws, &mut donor.preparation)),
        )
    }

    pub(super) fn forest_section(&self) -> Option<(&PlacementDraws, Preparation)> {
        if self.omission.is_some() {
            self.donor
                .as_ref()
                .map(|donor| (&donor.draws, donor.preparation))
        } else {
            Some((&self.draws, self.preparation))
        }
    }

    pub(super) fn assign(&mut self, view: RoomView, reactivated: bool) -> bool {
        let changed = self.preparation.assign(view, reactivated);
        if changed {
            self.draws.ray_watch.invalidate();
            self.shadow_lease = OnceLock::new();
        }
        changed
    }

    pub(super) fn confirm_ray(
        &mut self,
        view: RoomView,
        extracted: impl Fn(Entity) -> Option<AssetId<Mesh>>,
    ) -> bool {
        if !matches!(self.preparation, Preparation::Ready(raster) if raster == view)
            || !self
                .draws
                .draws()
                .all(|(entity, expected, _)| expected.is_some() && extracted(entity) == expected)
        {
            return false;
        }
        self.draws.ray_watch.confirm(view);
        true
    }
}

enum PreparedPage {
    Admission {
        owner: PageOwner,
        placements: PreparedPlacements,
        batches: batches::BatchPlan,
        replaces: Option<Entity>,
    },
    AuthoringRefresh {
        draw_root: Entity,
        poses: authoring::PoseRefresh,
    },
}

enum PageOwner {
    Packed {
        source: Weak<PlacementPages>,
        section: PackedPublication,
    },
    Authoring(Arc<[usize]>),
}

enum PackedPublication {
    Whole,
    Residual {
        coverage: PackedForestCoverage,
        retained: Option<Arc<RetainedDonorRows>>,
    },
    Donors {
        coverage: PackedForestCoverage,
        retained: Option<Arc<RetainedDonorRows>>,
    },
}

enum PackedPreparation {
    Whole,
    Residual(PackedForestCoverage),
    Donors(PackedForestCoverage),
    RetainedDonors {
        coverage: PackedForestCoverage,
        retained: Arc<RetainedDonorRows>,
    },
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Reservation {
    read_bytes: u64,
}

struct PageRequest {
    space: String,
    generation: Entity,
    id: PlacementPageId,
    revision: u64,
    receipt: Option<receipts::Request>,
}

enum PageInput {
    Packed {
        source: Arc<PlacementPages>,
        section: PackedPreparation,
        anchor: Option<Entity>,
        excluded: Option<Arc<str>>,
    },
    Authoring {
        rows: Vec<Placement>,
        ordinals: Arc<[usize]>,
        previous: Option<(Entity, authoring::DrawSnapshot)>,
        replaces: Option<Entity>,
    },
}

struct PageJob {
    request: PageRequest,
    reserved: Reservation,
    input: PageInput,
}

struct PageTicket {
    request: PageRequest,
    reserved: Reservation,
    cancelled: Arc<AtomicBool>,
}

type WorkerResult = Option<Result<PreparedPage, String>>;

struct PageLoad {
    tickets: Vec<PageTicket>,
    task: Task<Vec<WorkerResult>>,
}

struct PageCompletion {
    request: PageRequest,
    reserved: Reservation,
    result: WorkerResult,
}

#[derive(Default)]
pub(super) struct PageWork {
    loads: Vec<PageLoad>,
    ready: VecDeque<PublishPage>,
    bootstrap_stage_debt: Duration,
}

impl PageWork {
    pub(super) fn is_empty(&self) -> bool {
        self.loads.is_empty() && self.ready.is_empty()
    }

    pub(super) fn loading(&self) -> Option<&str> {
        self.loads
            .first()
            .and_then(|load| load.tickets.first())
            .map(|ticket| ticket.request.space.as_str())
            .or_else(|| self.ready.front().map(|page| page.request.space.as_str()))
    }

    #[cfg(test)]
    pub(super) fn reading(&self, generation: Entity) -> bool {
        self.loads
            .iter()
            .flat_map(|load| &load.tickets)
            .any(|ticket| ticket.request.generation == generation)
    }

    fn reservations(&self) -> Reservation {
        self.loads
            .iter()
            .flat_map(|load| &load.tickets)
            .map(|ticket| ticket.reserved)
            .chain(self.ready.iter().map(|page| page.reserved))
            .fold(Reservation::default(), |sum, active| Reservation {
                read_bytes: sum.read_bytes + active.read_bytes,
            })
    }

    fn queued_ids(&self, generation: Entity) -> HashSet<PlacementPageId> {
        self.loads
            .iter()
            .flat_map(|load| &load.tickets)
            .map(|ticket| &ticket.request)
            .chain(self.ready.iter().map(|page| &page.request))
            .filter(|request| request.generation == generation)
            .map(|request| request.id)
            .collect()
    }

    pub(super) fn active_reads(&self) -> usize {
        self.loads.len()
    }

    pub(super) fn active_read_pages(&self) -> usize {
        self.loads.iter().map(|load| load.tickets.len()).sum()
    }

    fn take_completed(
        &mut self,
        mut owns: impl FnMut(&PageRequest) -> bool,
    ) -> Vec<PageCompletion> {
        let mut completions = Vec::new();
        let mut cursor = 0;
        while let Some(load) = self.loads.get_mut(cursor) {
            for ticket in &load.tickets {
                if !owns(&ticket.request) {
                    // Keep each reservation until its worker has returned.
                    ticket.cancelled.store(true, Ordering::Relaxed);
                }
            }
            if let Some(results) = block_on(poll_once(&mut load.task)) {
                let load = self.loads.swap_remove(cursor);
                assert_eq!(load.tickets.len(), results.len(), "one result per page");
                completions.extend(load.tickets.into_iter().zip(results).map(
                    |(ticket, result)| PageCompletion {
                        request: ticket.request,
                        reserved: ticket.reserved,
                        result: if ticket.cancelled.load(Ordering::Relaxed) {
                            None
                        } else {
                            result
                        },
                    },
                ));
            } else {
                cursor += 1;
            }
        }
        completions
    }
}

impl PageRoom {
    fn descriptor(&self, index: usize) -> PageDescriptor {
        let mut descriptor = self.source.descriptor(index);
        if let Some(&revision) = self.packed_surface_revisions.get(&descriptor.id) {
            descriptor.revision = revision;
        }
        descriptor
    }

    pub(super) fn authoring_forest_shards<'a>(
        &self,
        members: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<(PlacementPageId, usize)>> {
        let PageSource::Authoring(catalog) = &self.source else {
            return None;
        };
        catalog.pages_matching_ids(members)
    }

    pub(super) fn current_forest_page(&self, id: PlacementPageId) -> Option<&PageDraws> {
        let page = self.resident.get(&id)?;
        let revision = match &self.source {
            PageSource::Authoring(catalog) => catalog.page(id)?.descriptor.revision,
            PageSource::Packed(_) => self.packed_surface_revisions.get(&id).copied().unwrap_or(0),
        };
        (page.revision == revision).then_some(page)
    }

    pub(super) fn packed_source(&self) -> Option<&Arc<PlacementPages>> {
        match &self.source {
            PageSource::Packed(pages) => Some(pages),
            PageSource::Authoring(_) => None,
        }
    }

    pub(super) fn is_authoring(&self) -> bool {
        matches!(self.source, PageSource::Authoring(_))
    }

    pub(super) fn publication_revision(&self) -> u64 {
        match &self.source {
            PageSource::Authoring(catalog) => catalog.publication_revision,
            PageSource::Packed(_) if self.has_packed_picking() => {
                self.shadow_revision.load(Ordering::Acquire)
            }
            PageSource::Packed(_) => 0,
        }
    }

    pub(super) fn has_packed_picking(&self) -> bool {
        self.packed_pick.is_some()
    }

    fn packed_pick_base(
        &mut self,
        id: PlacementPageId,
        count: usize,
        supplemental: bool,
    ) -> Option<u32> {
        let picks = self.packed_pick.as_mut()?;
        if !supplemental && let Some(previous) = self.resident.get(&id) {
            for (draws, _) in previous.sections() {
                if let Some(rows) = &draws.packed_pick_rows {
                    picks.release(rows.first());
                }
            }
        }
        picks.allocate(
            super::packed_picking::Section {
                page: id,
                donor: supplemental,
            },
            count,
        )
    }

    pub(super) fn packed_pick(&self, ordinal: u32) -> Option<(&str, PlacementPageId)> {
        let section = self.packed_pick.as_ref()?.locate(ordinal)?;
        let page = self.current_forest_page(section.page)?;
        let draws = if section.donor {
            &page.donor.as_ref()?.draws
        } else {
            &page.draws
        };
        Some((draws.packed_pick_rows.as_ref()?.id(ordinal)?, section.page))
    }

    pub(super) fn authored_page(&self, ordinal: usize) -> Option<&PageDraws> {
        let PageSource::Authoring(catalog) = &self.source else {
            return None;
        };
        self.current_forest_page(catalog.page_of(ordinal)?.descriptor.id)
    }

    fn release_packed_pick_rows(&mut self, draws: &PlacementDraws) {
        if let Some(picks) = &mut self.packed_pick
            && let Some(rows) = &draws.packed_pick_rows
        {
            picks.release(rows.first());
        }
    }

    pub(super) fn contains_authored_ordinal(&self, ordinal: usize) -> bool {
        matches!(&self.source, PageSource::Authoring(catalog) if catalog.page_of(ordinal).is_some())
    }

    pub(super) fn editor_pick_tags_for_members<'a>(
        &self,
        members: impl Iterator<Item = &'a str>,
    ) -> Option<Arc<[u32]>> {
        let PageSource::Authoring(catalog) = &self.source else {
            return None;
        };
        Some(
            members
                .map(|id| {
                    catalog
                        .forest_ordinal(id)
                        .and_then(super::editor_pick_tag)
                        .unwrap_or_default()
                })
                .collect(),
        )
    }

    pub(super) fn mark_editor_change(&mut self, ordinal: usize) {
        if let PageSource::Authoring(catalog) = &mut self.source {
            catalog.mark_changed(ordinal);
        }
    }

    pub(super) fn set_editor_exclusion(
        &mut self,
        next: Option<(PlacementPageId, Arc<str>)>,
        revision: u64,
    ) {
        if self.editor_exclusion == next {
            return;
        }
        let previous = std::mem::replace(&mut self.editor_exclusion, next);
        for (page, _) in previous.iter().chain(&self.editor_exclusion) {
            self.packed_surface_revisions.insert(*page, revision);
            self.spatial.changed(*page);
            self.retained_donors.remove(page);
        }
        self.advance_shadow_revision();
    }

    pub(super) fn editor_exclusion_ready(&self, id: PlacementPageId, row: &str) -> bool {
        self.editor_exclusion
            .as_ref()
            .is_some_and(|(page, selected)| {
                *page == id
                    && selected.as_ref() == row
                    && self.resident.get(&id).is_none_or(|draws| {
                        let Some(index) = self.source.index_of(id) else {
                            return true;
                        };
                        draws.revision == self.descriptor(index).revision
                    })
            })
    }

    pub(super) fn change_record_surfaces(
        &mut self,
        bases: &BTreeSet<usize>,
        slots: &crate::ModelSlots,
        revision: u64,
        work: &PageWork,
        generation: Entity,
    ) -> usize {
        let catalog = match &mut self.source {
            PageSource::Authoring(catalog) => catalog,
            PageSource::Packed(source) => {
                let queued = work.queued_ids(generation);
                self.packed_surface_revisions
                    .retain(|id, _| self.resident.contains_key(id) || queued.contains(id));
                let affected: BTreeSet<_> = self
                    .resident
                    .keys()
                    .chain(queued.iter())
                    .filter(|&&id| {
                        source
                            .pages()
                            .binary_search_by_key(&id, |page| page.id)
                            .ok()
                            .is_some_and(|position| {
                                source.pages()[position].bases.iter().any(|base| {
                                    slots
                                        .bases
                                        .get(base)
                                        .is_some_and(|slot| bases.contains(slot))
                                })
                            })
                    })
                    .copied()
                    .collect();
                for &id in &affected {
                    self.packed_surface_revisions.insert(id, revision);
                    self.spatial.changed(id);
                    self.retained_donors.remove(&id);
                }
                if !affected.is_empty() {
                    self.advance_shadow_revision();
                }
                return affected.len();
            }
        };
        let affected = catalog.surface_pages(bases);
        if !affected.is_empty() {
            self.demand = None;
        }
        for &index in &affected {
            let descriptor = &mut catalog.pages[index].descriptor;
            descriptor.revision = revision;
            if self.resident.contains_key(&descriptor.id) {
                catalog.refresh_resident.insert(descriptor.id);
                catalog.rebuild_surfaces.insert(descriptor.id);
                self.spatial.changed(descriptor.id);
            }
        }
        affected.len()
    }

    pub(super) fn update_authoring(
        &mut self,
        scene: &SpaceScene,
        space: &mundus_world::Space,
        index: &SceneIndex,
        revision: u64,
    ) -> Result<(), String> {
        let PageSource::Authoring(catalog) = &mut self.source else {
            return Ok(());
        };
        for changed in catalog.refresh(&scene.placements, space, &index.0, &index.2, revision)? {
            let id = catalog.pages[changed].descriptor.id;
            if self.resident.contains_key(&id) {
                catalog.refresh_resident.insert(id);
                self.spatial.changed(id);
            }
            self.index
                .refit(changed, |i| catalog.pages[i].descriptor.bounds);
        }
        self.demand = None;
        Ok(())
    }

    pub(super) fn advance_shadow_revision(&self) {
        self.shadow_revision.fetch_add(1, Ordering::Release);
    }

    pub(super) fn new(prepared: PreparedPageSource) -> Self {
        Self {
            sun: prepared.sun,
            index: prepared.index,
            spatial: Default::default(),
            local_lights: LocalLightDemand::default(),
            local_lights_changed: false,
            source: prepared.source,
            packed_pick: prepared.packed_editor_picking.then(Box::default),
            environment: prepared.environment,
            resident: BTreeMap::new(),
            packed_surface_revisions: BTreeMap::new(),
            editor_exclusion: None,
            retained_donors: BTreeMap::new(),
            announced_view: None,
            main_ready_once: false,
            shadow_revision: Arc::new(AtomicU64::new(0)),
            regional_color: BTreeSet::new(),
            regional_donors: BTreeMap::new(),
            demand: None,
            receipts: None,
            logged_coverage: false,
            reclaim_cursor: None,
        }
    }

    pub(super) fn set_local_lights(&mut self, next: &mut LocalLightDemand) {
        if self.local_lights != *next {
            std::mem::swap(&mut self.local_lights, next);
            self.local_lights_changed = true;
        }
    }

    pub(super) fn local_light_ready(&self, bounds: Bounds, room: Preparation) -> bool {
        let Some(demand) = &self.demand else {
            return false;
        };
        let volume = coverage::Volume::new(demand.pose, demand.settings, &[]);
        !volume.sees_local_light(bounds)
            || self.index.visit_local_lights(
                &[bounds],
                |index| self.source.descriptor(index).bounds,
                |index| {
                    let descriptor = self.descriptor(index);
                    self.resident.get(&descriptor.id).is_some_and(|page| {
                        page.revision == descriptor.revision
                            && (page.omission.is_none()
                                || page.donor.as_ref().is_some_and(|donor| donor.preparation.ready()))
                            && matches!(page.preparation, Preparation::Ready(view) if Some(view) == room.view())
                    })
                },
            )
    }

    pub(super) fn draws(&self) -> impl Iterator<Item = &PlacementDraws> {
        self.resident
            .values()
            .flat_map(|page| page.sections().map(|(draws, _)| draws))
    }

    pub(super) fn set_regional_color(&mut self, cells: BTreeSet<[i128; 2]>) {
        if self.regional_color != cells {
            self.regional_color = cells;
            self.demand = None;
        }
    }

    pub(super) fn set_regional_donors(
        &mut self,
        grants: BTreeMap<[i128; 2], RegionalDonorCoverage>,
    ) {
        if self.regional_donors != grants {
            self.regional_donors = grants;
            self.demand = None;
        }
    }

    fn published_grant(
        &self,
        id: PlacementPageId,
        omission: &PackedForestCoverage,
    ) -> Option<&RegionalDonorCoverage> {
        let identity = omission.visual_identity()?;
        self.regional_donors.get(&id.cell).filter(|grant| {
            grant.coverage.visual_identity() == Some(identity)
                && grant.packet.coverage_frame().is_some()
        })
    }

    fn covers_donors(&self, index: usize, page: &PageDraws) -> bool {
        let Some(omission) = &page.omission else {
            return true;
        };
        if page
            .donor
            .as_ref()
            .is_some_and(|donor| donor.preparation.ready())
        {
            return true;
        }
        self.can_omit_donors(index, omission)
    }

    fn can_omit_donors(&self, index: usize, omission: &PackedForestCoverage) -> bool {
        let Some(demand) = &self.demand else {
            return false;
        };
        let id = self.source.descriptor(index).id;
        let need = demand.donors[index];
        !demand.donor_stock_needed(index, id, omission)
            && if need.main_color || !need.main_c3 {
                self.published_grant(id, omission)
                    .is_some_and(|grant| !grant.stock_needed)
            } else {
                true
            }
    }

    pub(super) fn can_avoid_forest_stock(&self, cell: [i128; 2]) -> bool {
        let (Some(source), Some(demand)) = (self.packed_source(), self.demand.as_ref()) else {
            return false;
        };
        let pages = source.pages();
        let first = pages.partition_point(|page| page.id.cell < cell);
        pages[first..]
            .iter()
            .take_while(|page| page.id.cell == cell)
            .enumerate()
            .any(|(offset, page)| {
                let need = demand.donors[first + offset];
                need.main_color
                    && !need.independent
                    && self.resident.get(&page.id).is_none_or(|resident| {
                        resident.omission.is_some() && resident.donor.is_none()
                    })
            })
    }

    #[cfg(test)]
    pub(super) fn demand(
        &mut self,
        space: &str,
        pose: Pose,
        attempted: Option<Pose>,
        settings: ViewSettings,
    ) -> bool {
        self.demand_with_canopy(space, pose, attempted, settings, None)
    }

    pub(super) fn demand_with_canopy(
        &mut self,
        space: &str,
        pose: Pose,
        attempted: Option<Pose>,
        settings: ViewSettings,
        canopy: Option<PrimaryCanopyDemand>,
    ) -> bool {
        let attempted = attempted.filter(|p| *p != pose);
        if !self.local_lights_changed
            && self.demand.as_ref().is_some_and(|d| {
                d.pose == pose
                    && d.attempted == attempted
                    && d.settings == settings
                    && match (&d.canopy, &canopy) {
                        (Some(a), Some(b)) => {
                            a.before_c3_far == b.before_c3_far
                                && match (&a.coverage, &b.coverage) {
                                    (Some(a), Some(b)) => a.same(b),
                                    (None, None) => true,
                                    _ => false,
                                }
                        }
                        (None, None) => true,
                        _ => false,
                    }
            })
        {
            return false;
        }
        let current = ViewSettings {
            proposed_sun: None,
            ..settings
        };
        let mut donors = vec![DonorDemand::default(); self.source.len()];
        let current_volume = coverage::Volume::new(pose, current, &self.local_lights.active);
        let before_c3 = canopy.as_ref().map(|canopy| {
            coverage::Volume::with_receiver_limit(
                pose,
                ViewSettings {
                    mirror_height: None,
                    ..current
                },
                &[],
                Some(MotionSunCoverage {
                    receiver_far: canopy.before_c3_far,
                    sample_cascade_far: canopy.before_c3_far,
                }),
            )
        });
        let packed = self.packed_source().is_some();
        let mut select = |volume: &coverage::Volume, near: Option<&coverage::Volume>| {
            let mut indices = Vec::new();
            self.index.visit(
                volume,
                |index| self.source.descriptor(index).bounds,
                |i| {
                    if self.needs_stock(i, volume) {
                        indices.push(i);
                        if packed {
                            let page = self.source.descriptor(i);
                            let demand = &mut donors[i];
                            demand.main_color |= volume.sees_main(page.bounds);
                            if volume.needs_stock(page.bounds, true) {
                                if near.is_some_and(|near| volume.main_c3_only(page.bounds, near)) {
                                    demand.main_c3 = true;
                                } else {
                                    demand.independent = true;
                                }
                            }
                        }
                    }
                    true
                },
            );
            indices
        };
        let required = select(&current_volume, before_c3.as_ref());
        let approaching = attempted
            .map(|pose| {
                select(
                    &coverage::Volume::new(pose, current, &self.local_lights.active),
                    None,
                )
            })
            .unwrap_or_default();
        let mut pending_sun = Vec::new();
        if !settings.all
            && settings
                .sun
                .zip(settings.proposed_sun)
                .is_some_and(|((active, _), proposed)| active != proposed)
        {
            let volume = coverage::Volume::new(pose, settings, &[]);
            self.index.visit(
                &volume,
                |index| self.source.descriptor(index).bounds,
                |i| {
                    if volume.needs_stock(self.source.descriptor(i).bounds, true) {
                        donors[i].independent = true;
                    }
                    if required.binary_search(&i).is_err() && self.needs_stock(i, &volume) {
                        pending_sun.push(i);
                    }
                    true
                },
            );
        }
        let mut pending_lights = Vec::new();
        if !self.local_lights.pending.is_empty() {
            let active = coverage::Volume::new(pose, current, &[]);
            let next = attempted.map(|pose| coverage::Volume::new(pose, current, &[]));
            let pending: Vec<_> = self
                .local_lights
                .pending
                .iter()
                .copied()
                .filter(|&light| {
                    active.sees_local_light(light)
                        || next
                            .as_ref()
                            .is_some_and(|volume| volume.sees_local_light(light))
                })
                .collect();
            self.index.visit_local_lights(
                &pending,
                |i| self.source.descriptor(i).bounds,
                |i| {
                    donors[i].independent = true;
                    if required.binary_search(&i).is_err()
                        && approaching.binary_search(&i).is_err()
                        && pending_sun.binary_search(&i).is_err()
                    {
                        pending_lights.push(i);
                    }
                    true
                },
            );
        }
        let distance = |index: usize, eye: Vec3| {
            let b = self.source.descriptor(index).bounds;
            let eye = eye.as_dvec3();
            eye.distance_squared(eye.clamp(
                Vec3::from_array(b.min).as_dvec3(),
                Vec3::from_array(b.max).as_dvec3(),
            ))
        };
        let mut ranked = required.clone();
        let active_eye = Vec3::from_array(pose.translation);
        // A page seen directly can contribute both geometry and material
        // demand. Shadow-only pages retain their normal distance order.
        ranked.sort_by_cached_key(|&i| {
            let bounds = self.source.descriptor(i).bounds;
            (
                !settings.all && !current_volume.sees_main(bounds),
                distance(i, active_eye).to_bits(),
                i,
            )
        });
        if let Some(next) = attempted {
            let eye = Vec3::from_array(next.translation);
            let first = ranked.len();
            ranked.extend(
                approaching
                    .iter()
                    .copied()
                    .filter(|i| required.binary_search(i).is_err()),
            );
            ranked[first..].sort_by_cached_key(|&i| (distance(i, eye).to_bits(), i));
        }
        let first = ranked.len();
        ranked.extend(
            pending_sun
                .iter()
                .copied()
                .filter(|i| approaching.binary_search(i).is_err()),
        );
        ranked.extend(&pending_lights);
        ranked[first..].sort_by_cached_key(|&i| (distance(i, active_eye).to_bits(), i));
        if !self.logged_coverage {
            self.logged_coverage = true;
            let source = if self.is_authoring() {
                "authoring"
            } else {
                "packed"
            };
            info!(%space, source, required_pages = required.len(), catalog_pages = self.source.len(),
                "initial placement page coverage");
        }
        self.demand = Some(PageDemand {
            pose,
            attempted,
            settings,
            required,
            approaching,
            pending_sun,
            pending_lights,
            ranked,
            donors,
            canopy,
        });
        self.local_lights_changed = false;
        true
    }

    fn model_reclaim_candidate(&mut self, pressure: u64) -> Option<(ModelReclaimTarget, u64)> {
        let demand = self.demand.as_ref()?;
        if demand.settings.all {
            return None;
        }
        let mut best = None;
        for _ in 0..self.resident.len().min(MODEL_RECLAIM_PROBES_PER_ROOM) {
            let (&id, page) = self
                .reclaim_cursor
                .and_then(|id| self.resident.range((Excluded(id), Unbounded)).next())
                .or_else(|| self.resident.first_key_value())?;
            self.reclaim_cursor = Some(id);
            let donor = self.reclaimable_donor(id, page, demand);
            let whole = self.can_reclaim_models(id, page, demand);
            let donor_bytes = donor.map(|draws| draws.static_draws.reserved_bytes);
            let whole_bytes = whole.then(|| {
                page.sections()
                    .map(|(draws, _)| draws.static_draws.reserved_bytes)
                    .sum()
            });
            for (section, bytes) in [
                (ModelReclaimSection::Donor, donor_bytes),
                (ModelReclaimSection::Whole, whole_bytes),
            ] {
                let Some(bytes) = bytes.filter(|&bytes| bytes != 0) else {
                    continue;
                };
                let target = ModelReclaimTarget { id, section };
                let fit = model_reclaim_fit(target, bytes, pressure);
                if best.is_none_or(|(old_target, old)| {
                    fit > model_reclaim_fit(old_target, old, pressure)
                }) {
                    best = Some((target, bytes));
                }
            }
        }
        best
    }

    fn can_reclaim_models(
        &self,
        id: PlacementPageId,
        page: &PageDraws,
        demand: &PageDemand,
    ) -> bool {
        !demand.settings.all
            && page
                .donor
                .as_ref()
                .is_none_or(|donor| !self.donor_has_current_hold(id, donor))
            && page
                .sections()
                .all(|(draws, preparation)| preparation.ready() && !draws.ray_watch.pending())
            && self.source.index_of(id).is_some_and(|index| {
                demand.required.binary_search(&index).is_err()
                    && demand.approaching.binary_search(&index).is_err()
                    && demand.pending_sun.binary_search(&index).is_err()
                    && demand.pending_lights.binary_search(&index).is_err()
            })
    }

    fn donor_has_current_hold(&self, id: PlacementPageId, donor: &DonorSection) -> bool {
        donor.protected_by.is_some_and(|generation| {
            self.regional_donors.get(&id.cell).is_some_and(|grant| {
                grant.packet.generation() == generation && grant.packet.coverage_frame().is_some()
            })
        })
    }

    fn reclaimable_donor<'a>(
        &self,
        id: PlacementPageId,
        page: &'a PageDraws,
        demand: &PageDemand,
    ) -> Option<&'a PlacementDraws> {
        let donor = page.donor.as_ref()?;
        let omission = page.omission.as_ref()?;
        let index = self.source.index_of(id)?;
        let Preparation::Ready(view) = page.preparation else {
            return None;
        };
        if demand.settings.all
            || self.donor_has_current_hold(id, donor)
            || !matches!(donor.preparation, Preparation::Ready(bound) if bound == view)
            || donor.draws.ray_watch.pending()
            || page.revision != self.descriptor(index).revision
            || !self.can_omit_donors(index, omission)
        {
            return None;
        }
        let grant = self.published_grant(id, omission)?;
        (!grant.stock_needed && grant.eye == view.camera).then_some(&donor.draws)
    }

    pub(super) fn retired_donor_was_covered(
        &self,
        id: PlacementPageId,
        omission: &PackedForestCoverage,
        incumbent: std::num::NonZeroU64,
    ) -> bool {
        self.published_grant(id, omission)
            .is_some_and(|grant| grant.packet.generation() == incumbent)
    }

    fn prepared(&self, index: usize) -> bool {
        self.missing_page(index).is_none()
    }

    fn needs_stock(&self, index: usize, volume: &coverage::Volume) -> bool {
        if self.regional_color.is_empty() {
            return true;
        }
        let descriptor = self.source.descriptor(index);
        volume.needs_stock(
            descriptor.bounds,
            self.regional_color.contains(&descriptor.id.cell),
        )
    }

    fn retains_work(&self, index: usize) -> bool {
        if self.regional_color.is_empty() {
            return true;
        }
        let descriptor = self.source.descriptor(index);
        !self.regional_color.contains(&descriptor.id.cell)
            || self.demand.as_ref().is_none_or(|demand| {
                [
                    &demand.required,
                    &demand.approaching,
                    &demand.pending_sun,
                    &demand.pending_lights,
                ]
                .iter()
                .any(|indices| indices.binary_search(&index).is_ok())
            })
    }

    fn missing_page(&self, index: usize) -> Option<MissingPage> {
        let descriptor = self.descriptor(index);
        match self.resident.get(&descriptor.id) {
            None => Some(MissingPage::Absent),
            Some(page) if page.revision != descriptor.revision => Some(MissingPage::Stale),
            Some(page) if !page.preparation.ready() || !self.covers_donors(index, page) => {
                Some(MissingPage::Preparing)
            }
            Some(_) => None,
        }
    }

    pub(super) fn missing_required_pages(
        &self,
    ) -> impl Iterator<Item = (PlacementPageId, &'static str)> + '_ {
        self.demand
            .iter()
            .flat_map(|demand| &demand.required)
            .filter_map(|&index| {
                let status = match self.missing_page(index)? {
                    MissingPage::Absent => "absent",
                    MissingPage::Stale => "stale",
                    MissingPage::Preparing => "preparing",
                };
                Some((self.source.descriptor(index).id, status))
            })
    }

    pub(super) fn ready(&self) -> bool {
        !self.has_pending_edits()
            && self
                .demand
                .as_ref()
                .is_some_and(|d| d.required.iter().all(|&i| self.prepared(i)))
    }

    pub(super) fn local_probe_placement_count(&self) -> Option<usize> {
        let source = self.packed_source()?;
        if self.resident.len() != source.pages().len() {
            return None;
        }
        usize::try_from(source.placement_count()).ok()
    }

    pub(super) fn local_probe_coverage(&self, view: RoomView) -> Option<u64> {
        for row in self.packed_source()?.pages() {
            let page = self.resident.get(&row.id)?;
            let revision = self
                .packed_surface_revisions
                .get(&row.id)
                .copied()
                .unwrap_or(0);
            if page.revision != revision
                || !matches!(page.preparation, Preparation::Ready(ready) if ready == view)
                || page.omission.is_some()
                || page.donor.is_some()
                || !page.draws.forward_primitives()
                || !page.draws.static_draws.counts.is_empty()
                || page.draws.assets.len() != row.placement_count
            {
                return None;
            }
        }
        Some(self.shadow_revision.load(Ordering::Acquire))
    }

    pub(super) fn first_page_outside_main_color(
        &self,
        mut pages: impl Iterator<Item = PlacementPageId>,
    ) -> Option<PlacementPageId> {
        let demand = self.demand.as_ref()?;
        let volume = coverage::Volume::new(demand.pose, demand.settings, &[]);
        pages.find(|&page| {
            self.source
                .index_of(page)
                .is_some_and(|index| !volume.sees_main(self.source.descriptor(index).bounds))
        })
    }

    pub(super) fn main_color_published(&self) -> bool {
        let Some(demand) = &self.demand else {
            return false;
        };
        let volume = coverage::Volume::new(demand.pose, demand.settings, &[]);
        !self.has_pending_edits()
            && demand.required.iter().all(|&index| {
                let page = self.descriptor(index);
                !volume.sees_main(page.bounds)
                    || self.regional_color.contains(&page.id.cell)
                    || self.resident.get(&page.id).is_some_and(|resident| {
                        resident.revision == page.revision && self.covers_donors(index, resident)
                    })
            })
    }

    pub(super) fn has_pending_edits(&self) -> bool {
        matches!(&self.source, PageSource::Authoring(catalog) if !catalog.refresh_resident.is_empty())
    }

    /// Require current and proposed caster coverage at the current eye. A
    /// settled exterior can stream distant casters after the direction advances.
    pub(super) fn sun_prepared(&self, direction: [f32; 3]) -> bool {
        if self.sun.is_none_or(|sun| sun.direction == direction) {
            return true;
        }
        let Some(demand) = &self.demand else {
            return false;
        };
        if demand.settings.sun.is_none() {
            return true;
        }
        if self.has_pending_edits()
            || demand.settings.proposed_sun != Some(direction)
            || demand.settings.sun.map(|(rays, _)| rays) != self.sun.map(|sun| sun.direction)
        {
            return false;
        }
        let mut covering = demand.required.iter().chain(&demand.pending_sun).copied();
        let Some(receiver_limit) = self.motion_sun() else {
            return covering.all(|index| self.prepared(index));
        };
        self.prepared_in_receiver_volume(covering, || {
            coverage::Volume::with_receiver_limit(
                demand.pose,
                demand.settings,
                &[],
                Some(receiver_limit),
            )
        })
    }

    pub(super) fn covered_pose(&self, pose: Pose) -> bool {
        self.covered_pose_through(pose, None)
    }

    pub(super) fn covered_motion_pose(&self, pose: Pose) -> bool {
        self.covered_pose_through(pose, self.motion_sun())
    }

    pub(super) fn motion_sun(&self) -> Option<MotionSunCoverage> {
        let settings = self.demand.as_ref()?.settings;
        if self.main_ready_once && !settings.all {
            settings.motion_sun
        } else {
            None
        }
    }

    fn motion_demand(&self) -> Option<(coverage::Volume, Option<coverage::Volume>)> {
        let receiver_limit = self.motion_sun()?;
        let demand = self.demand.as_ref()?;
        let volume = |pose| {
            coverage::Volume::with_receiver_limit(
                pose,
                demand.settings,
                &self.local_lights.active,
                Some(receiver_limit),
            )
        };
        Some((volume(demand.pose), demand.attempted.map(volume)))
    }

    fn covered_pose_through(&self, pose: Pose, receiver_limit: Option<MotionSunCoverage>) -> bool {
        let Ok((settings, cached)) = self.pose_coverage(pose) else {
            return false;
        };
        let volume = || {
            coverage::Volume::with_receiver_limit(
                pose,
                settings,
                &self.local_lights.active,
                receiver_limit,
            )
        };
        if let Some(indices) = cached {
            if receiver_limit.is_none() {
                return indices.iter().all(|&i| self.prepared(i));
            }
            return self.prepared_in_receiver_volume(indices.iter().copied(), volume);
        }
        let volume = volume();
        self.index.visit(
            &volume,
            |index| self.source.descriptor(index).bounds,
            |i| {
                if !self.needs_stock(i, &volume) {
                    return true;
                }
                let descriptor = self.source.descriptor(i);
                self.prepared(i)
                    && self.resident.get(&descriptor.id).is_some_and(|page| {
                        let Some(omission) = &page.omission else {
                            return true;
                        };
                        page.donor
                            .as_ref()
                            .is_some_and(|donor| donor.preparation.ready())
                            || !volume.needs_stock(descriptor.bounds, true)
                                && (!volume.sees_main(descriptor.bounds)
                                    || self
                                        .published_grant(descriptor.id, omission)
                                        .is_some_and(|grant| !grant.stock_needed))
                    })
            },
        )
    }

    fn prepared_in_receiver_volume(
        &self,
        mut indices: impl Iterator<Item = usize>,
        mut volume: impl FnMut() -> coverage::Volume,
    ) -> bool {
        let mut foreground = None;
        indices.all(|index| {
            self.prepared(index)
                || !foreground
                    .get_or_insert_with(&mut volume)
                    .includes(self.source.descriptor(index).bounds)
        })
    }

    pub(super) fn missing_motion_coverage(
        &self,
        pose: Pose,
    ) -> Result<MissingPlacementPages, PlacementCoverageBlocker> {
        let (settings, cached) = self.pose_coverage(pose)?;
        let receiver_limit = self.motion_sun();
        let volume = coverage::Volume::with_receiver_limit(
            pose,
            settings,
            &self.local_lights.active,
            receiver_limit,
        );
        let bounds_at = |i| self.source.descriptor(i).bounds;
        let mut missing = MissingPlacementPages::new();
        let mut count_missing = |i| {
            if self.needs_stock(i, &volume)
                && let Some(reason) = self.missing_page(i)
            {
                let counts = missing
                    .entry(volume.page_coverage(bounds_at(i)))
                    .or_default();
                match reason {
                    MissingPage::Absent => counts.absent += 1,
                    MissingPage::Stale => counts.stale += 1,
                    MissingPage::Preparing => counts.preparing += 1,
                }
            }
            true
        };
        if let Some(indices) = cached {
            for &i in indices {
                if receiver_limit.is_none() || volume.includes(bounds_at(i)) {
                    count_missing(i);
                }
            }
        } else {
            self.index.visit(&volume, bounds_at, count_missing);
        }
        Ok(missing)
    }

    fn pose_coverage(
        &self,
        pose: Pose,
    ) -> Result<(ViewSettings, Option<&[usize]>), PlacementCoverageBlocker> {
        let d = self
            .demand
            .as_ref()
            .ok_or(PlacementCoverageBlocker::NoDemand)?;
        if self.has_pending_edits() {
            return Err(PlacementCoverageBlocker::PendingEdits);
        }
        // Publication can change the active direction after this frame built
        // its attempted cut. Consult the actual direction until the next cut.
        let settings = ViewSettings {
            sun: d
                .settings
                .sun
                .zip(self.sun)
                .map(|((_, distance), sun)| (sun.direction, distance)),
            proposed_sun: None,
            ..d.settings
        };
        let current = !self.local_lights_changed && d.settings.sun == settings.sun;
        let cached = if current && d.pose == pose {
            Some(d.required.as_slice())
        } else if current && d.attempted == Some(pose) {
            Some(d.approaching.as_slice())
        } else {
            None
        };
        Ok((settings, cached))
    }

    fn candidates<'a>(
        &'a self,
        work: &PageWork,
        generation: Entity,
        required_only: bool,
    ) -> impl Iterator<Item = PageDescriptor> + use<'a> {
        let queued = work.queued_ids(generation);
        let refreshing = |id: &PlacementPageId| match &self.source {
            PageSource::Authoring(catalog) => catalog.refresh_resident.contains(id),
            PageSource::Packed(_) => self
                .packed_surface_revisions
                .get(id)
                .zip(self.resident.get(id))
                .is_some_and(|(revision, page)| *revision != page.revision),
        };
        let authored = match &self.source {
            PageSource::Authoring(catalog) => Some(&catalog.refresh_resident),
            PageSource::Packed(_) => None,
        };
        let refresh = authored.into_iter().flatten().copied().chain(
            self.packed_surface_revisions
                .iter()
                .filter_map(|(&id, &revision)| {
                    self.resident
                        .get(&id)
                        .is_some_and(|page| page.revision != revision)
                        .then_some(id)
                }),
        );
        let ranked = self
            .demand
            .iter()
            .flat_map(move |d| {
                let len = if required_only {
                    d.required.len()
                } else {
                    d.ranked.len()
                };
                &d.ranked[..len]
            })
            .map(|&i| self.descriptor(i))
            .filter(move |page| !refreshing(&page.id));
        refresh
            .filter_map(|id| self.source.index_of(id))
            .filter(move |index| {
                self.retains_work(*index)
                    && (!required_only
                        || self
                            .demand
                            .as_ref()
                            .is_some_and(|d| d.required.binary_search(index).is_ok()))
            })
            .map(|i| self.descriptor(i))
            .chain(ranked)
            .filter(move |page| {
                !queued.contains(&page.id)
                    && self.resident.get(&page.id).is_none_or(|draws| {
                        draws.revision != page.revision
                            || (draws.donor.is_none()
                                && draws.omission.as_ref().is_some_and(|omission| {
                                    self.source
                                        .index_of(page.id)
                                        .is_some_and(|index| !self.can_omit_donors(index, omission))
                                }))
                    })
            })
    }

    fn job(
        &self,
        page: PageDescriptor,
        space: &str,
        generation: Entity,
        scene: Option<&SpaceScene>,
        forest_leaves: Option<&GroupPlacementBases>,
        planned: Option<PackedForestCoverage>,
    ) -> Option<PageJob> {
        let receipt = self.receipts.as_ref().map(|cut| cut.request(page.id));
        let input = match &self.source {
            PageSource::Packed(source) => {
                let incumbent = self.resident.get(&page.id);
                let excluded = self
                    .editor_exclusion
                    .as_ref()
                    .filter(|(id, _)| *id == page.id)
                    .map(|(_, row)| row.clone());
                let section = if excluded.is_some()
                    || incumbent.is_some_and(|incumbent| incumbent.revision != page.revision)
                {
                    PackedPreparation::Whole
                } else if let Some(incumbent) = incumbent
                    && let Some(omission) = &incumbent.omission
                {
                    match self.retained_donor_rows(page, source, generation, incumbent, omission) {
                        Some(retained) => PackedPreparation::RetainedDonors {
                            coverage: omission.clone(),
                            retained,
                        },
                        None => PackedPreparation::Donors(omission.clone()),
                    }
                } else if let Some(coverage) = planned {
                    PackedPreparation::Residual(coverage)
                } else {
                    PackedPreparation::Whole
                };
                PageInput::Packed {
                    source: source.clone(),
                    section,
                    anchor: incumbent.map(|page| page.draws.root),
                    excluded,
                }
            }
            PageSource::Authoring(catalog) => {
                let scene = scene?;
                let selected = catalog.page(page.id).expect("current authored page");
                let rows: Vec<_> = selected
                    .ordinals
                    .iter()
                    .map(|&ordinal| scene.placements[ordinal].clone())
                    .collect();
                let incumbent = self
                    .resident
                    .get(&page.id)
                    .map(|published| &published.draws);
                let replaces = incumbent
                    .filter(|draws| {
                        catalog.rebuild_surfaces.contains(&page.id)
                            || forest_leaves
                                .is_some_and(|bases| draws.forest_leaf_changed(&rows, bases))
                    })
                    .map(|draws| draws.root);
                let previous = incumbent
                    .filter(|_| replaces.is_none())
                    .map(|draws| (draws.root, draws.authoring_snapshot()));
                PageInput::Authoring {
                    rows,
                    ordinals: selected.ordinals.clone(),
                    previous,
                    replaces,
                }
            }
        };
        Some(PageJob {
            request: PageRequest {
                space: space.to_owned(),
                generation,
                id: page.id,
                revision: page.revision,
                receipt,
            },
            reserved: Reservation {
                read_bytes: page.input_bytes,
            },
            input,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum ModelReclaimSection {
    Whole,
    Donor,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ModelReclaimTarget {
    id: PlacementPageId,
    section: ModelReclaimSection,
}

fn reclaim_fit(bytes: u64, pressure: u64) -> (u64, Reverse<u64>) {
    (bytes.min(pressure), Reverse(bytes))
}

fn model_reclaim_fit(
    target: ModelReclaimTarget,
    bytes: u64,
    pressure: u64,
) -> ((u64, Reverse<u64>), ModelReclaimSection) {
    (reclaim_fit(bytes, pressure), target.section)
}

/// Cut evaluation runs first. Only the current main room and the portal
/// whose mapped eye was evaluated this update can supply a victim.
pub(super) fn reclaim_model_page(
    stream: &mut Stream,
    main: &str,
    portal: Option<&str>,
    commands: &mut Commands,
) {
    if stream.require_all_placement_pages {
        return;
    }
    let spaces = || std::iter::once(main).chain(portal.filter(|&space| space != main));
    if !spaces().any(|space| stream.has_placement_pages(space)) {
        return;
    }
    let Some(budget) = &stream.model_page_budget else {
        return;
    };
    let pressure = budget.pressure();
    if pressure == 0 {
        return;
    }
    if stream.model_page_pool.is_some() {
        reclaim_model_slab(stream, spaces(), pressure, commands);
        return;
    }
    let mut best = None;
    for space in spaces() {
        let Some(pages) = stream
            .resident
            .get_mut(space)
            .and_then(|room| room.pages.as_mut())
        else {
            continue;
        };
        if let Some((target, bytes)) = pages.model_reclaim_candidate(pressure)
            && best.is_none_or(|(_, old_target, old)| {
                model_reclaim_fit(target, bytes, pressure)
                    > model_reclaim_fit(old_target, old, pressure)
            })
        {
            best = Some((space, target, bytes));
        }
    }
    let Some((space, target, bytes)) = best else {
        return;
    };
    detach_model_target(stream, space, target, pressure, bytes, commands);
}

struct ReclaimableModelSlab<'a> {
    backing: bevy::pbr::StaticMeshBacking,
    targets: Vec<(&'a str, ModelReclaimTarget)>,
}

fn reclaim_model_slab<'a>(
    stream: &mut Stream,
    spaces: impl Iterator<Item = &'a str>,
    pressure: u64,
    commands: &mut Commands,
) {
    // This scan runs under physical pressure. A dormant page sharing any backing
    // with required, staged or unevaluated pages cannot return that allocation.
    let mut slabs = std::collections::BTreeMap::<_, ReclaimableModelSlab<'a>>::new();
    for space in spaces {
        let Some(pages) = stream
            .resident
            .get(space)
            .and_then(|room| room.pages.as_ref())
        else {
            continue;
        };
        let Some(demand) = &pages.demand else {
            continue;
        };
        for (&id, page) in &pages.resident {
            let whole = pages.can_reclaim_models(id, page, demand);
            let mut add = |draws: &PlacementDraws, section| {
                let target = ModelReclaimTarget { id, section };
                for backing in draws
                    .static_draws
                    .model_pages
                    .iter()
                    .filter_map(bevy::pbr::StaticMeshPageRef::backing)
                {
                    slabs
                        .entry(backing.identity)
                        .or_insert_with(|| ReclaimableModelSlab {
                            backing,
                            targets: Vec::new(),
                        })
                        .targets
                        .push((space, target));
                }
            };
            if whole {
                add(&page.draws, ModelReclaimSection::Whole);
            }
            if let Some(donor) = pages.reclaimable_donor(id, page, demand) {
                add(donor, ModelReclaimSection::Donor);
            } else if whole && let Some(donor) = &page.donor {
                add(&donor.draws, ModelReclaimSection::Whole);
            }
        }
    }
    let Some(mut slab) = slabs
        .into_values()
        .filter(|slab| slab.targets.len() == slab.backing.live_pages)
        .max_by_key(|slab| reclaim_fit(slab.backing.bytes, pressure))
    else {
        return;
    };
    // A whole-page victim already includes its donor section if both share the slab.
    slab.targets.sort_unstable();
    slab.targets
        .dedup_by_key(|(space, target)| (*space, target.id));
    for (index, (space, target)) in slab.targets.into_iter().enumerate() {
        let bytes = if index == 0 { slab.backing.bytes } else { 0 };
        detach_model_target(stream, space, target, pressure, bytes, commands);
    }
}

fn detach_model_target(
    stream: &mut Stream,
    space: &str,
    target: ModelReclaimTarget,
    pressure: u64,
    projected_bytes: u64,
    commands: &mut Commands,
) {
    let id = target.id;
    if target.section == ModelReclaimSection::Whole {
        detach_model_page(stream, space, id, pressure, projected_bytes, commands);
        return;
    }
    let room = stream
        .resident
        .get_mut(space)
        .expect("evaluated resident room");
    let generation = room.root;
    let pages = room.pages.as_mut().expect("evaluated packed page room");
    let page = pages.resident.get_mut(&id).expect("selected donor page");
    let residual_root = page.draws.root;
    let donor = page.donor.take().expect("selected donor section");
    let donor_root = donor.draws.root;
    pages.release_packed_pick_rows(&donor.draws);
    pages.spatial.changed(id);
    pages.advance_shadow_revision();
    stream.release_draw_set(space, &donor.draws, commands);
    commands.entity(donor_root).despawn();
    stream.placement_demand_page_changed(generation, id);
    info!(
        %space, ?id, ?generation, ?residual_root, ?donor_root,
        model_bytes = donor.draws.static_draws.reserved_bytes, projected_bytes,
        pressure_bytes = pressure, reason = "shared_model_pressure",
        "placement donor section detached"
    );
}

fn detach_model_page(
    stream: &mut Stream,
    space: &str,
    id: PlacementPageId,
    pressure: u64,
    projected_bytes: u64,
    commands: &mut Commands,
) {
    let room = stream
        .resident
        .get_mut(space)
        .expect("evaluated resident room");
    let generation = room.root;
    let pages = room.pages.as_mut().expect("evaluated packed page room");
    let cut = pages.demand.as_ref().expect("evaluated placement cut");
    let (current_pages, attempted_pages) = (cut.required.len(), cut.approaching.len());
    let page = pages.resident.remove(&id).expect("selected resident page");
    for (draws, _) in page.sections() {
        pages.release_packed_pick_rows(draws);
    }
    pages.retained_donors.remove(&id);
    pages.spatial.changed(id);
    if let PageSource::Authoring(catalog) = &mut pages.source {
        catalog.refresh_resident.remove(&id);
        catalog.rebuild_surfaces.remove(&id);
        catalog.publication_revision += 1;
    }
    pages.advance_shadow_revision();
    receipts::record_release(space, generation, id, &page, "shared_model_pressure");
    if let Some(donor) = &page.donor {
        stream.release_draw_set(space, &donor.draws, commands);
    }
    stream.release_placement_page(space, id, &page.draws, commands);
    stream.placement_demand_page_changed(generation, id);
    info!(
        %space, ?id, ?generation, root = ?page.draws.root,
        current_pages, attempted_pages, model_bytes = page.draws.static_draws.reserved_bytes,
        projected_bytes, pressure_bytes = pressure,
        reason = "shared_model_pressure",
        "placement page detached"
    );
}

pub(super) fn read_room(
    vfs: &Vfs,
    space: &mundus_world::Space,
    world: &Arc<mundus_world::NativeWorld>,
    effective: &Arc<mundus_world::NativeWorld>,
    slots: &crate::ModelSlots,
    ray: Option<&crate::rtgi::environment::EnvironmentBudget>,
    selected: Option<Arc<PlacementPages>>,
    packed_editor_picking: bool,
    package_terrain: Option<&crate::terrain::PackageTerrainBinding>,
) -> Result<Option<PreparedRoom>, String> {
    if let Some(pages) = selected {
        if pages.space().id != space.id || !Arc::ptr_eq(pages.source().1, world) {
            return Err(format!(
                "selected placement source no longer owns {}",
                space.id
            ));
        }
        return prepare_page_room(
            pages,
            space,
            effective,
            slots,
            ray,
            packed_editor_picking,
            package_terrain,
        )
        .map(Some);
    }
    if world.representation != mundus_world::WorldRepresentation::Cooked {
        return Ok(None);
    }
    let pages = match PlacementPages::read(vfs, world.clone(), &space.id) {
        Ok(pages) => Arc::new(pages),
        Err(mundus_world::WorldError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    };
    prepare_page_room(
        pages,
        space,
        effective,
        slots,
        ray,
        packed_editor_picking,
        package_terrain,
    )
    .map(Some)
}

fn prepare_page_room(
    pages: Arc<PlacementPages>,
    space: &mundus_world::Space,
    world: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
    ray: Option<&crate::rtgi::environment::EnvironmentBudget>,
    packed_editor_picking: bool,
    package_terrain: Option<&crate::terrain::PackageTerrainBinding>,
) -> Result<PreparedRoom, String> {
    let mut metadata = pages.read_metadata().map_err(|e| e.to_string())?;
    if let Some(binding) = package_terrain {
        metadata.terrain = None;
        metadata.terrain_pages = match binding {
            crate::terrain::PackageTerrainBinding::Prepared(room) => Some(room.layout),
            crate::terrain::PackageTerrainBinding::Removed => None,
        };
    }
    let environment = ray.and_then(|budget| budget.capture(&metadata, space.bounds));
    if ray.is_some() {
        info!(
            "ray_irradiance environment space={} validated_payload_bytes={} retained_bytes={:?}",
            space.id,
            pages.environment_byte_len(),
            environment.as_ref().map(|e| e.bytes())
        );
    }
    let mut room =
        super::prepare_room(metadata, space.bounds, false, world, slots, package_terrain)?;
    let sun = pages.sun();
    let source = PageSource::Packed(pages);
    room.page_source = Some(PreparedPageSource {
        index: source.coverage(),
        source,
        sun,
        environment,
        packed_editor_picking,
    });
    Ok(room)
}

pub(super) fn prepare_authoring(
    scene: &SpaceScene,
    space: &mundus_world::Space,
    world: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
    forest: Option<Arc<GroupPlacementBases>>,
) -> Result<PreparedPageSource, String> {
    let source = PageSource::Authoring(authored::Catalog::new(
        &scene.placements,
        space,
        world,
        slots,
        forest,
    )?);
    Ok(PreparedPageSource {
        index: source.coverage(),
        source,
        sun: scene.sun,
        environment: None,
        packed_editor_picking: false,
    })
}

/// Fill the I/O pool queue in view priority order. Completed payloads still
/// hold their byte reservation until their draw set has been published.
pub(super) fn schedule(
    stream: &mut Stream,
    index: &SceneIndex,
    editor: Option<&Editor>,
    main: &str,
    portal: Option<&str>,
    device: Option<&RenderDevice>,
    products: (Option<&VisualForestProducts>, Option<&RegionalCanopies>),
    phase: crate::frame_budget::StreamingPhase,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.placements.admit").entered();
    let started = Instant::now();
    retained::reclaim(stream);
    let before = stream.page_work.active_read_pages();
    let workers_before = stream.page_work.active_reads();
    schedule_into_queue(stream, index, editor, main, portal, device, products, phase);
    let submitted = stream.page_work.active_read_pages() - before;
    if submitted != 0 {
        let workers = stream.page_work.active_reads() - workers_before;
        debug!(submitted, workers, dispatch_us = %started.elapsed().as_micros(), "placement page dispatch");
    }
}

fn schedule_into_queue(
    stream: &mut Stream,
    index: &SceneIndex,
    editor: Option<&Editor>,
    main: &str,
    portal: Option<&str>,
    device: Option<&RenderDevice>,
    products: (Option<&VisualForestProducts>, Option<&RegionalCanopies>),
    phase: crate::frame_budget::StreamingPhase,
) {
    let (visual, canopies) = products;
    let started = Instant::now();
    let jobs = stream.placement_page_jobs;
    // Bound packed reads and authored row snapshots waiting for publication.
    // A batch plan owns its physical permits separately for admitted groups.
    let read_budget = stream.placement_page_read_bytes;
    let mut reserved = stream.page_work.reservations();
    if stream.page_work.loads.len() >= jobs || reserved.read_bytes >= read_budget {
        return;
    }
    let capacity = stream.static_batch_capacity(device);
    let cell = stream.static_mesh_batch_cell_meters;
    let delay = stream.delay;
    for space in std::iter::once(main).chain(portal) {
        if stream.failed.contains_key(space)
            || stream
                .held_skins
                .get(space)
                .is_some_and(|held| held.bytes > stream.available_pose_bytes())
        {
            continue;
        }
        let Some((generation, sun_revision, pages)) = stream
            .resident
            .get(space)
            .and_then(|room| Some((room.root, room.sun_revision, room.pages.as_ref()?)))
        else {
            continue;
        };
        let Some(bounds) = index.space(space).map(|space| space.bounds) else {
            continue;
        };
        let settings = batches::BatchSettings {
            origin: bounds.min,
            cell_meters: cell,
            capacity,
            forest_leaves: match pages.packed_source() {
                Some(source) => stream.forest_leaf_bases(source),
                None => stream.editor_forest_leaf_bases(space),
            },
            model_page_budget: stream.model_page_budget.clone(),
            model_page_pool: stream.model_page_pool.clone(),
        };
        let scene = editor.and_then(|editor| editor.world.scene(space));
        if space == main
            && pages.is_authoring()
            && !pages.main_ready_once
            && delay.is_zero()
            && let Some(scene) = scene
        {
            let mut required = pages
                .candidates(&stream.page_work, generation, true)
                .take_while(|page| page.revision == 0)
                .peekable();
            if required.peek().is_some() {
                let pool = AsyncComputeTaskPool::try_get()
                    .map_or_else(|| &**IoTaskPool::get(), |pool| &**pool);
                let workers = jobs
                    .min(pool.thread_num().max(1))
                    .saturating_sub(stream.page_work.loads.len());
                let allowance = phase.repay(
                    &mut stream.page_work.bootstrap_stage_debt,
                    stream.placement_page_apply_budget,
                );
                if let Some(allowance) = allowance
                    && workers > 0
                {
                    let mut groups: Vec<Vec<_>> = (0..workers).map(|_| Vec::new()).collect();
                    let mut frame = FrameBudget::new(allowance, Instant::now);
                    while let Some(job) = frame.run(|| {
                        let page = required.next()?;
                        if !can_read(reserved.read_bytes, page.input_bytes, read_budget) {
                            return None;
                        }
                        let job = pages.job(
                            page,
                            space,
                            generation,
                            Some(scene),
                            settings.forest_leaves.as_deref(),
                            None,
                        )?;
                        reserved.read_bytes += job.reserved.read_bytes;
                        Some(job)
                    }) {
                        groups[(frame.completed - 1) % workers].push(job);
                    }
                    stream.page_work.bootstrap_stage_debt = frame.spent.saturating_sub(allowance);
                    stream.page_work.loads.extend(
                        groups
                            .into_iter()
                            .filter(|group| !group.is_empty())
                            .map(|group| {
                                start_pages(group, index, settings.clone(), delay, pool, None)
                            }),
                    );
                }
                return;
            }
        }
        let planned_canopy = (space == main)
            .then(|| {
                let demand = pages.demand.as_ref()?;
                demand.canopy.as_ref()?;
                canopies?.planned_stock(
                    generation,
                    pages.packed_source()?,
                    demand.pose,
                    sun_revision,
                    started,
                )
            })
            .flatten();
        let defer_donors = |page: PageDescriptor| {
            let source = pages.packed_source()?;
            let index = pages.source.index_of(page.id)?;
            let demand = pages.demand.as_ref()?;
            let need = demand.donors[index];
            if need.independent {
                return None;
            }
            let may_defer = |coverage: &PackedForestCoverage| {
                !demand.donor_stock_needed(index, page.id, coverage)
                    || need.main_c3
                        && planned_canopy.as_ref().is_some_and(|canopy| {
                            canopy.can_wait_for_bases(page.id, coverage.donor_bases())
                        })
            };
            if let Some(grant) = pages.regional_donors.get(&page.id.cell)
                && ((!need.main_color && need.main_c3)
                    || !grant.stock_needed && grant.packet.coverage_frame().is_some())
                && may_defer(&grant.coverage)
            {
                return Some(grant.coverage.clone());
            }
            if need.main_c3 && !need.main_color {
                let canopy = demand
                    .canopy
                    .as_ref()
                    .and_then(|canopy| canopy.coverage.as_ref());
                let donor = canopy
                    .and_then(|coverage| coverage.donor_page(page.id))
                    .or_else(|| planned_canopy.as_ref()?.donor_page(page.id));
                if let Some(donor) = donor {
                    return Some(PackedForestCoverage::from_canopy(donor));
                }
            }
            let visual = visual?;
            let coverage = if let Some(plan) =
                visual.planned_color_stock(generation, source, page.id.cell, started)
            {
                let bases = settings.forest_leaves.as_ref()?.clone();
                PackedForestCoverage::from_packet(plan.slab().packet_arc().clone(), bases)
            } else {
                let catalogue =
                    visual.early_color_stock(generation, source, page.id.cell, started)?;
                PackedForestCoverage::from_catalogue(source, catalogue)
            };
            may_defer(&coverage).then_some(coverage)
        };
        let mut candidates = pages.candidates(&stream.page_work, generation, false);
        let mut foreground = Vec::new();
        let mut background = Vec::new();
        if let Some((current, attempted)) = pages.motion_demand() {
            // Give available jobs to missing motion coverage before optional
            // distant casters. Keep the existing order within either class.
            let available = jobs - stream.page_work.loads.len();
            for page in candidates.by_ref() {
                if current.includes(page.bounds)
                    || attempted
                        .as_ref()
                        .is_some_and(|volume| volume.includes(page.bounds))
                {
                    foreground.push(page);
                    if foreground.len() == available {
                        break;
                    }
                } else if background.len() < available {
                    background.push(page);
                }
            }
        }
        for page in foreground.into_iter().chain(background).chain(candidates) {
            let read_bytes = page.input_bytes;
            if !can_read(reserved.read_bytes, read_bytes, read_budget) {
                // Retain the oldest distance priority until it can be funded.
                return;
            }
            let planned = defer_donors(page);
            if planned.is_none()
                && planned_canopy
                    .as_ref()
                    .is_some_and(|canopy| canopy.reading_catalogue())
                && pages.source.index_of(page.id).is_some_and(|index| {
                    pages.demand.as_ref().is_some_and(|demand| {
                        let need = demand.donors[index];
                        need.main_c3 && !need.main_color && !need.independent
                    })
                })
            {
                // This has no immediate color or near caster requirement. Let
                // the live, bounded catalogue read decide its donor membership.
                continue;
            }
            if receipts::enabled()
                && planned.is_some()
                && pages.source.index_of(page.id).is_some_and(|i| {
                    pages
                        .demand
                        .as_ref()
                        .is_some_and(|demand| demand.donors[i].main_c3)
                })
            {
                let canopy_only = planned
                    .as_ref()
                    .is_some_and(|plan| plan.visual_identity().is_none());
                debug!(target: "mundus_viewer::placement_page_receipts",
                    %space, ?generation, id = ?page.id, canopy_only,
                    "placement donor deferral uses main C3 representation demand");
            }
            let omission = pages
                .resident
                .get(&page.id)
                .and_then(|page| page.omission.as_ref());
            if let Some(omission) = omission
                && planned
                    .as_ref()
                    .is_some_and(|coverage| coverage.same_membership(omission))
            {
                continue;
            }
            let changed_cohort = planned.is_some() && omission.is_some();
            let Some(job) = pages.job(
                page,
                space,
                generation,
                scene,
                settings.forest_leaves.as_deref(),
                planned,
            ) else {
                continue;
            };
            if let (Some(omission), Some(receipt)) = (omission, job.request.receipt) {
                record_donor_recovery(
                    pages,
                    space,
                    generation,
                    page.id,
                    omission,
                    receipt,
                    changed_cohort,
                    planned_canopy.as_ref(),
                    visual,
                    started,
                );
            }
            stream.page_work.loads.push(start_pages(
                vec![job],
                index,
                settings.clone(),
                delay,
                IoTaskPool::get(),
                stream.model_host_account.as_ref(),
            ));
            reserved.read_bytes += read_bytes;
            if stream.page_work.loads.len() >= jobs {
                return;
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "joins the actual dispatch with its current consumer proofs"
)]
fn record_donor_recovery(
    pages: &PageRoom,
    space: &str,
    generation: Entity,
    id: PlacementPageId,
    omission: &PackedForestCoverage,
    receipt: receipts::Request,
    changed_cohort: bool,
    planned_canopy: Option<&crate::forest_tier_startup::regional::PlannedCanopyStock<'_>>,
    visual: Option<&crate::forest_tier_startup::visual::VisualForestProducts>,
    now: Instant,
) {
    let Some(source) = pages.packed_source() else {
        return;
    };
    let Some(demand) = &pages.demand else { return };
    let Some(index) = pages.source.index_of(id) else {
        return;
    };
    let need = demand.donors[index];
    let grant = pages.regional_donors.get(&id.cell);
    let canopy = demand
        .canopy
        .as_ref()
        .and_then(|canopy| canopy.coverage.as_ref());
    debug!(target: "mundus_viewer::placement_page_receipts",
        ticket = receipt.ticket, reasons = receipt.reasons, %space, ?id, ?generation,
        main_color = need.main_color, independent_stock = need.independent,
        main_c3 = need.main_c3, changed_cohort,
        main_color_grant_same_cohort = grant.is_some_and(|grant| grant.coverage.same_membership(omission)),
        main_color_grant_frame = ?grant.and_then(|grant| grant.packet.coverage_frame()),
        main_color_needs_stock = grant.is_some_and(|grant| grant.stock_needed),
        c3_current = canopy.is_some_and(|canopy| canopy.matches_bases(id, omission.donor_bases())),
        c3_planned = planned_canopy.is_some_and(|canopy| canopy.can_wait_for_bases(id, omission.donor_bases())),
        "placement donor recovery decision");
    if let Some(visual) = visual {
        visual.record_donor_color_progress(receipt.ticket, generation, source, id.cell, now);
    }
}

fn can_read(in_use: u64, bytes: u64, budget: u64) -> bool {
    in_use == 0 || bytes <= budget.saturating_sub(in_use)
}

struct WorkerPage {
    id: PlacementPageId,
    generation: Entity,
    input: PageInput,
    cancelled: Arc<AtomicBool>,
    receipt: Option<receipts::Request>,
    input_bytes: u64,
}

fn start_pages(
    jobs: Vec<PageJob>,
    index: &SceneIndex,
    settings: batches::BatchSettings,
    delay: Duration,
    pool: &TaskPool,
    account: Option<&crate::memory::Account>,
) -> PageLoad {
    let slots = index.2.clone();
    let world = index.0.clone();
    let account = account.cloned();
    let (tickets, inputs): (Vec<_>, Vec<_>) = jobs.into_iter().map(|job| {
        let PageJob { request, reserved, input } = job;
        let (id, generation) = (request.id, request.generation);
        let cancelled = Arc::new(AtomicBool::new(false));
        debug!(space = %request.space, ?id, ?generation, bytes = reserved.read_bytes, "placement page requested");
        let receipt = request.receipt;
        if let Some(receipt) = receipt {
            debug!(target: "mundus_viewer::placement_page_receipts",
                ticket = receipt.ticket, reasons = receipt.reasons, space = %request.space,
                revision = request.revision, ?id, ?generation, bytes = reserved.read_bytes,
                admission_us = %receipt.admitted.elapsed().as_micros(),
                "placement page dispatched");
        }
        (
            PageTicket { request, reserved, cancelled: cancelled.clone() },
            WorkerPage { id, generation, input, cancelled, receipt, input_bytes: reserved.read_bytes },
        )
    }).unzip();
    let task = pool.spawn(async move {
        inputs
            .into_iter()
            .map(|page| {
                prepare_page(
                    page,
                    &world,
                    &slots,
                    settings.clone(),
                    delay,
                    account.as_ref(),
                )
            })
            .collect()
    });
    PageLoad { tickets, task }
}

fn prepare_page(
    page: WorkerPage,
    world: &mundus_world::NativeWorld,
    slots: &crate::ModelSlots,
    settings: batches::BatchSettings,
    delay: Duration,
    account: Option<&crate::memory::Account>,
) -> WorkerResult {
    let WorkerPage {
        id,
        generation,
        input,
        cancelled,
        receipt,
        input_bytes,
    } = page;
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let read_started = Instant::now();
    let mut reused = None;
    let (records, mut owner, previous, replaces, packed_input) = {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.placement_page.read").entered();
        match input {
            PageInput::Packed {
                source,
                section,
                anchor,
                excluded,
            } => {
                let owner = Arc::downgrade(&source);
                let (records, section, packed_input) = match section {
                    PackedPreparation::RetainedDonors { coverage, retained } => {
                        reused =
                            Some((retained.records.len(), retained.source_rows, retained.bytes));
                        (
                            Ok(retained.records.clone()),
                            PackedPublication::Donors {
                                coverage,
                                retained: None,
                            },
                            None,
                        )
                    }
                    section => (
                        source
                            .read_page(id)
                            .map(|mut records| {
                                if let Some(excluded) = excluded.as_deref() {
                                    records.retain(|row| row.id != excluded);
                                }
                                records
                            })
                            .map_err(|error| error.to_string()),
                        PackedPublication::Whole,
                        Some((source, section)),
                    ),
                };
                (
                    records,
                    PageOwner::Packed {
                        source: owner,
                        section,
                    },
                    None,
                    anchor,
                    packed_input,
                )
            }
            PageInput::Authoring {
                rows,
                ordinals,
                previous,
                replaces,
            } => (
                Ok(rows),
                PageOwner::Authoring(ordinals),
                previous,
                replaces,
                None,
            ),
        }
    };
    let read = read_started.elapsed();
    if let Some(receipt) = receipt {
        let packed = matches!(owner, PageOwner::Packed { .. });
        let consumed = records.is_ok();
        let read_payload = packed && consumed && reused.is_none();
        let (reused_donor_rows, avoided_decode_rows, reused_host_bytes) =
            reused.unwrap_or_default();
        debug!(target: "mundus_viewer::placement_page_receipts",
            ticket = receipt.ticket, packed, consumed, read_payload,
            payload_bytes = if read_payload { input_bytes } else { 0 },
            source_rows = if reused.is_none() { records.as_ref().map_or(0, Vec::len) } else { 0 },
            avoided_payload_bytes = if reused.is_some() { input_bytes } else { 0 },
            reused_donor_rows, avoided_decode_rows, reused_host_bytes,
            start_us = %read_started.duration_since(receipt.admitted).as_micros(),
            read_us = %read.as_micros(), "placement page payload");
    }
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let prepare_started = Instant::now();
    let mut skipped_donors = 0;
    let mut retained_host_bytes = 0;
    let placements = records.and_then(|mut records| {
        if let Some((source, work)) = packed_input
            && let PageOwner::Packed { section, .. } = &mut owner
        {
            match work {
                PackedPreparation::Whole => {}
                PackedPreparation::Residual(coverage) => {
                    if let Ok(members) = coverage.membership(&records, &source, id)
                        && records.iter().zip(&members).all(|(placement, &donor)| {
                            !donor || !matches!(
                                &world.render_bases()[slots.bases[&placement.base]].geometry,
                                BaseGeometry::MeshParts { .. }
                            ) && !matches!(
                                &world.render_bases()[slots.bases[&placement.base]].geometry,
                                BaseGeometry::Mesh { mesh } if world.meshes()[slots.meshes[mesh]].skin.is_some()
                            )
                        })
                    {
                        let before = records.len();
                        let retained = RetainedDonorRows::extract(&mut records, &members, account);
                        if retained.is_none() {
                            let mut members = members.into_iter();
                            records.retain(|_| members.next() == Some(false));
                        }
                        skipped_donors = before - records.len();
                        if skipped_donors != 0 {
                            retained_host_bytes = retained.as_ref().map_or(0, |retained| retained.bytes);
                            *section = PackedPublication::Residual { coverage, retained };
                        }
                    }
                }
                PackedPreparation::Donors(coverage) => {
                    let source_rows = records.len();
                    let mut members = coverage.membership(&records, &source, id)?.into_iter();
                    records.retain(|_| members.next() == Some(true));
                    let retained = RetainedDonorRows::copy(&records, source_rows, account);
                    retained_host_bytes = retained.as_ref().map_or(0, |retained| retained.bytes);
                    *section = PackedPublication::Donors { coverage, retained };
                }
                PackedPreparation::RetainedDonors { .. } => unreachable!("retained donor input skips the payload"),
            }
        }
        PreparedPlacements::new(
            records,
            world,
            slots,
            matches!(owner, PageOwner::Authoring(_)),
        )
    });
    let prepare = prepare_started.elapsed();
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    Some(placements.map(|placements| {
        let batch_started = Instant::now();
        let render_rows = placements.index.len();
        let prepared = if let Some((draw_root, previous)) = previous {
            PreparedPage::AuthoringRefresh {
                draw_root,
                poses: authoring::PoseRefresh::new(placements, Some(previous), world, slots),
            }
        } else {
            let batches = batches::BatchPlan::build(&placements, world, slots, settings);
            PreparedPage::Admission {
                owner,
                placements,
                batches,
                replaces,
            }
        };
        debug!(?id, ?generation, read_validate_us = %read.as_micros(),
            prepare_us = %prepare.as_micros(), batch_plan_us = %batch_started.elapsed().as_micros(),
            "placement page prepared");
        if let Some(receipt) = receipt {
            debug!(target: "mundus_viewer::placement_page_receipts",
                ticket = receipt.ticket, elapsed_us = %receipt.admitted.elapsed().as_micros(),
                prepare_us = %prepare.as_micros(), batch_plan_us = %batch_started.elapsed().as_micros(),
                omitted_rows = skipped_donors, render_rows, retained_host_bytes,
                "placement page cpu ready");
        }
        prepared
    }))
}

fn owns(
    resident: &BTreeMap<String, Resident>,
    failed: &HashMap<String, u64>,
    request: &PageRequest,
) -> bool {
    !failed.contains_key(&request.space)
        && resident.get(&request.space).is_some_and(|room| {
            room.root == request.generation
                && room.pages.as_ref().is_some_and(|pages| {
                    pages.source.index_of(request.id).is_some_and(|index| {
                        pages.descriptor(index).revision == request.revision
                            && pages.retains_work(index)
                    })
                })
        })
}

pub(super) fn poll(
    stream: &mut Stream,
    main: &str,
    apply_allowance: Option<Duration>,
    commands: &mut Commands,
    exit: &mut MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.placements.collect_workers").entered();
    let completions = stream
        .page_work
        .take_completed(|request| owns(&stream.resident, &stream.failed, request));
    for completed in completions {
        let request = completed.request;
        let Some(result) = completed
            .result
            .filter(|_| owns(&stream.resident, &stream.failed, &request))
        else {
            stream.discarded += 1;
            debug!(space = %request.space, id = ?request.id, "placement page discarded");
            request.record_outcome("discarded before ready");
            continue;
        };
        match result {
            Err(error) => {
                request.record_outcome("prepare failed");
                error!(
                    "loading placement page {:?} in {}: {error}",
                    request.id, request.space
                );
                stream.failed.insert(request.space.clone(), 0);
                if request.space == main {
                    exit.write(AppExit::error());
                }
            }
            Ok(prepared) => {
                request.record_outcome("queued for publication");
                stream.page_work.ready.push_back(PublishPage {
                    request,
                    reserved: completed.reserved,
                    prepared,
                });
            }
        }
    }
    let before = stream.page_work.ready.len();
    stream.page_work.ready.retain(|page| {
        let current = owns(&stream.resident, &stream.failed, &page.request);
        if !current {
            page.request.record_outcome("discarded after ready");
        }
        current
    });
    stream.discarded += (before - stream.page_work.ready.len()) as u32;
    if let Some(allowance) = apply_allowance
        && !stream.page_work.ready.is_empty()
    {
        let main = main.to_owned();
        commands.queue(move |world: &mut World| apply_ready(world, &main, allowance));
    }
}

struct PublishPage {
    request: PageRequest,
    reserved: Reservation,
    prepared: PreparedPage,
}

fn apply_ready(world: &mut World, main: &str, allowance: Duration) {
    use crate::frame_budget::{PublicationBudget, Publisher};

    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.apply.placement_pages").entered();
    let mut frame = FrameBudget::new(allowance, Instant::now);
    while frame
        .run(|| {
            if world.resource::<Stream>().page_work.ready.is_empty()
                || world
                    .get_resource_mut::<PublicationBudget>()
                    .is_some_and(|mut budget| !budget.admit(Publisher::Placement))
            {
                return None;
            }
            let started = Instant::now();
            let input = {
                let mut stream = world.resource_mut::<Stream>();
                let ready = &mut stream.page_work.ready;
                let slot = ready
                    .iter()
                    .position(|page| page.request.space == main)
                    .unwrap_or(0);
                ready.remove(slot)?
            };
            let id = input.request.id;
            let generation = input.request.generation;
            let receipt = input.request.receipt;
            let result = world.run_system_cached_with(publish_page, input);
            if let Some(mut budget) = world.get_resource_mut::<PublicationBudget>() {
                budget.record(Publisher::Placement, started.elapsed());
            }
            if let Some(receipt) = receipt {
                debug!(target: "mundus_viewer::placement_page_receipts",
                    ticket = receipt.ticket, attached = matches!(&result, Ok(true)),
                    elapsed_us = %receipt.admitted.elapsed().as_micros(),
                    apply_us = %started.elapsed().as_micros(), "placement page application");
            }
            match result {
                Ok(true) => debug!(?id, ?generation, apply_us = %started.elapsed().as_micros(),
                "placement page applied"),
                Ok(false) => {}
                Err(error) => {
                    error!("applying placement page: {error}");
                    world.write_message(AppExit::error());
                }
            }
            Some(())
        })
        .is_some()
    {}
    // A whole page can overrun the allowance. Pay that time before next admission.
    let mut stream = world.resource_mut::<Stream>();
    stream.page_apply_debt = frame.spent.saturating_sub(allowance);
    debug!(
        pages = frame.completed,
        remaining = stream.page_work.ready.len(),
        work_us = %frame.spent.as_micros(),
        debt_us = %stream.page_apply_debt.as_micros(),
        "placement page apply window"
    );
}

fn publish_page(
    In(input): In<PublishPage>,
    index: Res<SceneIndex>,
    mut stream: ResMut<Stream>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    proof_budget: Option<Res<PackedShadowProofBudget>>,
    editor: Option<Res<Editor>>,
    mut commands: Commands,
) -> bool {
    let PublishPage {
        request, prepared, ..
    } = input;
    if !owns(&stream.resident, &stream.failed, &request) {
        return false;
    }
    let (owner, placements, batches, replaces) = match prepared {
        PreparedPage::Admission {
            owner,
            placements,
            batches,
            replaces,
        } => (owner, placements, batches, replaces),
        PreparedPage::AuthoringRefresh { draw_root, poses } => {
            return refresh_authoring_page(&mut stream, &request, draw_root, poses, &mut commands);
        }
    };
    let PageRequest {
        space,
        generation,
        id,
        revision,
        receipt,
    } = request;
    let room = &stream.resident[&space];
    let pages = room.pages.as_ref().expect("current placement page room");
    if pages.resident.get(&id).map(|page| page.draws.root) != replaces {
        return false;
    }
    let (packed, authored_ordinals, section) = match owner {
        PageOwner::Packed { source, section }
            if room
                .pages
                .as_ref()
                .and_then(PageRoom::packed_source)
                .is_some_and(|current| Arc::as_ptr(current) == source.as_ptr()) =>
        {
            (Some(source), None, section)
        }
        PageOwner::Authoring(ordinals)
            if room.pages.as_ref().is_some_and(PageRoom::is_authoring) =>
        {
            (None, Some(ordinals), PackedPublication::Whole)
        }
        _ => return false,
    };
    let available = stream.available_pose_bytes();
    let required = placements.pose_bytes;
    if required > available {
        let revision = room.requested_revision;
        let author_revision = editor
            .as_ref()
            .map_or(0, |editor| editor.world.scene_revision(&space));
        // Let the budget gate retry once old skin owners release. Keeping an
        // unfundable prepared page would hold the shared byte queue indefinitely.
        stream
            .held_skins
            .entry(space)
            .and_modify(|held| {
                held.bytes = held.bytes.max(required);
            })
            .or_insert(HeldSkins {
                bytes: required,
                revision,
                author_revision,
            });
        return false;
    }
    let supplemental = matches!(section, PackedPublication::Donors { .. });
    let donor_grant = if let PackedPublication::Donors { coverage, .. } = &section {
        let Some(incumbent) = pages.resident.get(&id) else {
            return false;
        };
        let Some(omission) = &incumbent.omission else {
            return false;
        };
        if incumbent.donor.is_some() || !coverage.same_membership(omission) {
            return false;
        }
        pages.published_grant(id, omission).cloned()
    } else {
        None
    };
    let layers = RenderLayers::layer(room.layer);
    let parent = if supplemental {
        replaces.expect("checked page anchor")
    } else {
        room.root
    };
    let layer_root = commands
        .spawn((Transform::IDENTITY, Visibility::default(), ChildOf(parent)))
        .id();
    let proof_budget = proof_budget.filter(|_| {
        packed.is_some()
            && matches!(section, PackedPublication::Whole)
            && !placements.index.has_multiple_parts()
    });
    let proof = proof_budget.as_ref().and_then(|budget| {
        // The batch reservation is exactly the admitted poses times stride.
        let grouped = batches.reserved_bytes / StaticMeshInstances::instance_stride();
        let draw_count = placements
            .records
            .len()
            .checked_sub(usize::try_from(grouped).ok()?)?
            .checked_add(batches.groups.len())?;
        budget.reserve(draw_count)
    });
    let singletons = match &packed {
        Some(source) => stream.forest_singleton_bases(&space, id, source),
        None if stream.static_mesh_batch_deferred => stream.editor_forest_leaf_bases(&space),
        None => None,
    };
    let packed_pick_base = if stream.packed_editor_picking {
        stream
            .resident
            .get_mut(&space)
            .and_then(|room| room.pages.as_mut())
            .and_then(|pages| pages.packed_pick_base(id, placements.records.len(), supplemental))
    } else {
        None
    };
    let draws = spawn_placements(
        &space,
        layer_root,
        &layers,
        proof,
        authored_ordinals.as_ref(),
        packed_pick_base,
        placements,
        batches,
        &index,
        stream.static_mesh_batch_spatial_lod,
        stream.planar_lods,
        stream.static_mesh_batch_deferred,
        singletons.as_deref(),
        &mut commands,
        &mut stream.placement_assets,
        &mut meshes,
        &mut materials,
    );
    if stream
        .held_skins
        .get(&space)
        .is_some_and(|held| held.bytes <= available)
    {
        stream.held_skins.remove(&space);
    }
    let Some(pages) = stream
        .resident
        .get_mut(&space)
        .and_then(|room| room.pages.as_mut())
    else {
        return false;
    };
    pages.spatial.changed(id);
    if let PageSource::Authoring(catalog) = &mut pages.source {
        catalog.refresh_resident.remove(&id);
        catalog.rebuild_surfaces.remove(&id);
        catalog.publication_revision += 1;
        if let Some(cut) = &mut pages.receipts {
            cut.editor_refresh_completed(&space, generation, id);
        }
    }
    // The current source must see a new owner before its stock draws are ready.
    pages.advance_shadow_revision();
    if let PackedPublication::Donors { coverage, retained } = section {
        let protected_by = donor_grant.as_ref().and_then(|grant| {
            let hold = bevy::pbr::StaticMeshRegionalDonor::new(grant.eye, &grant.packet)?;
            for (entity, _, _) in draws.draws() {
                commands
                    .entity(entity)
                    .insert(hold.clone())
                    .insert_if_new(bevy::camera::visibility::ManagedVisibilityCandidate);
            }
            Some(grant.packet.generation())
        });
        if let Some(receipt) = receipt {
            receipts::record_publication(&index, &space, id, receipt, &draws, "donors");
        }
        let page = pages.resident.get_mut(&id).expect("checked page anchor");
        let residual = page.draws.root;
        page.donor = Some(DonorSection {
            draws,
            preparation: Preparation::default(),
            protected_by,
        });
        if let Some(rows) = retained {
            let source = packed.expect("retained rows came from a packed source");
            pages.install_retained_donor_rows(
                id,
                RetainedDonorPage {
                    source,
                    generation,
                    revision,
                    residual,
                    coverage,
                    rows,
                },
            );
        }
        stream.placement_demand_additions.push((space, id));
        stream.binding_pages.section_changed(generation, id);
        stream.placement_demand_page_changed(generation, id);
        return true;
    }
    pages.retained_donors.remove(&id);
    let omission = match section {
        PackedPublication::Residual { coverage, retained } => {
            if let Some(rows) = retained {
                let source = packed
                    .clone()
                    .expect("retained rows came from a packed source");
                pages.install_retained_donor_rows(
                    id,
                    RetainedDonorPage {
                        source,
                        generation,
                        revision,
                        residual: draws.root,
                        coverage: coverage.clone(),
                        rows,
                    },
                );
            }
            Some(coverage)
        }
        _ => None,
    };
    let shadow_owner = proof_budget
        .is_some()
        .then(|| CookedShadowLease(pages.shadow_revision.clone()));
    let previous = pages.resident.insert(
        id,
        PageDraws {
            draws,
            preparation: Preparation::default(),
            donor: None,
            omission,
            revision,
            shadow_lease: OnceLock::new(),
            _shadow_owner: shadow_owner,
        },
    );
    if let Some(previous) = previous {
        receipts::record_release(&space, generation, id, &previous, "replaced");
        if let Some(donor) = &previous.donor {
            stream.release_draw_set(&space, &donor.draws, &mut commands);
        }
        stream.release_placement_page(&space, id, &previous.draws, &mut commands);
    } else {
        stream.placement_demand_additions.push((space.clone(), id));
    }
    let Stream {
        resident,
        skin_installs,
        ..
    } = &mut *stream;
    let draws = &resident[&space].pages.as_ref().unwrap().resident[&id].draws;
    skin_installs.admit(
        &Arc::from(space.as_str()),
        Some(id),
        draws
            .mesh_groups
            .iter()
            .filter_map(|(&slot, group)| group.installed_skins.map(|_| slot)),
    );
    if let Some(receipt) = receipt {
        let section = if resident[&space].pages.as_ref().unwrap().resident[&id]
            .omission
            .is_some()
        {
            "residual"
        } else {
            "whole"
        };
        receipts::record_publication(&index, &space, id, receipt, draws, section);
    }
    stream.binding_pages.section_changed(generation, id);
    stream.placement_demand_page_changed(generation, id);
    debug!(space = %space, ?id, ?generation, "placement page published");
    true
}

fn refresh_authoring_page(
    stream: &mut Stream,
    request: &PageRequest,
    draw_root: Entity,
    poses: authoring::PoseRefresh,
    commands: &mut Commands,
) -> bool {
    let pages = stream
        .resident
        .get_mut(&request.space)
        .unwrap()
        .pages
        .as_mut()
        .unwrap();
    let PageSource::Authoring(catalog) = &mut pages.source else {
        return false;
    };
    let Some(page) = pages
        .resident
        .get_mut(&request.id)
        .filter(|page| page.draws.root == draw_root)
    else {
        return false;
    };
    authoring::apply_poses(
        &mut page.draws,
        &mut page.preparation,
        &request.space,
        poses,
        commands,
    );
    if let Preparation::AwaitExtraction(view)
    | Preparation::Checking(view)
    | Preparation::Ready(view) = page.preparation
    {
        page.assign(view, true);
        for (entity, _, _) in page.draws.draws() {
            commands
                .entity(entity)
                .insert(NoFrustumCulling)
                .remove::<DirectionalShadowWarmup>();
        }
    }
    page.revision = request.revision;
    catalog.refresh_resident.remove(&request.id);
    catalog.publication_revision += 1;
    if let Some(cut) = &mut pages.receipts {
        cut.editor_refresh_completed(&request.space, request.generation, request.id);
    }
    if let Some(receipt) = request.receipt {
        debug!(target: "mundus_viewer::placement_page_receipts",
            ticket = receipt.ticket, root = ?page.draws.root, "placement page refreshed in place");
    }
    pages.spatial.changed(request.id);
    stream
        .binding_pages
        .section_changed(request.generation, request.id);
    stream.placement_demand_page_changed(request.generation, request.id);
    true
}

/// Supply the native instance capacity without creating a GPU for the CPU fixture.
#[cfg(test)]
pub(super) fn publish_test_page(
    world: &mut World,
    space: &str,
    id: PlacementPageId,
    capacity: u32,
) -> bool {
    publish_test_section(world, space, id, capacity, None)
}

#[cfg(test)]
pub(super) fn publish_test_section(
    world: &mut World,
    space: &str,
    id: PlacementPageId,
    capacity: u32,
    planned: Option<PackedForestCoverage>,
) -> bool {
    let input = prepare_test_page_with_plan(world, space, id, capacity, planned);
    world.run_system_cached_with(publish_page, input).unwrap()
}

#[cfg(test)]
pub(super) fn retained_donor_input(
    stream: &Stream,
    space: &str,
    id: PlacementPageId,
    generation: Entity,
) -> Option<(usize, usize, u64)> {
    let pages = stream.resident[space].pages.as_ref()?;
    let page = pages.descriptor(pages.source.index_of(id)?);
    match pages.job(page, space, generation, None, None, None)?.input {
        PageInput::Packed {
            section: PackedPreparation::RetainedDonors { retained, .. },
            ..
        } => Some((retained.records.len(), retained.source_rows, retained.bytes)),
        _ => None,
    }
}

#[cfg(test)]
fn prepare_test_page(
    world: &World,
    space: &str,
    id: PlacementPageId,
    capacity: u32,
) -> PublishPage {
    prepare_test_page_with_plan(world, space, id, capacity, None)
}

#[cfg(test)]
fn prepare_test_page_with_plan(
    world: &World,
    space: &str,
    id: PlacementPageId,
    capacity: u32,
    planned: Option<PackedForestCoverage>,
) -> PublishPage {
    let stream = world.resource::<Stream>();
    let room = &stream.resident[space];
    let pages = room.pages.as_ref().unwrap();
    let descriptor = pages.descriptor(pages.source.index_of(id).unwrap());
    let index = world.resource::<SceneIndex>();
    let forest_leaves = match pages.packed_source() {
        Some(source) => stream.forest_leaf_bases(source),
        None => stream.editor_forest_leaf_bases(space),
    };
    let scene = world
        .get_resource::<Editor>()
        .and_then(|editor| editor.world.scene(space));
    let PageJob {
        request,
        reserved,
        input,
    } = pages
        .job(
            descriptor,
            space,
            room.root,
            scene,
            forest_leaves.as_deref(),
            planned,
        )
        .unwrap();
    let prepared = prepare_page(
        WorkerPage {
            id,
            generation: room.root,
            input,
            cancelled: Arc::new(AtomicBool::new(false)),
            receipt: None,
            input_bytes: reserved.read_bytes,
        },
        &index.0,
        &index.2,
        batches::BatchSettings {
            origin: index.space(space).unwrap().bounds.min,
            cell_meters: stream.static_mesh_batch_cell_meters,
            capacity: if stream.static_mesh_batch {
                capacity
            } else {
                0
            },
            forest_leaves,
            model_page_budget: stream.model_page_budget.clone(),
            model_page_pool: stream.model_page_pool.clone(),
        },
        Duration::ZERO,
        stream.model_host_account.as_ref(),
    )
    .unwrap()
    .unwrap();
    PublishPage {
        request,
        reserved,
        prepared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::tasks::TaskPool;

    fn packed_pick_app() -> (tempfile::TempDir, App, String, PlacementPageId) {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};

        let (scratch, mut app, space) =
            cooked_viewer_placements("sculpture-west", None, |_, placement| {
                vec![placement.clone()]
            });
        app.world_mut()
            .resource_mut::<Stream>()
            .enable_packed_editor_picking();
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let page = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .unwrap()
            .1
            .pages()[0]
            .id;
        assert!(publish_test_page(app.world_mut(), &space, page, 0));
        app.world_mut()
            .resource_mut::<Stream>()
            .mark_test_view_ready(&space);
        (scratch, app, space, page)
    }

    #[test]
    fn packed_editor_rejects_an_old_readback_after_recycling_a_page_tag() {
        let (_scratch, mut app, space, page) = packed_pick_app();
        let context = |app: &App| {
            app.world()
                .resource::<Stream>()
                .placement_pick_context(&space, Entity::PLACEHOLDER)
                .unwrap()
        };
        let first = context(&app);
        assert_eq!(
            app.world()
                .resource::<Stream>()
                .editor_pick_placement(&space, first, 1)
                .map(|hit| hit.id),
            Some("sculpture-west"),
        );
        assert!(publish_test_page(app.world_mut(), &space, page, 0));
        let stream = app.world().resource::<Stream>();
        assert!(stream.editor_pick_placement(&space, first, 1).is_none());
        assert_eq!(
            stream
                .editor_pick_placement(&space, context(&app), 1)
                .map(|hit| hit.id),
            Some("sculpture-west"),
        );
    }

    #[test]
    fn preview_tag_resolves_its_authored_source_and_rejects_retired_contexts() {
        use super::super::packed_picking::PREVIEW_TAG;
        use mundus_records::{PackageId, PlacementKey};

        fn spawn(
            In((space, key, source)): In<(String, PlacementKey, PackageId)>,
            mut commands: Commands,
            mut stream: ResMut<Stream>,
            index: Res<SceneIndex>,
            mut meshes: ResMut<Assets<Mesh>>,
            mut materials: ResMut<Assets<StandardMaterial>>,
        ) {
            assert!(
                stream
                    .spawn_placement_preview(
                        &space,
                        (key, source),
                        Placement {
                            id: "preview".into(),
                            base: "sculpture".into(),
                            pose: crate::pose(Transform::IDENTITY),
                            marker: None,
                            origin: None,
                        },
                        &index,
                        &mut commands,
                        &mut meshes,
                        &mut materials,
                    )
                    .unwrap()
            );
        }

        let (_scratch, mut app, space, page) = packed_pick_app();
        let world = app.world_mut();
        let key: PlacementKey = "mundus.base:0x4".parse().unwrap();
        let a: PackageId = "acceptance.placement-a".parse().unwrap();
        let b: PackageId = "acceptance.placement-b".parse().unwrap();
        let context = |stream: &Stream| {
            stream
                .placement_pick_context(&space, Entity::PLACEHOLDER)
                .unwrap()
        };
        let resident = context(world.resource::<Stream>());
        let start = (space.clone(), key.clone(), a.clone());
        world.run_system_cached_with(spawn, start.clone()).unwrap();
        let stream = world.resource::<Stream>();
        let preview = context(stream);
        let draws = &stream.resident[&space].placements;
        assert!(!draws.assets.is_empty());
        for asset in &draws.assets {
            assert_eq!(world.get::<MeshTag>(asset.0).unwrap().value, PREVIEW_TAG);
        }
        let stock = stream.editor_pick_placement(&space, preview, 1).unwrap();
        assert_eq!((stock.id, stock.page), ("sculpture-west", Some(page)));
        let hit = stream
            .editor_pick_placement(&space, preview, PREVIEW_TAG)
            .unwrap();
        assert_eq!(
            (hit.id, hit.identity, hit.page),
            ("preview", Some((&key, &a)), None)
        );
        assert!(
            stream
                .editor_pick_placement(&space, resident, PREVIEW_TAG)
                .is_none()
        );
        assert_eq!(preview.pages, resident.pages);

        let root = stream.placement_preview_root(&space).unwrap();
        assert_eq!(
            world
                .resource_mut::<Stream>()
                .reuse_placement_preview(&space, &key, &b, "sculpture"),
            Some(root),
        );
        let stream = world.resource::<Stream>();
        let switched = context(stream);
        assert!(
            stream
                .editor_pick_placement(&space, preview, PREVIEW_TAG)
                .is_none()
        );
        assert_eq!(
            stream
                .editor_pick_placement(&space, switched, PREVIEW_TAG)
                .unwrap()
                .identity,
            Some((&key, &b)),
        );

        world
            .run_system_cached(|mut stream: ResMut<Stream>, mut commands: Commands| {
                stream.clear_placement_preview(&mut commands);
            })
            .unwrap();
        let stream = world.resource::<Stream>();
        assert!(
            stream
                .editor_pick_placement(&space, switched, PREVIEW_TAG)
                .is_none()
        );
        assert!(
            stream
                .editor_pick_placement(&space, context(stream), PREVIEW_TAG)
                .is_none()
        );
        world.run_system_cached_with(spawn, start).unwrap();
        let stream = world.resource::<Stream>();
        assert_ne!(stream.placement_preview_root(&space), Some(root));
        assert!(
            stream
                .editor_pick_placement(&space, preview, PREVIEW_TAG)
                .is_none()
        );
        assert_eq!(
            stream
                .editor_pick_placement(&space, context(stream), PREVIEW_TAG)
                .unwrap()
                .identity,
            Some((&key, &a)),
        );
    }

    #[test]
    fn packed_surface_preview_replaces_only_the_affected_pages_and_discards_old_work() {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};
        use mundus_records::storage::{AUTHORING_KEY, RecordStore};
        use mundus_vfs::Mount;

        let (_scratch, mut app, space) =
            cooked_viewer_placements("sculpture-west", None, |scene, sculpture| {
                let mut control = scene
                    .placements
                    .iter()
                    .find(|row| row.id == "basin-orb")
                    .unwrap()
                    .clone();
                control.pose.translation[0] = 600.0;
                vec![sculpture.clone(), control]
            });
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let (generation, source) = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .map(|(root, source)| (root, source.clone()))
            .unwrap();
        let affected = source
            .pages()
            .iter()
            .find(|page| page.bases.iter().any(|base| base == "sculpture"))
            .unwrap()
            .id;
        let control = source
            .pages()
            .iter()
            .find(|page| page.id != affected)
            .unwrap()
            .id;
        for id in [affected, control] {
            assert!(publish_test_page(app.world_mut(), &space, id, 0));
        }
        let roots = |world: &World| {
            let stream = world.resource::<Stream>();
            let pages = &stream.resident[&space].pages.as_ref().unwrap().resident;
            (pages[&affected].draws.root, pages[&control].draws.root)
        };
        let (old, unaffected) = roots(app.world());
        let pending = prepare_test_page(app.world(), &space, affected, 0);
        app.world_mut()
            .resource_mut::<Stream>()
            .page_work
            .ready
            .push_back(pending);

        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let overlay = tempfile::tempdir().unwrap();
        let path = overlay.path().join(AUTHORING_KEY);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            include_str!("../../../../data/portal-lab-records-mod/records/package.kdl").replace(
                "field \"mode\" \"opaque\"",
                "field \"mode\" \"mask\"\n            field \"cutoff\" 0.25",
            ),
        )
        .unwrap();
        let records = Vfs::new(vec![
            Mount::loose(&fixture).unwrap(),
            Mount::loose(overlay.path()).unwrap(),
        ]);
        let seed = mundus_game::registry().unwrap();
        let store = RecordStore::open_for_cooking(&records, &seed)
            .unwrap()
            .unwrap();
        let scene = app.world().resource::<SceneIndex>();
        let canonical = scene.3.header().clone();
        let spatial = scene.3.clone();
        let assets = app.world().resource::<Stream>().vfs.clone();
        let catalog = Arc::new(
            mundus_world::records_native::NativeCatalog::build(&canonical, &store, &assets, None)
                .unwrap(),
        );
        let next = Arc::new(mundus_world::NativeWorld::new(canonical.clone(), catalog).unwrap());
        let mut meshes =
            MeshStream::for_scene(assets.clone(), scene, default(), Duration::ZERO, None).unwrap();
        let mut textures = TextureStream::new(
            assets,
            &canonical.textures,
            default(),
            false,
            Duration::ZERO,
            None,
        )
        .unwrap();
        app.world_mut()
            .resource_scope(|world, mut stream: Mut<Stream>| {
                let mut scene = world.resource_mut::<SceneIndex>();
                apply_record_surfaces(&mut scene, &mut stream, &mut textures, &mut meshes, next);
            });
        let stale = app
            .world_mut()
            .resource_mut::<Stream>()
            .page_work
            .ready
            .pop_back()
            .unwrap();
        assert!(
            !app.world_mut()
                .run_system_cached_with(publish_page, stale)
                .unwrap()
        );
        assert_eq!(roots(app.world()), (old, unaffected));
        {
            let stream = app.world().resource::<Stream>();
            let pages = stream.resident[&space].pages.as_ref().unwrap();
            assert!(
                pages
                    .candidates(&stream.page_work, generation, false)
                    .any(|page| page.id == affected && page.revision > 0)
            );
        }
        assert!(publish_test_page(app.world_mut(), &space, affected, 0));
        let (replacement, retained) = roots(app.world());
        assert_ne!(replacement, old);
        assert_eq!(retained, unaffected);
        let stream = app.world().resource::<Stream>();
        let (current_generation, current_source) = stream.placement_page_source(&space).unwrap();
        assert_eq!(current_generation, generation);
        assert!(Arc::ptr_eq(current_source, &source));
        assert!(Arc::ptr_eq(current_source.source().1, &spatial));
        let draws = &stream.resident[&space].pages.as_ref().unwrap().resident[&affected].draws;
        let draw = draws
            .mesh_placements
            .iter()
            .find(|row| row.record.id == "sculpture-west")
            .unwrap()
            .draw;
        let material = app
            .world()
            .resource::<Assets<StandardMaterial>>()
            .get(draws.assets[draw].2)
            .unwrap();
        assert_eq!(material.alpha_mode, AlphaMode::Mask(0.25));
    }

    #[test]
    fn runtime_sun_waits_for_its_own_casters_without_blocking_the_current_eye() {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};

        let (_fixture, mut app, space) =
            cooked_viewer_placements("basin-orb", None, |_, template| {
                [100., 600., 1100.]
                    .into_iter()
                    .enumerate()
                    .map(|(i, x)| Placement {
                        id: format!("sun-shadow-orb-{i}"),
                        pose: Pose {
                            translation: [x, 1., 3.],
                            ..Pose::IDENTITY
                        },
                        ..template.clone()
                    })
                    .collect()
            });
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let [left, center, right]: [_; 3] = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .unwrap()
            .1
            .pages()
            .iter()
            .map(|page| page.id)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        for id in [left, center] {
            assert!(publish_test_page(app.world_mut(), &space, id, 0));
        }
        let authored = Sun {
            direction: [1., 0., 0.],
            color: [1.; 3],
            illuminance: 263.,
            shadows: true,
            shadow_distance: 100.,
        };
        let light = app
            .world_mut()
            .spawn((
                crate::environment::sun_transform(&authored),
                DirectionalLight {
                    illuminance: authored.illuminance,
                    ..Default::default()
                },
            ))
            .id();
        let eye = Pose {
            translation: [600., 1.7, 8.],
            ..Pose::IDENTITY
        };
        let attempted = Pose {
            translation: [602., 1.7, 8.],
            ..eye
        };
        let current = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            room.sun = Some(light);
            room.sun_updates = super::super::sun::SunUpdates::new(Some(authored));
            assert!(stream.request_sun_direction(&space, Dir3::NEG_X));
            assert!(stream.request_sun_direction(&space, Dir3::Y));
            assert!(stream.request_sun_direction(&space, Dir3::Z));
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            pages.sun = Some(authored);
            for page in pages.resident.values_mut() {
                page.preparation = room.preparation;
            }
            pages.demand(
                &space,
                eye,
                Some(attempted),
                ViewSettings {
                    aspect: 1.,
                    far: 100.,
                    mirror_height: None,
                    sun: Some((authored.direction, authored.shadow_distance)),
                    proposed_sun: room.sun_updates.proposed_direction(),
                    motion_sun: None,
                    shadow_map_size: 2048,
                    all: false,
                },
            );
            let demand = pages.demand.as_ref().unwrap();
            assert_eq!(demand.required, [0, 1]);
            assert_eq!(demand.pending_sun, [2]);
            assert!(pages.ready() && pages.covered_pose(attempted));
            stream.resident_sun(&space).unwrap()
        };
        app.world_mut()
            .run_system_cached(super::super::apply_sun_edits)
            .unwrap();
        assert!(
            app.world()
                .get::<Transform>(light)
                .unwrap()
                .forward()
                .dot(Vec3::X)
                > 0.9999
        );
        assert!(publish_test_page(app.world_mut(), &space, right, 0));
        app.world_mut()
            .run_system_cached(super::super::apply_sun_edits)
            .unwrap();
        assert_eq!(
            app.world()
                .resource::<Stream>()
                .sun_motion_state(&space)
                .unwrap()
                .revision,
            current.sun_revision
        );
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let room = stream.resident.get_mut(&space).unwrap();
            room.pages
                .as_mut()
                .unwrap()
                .resident
                .get_mut(&right)
                .unwrap()
                .preparation = room.preparation;
        }
        app.world_mut()
            .run_system_cached(super::super::apply_sun_edits)
            .unwrap();
        let world = app.world();
        let stream = world.resource::<Stream>();
        let published = stream.resident_sun(&space).unwrap();
        assert_eq!(
            (
                published.root,
                published.light,
                published.placement_revision
            ),
            (current.root, current.light, current.placement_revision)
        );
        assert!(published.sun_revision > current.sun_revision);
        let state = stream.sun_motion_state(&space).unwrap();
        assert_eq!(state.authored_direction, authored.direction);
        assert_eq!(state.applied_direction, Dir3::NEG_X.to_array());
        assert_eq!(state.proposed_direction, Some(Dir3::Z.to_array()));
        assert!(
            world
                .get::<Transform>(light)
                .unwrap()
                .forward()
                .dot(Vec3::NEG_X)
                > 0.9999
        );
        assert_eq!(
            world.get::<DirectionalLight>(light).unwrap().illuminance,
            authored.illuminance
        );

        // The attempted cut still in the cache belonged to the old direction.
        let mut stream = app.world_mut().resource_mut::<Stream>();
        let pages = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap();
        assert!(pages.covered_pose(attempted));
        pages.resident.remove(&right);
        assert!(!pages.covered_pose(attempted));
    }

    #[test]
    fn moving_local_light_prepares_new_offscreen_pages_while_preserving_the_current_cut() {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};
        use crate::{environment, stream::local_lights};

        let (_fixture, mut app, space) =
            cooked_viewer_placements("basin-orb", None, |_, template| {
                [100.0, 600.0, 1100.0]
                    .into_iter()
                    .enumerate()
                    .map(|(i, x)| Placement {
                        id: format!("local-shadow-orb-{i}"),
                        pose: Pose {
                            translation: [x, 1.0, 3.0],
                            ..Pose::IDENTITY
                        },
                        ..template.clone()
                    })
                    .collect()
            });
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let ids: Vec<_> = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .unwrap()
            .1
            .pages()
            .iter()
            .map(|page| page.id)
            .collect();
        let &[left, center, right] = ids.as_slice() else {
            panic!("three separated test pages")
        };
        let view = ViewSettings {
            aspect: 1.,
            far: 100.,
            mirror_height: None,
            sun: None,
            proposed_sun: None,
            motion_sun: None,
            shadow_map_size: 2048,
            all: false,
        };
        let eye = Pose {
            translation: [600., 1.7, 8.],
            ..Pose::IDENTITY
        };
        for id in [left, center] {
            assert!(publish_test_page(app.world_mut(), &space, id, 0));
        }
        let root = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            for page in pages.resident.values_mut() {
                page.preparation = room.preparation;
            }
            pages.demand(&space, eye, None, view);
            room.root
        };
        local_lights::install(&mut app);
        let light = app
            .world_mut()
            .spawn((
                environment::point_light(&mundus_world::AuthoredPointLight {
                    id: "moving-point".into(),
                    position: [340., 1., 3.],
                    color: [1.; 3],
                    lumens: 800.,
                    range_meters: 270.,
                    shadows: true,
                }),
                ChildOf(root),
                InheritedVisibility::VISIBLE,
                local_lights::RoomLight::new(Arc::from(space.as_str()), true),
            ))
            .id();
        let light_state = |world: &World| {
            let point = world.get::<PointLight>(light).unwrap();
            (
                world.get::<Transform>(light).unwrap().translation.x,
                point.range,
                point.shadow_maps_enabled,
            )
        };
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(light_state(app.world()), (340., 270., true));
        app.world_mut()
            .get_mut::<Transform>(light)
            .unwrap()
            .translation
            .x = 860.;
        app.world_mut().get_mut::<PointLight>(light).unwrap().range = 280.;
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(light_state(app.world()), (340., 270., true));
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            pages.demand(&space, eye, None, view);
            assert_eq!(pages.demand.as_ref().unwrap().required, [0, 1]);
            assert_eq!(pages.demand.as_ref().unwrap().pending_lights, [2]);
            assert!(pages.ready());
        }
        assert!(publish_test_page(app.world_mut(), &space, right, 0));
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(
            light_state(app.world()),
            (340., 270., true),
            "host publication alone is insufficient"
        );
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let room = stream.resident.get_mut(&space).unwrap();
            room.pages
                .as_mut()
                .unwrap()
                .resident
                .get_mut(&right)
                .unwrap()
                .preparation = Preparation::Ready(RoomView {
                camera: root,
                shadows: false,
            });
        }
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(
            light_state(app.world()),
            (340., 270., true),
            "a different view's caster proof is insufficient"
        );
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let room = stream.resident.get_mut(&space).unwrap();
            room.pages
                .as_mut()
                .unwrap()
                .resident
                .get_mut(&right)
                .unwrap()
                .preparation = room.preparation;
        }
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(light_state(app.world()), (860., 280., true));
        let mut stream = app.world_mut().resource_mut::<Stream>();
        let pages = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap();
        pages.demand(&space, eye, None, view);
        assert_eq!(pages.demand.as_ref().unwrap().required, [1, 2]);
        assert!(pages.demand.as_ref().unwrap().pending_lights.is_empty());
        assert!(pages.ready());
    }

    #[test]
    fn loose_editor_rebatches_cross_leaf_moves_and_rejects_stale_replacements() {
        use super::super::authoring::tests::{test_app, until};
        use bevy::{
            light::shadow_spatial::ShadowCasterPage,
            transform::{TransformPlugin, TransformSystems},
        };
        use std::{fs, path::Path};

        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let base = tempfile::tempdir().unwrap();
        let layer = tempfile::tempdir().unwrap();
        let mut world = mundus_world::WorldIndex::from_bytes(
            &fs::read(data.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
        )
        .unwrap();
        let space = world.spawn.space.clone();
        let definition = world.spaces.iter_mut().find(|s| s.id == space).unwrap();
        definition.bounds = Bounds {
            min: [-1024.; 3],
            max: [1024.; 3],
        };
        let mut scene =
            SpaceScene::from_bytes(&fs::read(data.join(&definition.scene)).unwrap()).unwrap();
        scene.placements = [
            ("far", 616., -72.),
            ("near-first", 8., -72.),
            ("near-second", 16., -72.),
            ("near-west", -8., -72.),
            ("near-depth", 8., -320.),
        ]
        .into_iter()
        .map(|(id, x, z)| Placement {
            id: id.into(),
            base: "sculpture".into(),
            pose: Pose {
                translation: [x, 0., z],
                ..Pose::IDENTITY
            },
            marker: None,
            origin: None,
        })
        .collect();
        scene.sun = None;
        let path = base.path().join(&definition.scene);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&scene).unwrap()).unwrap();
        fs::write(
            base.path().join(mundus_world::WORLD_INDEX_KEY),
            serde_json::to_vec(&world).unwrap(),
        )
        .unwrap();

        let mut app = test_app(base.path(), layer.path(), &world);
        app.add_plugins(TransformPlugin).add_systems(
            PostUpdate,
            shadow_visibility::register.after(TransformSystems::Propagate),
        );
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.ray_environment = None;
            stream.static_mesh_batch = true;
            stream.delay = Duration::ZERO;
            stream.configure_editor_forest_leaf_batches(
                &space,
                Arc::new(
                    GroupPlacementBases::try_from(BTreeSet::from(["sculpture".to_owned()]))
                        .unwrap(),
                ),
            );
            stream.placement_page_jobs = 1;
            stream.placement_page_read_bytes = 512;
            stream.placement_page_apply_budget = Duration::from_millis(10);
        }
        app.world_mut().resource_mut::<Pilot>().pose = Pose::IDENTITY;
        app.insert_resource(ExteriorView {
            camera_far_meters: Some(380.),
            ..default()
        });
        until(&mut app, &|stream| stream.has_placement_pages(&space));
        let near = PlacementPageId {
            cell: [0, -1],
            shard: 0,
        };
        let far = PlacementPageId {
            cell: [2, -1],
            shard: 0,
        };
        assert!(publish_test_page(app.world_mut(), &space, near, 8));
        app.update();
        {
            let stream = app.world().resource::<Stream>();
            assert_eq!(stream.page_work.active_reads(), 1);
            assert_eq!(stream.page_work.active_read_pages(), 2);
            assert!(stream.page_work.reservations().read_bytes <= stream.placement_page_read_bytes);
        }
        until(&mut app, &|stream| {
            stream.resident[&space]
                .pages
                .as_ref()
                .unwrap()
                .resident
                .len()
                == 3
        });
        let (root, group, old_context) = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            assert!(stream.placement_page_source(&space).is_none());
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            assert_eq!(pages.demand.as_ref().unwrap().required, vec![0, 1, 2]);
            assert!(!pages.resident.contains_key(&far));
            pages.main_ready_once = true;
            for page in pages.resident.values_mut() {
                page.preparation = room.preparation;
            }
            let page = pages.resident.get(&near).unwrap();
            assert_eq!(page.draws.static_draws.counts, vec![2]);
            let (root, group) = (page.draws.root, page.draws.assets[0].0);
            let context = stream
                .placement_pick_context(&space, Entity::PLACEHOLDER)
                .unwrap();
            assert_eq!(stream.editor_pick_ordinal(&space, context, 3), Some(2));
            assert_eq!(stream.editor_pick_ordinal(&space, context, 0), None);
            assert_eq!(stream.editor_pick_ordinal(&space, context, u32::MAX), None);
            let room_root = stream.resident[&space].root;
            assert_eq!(
                &*stream
                    .editor_pick_tags_for_members(
                        room_root,
                        ["near-second", "unknown", "near-first"].into_iter(),
                    )
                    .unwrap(),
                &[3, 0, 2],
            );
            pages_shadow_ready(&mut stream, &space, near);
            (root, group, context)
        };
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(app.world().get::<ShadowCasterPage>(group).unwrap().0, root);

        let attempted = Pose {
            translation: [616., 0., 0.],
            ..Pose::IDENTITY
        };
        app.world_mut()
            .resource_mut::<Stream>()
            .request_placement_step((&space, attempted), None);
        app.update();
        {
            let stream = app.world().resource::<Stream>();
            let room = &stream.resident[&space];
            let pages = room.pages.as_ref().unwrap();
            assert_eq!(pages.demand.as_ref().unwrap().approaching, vec![3]);
            assert_eq!(stream.page_work.active_read_pages(), 1);
            assert!(!pages.covered_pose(attempted));
        }
        until(&mut app, &|stream| {
            stream.resident[&space]
                .pages
                .as_ref()
                .unwrap()
                .resident
                .contains_key(&far)
        });
        // Even a page publication in the same room and authored revision
        // invalidates a request still waiting for its GPU readback.
        assert!(
            app.world()
                .resource::<Stream>()
                .editor_pick_ordinal(&space, old_context, 3)
                .is_none()
        );
        // Run the ordinary worker and publisher with a deterministic capacity
        // for the edited page. The headless app has no render device.
        app.world_mut().resource_mut::<Stream>().placement_page_jobs = 0;
        let mut previous_root = root;
        let mut stale = None;
        for (command, expected) in [
            (0, 24.),
            (1, 520.),
            (2, 24.),
            (3, 520.),
            (2, 24.),
            (3, 520.),
        ] {
            app.world_mut()
                .resource_scope(|world, mut stream: Mut<Stream>| {
                    world.resource_scope(|world, mut index: Mut<SceneIndex>| {
                        let mut editor = world.resource_mut::<Editor>();
                        let changed = match command {
                            0 | 1 => {
                                let mut moved = scene.placements[2].pose;
                                moved.translation[0] = expected;
                                let result =
                                    editor
                                        .world
                                        .set_placement_pose(&space, "near-second", moved);
                                editor.feedback(result, &mut index, &mut stream)
                            }
                            2 => editor.undo(&mut index, &mut stream),
                            _ => editor.redo(&mut index, &mut stream),
                        };
                        assert!(changed);
                    });
                });
            app.update();
            let revision = app.world().resource::<Stream>().room_revision(&space);
            if command == 1 {
                // An undo supersedes this prepared page before it can attach.
                let replacement = prepare_test_page(app.world(), &space, near, 8);
                assert!(matches!(
                    replacement.prepared,
                    PreparedPage::Admission {
                        replaces: Some(_),
                        ..
                    }
                ));
                stale = Some(replacement);
                continue;
            }
            let superseded = stale.is_some();
            if let Some(replacement) = stale.take() {
                assert!(
                    !app.world_mut()
                        .run_system_cached_with(publish_page, replacement)
                        .unwrap()
                );
            }
            assert!(publish_test_page(app.world_mut(), &space, near, 8));
            let stream = app.world().resource::<Stream>();
            let pages = stream.resident[&space].pages.as_ref().unwrap();
            let page = &pages.resident[&near];
            assert_eq!(page.revision, revision);
            let root = page.draws.root;
            if command == 0 || superseded {
                assert_eq!(root, previous_root);
                assert_eq!(page.draws.assets[0].0, group);
            } else {
                assert_ne!(root, previous_root);
                assert!(app.world().get_entity(previous_root).is_err());
            }
            assert_eq!(stream.editor_pick_ordinal(&space, old_context, 3), None);
            let descriptor = pages
                .source
                .descriptor(pages.source.index_of(near).unwrap());
            assert!(descriptor.bounds.contains([expected, 0., -72.]));
            assert_eq!(
                pages.authoring_forest_shards(["near-second"]).unwrap(),
                [(near, 2)]
            );
            let (_, authored) = stream.regional_editor_stock(&space).unwrap();
            assert_eq!(authored.authored_root_revision(), Some(revision));
            let root_node =
                HlodNode::from_world_xz(mundus_world::hlod::HlodLevel::Cell1024, [expected, -72.])
                    .unwrap();
            assert!(authored.authored_roots()[&root_node].contains([expected, 0., -72.]));
            let [first, second] = &page.draws.mesh_placements[..] else {
                panic!("forest fixture rows")
            };
            assert_eq!(second.ordinal, 1);
            assert_eq!(second.record.pose.translation[0], expected);
            assert_eq!(first.draw == second.draw, expected == 24.);
            let draw = page.draws.assets[second.draw].0;
            let instances = app.world().get::<StaticMeshInstances>(draw).unwrap();
            assert_eq!(
                instances.transforms().last().unwrap().translation.x,
                expected
            );
            assert!(app.world().get::<ShadowCasterPage>(draw).is_none());
            pages_shadow_ready(&mut app.world_mut().resource_mut::<Stream>(), &space, near);
            app.world_mut().run_schedule(PostUpdate);
            assert_eq!(app.world().get::<ShadowCasterPage>(draw).unwrap().0, root);
            previous_root = root;
        }

        // Simulate the render receipt that the native viewer supplies to check_prepared.
        fn pages_shadow_ready(stream: &mut Stream, space: &str, id: PlacementPageId) {
            let room = stream.resident.get_mut(space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            pages.resident.get_mut(&id).unwrap().preparation = room.preparation;
            pages.spatial.changed(id);
        }
    }

    #[test]
    fn scene_probe_requires_all_current_forward_primitive_pages() {
        use super::super::{
            LocalProbeHold,
            placement_page_tests::{cooked_viewer_material, until},
        };

        let (_fixture, mut app, space) = cooked_viewer_material("basin-orb", None);
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .resident
                .get(&space)
                .is_some_and(|room| {
                    room.pages
                        .as_ref()
                        .is_some_and(|pages| pages.resident.len() >= 2)
                })
        });
        let (root, offscreen, view) = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            let view = room.prepared_view().unwrap();
            let pages = room.pages.as_mut().unwrap();
            for page in pages.resident.values_mut() {
                page.preparation = Preparation::Ready(view);
            }
            let offscreen: [PlacementPageId; 2] = pages
                .packed_source()
                .unwrap()
                .pages()
                .iter()
                .filter(|row| !pages.resident.contains_key(&row.id))
                .map(|row| row.id)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            (room.root, offscreen, view)
        };
        {
            let stream = app.world().resource::<Stream>();
            assert!(stream.ready(&space));
            assert!(matches!(
                stream.local_probe_room(&space, view.camera, |_| unreachable!()),
                Err(LocalProbeHold::Coverage)
            ));
        }

        for id in offscreen {
            assert!(publish_test_page(app.world_mut(), &space, id, 0));
        }
        let mut stream = app.world_mut().resource_mut::<Stream>();
        assert!(matches!(
            stream.local_probe_room(&space, view.camera, |draws| draws == 4),
            Err(LocalProbeHold::Coverage)
        ));
        let pages = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap();
        for id in offscreen {
            pages.resident.get_mut(&id).unwrap().preparation = Preparation::Ready(view);
        }
        assert!(matches!(
            stream.local_probe_room(&space, view.camera, |_| false),
            Err(LocalProbeHold::Budget)
        ));
        let Ok(owner) = stream.local_probe_room(&space, view.camera, |draws| draws == 4) else {
            panic!("the full prepared room is eligible for a cubemap");
        };
        assert_eq!(owner.root, root);
        assert!(owner.page_revision.is_some());

        let [far, _] = offscreen;
        {
            let page = stream
                .resident
                .get_mut(&space)
                .unwrap()
                .pages
                .as_mut()
                .unwrap()
                .resident
                .get_mut(&far)
                .unwrap();
            page.draws.has_blended_draws = true;
        }
        assert!(matches!(
            stream.local_probe_room(&space, view.camera, |_| true),
            Err(LocalProbeHold::Coverage)
        ));
        let pages = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap();
        pages
            .resident
            .get_mut(&far)
            .unwrap()
            .draws
            .has_blended_draws = false;
        pages.packed_surface_revisions.insert(far, 1);
        assert!(matches!(
            stream.local_probe_room(&space, view.camera, |_| true),
            Err(LocalProbeHold::Coverage)
        ));
    }

    #[test]
    fn model_pressure_detaches_only_an_outside_page_and_dispatches_it_again_on_demand() {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};
        use crate::skin::InstallStep;
        use bevy::ecs::system::RunSystemOnce;
        use bevy::render::dedicated_memory::{DedicatedGpuBudget, DedicatedGpuLease};

        struct TestModelLease;
        impl DedicatedGpuLease for TestModelLease {
            fn confirm(&mut self) {}
            fn retire(&mut self) {}
        }

        let (_fixture, mut app, space) =
            cooked_viewer_placements("sculpture-east", None, |_, template| {
                [0.0, 5000.0, 10000.0]
                    .into_iter()
                    .enumerate()
                    .flat_map(|(page, x)| {
                        (0..2).map(move |member| mundus_world::Placement {
                            id: format!("pressure-sculpture-{page}-{member}"),
                            pose: Pose {
                                translation: [x + member as f32, 1.0, 3.0],
                                ..Pose::IDENTITY
                            },
                            ..template.clone()
                        })
                    })
                    .collect()
            });
        let pressure = Arc::new(AtomicU64::new(0));
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.static_mesh_batch = true;
            let observed = pressure.clone();
            stream.model_page_budget = Some(Arc::new(DedicatedGpuBudget::new(
                |_| Some(Box::new(TestModelLease)),
                move || observed.load(Ordering::Relaxed),
            )));
        }
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let (room_root, source) = {
            let stream = app.world().resource::<Stream>();
            let (owner, source) = stream.placement_page_source(&space).unwrap();
            (owner, source.clone())
        };
        let [near, approaching, dormant]: [PlacementPageId; 3] = source
            .pages()
            .iter()
            .map(|page| page.id)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        for id in [near, approaching, dormant] {
            assert!(publish_test_page(app.world_mut(), &space, id, 64));
        }
        let (retired_root, shadow_revision, placement_revision) = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let placement_revision = stream.placement_revision;
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            for page in pages.resident.values_mut() {
                assert_ne!(page.draws.static_draws.reserved_bytes, 0);
                page.preparation = room.preparation;
            }
            (
                pages.resident[&dormant].draws.root,
                pages.shadow_revision.load(Ordering::Acquire),
                placement_revision,
            )
        };

        app.world_mut().run_system_once(stream_spaces).unwrap();
        assert!(
            app.world().get_entity(retired_root).is_ok(),
            "warm with headroom"
        );
        pressure.store(1, Ordering::Relaxed);
        {
            app.world_mut()
                .resource_mut::<Stream>()
                .require_all_placement_pages = true;
            app.world_mut().run_system_once(stream_spaces).unwrap();
            assert!(
                app.world().get_entity(retired_root).is_ok(),
                "all-world proof owns the page"
            );
        }
        let attempt = Pose {
            translation: [5000.0, 1.0, 3.0],
            ..Pose::IDENTITY
        };
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.require_all_placement_pages = false;
            stream.request_placement_step((&space, attempt), None);
            let owner: Arc<str> = space.as_str().into();
            stream
                .skin_installs
                .admit(&owner, Some(near), [0].into_iter());
            stream
                .skin_installs
                .admit(&owner, Some(dormant), [0].into_iter());
            // A not-yet-confirmed page may still be preparing raster coverage.
            let page = stream
                .resident
                .get_mut(&space)
                .unwrap()
                .pages
                .as_mut()
                .unwrap()
                .resident
                .get_mut(&dormant)
                .unwrap();
            page.preparation = Preparation::Unassigned;
        }
        app.world_mut().run_system_once(stream_spaces).unwrap();
        assert!(
            app.world().get_entity(retired_root).is_ok(),
            "pending page kept"
        );
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.request_placement_step((&space, attempt), None);
            let room = stream.resident.get_mut(&space).unwrap();
            room.pages
                .as_mut()
                .unwrap()
                .resident
                .get_mut(&dormant)
                .unwrap()
                .preparation = room.preparation;
        }
        app.world_mut().run_system_once(stream_spaces).unwrap();
        assert!(app.world().get_entity(retired_root).is_err());
        {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            let room = &stream.resident[&space];
            let pages = room.pages.as_ref().unwrap();
            assert_eq!(room.root, room_root);
            assert!(Arc::ptr_eq(pages.packed_source().unwrap(), &source));
            assert!(pages.resident.contains_key(&near));
            assert!(pages.resident.contains_key(&approaching));
            assert!(!pages.resident.contains_key(&dormant));
            assert!(pages.ready() && pages.covered_pose(attempt));
            assert!(pages.shadow_revision.load(Ordering::Acquire) > shadow_revision);
            assert_eq!(stream.placement_revision, placement_revision + 1);
            let mut pending = Vec::new();
            stream.skin_installs.run(
                &mut FrameBudget::new(Duration::MAX, Instant::now),
                |_, id, _| {
                    pending.push(id);
                    InstallStep::Finished
                },
            );
            assert_eq!(pending, [Some(near)]);
            assert!(stream.page_work.is_empty());
            stream.request_placement_step(
                (
                    &space,
                    Pose {
                        translation: [10000.0, 1.0, 3.0],
                        ..Pose::IDENTITY
                    },
                ),
                None,
            );
        }
        pressure.store(0, Ordering::Relaxed);
        app.world_mut().run_system_once(stream_spaces).unwrap();
        assert!(
            app.world()
                .resource::<Stream>()
                .page_work
                .reading(room_root)
        );
        until(&mut app, |world| {
            world.resource::<Stream>().resident[&space]
                .pages
                .as_ref()
                .unwrap()
                .resident
                .contains_key(&dormant)
        });
        let stream = app.world().resource::<Stream>();
        assert_ne!(
            stream.resident[&space].pages.as_ref().unwrap().resident[&dormant]
                .draws
                .root,
            retired_root
        );
    }

    #[test]
    fn model_reclaim_cursor_reaches_pages_after_one_probe_window() {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};

        let (_fixture, mut app, space) =
            cooked_viewer_placements("basin-orb", None, |_, template| {
                (0..(MODEL_RECLAIM_PROBES_PER_ROOM + 2))
                    .map(|cell| mundus_world::Placement {
                        id: format!("pressure-orb-{cell}"),
                        pose: Pose {
                            translation: [512.0 * cell as f32, 1.0, 3.0],
                            ..Pose::IDENTITY
                        },
                        ..template.clone()
                    })
                    .collect()
            });
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let ids = {
            let stream = app.world().resource::<Stream>();
            stream
                .placement_page_source(&space)
                .unwrap()
                .1
                .pages()
                .iter()
                .map(|page| page.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids.len(), MODEL_RECLAIM_PROBES_PER_ROOM + 2);
        for &id in &ids {
            assert!(publish_test_page(app.world_mut(), &space, id, 0));
        }
        let mut stream = app.world_mut().resource_mut::<Stream>();
        stream.mark_test_view_ready(&space);
        let room = stream.resident.get_mut(&space).unwrap();
        let pages = room.pages.as_mut().unwrap();
        pages.demand(
            &space,
            Pose::IDENTITY,
            None,
            ViewSettings {
                aspect: 1.0,
                far: 100.0,
                mirror_height: None,
                sun: None,
                proposed_sun: None,
                motion_sun: None,
                shadow_map_size: 2048,
                all: false,
            },
        );
        for page in pages.resident.values_mut() {
            page.preparation = room.preparation;
        }
        let victim = *ids.last().unwrap();
        pages
            .resident
            .get_mut(&victim)
            .unwrap()
            .draws
            .static_draws
            .reserved_bytes = 1;
        assert_eq!(pages.model_reclaim_candidate(1), None);
        assert_eq!(
            pages.reclaim_cursor,
            Some(ids[MODEL_RECLAIM_PROBES_PER_ROOM - 1])
        );
        assert_eq!(
            pages.model_reclaim_candidate(1),
            Some((
                ModelReclaimTarget {
                    id: victim,
                    section: ModelReclaimSection::Whole,
                },
                1,
            ))
        );
    }

    #[test]
    fn packed_shadow_certificate_reservation_survives_view_reassignment() {
        let stride = std::mem::size_of::<PackedShadowWriter>() as u64;
        let budget = PackedShadowProofBudget::new(stride);
        let proof = budget.reserve(1).unwrap();
        assert_eq!(budget.used_bytes(), stride);
        assert!(budget.reserve(1).is_none());
        let mut page = PageDraws {
            draws: PlacementDraws::empty(Entity::PLACEHOLDER),
            preparation: Preparation::default(),
            donor: None,
            omission: None,
            revision: 0,
            shadow_lease: OnceLock::new(),
            _shadow_owner: None,
        };
        page.draws.packed_shadow_proofs = Some(proof);
        page.assign(
            RoomView {
                camera: Entity::PLACEHOLDER,
                shadows: true,
            },
            false,
        );
        assert_eq!(
            page.draws.packed_shadow_proofs.as_ref().unwrap().admitted,
            1
        );
        assert_eq!(budget.used_bytes(), stride);
        drop(page);
        assert_eq!(budget.used_bytes(), 0);
        assert!(budget.reserve(1).is_some());
    }

    #[test]
    fn cooked_shadow_lease_is_replaced_with_the_raster_owner() {
        let view = RoomView {
            camera: Entity::PLACEHOLDER,
            shadows: true,
        };
        let mut page = PageDraws {
            draws: PlacementDraws::empty(Entity::PLACEHOLDER),
            preparation: Preparation::Ready(view),
            donor: None,
            omission: None,
            revision: 0,
            shadow_lease: OnceLock::new(),
            _shadow_owner: None,
        };
        let revision = Arc::new(AtomicU64::new(0));
        let first = CookedShadowPage(&page, &revision).lease();
        assert!(!page.assign(view, false));
        assert!(CookedShadowPage(&page, &revision).lease().ptr_eq(&first));
        assert!(page.assign(view, true));
        assert_eq!(first.strong_count(), 0);
        assert!(!CookedShadowPage(&page, &revision).lease().ptr_eq(&first));
        assert_eq!(revision.load(Ordering::Acquire), 1);
        drop(page);
        assert_eq!(revision.load(Ordering::Acquire), 2);
    }

    fn request(coordinate: i128) -> PageRequest {
        PageRequest {
            space: "yard".into(),
            generation: Entity::PLACEHOLDER,
            revision: 0,
            receipt: None,
            id: PlacementPageId {
                cell: [coordinate, 0],
                shard: 0,
            },
        }
    }

    #[test]
    fn completed_worker_bypasses_an_earlier_pending_job_and_rejects_only_the_stale_page() {
        let pool = IoTaskPool::get_or_init(TaskPool::new);
        let mut work = PageWork::default();
        let large = Reservation { read_bytes: 19 };
        let small = Reservation { read_bytes: 11 };
        let stale = Reservation { read_bytes: 13 };
        work.loads.push(PageLoad {
            tickets: vec![PageTicket {
                request: request(1),
                reserved: large,
                cancelled: Arc::new(AtomicBool::new(false)),
            }],
            task: pool.spawn(std::future::pending()),
        });
        work.loads.push(PageLoad {
            tickets: vec![
                PageTicket {
                    request: request(2),
                    reserved: small,
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                PageTicket {
                    request: request(3),
                    reserved: stale,
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
            ],
            task: pool.spawn(async {
                vec![
                    Some(Ok(PreparedPage::Admission {
                        owner: PageOwner::Packed {
                            source: Weak::new(),
                            section: PackedPublication::Whole,
                        },
                        placements: PreparedPlacements {
                            ray: None,
                            records: Vec::new(),
                            index: PlacementIndex::new(Vec::new()),
                            pose_bytes: 0,
                            skinned_bounds: Vec::new(),
                        },
                        batches: batches::BatchPlan::default(),
                        replaces: None,
                    })),
                    Some(Err("stale input".into())),
                ]
            }),
        });
        assert_eq!(work.reservations(), Reservation { read_bytes: 43 });
        let started = Instant::now();
        let completed = loop {
            let done = work.take_completed(|ticket| ticket.id != request(3).id);
            if !done.is_empty() {
                break done;
            }
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "later worker did not finish"
            );
            std::thread::yield_now();
        };
        let [current, expired] = <[PageCompletion; 2]>::try_from(completed).ok().unwrap();
        assert_eq!(current.request.id, request(2).id);
        assert_eq!(current.reserved, small);
        assert!(current.result.unwrap().is_ok());
        assert_eq!(expired.request.id, request(3).id);
        assert_eq!(expired.reserved, stale);
        assert!(expired.result.is_none());
        assert_eq!(work.reservations(), large);
        let active = work.queued_ids(Entity::PLACEHOLDER);
        assert!(active.contains(&request(1).id));
        assert!(!active.contains(&request(2).id));
        assert!(!active.contains(&request(3).id));
    }

    #[test]
    fn an_indivisible_oversized_page_uses_an_empty_budget_exclusively() {
        assert!(can_read(0, 33, 16));
        assert!(!can_read(33, 1, 16));
        assert!(!can_read(8, 33, 16));
        assert!(can_read(8, 8, 16));
        assert!(!can_read(8, 9, 16));
    }

    #[test]
    fn regional_only_pages_skip_admission_until_an_independent_consumer_or_withdrawal() {
        use super::super::placement_page_tests::{cooked_viewer_placements, until};

        let (_fixture, mut app, space) = cooked_viewer_placements("basin-orb", None, |_, row| {
            vec![Placement {
                pose: Pose {
                    translation: [0., 1., 3.],
                    ..Pose::IDENTITY
                },
                ..row.clone()
            }]
        });
        app.world_mut().resource_mut::<Stream>().placement_page_jobs = 0;
        until(&mut app, |world| {
            world
                .resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let mut stream = app.world_mut().resource_mut::<Stream>();
        let room = stream.resident.get_mut(&space).unwrap();
        let pages = room.pages.as_mut().unwrap();
        let page = pages.source.descriptor(0);
        let pose = Pose {
            translation: [0., 2., 10.],
            ..Pose::IDENTITY
        };
        let view = ViewSettings {
            aspect: 1.,
            far: 80.,
            mirror_height: None,
            sun: None,
            proposed_sun: None,
            motion_sun: None,
            shadow_map_size: 2048,
            all: false,
        };
        let work = PageWork::default();
        pages.demand(&space, pose, None, view);
        assert_eq!(pages.candidates(&work, room.root, false).count(), 1);
        pages.set_regional_color(BTreeSet::from([page.id.cell]));
        pages.demand(&space, pose, None, view);
        assert!(pages.resident.is_empty());
        assert!(pages.ready());
        assert!(pages.main_color_published());
        assert!(pages.covered_pose(pose));
        assert!(!pages.retains_work(0));
        assert_eq!(pages.candidates(&work, room.root, false).count(), 0);

        pages.set_local_lights(&mut LocalLightDemand {
            active: vec![page.bounds],
            pending: Vec::new(),
        });
        pages.demand(&space, pose, None, view);
        assert!(!pages.ready());
        assert!(pages.main_color_published());
        assert!(pages.retains_work(0));
        assert_eq!(pages.candidates(&work, room.root, false).count(), 1);

        pages.set_local_lights(&mut LocalLightDemand::default());
        pages.set_regional_color(BTreeSet::new());
        pages.demand(&space, pose, None, view);
        assert!(!pages.ready());
        assert!(!pages.main_color_published());
        assert_eq!(pages.candidates(&work, room.root, false).count(), 1);
    }
}
