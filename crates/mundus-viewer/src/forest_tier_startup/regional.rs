//! Stream authenticated shadow geometry for the physical main C3 pass.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

const CANOPY_CATALOGUE_LEAD: Duration = Duration::from_millis(150);
const CANOPY_PRODUCT_STALL: Duration = Duration::from_millis(160);
const CANOPY_PRODUCT_LEAD: Duration = Duration::from_millis(450);

use bevy::camera::primitives::Aabb;
use bevy::light::{
    Cascades, DirectionalLightShadowMap,
    directional_shadow_candidates::DirectionalShadowView,
    shadow_spatial::{
        DirectionalRegionalCasters, PrepareShadowCasterCuts, RegionalShadowPage,
        ShadowReceiverRegion,
    },
};
use bevy::pbr::{
    ForestDirectionalCuts, RegionalCanopyHandoff, RegionalCanopyMesh, RegionalCanopyOffer,
    RegionalCanopyReceipt, install_regional_canopy_handoff,
};
use bevy::render::{Extract, ExtractSchedule, RenderApp};
use bevy::tasks::IoTaskPool;
use mundus_world::hlod::{
    forest_canopy::{
        ForestCanopyBase, ForestCanopyCatalogue, ForestCanopyCell, ForestCanopyPage,
        ForestCanopyRegion,
    },
    service::HlodProductService,
    service::node_packet::{NodePacketReader, NodePacketStore},
};
use mundus_world::{BaseAlpha, BaseGeometry, Bounds, PlacementPageId, Pose};

use crate::SceneIndex;
use crate::forest_discovery::dispatch::{
    Cameras, DirectionalForestPass, DirectionalForestViews, DispatchForestDiscovery,
};
use crate::memory::{Account, BackingKind, Consumer, Lease, Memory};
use crate::render::gpu_frame_timing::EarlyC3;
use crate::stream::{CoverageIndex, RegionalStock};
use crate::texture::TextureStream;

use super::*;

mod source;
use source::{CatalogueInput, CatalogueTask};
mod editor_proof;

mod candidates;
use candidates::Candidates;

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::hlod::HlodLevel;

    #[test]
    fn rejected_parent_leaves_its_descendants_eligible_for_startup() {
        let parent = HlodNode::new(HlodLevel::Cell512, [-1, 0]).unwrap();
        let child = parent.children().unwrap()[0];
        let mut coverage = StartupCanopyCoverage::default();
        coverage.record(parent, StartupCanopy::Stock);
        coverage.record(child, StartupCanopy::Pending);
        assert_eq!(coverage.counts(), (1, 0));

        let mut coverage = StartupCanopyCoverage::default();
        coverage.record(parent, StartupCanopy::Stock);
        coverage.record(child, StartupCanopy::Submitted);
        assert_eq!(coverage.counts(), (1, 1));
    }

    #[test]
    fn a_pending_parent_keeps_its_startup_requirement() {
        let parent = HlodNode::new(HlodLevel::Cell512, [0, 0]).unwrap();
        let child = parent.children().unwrap()[0];
        let mut coverage = StartupCanopyCoverage::default();
        coverage.record(parent, StartupCanopy::Pending);
        coverage.record(child, StartupCanopy::Submitted);
        assert_eq!(coverage.counts(), (1, 0));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_inactive_view_reclaims_a_completed_canopy_upload_body() {
        use std::num::NonZeroU64;

        let mut app = App::new();
        let (texture, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                host_limit_bytes: NonZeroU64::new(144),
                ..Default::default()
            },
        );
        let account = app
            .world()
            .resource::<Memory>()
            .account(Consumer::Shadow, BackingKind::Dedicated);
        let pool = bevy::tasks::TaskPoolBuilder::new().num_threads(1).build();
        let read_account = account.clone();
        let read = pool.spawn(async move {
            let mut lease = read_account.reserve_staged(0, 144, 0).unwrap();
            let (_, upload) = lease.confirm_upload_with_optional_host(48, 0, 48);
            Ok(Arc::new(
                RegionalCanopyMesh::new(
                    [1; 32],
                    Arc::new([0; 48]),
                    3,
                    3,
                    1.,
                    [0., 90.],
                    Arc::new(upload.unwrap()),
                )
                .unwrap(),
            ))
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !read.is_finished() {
            assert!(Instant::now() < deadline, "canopy read did not finish");
            std::thread::yield_now();
        }
        let now = Instant::now();
        let mut state = RegionalCanopies::new(account.clone(), now);
        state.entries.insert(
            0,
            Entry {
                body: Body::Reading(read),
                used: 0,
                receipt: Arc::default(),
                lead: CanopyLead::new(now),
                stock: StockRoster::default(),
            },
        );
        state.reads.push(0);

        texture.set_staged_coverage_need(Some((5, 120)));
        assert_eq!(account.host_reclaim_pressure(), 24);
        assert!(texture.reserve_coverage_staged(5, 120, 0).is_none());
        state.reclaim_idle_bodies(now);
        assert!(texture.reserve_coverage_staged(5, 120, 0).is_some());
        assert_eq!(account.host_reclaim_pressure(), 0);
        assert!(state.reads.is_empty());
        assert!(matches!(
            state.entries[&0].body,
            Body::Ready {
                upload_reclaimed: true,
                ..
            }
        ));
    }
}

#[derive(Resource)]
pub(crate) struct RegionalCanopies {
    account: Account,
    catalogue_task: Option<CatalogueTask>,
    catalogue_started: Option<Instant>,
    catalogue: Option<Arc<Catalogue>>,
    requested_source: Option<Arc<PlacementPages>>,
    requested_catalogue_revision: Option<u64>,
    catalogue_after: Instant,
    room: Option<Entity>,
    source_revision: Option<(u64, u64)>,
    tainted: BTreeSet<String>,
    entries: HashMap<usize, Entry>,
    candidates: Candidates,
    reads: Vec<usize>,
    read_candidates: Vec<CanopyReadCandidate>,
    offers: Vec<RegionalCanopyOffer>,
    applied_view: Option<DirectionalForestPass>,
    startup_required: bool,
    startup_ready: Option<(Entity, Entity)>,
    startup_progress: Option<(Entity, Entity, usize, usize)>,
    startup_stock: BTreeSet<HlodNode>,
    applied: BTreeSet<HlodNode>,
    stock_coverage: StockCoverage,
    planned_view: Option<CanopyStockView>,
    planned_products: Vec<usize>,
    clock: u64,
    last_trace: Instant,
}

impl RegionalCanopies {
    fn new(account: Account, now: Instant) -> Self {
        Self {
            account,
            catalogue_task: None,
            catalogue_started: None,
            catalogue: None,
            requested_source: None,
            requested_catalogue_revision: None,
            catalogue_after: now,
            room: None,
            source_revision: None,
            tainted: BTreeSet::new(),
            entries: HashMap::new(),
            candidates: Candidates::default(),
            reads: Vec::new(),
            read_candidates: Vec::new(),
            offers: Vec::new(),
            applied_view: None,
            startup_required: false,
            startup_ready: None,
            startup_progress: None,
            startup_stock: BTreeSet::new(),
            applied: BTreeSet::new(),
            stock_coverage: StockCoverage::default(),
            planned_view: None,
            planned_products: Vec::new(),
            clock: 0,
            last_trace: now,
        }
    }

    fn reclaim_idle_bodies(&mut self, now: Instant) {
        // A completed read owns its optional upload body until the result is
        // polled. The host broker can request those bytes even without a view.
        poll_body_reads(&mut self.reads, &mut self.entries, now);
        reclaim_upload_bodies(
            &self.account,
            &mut self.entries,
            self.clock.wrapping_add(1),
        );
    }
}

#[derive(Clone, Copy, PartialEq)]
struct CanopyStockView {
    room: Entity,
    pose: Pose,
    shadow: DirectionalShadowView,
    sun_revision: u64,
    clip: [u32; 16],
}

enum StartupCanopy {
    Stock,
    Pending,
    Submitted,
}

#[derive(Default)]
struct StartupCanopyCoverage {
    required: BTreeSet<HlodNode>,
    submitted: usize,
}

impl StartupCanopyCoverage {
    fn record(&mut self, node: HlodNode, target: StartupCanopy) {
        if !matches!(target, StartupCanopy::Stock)
            && !has_ancestor(&self.required, node)
            && self.required.insert(node)
        {
            self.submitted += usize::from(matches!(target, StartupCanopy::Submitted));
        }
    }

    fn counts(&self) -> (usize, usize) {
        (self.required.len(), self.submitted)
    }
}

#[derive(Default)]
struct StockCoverage {
    view: Option<CanopyStockView>,
    selected: Vec<usize>,
    next: Vec<usize>,
    cells: Arc<BTreeMap<[i128; 2], CanopyStockCell>>,
    revision: u64,
}

impl StockCoverage {
    fn publish(
        &mut self,
        products: &[ForestCanopyRegion],
        entries: &HashMap<usize, Entry>,
        view: CanopyStockView,
    ) {
        self.view = Some(view);
        if self.selected == self.next {
            return;
        }
        self.revision = self
            .revision
            .checked_add(1)
            .expect("C3 coverage revision exhausted");
        std::mem::swap(&mut self.selected, &mut self.next);
        let mut cells = BTreeMap::new();
        for &product in &self.selected {
            let receipt = &entries[&product].receipt;
            for (cell, cohort) in products[product].cells().iter().enumerate() {
                if !cohort.bases.is_empty() {
                    cells.insert(
                        cohort.cell,
                        CanopyStockCell {
                            product,
                            cell,
                            receipt: receipt.clone(),
                        },
                    );
                }
            }
        }
        self.cells = Arc::new(cells);
    }

    fn reset_source(&mut self) {
        self.view = None;
        self.selected.clear();
        self.next.clear();
        self.cells = Arc::default();
        self.revision = self
            .revision
            .checked_add(1)
            .expect("C3 coverage revision exhausted");
    }
}

struct CanopyStockCell {
    product: usize,
    cell: usize,
    receipt: Arc<RegionalCanopyReceipt>,
}

/// A checked packed body and a whole non-marker canopy cohort within it.
/// Its provenance follows the catalogue, independently of GPU allocation and view.
#[derive(Clone)]
pub(crate) struct CanopyDonorPage {
    catalogue: Arc<Catalogue>,
    product: usize,
    cell: usize,
    page: ForestCanopyPage,
}

impl CanopyDonorPage {
    fn new(
        catalogue: &Arc<Catalogue>,
        product: usize,
        cell: usize,
        page: PlacementPageId,
    ) -> Option<Self> {
        let cohort = &catalogue.products.regions()[product].cells()[cell];
        if cohort.bases.is_empty() {
            return None;
        }
        let index = cohort
            .pages
            .binary_search_by_key(&page, |entry| entry.id)
            .ok()?;
        Some(Self {
            catalogue: catalogue.clone(),
            product,
            cell,
            page: cohort.pages[index],
        })
    }

    pub(crate) fn bases(&self) -> &[ForestCanopyBase] {
        &self.catalogue.products.regions()[self.product].cells()[self.cell].bases
    }

    /// Page reads from this immutable source have already validated the body
    /// fingerprint that the catalogue records for this exact address.
    pub(crate) fn matches_source(&self, source: &PlacementPages, page: PlacementPageId) -> bool {
        std::ptr::eq(source, Arc::as_ptr(&self.catalogue.source)) && self.page.id == page
    }

    pub(crate) fn same_membership(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.catalogue.source, &other.catalogue.source)
            && self.page == other.page
            && self
                .bases()
                .iter()
                .map(|base| &base.id)
                .eq(other.bases().iter().map(|base| &base.id))
    }
}

/// Canonical game source cohorts for the main eye's physically submitted C3 cut.
pub(crate) struct CanopyStockCoverage {
    catalogue: Arc<Catalogue>,
    cells: Arc<BTreeMap<[i128; 2], CanopyStockCell>>,
    revision: u64,
    view: CanopyStockView,
}

impl CanopyStockCoverage {
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.revision == other.revision && self.view == other.view
    }

    pub(crate) fn donor_page(&self, page: PlacementPageId) -> Option<CanopyDonorPage> {
        let selection = self.cells.get(&page.cell)?;
        self.submitted(selection)?;
        let plan = CanopyDonorPage::new(&self.catalogue, selection.product, selection.cell, page)?;
        selection.receipt.retain_for_stock_coverage();
        Some(plan)
    }

    pub(crate) fn matches_bases<'b>(
        &self,
        page: PlacementPageId,
        bases: impl Iterator<Item = &'b str>,
    ) -> bool {
        self.proof(page, bases).is_some()
    }

    /// A claim keeps this canopy allocation available under ordinary pressure
    /// while the current C3 selection continues to offer the product.
    pub(crate) fn covers_bases<'b>(
        &self,
        page: PlacementPageId,
        bases: impl Iterator<Item = &'b str>,
    ) -> bool {
        let Some(receipt) = self.proof(page, bases) else {
            return false;
        };
        receipt.retain_for_stock_coverage();
        true
    }

    fn proof<'b>(
        &self,
        page: PlacementPageId,
        mut bases: impl Iterator<Item = &'b str>,
    ) -> Option<&RegionalCanopyReceipt> {
        let (cohorts, receipt) = self.cohorts(page)?;
        bases
            .all(|base| {
                cohorts
                    .binary_search_by(|cohort| cohort.id.as_str().cmp(base))
                    .is_ok()
            })
            .then_some(receipt)
    }

    fn submitted(&self, selection: &CanopyStockCell) -> Option<u32> {
        selection.receipt.submitted_to(
            self.view.shadow.camera.into(),
            self.view.shadow.light.into(),
            self.view.clip,
        )
    }

    fn cohorts(
        &self,
        page: PlacementPageId,
    ) -> Option<(&[ForestCanopyBase], &RegionalCanopyReceipt)> {
        let selection = self.cells.get(&page.cell)?;
        let cell = &self.catalogue.products.regions()[selection.product].cells()[selection.cell];
        cell.pages
            .binary_search_by_key(&page, |entry| entry.id)
            .ok()?;
        self.submitted(selection)?;
        Some((&cell.bases, &selection.receipt))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CanopyStage {
    Reading,
    Prepared,
    Uploaded,
}

struct CanopyLead {
    started: Instant,
    advanced: Instant,
    stage: CanopyStage,
}

impl CanopyLead {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            advanced: now,
            stage: CanopyStage::Reading,
        }
    }

    fn current(&self, now: Instant) -> bool {
        now.duration_since(self.advanced) < CANOPY_PRODUCT_STALL
            && now.duration_since(self.started) < CANOPY_PRODUCT_LEAD
    }

    fn advance(&mut self, stage: CanopyStage, now: Instant) {
        if stage > self.stage && self.current(now) {
            self.advanced = now;
            self.stage = stage;
        }
    }
}

pub(crate) struct PlannedCanopyStock<'a> {
    owner: &'a RegionalCanopies,
    opening_catalogue: bool,
}

impl PlannedCanopyStock<'_> {
    pub(crate) fn reading_catalogue(&self) -> bool {
        self.opening_catalogue
    }

    /// A live catalogue reader permits a brief provisional lead for checked
    /// visual cohorts. It carries no canopy-only donor proof until it resolves.
    pub(crate) fn can_wait_for_bases<'a>(
        &self,
        page: PlacementPageId,
        bases: impl Iterator<Item = &'a str> + Clone,
    ) -> bool {
        self.opening_catalogue
            || self.cohorts(page).any(|(_, _, cell)| {
                bases.clone().all(|base| {
                    cell.bases
                        .binary_search_by(|cohort| cohort.id.as_str().cmp(base))
                        .is_ok()
                })
            })
    }

    pub(crate) fn donor_page(&self, page: PlacementPageId) -> Option<CanopyDonorPage> {
        let (product, cell, _) = self.cohorts(page).next()?;
        CanopyDonorPage::new(self.owner.catalogue.as_ref()?, product, cell, page)
    }

    fn cohorts(
        &self,
        page: PlacementPageId,
    ) -> impl Iterator<Item = (usize, usize, &ForestCanopyCell)> {
        self.owner.catalogue.iter().flat_map(move |catalogue| {
            self.owner
                .planned_products
                .iter()
                .filter_map(move |&product| {
                    let cells = catalogue.products.regions()[product].cells();
                    let cell = cells
                        .binary_search_by_key(&page.cell, |entry| entry.cell)
                        .ok()?;
                    let cohort = &cells[cell];
                    if cohort.bases.is_empty() {
                        return None;
                    }
                    cohort
                        .pages
                        .binary_search_by_key(&page, |entry| entry.id)
                        .ok()?;
                    Some((product, cell, cohort))
                })
        })
    }
}

struct Catalogue {
    source: Arc<PlacementPages>,
    editor_revision: Option<u64>,
    store: Arc<NodePacketReader>,
    products: Arc<ForestCanopyCatalogue>,
    index: CoverageIndex,
    _lease: Lease,
}

enum Body {
    Reading(Task<Result<Arc<RegionalCanopyMesh>, WorldError>>),
    Ready {
        mesh: Arc<RegionalCanopyMesh>,
        upload_reclaimed: bool,
    },
    Failed,
}

struct CanopyReadCandidate {
    product: usize,
    view_priority: Option<(u32, u32)>,
    order: usize,
}

struct Entry {
    body: Body,
    receipt: Arc<RegionalCanopyReceipt>,
    lead: CanopyLead,
    used: u64,
    stock: StockRoster,
}

#[derive(Default)]
struct StockRoster {
    revision: Option<u64>,
    pages: Vec<PageStock>,
    groups: Arc<[Entity]>,
}

#[derive(Default)]
struct PageStock {
    sections: [SectionStock; 2],
}

#[derive(Default)]
struct SectionStock {
    root: Option<Entity>,
    groups: Arc<[Entity]>,
}

impl StockRoster {
    fn update(&mut self, region: &ForestCanopyRegion, stock: &RegionalStock<'_>) {
        if self.revision == Some(stock.revision()) {
            return;
        }
        self.revision = Some(stock.revision());
        let covered = region
            .cells()
            .iter()
            .filter(|cell| !cell.bases.is_empty())
            .flat_map(|cell| cell.pages.iter().map(move |page| (cell, page.id)));
        let mut changed = false;
        for (index, (cell, id)) in covered.enumerate() {
            if index == self.pages.len() {
                self.pages.push(PageStock::default());
            }
            let page = &mut self.pages[index];
            for (section, root) in page.sections.iter_mut().zip(stock.roots(id)) {
                if section.root == root {
                    continue;
                }
                changed = true;
                section.root = root;
                let mut groups = Vec::new();
                if let Some(root) = root {
                    stock.collect(
                        id,
                        root,
                        |base| {
                            cell.bases
                                .binary_search_by(|candidate| candidate.id.as_str().cmp(base))
                                .is_ok()
                        },
                        &mut groups,
                    );
                    groups.sort_unstable();
                }
                section.groups = groups.into();
            }
        }
        if changed {
            self.groups = self
                .pages
                .iter()
                .flat_map(|page| &page.sections)
                .flat_map(|section| section.groups.iter().copied())
                .collect();
        }
    }
}

#[derive(SystemParam)]
struct Sources<'w> {
    owner: Option<Res<'w, ForestTierStartup>>,
    editor: Option<Res<'w, crate::editor::Editor>>,
    pilot: Res<'w, crate::Pilot>,
    stream: Res<'w, Stream>,
    index: Res<'w, SceneIndex>,
    geometry: Res<'w, MeshStream>,
    textures: Res<'w, TextureStream>,
    phase: Option<Res<'w, crate::frame_budget::StreamingPhase>>,
}

pub(crate) fn install(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let configured = app
        .world()
        .get_resource::<crate::config::ExteriorView>()
        .and_then(|view| view.shadows)
        .and_then(|shadows| shadows.forest_hlod)
        .is_some();
    if !configured {
        return Ok(());
    }
    editor_proof::install(app)?;
    let now = Instant::now();
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Shadow, BackingKind::Dedicated);
    app.insert_resource(RegionalCanopies::new(account.clone(), now));
    crate::geometry::install_authored_mesh_tracking(app);
    app.init_resource::<DirectionalRegionalCasters>();
    install_regional_canopy_handoff(app);
    app.add_systems(
        PostUpdate,
        select
            .in_set(PrepareShadowCasterCuts)
            .after(DispatchForestDiscovery)
            .after(bevy::light::update_directional_light_frusta)
            .after(crate::geometry::track_authored_mesh_changes)
            .after(crate::texture::track_authored_image_changes)
            .after(crate::stream::shadow_visibility::publish)
            .before(crate::stream::admit_packed_pages),
    );
    let render = app.sub_app_mut(RenderApp);
    if !render
        .world()
        .contains_resource::<bevy::pbr::ForestCanopyGeometry>()
    {
        render.insert_resource(bevy::pbr::ForestCanopyGeometry::new(
            crate::memory::dedicated_render_budget(account),
        ));
    }
    render
        .init_resource::<ForestDirectionalCuts>()
        .add_systems(ExtractSchedule, extract);
    Ok(())
}

use bevy::ecs::system::SystemParam;

fn extract(regions: Extract<Res<RegionalCanopies>>, mut cuts: ResMut<ForestDirectionalCuts>) {
    cuts.replace_regional(regions.offers.iter().cloned().collect());
}

impl RegionalCanopies {
    pub(crate) fn startup_ready(&self, room: Entity, camera: Entity) -> bool {
        !self.startup_required || self.startup_ready == Some((room, camera))
    }

    pub(crate) fn has_cut(&self, view: DirectionalForestPass) -> bool {
        self.applied_view == Some(view) && !self.applied.is_empty()
    }

    /// A recent regional draw makes overlapping legacy tier preparation redundant.
    /// If the next cut changes, unprepared legacy tiers still have normal stock coverage.
    pub(crate) fn covers(&self, view: DirectionalForestPass, node: HlodNode) -> bool {
        self.has_cut(view) && (self.applied.contains(&node) || has_ancestor(&self.applied, node))
    }

    pub(crate) fn overlaps(&self, view: DirectionalForestPass, node: HlodNode) -> bool {
        self.covers(view, node)
            || self
                .applied_nodes(view)
                .any(|regional| node.contains(regional))
    }

    pub(crate) fn applied_nodes(
        &self,
        view: DirectionalForestPass,
    ) -> impl Iterator<Item = HlodNode> + '_ {
        (self.applied_view == Some(view))
            .then_some(&self.applied)
            .into_iter()
            .flatten()
            .copied()
    }

    pub(crate) fn stock_coverage(
        &self,
        room: Entity,
        source: &Arc<PlacementPages>,
        eye: Entity,
        sun: Entity,
        pose: Pose,
        sun_revision: u64,
    ) -> Option<CanopyStockCoverage> {
        let catalogue = self.catalogue.as_ref()?;
        let view = self.stock_coverage.view?;
        (view.room == room
            && view.pose == pose
            && view.sun_revision == sun_revision
            && view.shadow
                == (DirectionalShadowView {
                    camera: eye,
                    light: sun,
                })
            && Arc::ptr_eq(source, &catalogue.source)
            && !self.stock_coverage.cells.is_empty())
        .then_some(CanopyStockCoverage {
            catalogue: catalogue.clone(),
            cells: self.stock_coverage.cells.clone(),
            revision: self.stock_coverage.revision,
            view,
        })
    }

    pub(crate) fn planned_stock(
        &self,
        room: Entity,
        source: &Arc<PlacementPages>,
        pose: Pose,
        sun_revision: u64,
        now: Instant,
    ) -> Option<PlannedCanopyStock<'_>> {
        let view = self.planned_view?;
        if view.room != room || view.pose != pose || view.sun_revision != sun_revision {
            return None;
        }
        if self
            .catalogue
            .as_ref()
            .is_some_and(|catalogue| Arc::ptr_eq(&catalogue.source, source))
        {
            return (!self.planned_products.is_empty()).then_some(PlannedCanopyStock {
                owner: self,
                opening_catalogue: false,
            });
        }
        (self.catalogue_task.is_some()
            && self
                .requested_source
                .as_ref()
                .is_some_and(|requested| Arc::ptr_eq(requested, source))
            && self
                .catalogue_started
                .is_some_and(|started| now.duration_since(started) < CANOPY_CATALOGUE_LEAD))
        .then_some(PlannedCanopyStock {
            owner: self,
            opening_catalogue: true,
        })
    }

    fn update_taints(&mut self, sources: &Sources) {
        let revision = (
            sources.geometry.authored_stock_revision(),
            sources.textures.authored_shadow_revision(),
        );
        if self.source_revision == Some(revision) {
            return;
        }
        self.source_revision = Some(revision);
        self.tainted.clear();
        for base in &sources.index.0.base_objects {
            let BaseGeometry::Mesh { mesh } = &base.geometry else {
                continue;
            };
            let mesh_tainted = sources
                .index
                .2
                .meshes
                .get(mesh)
                .is_some_and(|&slot| sources.geometry.shadow_mesh_bytes_tainted(slot));
            let mask_tainted = std::iter::once(0)
                .chain(base.lod_materials.keys().copied())
                .map(|level| base.material_at(level))
                .filter(|material| matches!(material.alpha, BaseAlpha::Mask { .. }))
                .filter_map(|material| material.base_color_texture)
                .filter_map(|texture| sources.index.2.textures.get(texture))
                .any(|&slot| sources.textures.shadow_tail_bytes_tainted(slot));
            if mesh_tainted || mask_tainted {
                self.tainted.insert(base.id.clone());
            }
        }
    }
}

#[derive(Default)]
struct DemandStats {
    visited: usize,
    outside_projection: usize,
    incompatible_quality: usize,
    invalid_source: usize,
    unsuitable_coverage: usize,
    qualified_checks: usize,
    pending: usize,
    denied_host: usize,
    read_failed: usize,
    rows: u64,
    groups: usize,
    body_bytes: u64,
    ready: usize,
    drawn: usize,
}

fn select(
    mut state: ResMut<RegionalCanopies>,
    sources: Sources,
    views: Option<Res<DirectionalForestViews>>,
    cameras: Cameras,
    recv: Option<Res<EarlyC3>>,
    transforms: Query<&GlobalTransform>,
    cascades: Query<&Cascades>,
    atlas: Res<DirectionalLightShadowMap>,
    mut early_casters: ResMut<DirectionalRegionalCasters>,
    mut handoff: ResMut<RegionalCanopyHandoff>,
) {
    #[cfg(feature = "tracy")]
    let _span = bevy::log::info_span!("regional_canopy.select").entered();
    let state = &mut *state;
    state.offers.clear();
    state.applied_view = None;
    state.applied.clear();
    state.stock_coverage.view = None;
    state.stock_coverage.next.clear();
    state.planned_view = None;
    state.planned_products.clear();
    handoff.replace(std::iter::empty());
    let now = Instant::now();
    let startup = sources
        .phase
        .as_deref()
        .is_some_and(|phase| phase.is_initial_loading());
    if !startup {
        state.startup_stock.clear();
    }
    state.startup_ready = None;
    let game = sources
        .owner
        .as_ref()
        .filter(|owner| owner.owns_space(&sources.pilot.space) && owner.prepared().has_canopy());
    state.startup_required = startup && game.is_some();
    let game = game.and_then(|owner| {
        owner
            .request_scope(&sources.stream)
            .map(|scope| (owner, scope))
    });
    if startup && let Some((_, scope)) = &game {
        state.startup_required = cameras.has_main_c3(scope.room);
    }
    let selection = game
        .as_ref()
        .and_then(|(owner, scope)| {
            let stock = sources.stream.regional_stock(scope.room, &scope.source)?;
            let view = views
                .as_ref()?
                .current(scope)
                .find(|view| view.pass.is_main() && view.pass.cascade == 3)?;
            Some((
                scope.room,
                stock,
                view,
                CatalogueInput::Game(owner, &scope.source),
            ))
        })
        .or_else(|| {
            let editor = sources.editor.as_ref()?.current_canopy()?;
            let space = &editor.pages.space().id;
            if space != &sources.pilot.space {
                return None;
            }
            let (room, stock) = sources.stream.regional_editor_stock(space)?;
            let view = cameras.editor_c3(room)?;
            Some((room, stock, view, CatalogueInput::Editor(editor)))
        });
    let Some((room, stock, view, input)) = selection else {
        state.room = None;
        state.reclaim_idle_bodies(now);
        return;
    };
    let Ok(room_pose) = transforms.get(room) else {
        state.reclaim_idle_bodies(now);
        return;
    };
    if room_pose.affine() != bevy::math::Affine3A::IDENTITY {
        state.startup_ready = Some((room, view.pass.eye));
        state.reclaim_idle_bodies(now);
        return;
    }
    let Ok(fits) = cascades.get(view.pass.sun) else {
        state.reclaim_idle_bodies(now);
        return;
    };
    if fits.is_shared(view.pass.eye, 3)
        || fits.cascades.values().any(|maps| {
            maps.get(3)
                .is_some_and(|map| map.shared_with == Some(view.pass.eye))
        })
    {
        state.startup_ready = Some((room, view.pass.eye));
        state.reclaim_idle_bodies(now);
        return;
    }
    let Ok(sun) = transforms.get(view.pass.sun) else {
        state.reclaim_idle_bodies(now);
        return;
    };
    let elevation = f64::from(sun.back().dot(Vec3::Y).clamp(-1., 1.))
        .asin()
        .to_degrees();
    let projection = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits)).transpose();
    let texel = [projection.x_axis, projection.y_axis]
        .map(|axis| 2. / (axis.truncate().length() * atlas.size as f32));
    let texel = f64::from(texel[0].min(texel[1]));
    if !texel.is_finite() || !elevation.is_finite() {
        state.reclaim_idle_bodies(now);
        return;
    }
    let region = recv
        .as_ref()
        .filter(|recv| recv.applied)
        .and_then(|recv| recv.region.as_ref())
        .filter(|(key, _)| key.camera == view.pass.eye && key.light == view.pass.sun)
        .map(|(_, region)| region.as_ref());
    let intersects = |bounds| view.intersects(bounds) && reaches_receiver(bounds, region);
    state.applied_view = Some(view.pass);
    let stock_view = matches!(input, CatalogueInput::Game(..))
        .then(|| sources.stream.resident_sun(&sources.pilot.space))
        .flatten()
        .filter(|sun| sun.root == room && sun.light == view.pass.sun)
        .map(|sun| CanopyStockView {
            room,
            pose: sources.pilot.pose,
            shadow: DirectionalShadowView {
                camera: view.pass.eye,
                light: view.pass.sun,
            },
            sun_revision: sun.sun_revision,
            clip: view.clip_from_world,
        });

    state.planned_view = stock_view;
    if !state.poll_catalogue(&input, now) {
        if startup
            && state.catalogue_task.is_none()
            && (now < state.catalogue_after || !state.account.allows_growth())
        {
            // No new regional coverage was acquired. The placement stream
            // still requires its current stock caster pages before presentation.
            state.startup_ready = Some((room, view.pass.eye));
        }
        state.reclaim_idle_bodies(now);
        return;
    }
    state.update_taints(&sources);
    let Some(catalogue) = &state.catalogue else {
        state.reclaim_idle_bodies(now);
        return;
    };
    if state.room != Some(room) {
        state.room = Some(room);
        state.startup_stock.clear();
        for entry in state.entries.values_mut() {
            entry.stock = StockRoster::default();
        }
    }

    state.clock = state.clock.wrapping_add(1);
    let clock = state.clock;
    let trace = now.duration_since(state.last_trace) >= Duration::from_secs(1);
    let mut stats = DemandStats::default();
    let products = catalogue.products.regions();
    state.candidates.begin();
    catalogue.index.visit_matching(
        intersects,
        |i| products[i].source_bounds(),
        |index| {
            stats.visited += 1;
            state.candidates.push(index, products[index].node().level());
            true
        },
    );

    poll_body_reads(&mut state.reads, &mut state.entries, now);

    let mut readers = state.reads.len();
    let workers = IoTaskPool::get().thread_num();
    let worker_count = if startup {
        workers
    } else {
        workers.div_ceil(2)
    }
    .max(1);
    state.read_candidates.clear();
    let eye = stock_view.and_then(|view| transforms.get(view.shadow.camera).ok());
    let mut requested = BTreeSet::new();
    let mut covered = BTreeSet::new();
    let mut startup_coverage = StartupCanopyCoverage::default();
    let mut early_pages = Vec::new();
    let node_at = |index: usize| products[index].node();
    while let Some((index, rows)) = state.candidates.next(node_at, &covered, |index| {
        qualify(
            &products[index],
            texel,
            elevation,
            &intersects,
            &state.tainted,
            &mut stats,
        )
    }) {
        let product = &products[index];
        let node = product.node();
        let entry = state.entries.get(&index);
        let submitted_to_view = |entry: &Entry| {
            entry.receipt.submitted_to(
                view.pass.eye.into(),
                view.pass.sun.into(),
                view.clip_from_world,
            )
        };
        if startup {
            let rejected = state.startup_stock.contains(&node)
                || entry.is_some_and(|entry| {
                    matches!(entry.body, Body::Failed)
                        || entry.receipt.rejected_for(
                            view.pass.eye.into(),
                            view.pass.sun.into(),
                            view.clip_from_world,
                        )
                });
            let target = if rejected {
                StartupCanopy::Stock
            } else if entry.and_then(submitted_to_view).is_some() {
                StartupCanopy::Submitted
            } else {
                StartupCanopy::Pending
            };
            startup_coverage.record(node, target);
            if rejected {
                stats.read_failed +=
                    usize::from(entry.is_some_and(|entry| matches!(entry.body, Body::Failed)));
                continue;
            }
        }

        let needs_upload = state.entries.get(&index).is_none_or(|entry| {
            matches!(
                entry.body,
                Body::Ready {
                    upload_reclaimed: true,
                    ..
                }
            ) && !entry.receipt.ready()
        });
        if needs_upload && !has_ancestor(&requested, node) {
            if readers < worker_count {
                state.read_candidates.push(CanopyReadCandidate {
                    product: index,
                    view_priority: eye.and_then(|eye| {
                        canopy_read_priority(
                            product,
                            eye,
                            &sources.stream,
                            &sources.pilot.space,
                            room,
                        )
                    }),
                    order: state.read_candidates.len(),
                });
            } else {
                stats.denied_host += 1;
            }
            requested.insert(node);
        }
        let Some(entry) = state.entries.get_mut(&index) else {
            stats.pending += 1;
            continue;
        };
        entry.used = clock;
        let ready = entry.receipt.ready();
        if ready {
            entry.lead.advance(CanopyStage::Uploaded, now);
        }
        if stock_view.is_some()
            && entry.lead.current(now)
            && (matches!(entry.body, Body::Reading(_))
                || matches!(entry.body, Body::Ready { .. }) && !needs_upload)
        {
            state.planned_products.push(index);
        }
        let mesh = match &entry.body {
            Body::Ready { mesh, .. } if !needs_upload => mesh.clone(),
            Body::Ready { .. } => {
                stats.pending += 1;
                continue;
            }
            Body::Reading(_) => {
                stats.pending += 1;
                continue;
            }
            Body::Failed => {
                stats.read_failed += 1;
                continue;
            }
        };
        let Some(cell) = footprint(node) else {
            continue;
        };
        stats.body_bytes += product.mesh.body.len;
        // The render world may admit this body this frame. Keep ready descendants
        // as fallback until the regional GPU backing is actually prepared.
        entry.stock.update(product, &stock);
        let excluded = entry.stock.groups.clone();
        if ready {
            covered.insert(node);
            if entry.receipt.frame().is_some() {
                state.applied.insert(node);
            }
            if stock_view.is_some() && submitted_to_view(entry).is_some() {
                state.stock_coverage.next.push(index);
            }
            stats.ready += 1;
            stats.rows += rows;
            stats.groups += excluded.len();
            if trace {
                debug!(
                    ?node,
                    reachable_rows = rows,
                    live_groups = excluded.len(),
                    proxy_indices = product.mesh.indices,
                    mesh_bytes = product.mesh.body.len,
                    "independent forest canopy region support"
                );
            }
            let fingerprint = product.fingerprint().digest;
            early_pages.extend(
                entry
                    .stock
                    .pages
                    .iter()
                    .flat_map(|page| &page.sections)
                    .filter_map(|section| {
                        Some(RegionalShadowPage {
                            page: section.root?,
                            region: fingerprint,
                            members: section.groups.clone(),
                        })
                    }),
            );
        }
        stats.drawn += usize::from(entry.receipt.frame().is_some());
        state.offers.push(RegionalCanopyOffer {
            eye: view.pass.eye.into(),
            sun: view.pass.sun.into(),
            clip_from_world: view.clip_from_world,
            cell,
            mesh,
            excluded,
            receipt: entry.receipt.clone(),
            startup,
        });
    }

    if startup {
        let (expected, submitted) = startup_coverage.counts();
        let progress = (room, view.pass.eye, expected, submitted);
        if state.startup_progress.replace(progress) != Some(progress) {
            debug!(?room, camera = ?view.pass.eye, expected, submitted,
                "initial C3 forest regional coverage");
        }
        if expected == submitted {
            state.startup_ready = Some((room, view.pass.eye));
        }
    }

    state.read_candidates.sort_unstable_by_key(|candidate| {
        (
            candidate.view_priority.is_none(),
            candidate.view_priority,
            candidate.order,
        )
    });
    for candidate in state.read_candidates.drain(..) {
        if readers == worker_count {
            break;
        }
        let index = candidate.product;
        let product = &products[index];
        if let Some(task) = prepare(&catalogue.store, product, &state.account) {
            readers += 1;
            state.reads.push(index);
            match state.entries.entry(index) {
                std::collections::hash_map::Entry::Occupied(mut existing) => {
                    let entry = existing.get_mut();
                    entry.body = Body::Reading(task);
                    entry.lead = CanopyLead::new(now);
                }
                std::collections::hash_map::Entry::Vacant(new) => {
                    new.insert(Entry {
                        body: Body::Reading(task),
                        used: clock,
                        receipt: Arc::default(),
                        lead: CanopyLead::new(now),
                        stock: StockRoster::default(),
                    });
                }
            }
            if stock_view.is_some() {
                state.planned_products.push(index);
            }
            if trace && candidate.view_priority.is_some() {
                debug!(node = ?product.node(), priority = ?candidate.view_priority,
                    "canopy read prioritized for avoidable main-eye stock");
            }
        } else {
            stats.denied_host += 1;
            if startup {
                // Leave this branch to stock or a descendant for the held eye.
                // Gameplay admission can retry it after the first present.
                state.startup_stock.insert(product.node());
            }
        }
    }

    early_casters.replace(
        DirectionalShadowView {
            camera: view.pass.eye,
            light: view.pass.sun,
        },
        early_pages,
    );
    handoff.replace(state.offers.iter().cloned());
    if let Some(stock_view) = stock_view {
        state
            .stock_coverage
            .publish(products, &state.entries, stock_view);
    }
    reclaim_upload_bodies(&state.account, &mut state.entries, clock);
    if trace {
        state.last_trace = now;
        debug!(
            regions = products.len(),
            offers = state.offers.len(),
            readers,
            visited = stats.visited,
            projection = stats.outside_projection,
            quality = stats.incompatible_quality,
            source = stats.invalid_source,
            support = stats.unsuitable_coverage,
            qualified_checks = stats.qualified_checks,
            ancestor = state.candidates.skipped,
            pending = stats.pending,
            denied_host = stats.denied_host,
            read_failed = stats.read_failed,
            ready = stats.ready,
            previously_drawn = stats.drawn,
            reachable_rows = stats.rows,
            covered_live_groups = stats.groups,
            offered_bytes = stats.body_bytes,
            "independent forest canopy demand"
        );
    }
}

fn canopy_read_priority(
    product: &ForestCanopyRegion,
    eye: &GlobalTransform,
    stream: &Stream,
    space: &str,
    room: Entity,
) -> Option<(u32, u32)> {
    let direction = *eye.forward();
    product
        .cells()
        .iter()
        .filter_map(|cell| {
            if cell.bases.is_empty() || !stream.can_avoid_forest_stock(space, room, cell.cell) {
                return None;
            }
            let center =
                Vec3::from_array(cell.bounds.min).midpoint(Vec3::from_array(cell.bounds.max));
            let offset = center - eye.translation();
            let depth = offset.dot(direction);
            if !depth.is_finite() || depth <= 0. {
                return None;
            }
            let lateral = (offset - depth * direction).length_squared() / (depth * depth);
            let distance = offset.length_squared();
            (lateral.is_finite() && distance.is_finite())
                .then_some((lateral.to_bits(), distance.to_bits()))
        })
        .min()
}

fn poll_body_reads(reads: &mut Vec<usize>, entries: &mut HashMap<usize, Entry>, now: Instant) {
    reads.retain(|index| {
        let Some(entry) = entries.get_mut(index) else {
            return false;
        };
        let Body::Reading(task) = &mut entry.body else {
            return false;
        };
        let Some(result) = block_on(poll_once(task)) else {
            return true;
        };
        entry.body = match result {
            Ok(mesh) => {
                entry.lead.advance(CanopyStage::Prepared, now);
                Body::Ready {
                    mesh,
                    upload_reclaimed: false,
                }
            }
            Err(error) => {
                warn!(%error, "independent forest canopy mesh rejected");
                Body::Failed
            }
        };
        false
    });
}

fn reclaim_upload_bodies(account: &Account, entries: &mut HashMap<usize, Entry>, clock: u64) {
    let mut shortage = account.host_reclaim_pressure();
    if shortage == 0 {
        return;
    }

    // Keep preparation for current pending uploads if older upload bodies
    // suffice. Resident draws and their stock roster survive host reclamation.
    let mut reclaimed = 0;
    for current in [false, true] {
        for entry in entries
            .values_mut()
            .filter(|entry| (entry.used == clock) == current)
        {
            let Body::Ready {
                mesh,
                upload_reclaimed,
            } = &mut entry.body
            else {
                continue;
            };
            if *upload_reclaimed {
                continue;
            }
            let released = mesh.reclaim_upload();
            *upload_reclaimed = true;
            shortage = shortage.saturating_sub(released);
            reclaimed += released;
            if shortage == 0 {
                break;
            }
        }
        if shortage == 0 {
            break;
        }
    }
    if reclaimed != 0 {
        debug!(
            bytes = reclaimed,
            remaining_shortage = shortage,
            "independent forest canopy host reclaimed"
        );
    }
}

fn prepare(
    store: &Arc<NodePacketReader>,
    product: &ForestCanopyRegion,
    account: &Account,
) -> Option<Task<Result<Arc<RegionalCanopyMesh>, WorldError>>> {
    let bytes = product.mesh.body.len;
    let mut lease = account.reserve_staged(0, bytes.checked_mul(3)?, 0)?;
    let store = store.clone();
    let product = product.clone();
    Some(IoTaskPool::get().spawn(async move {
        let data = store.read_canopy_region_mesh(&product, bytes)?;
        let bytes = super::super::forest_view::canopy_world_bytes(data, &product.mesh)?;
        let body_bytes = bytes.len() as u64;
        let (_, owner) = lease.confirm_upload_with_optional_host(body_bytes, 0, body_bytes);
        let owner = owner.ok_or_else(|| {
            WorldError::Invalid(
                "independent forest canopy mesh is missing its upload reservation".into(),
            )
        })?;
        RegionalCanopyMesh::new(
            product.fingerprint().digest,
            bytes,
            product.mesh.vertices,
            product.mesh.indices,
            product.quality.min_world_units_per_texel,
            product.quality.light_elevation_degrees,
            Arc::new(owner),
        )
        .map(Arc::new)
        .ok_or_else(|| WorldError::Invalid("invalid independent forest canopy mesh".into()))
    }))
}

fn qualify(
    product: &ForestCanopyRegion,
    texel: f64,
    elevation: f64,
    intersects: &impl Fn(Bounds) -> bool,
    tainted: &BTreeSet<String>,
    stats: &mut DemandStats,
) -> Option<u64> {
    stats.qualified_checks += 1;
    // This cascade's receiver footprint controls the approximation, even
    // when a grazing ray reaches a caster close to the eye.
    if texel < product.quality.min_world_units_per_texel
        || !(product.quality.light_elevation_degrees[0]
            ..=product.quality.light_elevation_degrees[1])
            .contains(&elevation)
    {
        stats.incompatible_quality += 1;
        return None;
    }
    if !intersects(world_bounds(product)) {
        stats.outside_projection += 1;
        return None;
    }
    if !tainted.is_empty()
        && product
            .cells()
            .iter()
            .flat_map(|cell| &cell.bases)
            .any(|base| tainted.contains(&base.id))
    {
        stats.invalid_source += 1;
        return None;
    }
    let (near_rows, rows) = product
        .cells()
        .iter()
        .filter(|cell| !cell.bases.is_empty())
        .fold((0, 0), |(near, all), cell| {
            let count = cell
                .bases
                .iter()
                .map(|base| u64::from(base.rows))
                .sum::<u64>();
            (
                near + if intersects(cell.bounds) { count } else { 0 },
                all + count,
            )
        });
    if near_rows == 0 || near_rows.saturating_mul(4) < rows {
        stats.unsuitable_coverage += 1;
        return None;
    }
    Some(near_rows)
}

fn world_bounds(region: &ForestCanopyRegion) -> Bounds {
    let mesh = &region.mesh;
    Bounds {
        min: std::array::from_fn(|i| mesh.origin[i] + mesh.bounds.min[i]),
        max: std::array::from_fn(|i| mesh.origin[i] + mesh.bounds.max[i]),
    }
}

fn reaches_receiver(bounds: Bounds, region: Option<&dyn ShadowReceiverRegion>) -> bool {
    region.is_none_or(|region| {
        !region.outside(&Aabb::from_min_max(bounds.min.into(), bounds.max.into()))
    })
}

fn has_ancestor(nodes: &BTreeSet<HlodNode>, node: HlodNode) -> bool {
    std::iter::successors(node.parent(), |node| node.parent())
        .any(|ancestor| nodes.contains(&ancestor))
}

fn footprint(node: HlodNode) -> Option<[[i128; 2]; 2]> {
    let width = i128::from(node.level().width_meters());
    let [x, z] = node.xz();
    let min = [x.checked_mul(width)?, z.checked_mul(width)?];
    Some([
        min,
        [min[0].checked_add(width)?, min[1].checked_add(width)?],
    ])
}
