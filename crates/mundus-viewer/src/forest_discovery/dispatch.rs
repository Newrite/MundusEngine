//! Color eyes and their directional cascades share one forest preparation window.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use bevy::{
    camera::{
        CameraProjection, CameraUpdateSystems, NormalizedRenderTarget, RenderTarget,
        primitives::{Aabb, CascadesFrusta, Frustum},
        visibility::{ViewVisibility, VisibilitySystems},
    },
    diagnostic::FrameCount,
    ecs::system::SystemParam,
    light::{Cascades, update_directional_light_frusta},
    math::Affine3A,
    pbr::{PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver, WaterEyeTarget},
    prelude::*,
    tasks::{AsyncComputeTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_world::{
    Bounds, PlacementPageId, WorldError,
    hlod::{
        HlodLevel, HlodNode,
        selection::{HlodCoverage, HlodDistance, HlodDistanceBand},
    },
};

use super::{ForestDiscovery, ForestDiscoveryBudget, ForestDiscoveryCursor, ForestDiscoveryIntent};
use crate::{
    Pilot,
    config::ExteriorView,
    environment::AuthoredShadows,
    frame_budget::StreamingPhase,
    forest_tier_startup::{
        ForestTierIntent, ForestTierPublication, ForestTierRequest, ForestTierRequestScope,
        ForestTierStartup,
        visual::{DiscoveryProduct, VisualForestProducts},
    },
    forest_view::runtime::ForestRuntime,
    render::{MainEye, water::Mirror},
    stream::{CookedShadowPages, Stream},
};

// A sweep freezes the view for a short series of bounded cursor advances. A
// moving view gets a fresh snapshot after this sweep completes or reaches its cap.
const UPDATES_PER_SWEEP: usize = 4;
const VISITS_PER_NODE_PER_UPDATE: usize = 4;
// A short translation may reuse only the advisory acquisition frontier. Keep
// the envelope small compared with even the finest represented forest cell.
const MAIN_DISCOVERY_TRAVEL: f64 = HlodLevel::Cell128.width_meters() as f64 / 16.0;
const FAR_CASCADES: [usize; 2] = [2, 3];
const COLOR_VIEWS: usize = 2;
const VIEW_COUNT: usize = COLOR_VIEWS + COLOR_VIEWS * FAR_CASCADES.len();

#[derive(Clone, Debug, Eq, Hash, PartialEq, SystemSet)]
pub(crate) struct DispatchForestDiscovery;

pub(crate) fn install(app: &mut App) {
    app.init_resource::<DirectionalForestViews>().add_systems(
        PostUpdate,
        dispatch
            .after(CameraUpdateSystems)
            .after(VisibilitySystems::UpdateFrusta)
            .after(update_directional_light_frusta)
            .in_set(DispatchForestDiscovery),
    );
    app.init_resource::<DirectionalForestProgress>();
}

#[derive(Default)]
struct Dispatch {
    scope: Option<ForestTierRequestScope>,
    index: Index,
    main_anchor: Option<MainDiscoveryAnchor>,
    sampled: Option<Views>,
    sweep: Option<Sweep>,
    previous: [BTreeSet<HlodNode>; VIEW_COUNT],
    staged: Option<Sweep>,
    submitted: Vec<ForestTierRequest>,
    room_ready: bool,
    shadow_view_turn: usize,
    tried_shadow_tiers: BTreeMap<HlodNode, Bounds>,
    deferred_shadow_tiers: BTreeMap<HlodNode, ShadowRetry>,
    shadow_waiting: bool,
    shadow_page_revision: Option<u64>,
    shadow_wave: Option<ShadowWave>,
    main_wave: Option<MainWave>,
    deferred_main: BTreeMap<HlodNode, DeferredMain>,
    next_main_probe: Option<Instant>,
    main_product_revision: u64,
    main_covered: BTreeSet<HlodNode>,
    declined_tiers: BTreeSet<HlodNode>,
    traced_publication: Option<ForestTierPublication>,
}

const LIFECYCLE: &str = "mundus_forest_discovery_lifecycle";

struct DiscoveryTrace<'a> {
    frame: u32,
    scope: &'a ForestTierRequestScope,
}

impl DiscoveryTrace<'_> {
    fn enabled(&self) -> bool {
        bevy::log::tracing::enabled!(target: LIFECYCLE, bevy::log::Level::DEBUG)
    }

    fn requested(
        &self,
        reason: &'static str,
        previous: &[ForestTierRequest],
        requests: &[ForestTierRequest],
        main: &[ForestTierRequest],
        directional: &[Candidate],
        admitted: usize,
    ) {
        if !self.enabled() {
            return;
        }
        let offered = |node| requests.iter().any(|request| request.node == node);
        let offered_nodes: Vec<_> = requests
            .iter()
            .map(|request| (request.node, request.intent))
            .collect();
        let removed: Vec<_> = previous
            .iter()
            .map(|request| request.node)
            .filter(|&node| !offered(node))
            .collect();
        let main: Vec<_> = main
            .iter()
            .map(|request| request.node)
            .filter(|&node| offered(node))
            .collect();
        let directional: Vec<_> = directional
            .iter()
            .map(|candidate| (candidate.request.node, candidate.directional_rows))
            .filter(|&(node, _)| offered(node))
            .collect();
        debug!(target: LIFECYCLE, event = "window_requested",
            frame = self.frame, room = ?self.scope.room, request = ?self.scope.request,
            reason, ?offered_nodes, ?removed, ?main, ?directional, admitted,
            "forest discovery lifecycle");
    }
}

// A refused or cold optional wave must leave room for another visible root.
// Current proof and model progress extends its time to finish within the wave.
const SHADOW_WAVE_STALL: Duration = Duration::from_secs(1);

struct ShadowWave {
    candidates: Vec<Candidate>,
    since: Instant,
    published: bool,
    progress: u64,
}

const MAIN_WAVE_STALL: Duration = Duration::from_secs(1);
const MAIN_PROBE_INTERVAL: Duration = Duration::from_millis(50);
const MAIN_RETRY_TURN_CHORD: f32 = 0.01;

struct MainWave {
    candidates: Vec<ForestTierRequest>,
    since: Instant,
    prepared: usize,
    ready: usize,
}

struct DeferredMain {
    bounds: Bounds,
    view: View,
    product: DiscoveryProduct,
    source_revision: Option<u64>,
    ready_pages: BTreeMap<PlacementPageId, Entity>,
    blocked_charge: Option<(u64, u64)>,
    displaced: bool,
}

struct MainRetryInputs<'a, 'room> {
    now: Instant,
    view: View,
    index: &'a ForestDiscovery,
    products: Option<&'a VisualForestProducts>,
    runtime: Option<&'a ForestRuntime>,
    stream: &'a Stream,
    pages: Option<&'a CookedShadowPages<'room>>,
    revision: Option<u64>,
    directional_lane_free: bool,
}

impl MainRetryInputs<'_, '_> {
    fn product(&self, node: HlodNode) -> DiscoveryProduct {
        self.products
            .map_or(DiscoveryProduct::Unavailable, |products| {
                products.discovery_product(node, self.now)
            })
    }

    fn ready_pages(&self, node: HlodNode) -> BTreeMap<PlacementPageId, Entity> {
        let Some(pages) = self.pages else {
            return BTreeMap::new();
        };
        let node = if node.level() == HlodLevel::Cell128 {
            node.parent().expect("forest leaf has a canonical slab")
        } else {
            node
        };
        super::slab_nodes(node)
            .filter_map(|slab| self.index.nodes.get(&slab))
            .flat_map(|source| &self.index.shards[source.shards.clone()])
            .filter_map(|&id| Some((id, pages.ready_page(id)?.root())))
            .collect()
    }

    fn suspend(&self, candidate: ForestTierRequest, displaced: bool) -> DeferredMain {
        DeferredMain {
            bounds: candidate.bounds,
            view: self.view,
            product: self.product(candidate.node),
            source_revision: self.revision,
            ready_pages: self.ready_pages(candidate.node),
            blocked_charge: self
                .runtime
                .and_then(|runtime| runtime.forest_preparation_need(candidate.node))
                .filter(|&charge| charge != (0, 0)),
            displaced,
        }
    }

    fn defer(
        &self,
        deferred: &mut BTreeMap<HlodNode, DeferredMain>,
        candidate: ForestTierRequest,
        reason: &'static str,
        displaced: bool,
        trace: &DiscoveryTrace<'_>,
    ) {
        let pending = self.suspend(candidate, displaced);
        debug!(target: LIFECYCLE, event = "main_retry_deferred", frame = trace.frame,
            room = ?trace.scope.room, node = ?candidate.node, product = ?pending.product, reason,
            blocked_charge = ?pending.blocked_charge,
            "forest discovery lifecycle");
        deferred.insert(candidate.node, pending);
    }
}

impl DeferredMain {
    fn wake(&mut self, node: HlodNode, live: &MainRetryInputs<'_, '_>) -> Option<&'static str> {
        if !live.view.in_reach(self.bounds) {
            return Some("outside_reach");
        }
        if retry_view_changed(
            self.view,
            live.view,
            self.bounds,
            live.index.bands.band(node.level()),
        ) {
            return Some("view_changed");
        }
        let product = live.product(node);
        if product_progressed(self.product, product)
            && (self.blocked_charge.is_none() || matches!(product, DiscoveryProduct::Ready(..)))
        {
            return Some("product_progress_or_admission");
        }
        self.product = product;
        if let Some(reason) = self.admission_wake(live.directional_lane_free, |gpu, host| {
            live.stream.forest_model_fits(gpu, host)
        }) {
            return Some(reason);
        }
        if self.source_revision != live.revision {
            self.source_revision = live.revision;
            let ready = live.ready_pages(node);
            let progressed = gained_ready_pages(&self.ready_pages, &ready);
            self.ready_pages = ready;
            if progressed {
                return Some("source_pages_ready");
            }
        }
        None
    }

    fn admission_wake(
        &self,
        directional_lane_free: bool,
        fits: impl FnOnce(u64, u64) -> bool,
    ) -> Option<&'static str> {
        if let Some((gpu, host)) = self.blocked_charge {
            fits(gpu, host).then_some("preparation_capacity_recovered")
        } else {
            (self.displaced && directional_lane_free).then_some("directional_lane_freed")
        }
    }
}

fn gained_ready_pages(
    before: &BTreeMap<PlacementPageId, Entity>,
    after: &BTreeMap<PlacementPageId, Entity>,
) -> bool {
    after.iter().any(|(id, root)| before.get(id) != Some(root))
}

fn product_progressed(previous: DiscoveryProduct, current: DiscoveryProduct) -> bool {
    current != previous
        && matches!(
            current,
            DiscoveryProduct::Ready(..) | DiscoveryProduct::Retryable
        )
}

fn retry_view_changed(anchor: View, live: View, bounds: Bounds, band: HlodDistanceBand) -> bool {
    // The anchor remains the view that stalled. Small motion accumulates
    // across frames and a frustum admission change wakes immediately.
    if anchor == live {
        return false;
    }
    let band_state = |view: View| {
        HlodDistance::to_bounds(view.position, bounds)
            .ok()
            .map(|distance| {
                (
                    band.wants_proxy(distance, false),
                    band.wants_proxy(distance, true),
                )
            })
    };
    anchor.eye != live.eye
        || anchor.reach != live.reach
        || anchor.visible(bounds) != live.visible(bounds)
        || band_state(anchor) != band_state(live)
        || anchor
            .position
            .into_iter()
            .zip(live.position)
            .map(|(a, b)| (f64::from(a) - f64::from(b)).powi(2))
            .sum::<f64>()
            >= MAIN_DISCOVERY_TRAVEL.powi(2)
        || anchor.frustum.half_spaces[..4]
            .iter()
            .zip(&live.frustum.half_spaces[..4])
            .any(|(a, b)| {
                (a.normal_d().truncate() - b.normal_d().truncate()).length_squared()
                    >= MAIN_RETRY_TURN_CHORD.powi(2)
            })
}

impl MainWave {
    fn retain_supplied(
        &mut self,
        requests: &[ForestTierRequest],
        mut displaced: impl FnMut(ForestTierRequest),
    ) {
        self.candidates.retain(|candidate| {
            let supplied = requests
                .iter()
                .any(|request| is_in_tier(candidate.node, request.node));
            if !supplied {
                displaced(*candidate);
            }
            supplied
        });
    }

    fn from_requests(
        main: &Scan,
        requests: &[ForestTierRequest],
        eligible: &impl Fn(&Candidate) -> bool,
        now: Instant,
    ) -> Option<Self> {
        let mut candidates: Vec<_> = main
            .candidates
            .iter()
            .filter(|candidate| {
                candidate.intent == ForestDiscoveryIntent::Current
                    && eligible(candidate)
                    && requests
                        .iter()
                        .any(|request| request.node == candidate.request.node)
            })
            .map(|candidate| candidate.request)
            .collect();
        candidates.sort_unstable_by_key(|candidate| candidate.node);
        candidates.dedup_by_key(|candidate| candidate.node);
        (!candidates.is_empty()).then_some(Self {
            candidates,
            since: now,
            prepared: 0,
            ready: 0,
        })
    }

    fn retain_pending(
        &mut self,
        covered: &BTreeSet<HlodNode>,
        declined: &BTreeSet<HlodNode>,
        published: &[HlodNode],
        live: &MainRetryInputs<'_, '_>,
    ) -> bool {
        let old_len = self.candidates.len();
        self.candidates.retain(|candidate| {
            !covered.contains(&candidate.node)
                && !declined.contains(&candidate.node)
                && live.view.in_reach(candidate.bounds)
                && (live.view.visible(candidate.bounds)
                    || !product_ready(live.products, candidate.node))
        });
        let prepared = self
            .candidates
            .iter()
            .filter(|candidate| published.binary_search(&candidate.node).is_ok())
            .count();
        let ready = self
            .candidates
            .iter()
            .filter(|candidate| product_ready(live.products, candidate.node))
            .count();
        let branch_progress = live.runtime.and_then(|runtime| {
            self.candidates
                .iter()
                .filter_map(|candidate| runtime.forest_preparation_progress(candidate.node))
                .max()
        });
        let wave_progress =
            self.candidates.len() < old_len || prepared > self.prepared || ready > self.ready;
        self.prepared = prepared;
        self.ready = ready;
        self.track_progress(live.now, wave_progress, branch_progress)
    }

    fn track_progress(
        &mut self,
        now: Instant,
        wave_progress: bool,
        branch_progress: Option<Instant>,
    ) -> bool {
        if wave_progress {
            self.since = now;
        }
        if let Some(progress) = branch_progress {
            self.since = self.since.max(progress);
        }
        !self.candidates.is_empty() && now.duration_since(self.since) < MAIN_WAVE_STALL
    }
}

fn product_ready(products: Option<&VisualForestProducts>, node: HlodNode) -> bool {
    products.is_some_and(|products| products.ready(node).is_some())
}

#[derive(Resource, Default)]
pub(crate) struct DirectionalForestProgress {
    progress: u64,
    tiers: BTreeMap<HlodNode, BranchProgress>,
    mesh_work: bool,
}

#[derive(Default)]
struct BranchProgress {
    offers: usize,
    pages: BTreeSet<PlacementPageId>,
    host_bytes: u64,
}

impl DirectionalForestProgress {
    pub(crate) fn advanced(&mut self, node: HlodNode) {
        if self.wants(node) {
            self.progress = self.progress.saturating_add(1);
        }
    }

    pub(crate) fn offered(&mut self, mut count: impl FnMut(HlodNode) -> usize) {
        for (&node, branch) in &mut self.tiers {
            let count = count(node);
            if count > branch.offers {
                branch.offers = count;
                self.progress = self.progress.saturating_add(1);
            }
        }
    }

    pub(crate) fn wants(&self, node: HlodNode) -> bool {
        std::iter::successors(Some(node), |node| node.parent())
            .any(|node| self.tiers.contains_key(&node))
    }

    fn branch(&mut self, node: HlodNode) -> Option<&mut BranchProgress> {
        let tier = std::iter::successors(Some(node), |node| node.parent())
            .find(|tier| self.tiers.contains_key(tier))?;
        self.tiers.get_mut(&tier)
    }

    pub(crate) fn waiting_for_page(&mut self, node: HlodNode, page: PlacementPageId) {
        if let Some(branch) = self.branch(node) {
            branch.pages.insert(page);
        }
    }

    pub(crate) fn waiting_for_host(&mut self, node: HlodNode, bytes: u64) {
        if let Some(branch) = self.branch(node) {
            branch.host_bytes = bytes;
        }
    }

    pub(crate) fn mesh_work(&mut self, preparing: bool) {
        self.mesh_work = preparing;
    }

    pub(crate) fn texture_work(&mut self, node: HlodNode) {
        if self.wants(node) {
            self.mesh_work = true;
        }
    }
}

struct ShadowRetry {
    candidate: Candidate,
    pages: BTreeSet<PlacementPageId>,
    host_bytes: u64,
    gpu_pressure: bool,
    room_pending: bool,
}

impl ShadowRetry {
    fn can_resume(
        &self,
        page_ready: &impl Fn(PlacementPageId) -> bool,
        host_headroom: u64,
        gpu_ready: bool,
        room_ready: bool,
    ) -> bool {
        self.pages.iter().copied().any(page_ready)
            || (self.host_bytes != 0 && host_headroom >= self.host_bytes)
            || (self.gpu_pressure && gpu_ready)
            || (self.room_pending && room_ready)
    }

    fn is_blocked(&self) -> bool {
        !self.pages.is_empty() || self.host_bytes != 0 || self.gpu_pressure || self.room_pending
    }
}

#[derive(Default)]
enum Index {
    #[default]
    Idle,
    Building(Task<Result<ForestDiscovery, WorldError>>),
    Ready(ForestDiscovery),
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Eye {
    Main {
        camera: Entity,
        window: Entity,
    },
    Mirror(PlanarWaterLink),
    Directional {
        camera: Entity,
        light: Entity,
        cascade: usize,
        link: Option<PlanarWaterLink>,
    },
}

impl Eye {
    fn camera(self) -> Entity {
        match self {
            Self::Main { camera, .. } | Self::Directional { camera, .. } => camera,
            Self::Mirror(link) => link.mirror,
        }
    }
}

#[derive(Clone, Copy)]
struct View {
    eye: Eye,
    position: [f32; 3],
    frustum: Frustum,
    clip_from_world: Option<[u32; 16]>,
    reach: Option<MainReach>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MainReach {
    live: HlodDistance,
    discovery: HlodDistance,
}

impl MainReach {
    fn new(meters: f64) -> Option<Self> {
        Some(Self {
            live: HlodDistance::from_meters(meters).ok()?,
            discovery: HlodDistance::from_meters(meters + MAIN_DISCOVERY_TRAVEL).ok()?,
        })
    }
}

struct MainDiscoveryAnchor {
    view: View,
    refresh_after: Instant,
}

fn sample_main_view(anchor: &mut Option<MainDiscoveryAnchor>, live: View, now: Instant) -> View {
    if live.reach.is_none() {
        *anchor = None;
        return live;
    }
    if let Some(current) = anchor
        && current.view.eye == live.eye
        && current.view.reach == live.reach
    {
        let travel_squared: f64 = live
            .position
            .into_iter()
            .zip(current.view.position)
            .map(|(a, b)| (f64::from(a) - f64::from(b)).powi(2))
            .sum();
        if travel_squared == 0.0
            || (travel_squared <= MAIN_DISCOVERY_TRAVEL.powi(2) && now < current.refresh_after)
        {
            return current.view;
        }
    }

    debug!(eye = ?live.eye, position = ?live.position, "forest discovery sampled main working set");
    *anchor = Some(MainDiscoveryAnchor {
        view: live,
        refresh_after: now + MAIN_PROBE_INTERVAL,
    });
    live
}

impl PartialEq for View {
    fn eq(&self, other: &Self) -> bool {
        self.eye == other.eye
            && self.position == other.position
            && self.reach == other.reach
            && self.clip_from_world == other.clip_from_world
            && self
                .frustum
                .half_spaces
                .iter()
                .zip(other.frustum.half_spaces.iter())
                .all(|(left, right)| left.normal_d() == right.normal_d())
    }
}

impl View {
    fn new(eye: Eye, pose: &GlobalTransform, frustum: &Frustum) -> Self {
        Self {
            eye,
            position: pose.translation().to_array(),
            frustum: *frustum,
            clip_from_world: None,
            reach: None,
        }
    }

    fn visible(self, bounds: Bounds) -> bool {
        let aabb = Aabb::from_min_max(Vec3::from_array(bounds.min), Vec3::from_array(bounds.max));
        if matches!(self.eye, Eye::Directional { .. }) {
            // Match the stock directional caster prism. Sunward casters can
            // shadow receivers even when they lie in front of its near plane.
            return self
                .frustum
                .intersects_obb(&aabb, &Affine3A::IDENTITY, false, true);
        }
        if let Eye::Mirror(link) = self.eye
            && bounds.max[1] < link.plane_height
        {
            return false;
        }
        self.frustum.intersects_obb_identity(&aabb)
    }

    fn same_reach(self, other: Self) -> bool {
        self.reach.is_some()
            && self.eye == other.eye
            && self.position == other.position
            && self.reach == other.reach
    }

    fn in_reach(self, bounds: Bounds) -> bool {
        self.reach.map_or_else(
            || self.visible(bounds),
            |reach| HlodDistance::to_bounds(self.position, bounds).is_ok_and(|d| d <= reach.live),
        )
    }

    fn in_discovery_reach(self, bounds: Bounds) -> bool {
        self.reach.map_or_else(
            || self.visible(bounds),
            |reach| {
                HlodDistance::to_bounds(self.position, bounds).is_ok_and(|d| d <= reach.discovery)
            },
        )
    }
}

/// A heading-independent envelope of the camera's actual far corners.
pub(crate) fn camera_reach(projection: &Projection) -> Option<HlodDistance> {
    HlodDistance::from_meters(far_corner_meters(projection)).ok()
}

fn far_corner_meters(projection: &Projection) -> f64 {
    let far = projection.far();
    f64::from(
        projection
            .get_frustum_corners(-far, -far)
            .into_iter()
            .map(|corner| corner.length())
            .fold(0.0_f32, f32::max),
    )
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DirectionalForestPass {
    pub(crate) eye: Entity,
    pub(crate) sun: Entity,
    pub(crate) cascade: u32,
    mirror_revision: Option<u64>,
}

impl DirectionalForestPass {
    pub(crate) fn is_main(self) -> bool {
        self.mirror_revision.is_none()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DirectionalForestView {
    pub(crate) pass: DirectionalForestPass,
    pub(crate) position: [f32; 3],
    pub(crate) frustum: Frustum,
    pub(crate) clip_from_world: [u32; 16],
}

impl DirectionalForestView {
    pub(crate) fn intersects(self, bounds: Bounds) -> bool {
        self.intersects_aabb(&Aabb::from_min_max(
            Vec3::from_array(bounds.min),
            Vec3::from_array(bounds.max),
        ))
    }

    pub(crate) fn intersects_aabb(self, bounds: &Aabb) -> bool {
        self.frustum
            .intersects_obb(bounds, &Affine3A::IDENTITY, false, true)
    }
}

#[derive(Resource, Default)]
pub(crate) struct DirectionalForestViews {
    scope: Option<ForestTierRequestScope>,
    views: [Option<View>; VIEW_COUNT - COLOR_VIEWS],
}

impl DirectionalForestViews {
    pub(crate) fn current<'a>(
        &'a self,
        scope: &ForestTierRequestScope,
    ) -> impl Iterator<Item = DirectionalForestView> + 'a {
        let current = self.scope.as_ref().is_some_and(|old| old.same(scope));
        self.views.iter().flatten().filter_map(move |view| {
            if !current {
                return None;
            }
            let Eye::Directional {
                camera,
                light,
                cascade,
                link,
            } = view.eye
            else {
                return None;
            };
            Some(DirectionalForestView {
                pass: DirectionalForestPass {
                    eye: camera,
                    sun: light,
                    cascade: cascade.try_into().ok()?,
                    mirror_revision: link.map(|link| link.revision),
                },
                position: view.position,
                frustum: view.frustum,
                clip_from_world: view.clip_from_world?,
            })
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Views {
    main: View,
    mirror: Option<View>,
    directional: [Option<View>; VIEW_COUNT - COLOR_VIEWS],
}

impl Views {
    fn slots(self) -> [Option<View>; VIEW_COUNT] {
        let [main_c2, main_c3, mirror_c2, mirror_c3] = self.directional;
        [
            Some(self.main),
            self.mirror,
            main_c2,
            main_c3,
            mirror_c2,
            mirror_c3,
        ]
    }
}

type CameraView<'a> = (
    &'a Camera,
    &'a RenderTarget,
    &'a GlobalTransform,
    &'a Frustum,
);

#[derive(SystemParam)]
pub(crate) struct Cameras<'w, 's> {
    window: Query<'w, 's, Entity, With<PrimaryWindow>>,
    main: Query<
        'w,
        's,
        (
            Entity,
            CameraView<'static>,
            Option<&'static PlanarWaterReceiver>,
            &'static Projection,
        ),
        With<MainEye>,
    >,
    captures: Query<'w, 's, (CameraView<'static>, &'static PlanarWaterCapture), Without<MainEye>>,
    suns: Query<
        'w,
        's,
        (
            Entity,
            &'static ChildOf,
            &'static DirectionalLight,
            &'static bevy::light::CascadeShadowConfig,
            &'static ViewVisibility,
            &'static Cascades,
            &'static CascadesFrusta,
        ),
        With<AuthoredShadows>,
    >,
}

impl Cameras<'_, '_> {
    fn current(&self, mirror: Option<&Mirror>, room: Entity, directional: bool) -> Option<Views> {
        let window = self.window.single().ok()?;
        let (eye, (main_camera, target, pose, frustum), receiver, projection) =
            self.main.single().ok()?;
        if !main_camera.is_active
            || !matches!(target.normalize(Some(window)), Some(NormalizedRenderTarget::Window(target)) if target.entity() == window)
            || main_camera.physical_viewport_size()?.min_element() == 0
            || !pose.translation().is_finite()
        {
            return None;
        }
        let mut main = View::new(
            Eye::Main {
                camera: eye,
                window,
            },
            pose,
            frustum,
        );
        main.reach = MainReach::new(far_corner_meters(projection));
        let capture = (|| {
            let (recipe, color) = match mirror?.forest_capture() {
                Some(recipe) => (recipe, true),
                None if directional => (mirror?.ordinary_capture()?, false),
                None => return None,
            };
            let link = recipe.link;
            if link != receiver?.0
                || link.eye != eye
                || link.mirror == eye
                || link.eye_target != WaterEyeTarget::Window(window)
                || recipe.root != room
            {
                return None;
            }
            let ((camera, target, pose, frustum), capture) = self.captures.get(link.mirror).ok()?;
            if !camera.is_active
                || camera.order >= main_camera.order
                || capture.0 != link
                || target.as_image()?.id() != link.mirror_target
                || camera.viewport.is_some()
                || camera.physical_viewport_size()? != recipe.size
                || pose.to_matrix() != GlobalTransform::from(recipe.pose).to_matrix()
                || camera.clip_from_view() != recipe.projection.get_clip_from_view()
            {
                return None;
            }
            Some((View::new(Eye::Mirror(link), pose, frustum), color))
        })();
        let mirror = capture.filter(|(_, color)| *color).map(|(view, _)| view);
        let directional = if directional {
            self.directional(room, [Some(main), capture.map(|(view, _)| view)])
        } else {
            [None; VIEW_COUNT - COLOR_VIEWS]
        };
        Some(Views {
            main,
            mirror,
            directional,
        })
    }

    pub(crate) fn editor_c3(&self, room: Entity) -> Option<DirectionalForestView> {
        let view = self.current(None, room, true)?.directional[1]?;
        let Eye::Directional {
            camera,
            light,
            cascade,
            link: None,
        } = view.eye
        else {
            return None;
        };
        Some(DirectionalForestView {
            pass: DirectionalForestPass {
                eye: camera,
                sun: light,
                cascade: cascade.try_into().ok()?,
                mirror_revision: None,
            },
            position: view.position,
            frustum: view.frustum,
            clip_from_world: view.clip_from_world?,
        })
    }

    /// The same uniquely visible authored sun owns the physical directional
    /// cuts. Its configured cascade count is known before projection fits.
    pub(crate) fn has_main_c3(&self, room: Entity) -> bool {
        self.shadow_sun(room)
            .is_some_and(|(_, config, _, _)| config.bounds.len() > 3)
    }

    fn shadow_sun(
        &self,
        room: Entity,
    ) -> Option<(Entity, &bevy::light::CascadeShadowConfig, &Cascades, &CascadesFrusta)> {
        let mut suns = self.suns.iter().filter(|(_, parent, light, _, visible, ..)| {
            parent.parent() == room && light.shadow_maps_enabled && visible.get()
        });
        let ((light, _, _, config, _, cascades, frusta), None) = (suns.next()?, suns.next()) else {
            return None;
        };
        Some((light, config, cascades, frusta))
    }

    fn directional(
        &self,
        room: Entity,
        views: [Option<View>; COLOR_VIEWS],
    ) -> [Option<View>; VIEW_COUNT - COLOR_VIEWS] {
        let Some((light, _, cascades, frusta)) = self.shadow_sun(room) else {
            return [None; VIEW_COUNT - COLOR_VIEWS];
        };
        std::array::from_fn(|index| {
            let view = views[index / FAR_CASCADES.len()]?;
            let cascade = FAR_CASCADES[index % FAR_CASCADES.len()];
            let camera = view.eye.camera();
            let cascade_input = cascades.cascades.get(&camera)?.get(cascade)?;
            if !cascade_input.clip_from_world.is_finite()
                || !cascade_input.texel_size.is_finite()
                || cascade_input.texel_size <= 0.0
            {
                return None;
            }
            let eye = Eye::Directional {
                camera,
                light,
                cascade,
                link: match view.eye {
                    Eye::Mirror(link) => Some(link),
                    _ => None,
                },
            };
            Some(View {
                eye,
                position: view.position,
                frustum: *frusta.frusta.get(&camera)?.get(cascade)?,
                clip_from_world: Some(
                    cascade_input
                        .clip_from_world
                        .to_cols_array()
                        .map(f32::to_bits),
                ),
                reach: None,
            })
        })
    }
}

fn dispatch(
    mut owner: ResMut<ForestTierStartup>,
    regional_settings: Res<crate::config::forest_lod::RegionalLodOverrides>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    mirror: Option<Res<Mirror>>,
    runtime: Option<Res<ForestRuntime>>,
    exterior: Option<Res<ExteriorView>>,
    mut directional: ResMut<DirectionalForestViews>,
    mut shadow_progress: ResMut<DirectionalForestProgress>,
    independent_canopy: Option<Res<crate::forest_tier_startup::regional::RegionalCanopies>>,
    products: Option<Res<VisualForestProducts>>,
    geometry: Res<crate::geometry::MeshStream>,
    cameras: Cameras,
    frame: Res<FrameCount>,
    phase: Option<Res<StreamingPhase>>,
    mut local: Local<Dispatch>,
) {
    let state = &mut *local;
    let Some(scope) = owner.request_scope(&stream) else {
        *state = Dispatch::default();
        *directional = DirectionalForestViews::default();
        *shadow_progress = DirectionalForestProgress::default();
        return;
    };
    if state.scope.as_ref().is_none_or(|old| !old.same(&scope)) {
        debug!(target: LIFECYCLE, event = "scope_changed", frame = frame.0,
            previous_room = ?state.scope.as_ref().map(|old| old.room), room = ?scope.room,
            request = ?scope.request, "forest discovery lifecycle");
        *state = Dispatch {
            scope: Some(scope.clone()),
            ..default()
        };
        *shadow_progress = DirectionalForestProgress::default();
    }
    let trace = DiscoveryTrace {
        frame: frame.0,
        scope: &scope,
    };
    let directional_enabled = runtime.is_some()
        && exterior
            .as_ref()
            .and_then(|exterior| exterior.shadows)
            .and_then(|shadows| shadows.forest_hlod)
            .is_some();
    let room_ready = stream.ready(&pilot.space);
    if room_ready && !state.room_ready {
        debug!(target: LIFECYCLE, event = "room_ready", frame = frame.0, room = ?scope.room,
            reset_directional_exclusions = state.tried_shadow_tiers.len(),
            "forest discovery lifecycle");
        state.tried_shadow_tiers.clear();
        state.shadow_waiting = false;
        state.sampled = None;
    }
    state.room_ready = room_ready;
    let views = (scope.source.space().id == pilot.space)
        .then(|| cameras.current(mirror.as_deref(), scope.room, directional_enabled))
        .flatten();
    let Some(mut views) = views else {
        *directional = DirectionalForestViews::default();
        state.main_anchor = None;
        state.sampled = None;
        state.sweep = None;
        state.staged = None;
        state.shadow_wave = None;
        state.main_wave = None;
        state.deferred_main.clear();
        state.next_main_probe = None;
        state.main_covered.clear();
        state.tried_shadow_tiers.clear();
        state.deferred_shadow_tiers.clear();
        state.shadow_waiting = false;
        *shadow_progress = DirectionalForestProgress::default();
        state.previous.iter_mut().for_each(BTreeSet::clear);
        if !state.submitted.is_empty()
            && let Some(admitted) = owner.set_requests(&stream, &scope, [])
        {
            trace.requested("views_lost", &state.submitted, &[], &[], &[], admitted);
            state.submitted.clear();
        }
        return;
    };
    if runtime.is_none() {
        views.main.reach = None;
    }
    if directional_enabled {
        directional.scope = Some(scope.clone());
        directional.views = views.directional;
    } else if directional.scope.is_some() {
        *directional = DirectionalForestViews::default();
    }

    let grant = owner.request_max_nodes();
    let scan_budget = discovery_budget(grant, phase.as_deref().copied().unwrap_or_default());
    let now = Instant::now();
    // Start the exact immutable packed window independently of the rolling
    // scheduler. Also feed discovery's ordinary owner for stock fallback and
    // subsequent refinement when that scheduler can accept the request.
    if runtime.is_some()
        && let Some(products) = products.as_deref()
        && let Some(early) = products.early_canonical_request(&scope, now, |node, bounds| {
            views.main.visible(bounds)
                && !state.declined_tiers.contains(&node)
                && !state
                    .main_covered
                    .iter()
                    .any(|&root| is_in_tier(node, root))
        })
    {
        if let Some(manifest) = geometry.forest_geometry_manifest() {
            owner.request_early_window(&stream, &scope, early.node, manifest);
        }
        if !owner.request_worker_pending()
            && !state
                .submitted
                .iter()
                .any(|request| is_in_tier(early.node, request.node))
            && let Some(requests) = append_early_color(&state.submitted, early, grant, |node| {
                owner.request_dependencies(node)
            })
            && let Some(admitted) = owner.set_requests(&stream, &scope, requests.iter().copied())
        {
            debug!(room = ?scope.room, node = ?early.node, admitted,
                "forest discovery joined early color to its canonical tier");
            trace.requested(
                "early_main",
                &state.submitted,
                &requests,
                &[early],
                state
                    .shadow_wave
                    .as_ref()
                    .map_or(&[], |wave| wave.candidates.as_slice()),
                admitted,
            );
            state.submitted = requests;
            let wave = state.main_wave.get_or_insert_with(|| MainWave {
                candidates: Vec::new(),
                since: now,
                prepared: 0,
                ready: 0,
            });
            wave.candidates.push(early);
            return;
        }
    }

    if matches!(state.index, Index::Idle) {
        let Some(bands) = owner.request_distance_bands(&stream) else {
            return;
        };
        let regional = regional_settings.resolve(bands);
        let bases = owner.request_placement_bases().clone();
        let source = scope.source.clone();
        let authority = scope.authority;
        let request = scope.request;
        state.index = Index::Building(AsyncComputeTaskPool::get().spawn(async move {
            ForestDiscovery::build(&source, &bases, bands, authority, request)
                .map(|index| index.with_regional(regional))
        }));
    }
    if let Index::Building(task) = &mut state.index
        && let Some(result) = block_on(poll_once(task))
    {
        state.index = match result {
            Ok(index) if index.matches(&scope.source, scope.authority, scope.request) => {
                Index::Ready(index)
            }
            Ok(_) => Index::Unavailable,
            Err(error) => {
                warn!(room = ?scope.room, %error, "forest discovery index unavailable");
                Index::Unavailable
            }
        };
    }
    let Index::Ready(index) = &state.index else {
        return;
    };
    let discovery_views = Views {
        main: sample_main_view(&mut state.main_anchor, views.main, now),
        ..views
    };
    let sampled = state.sampled;
    if let Err(error) = advance(
        &mut state.sampled,
        &mut state.sweep,
        &mut state.previous,
        &mut state.staged,
        index,
        discovery_views,
        scan_budget,
    ) {
        warn!(room = ?scope.room, %error, "forest discovery view rejected");
        state.sweep = None;
        state.sampled = Some(discovery_views);
    }
    if sampled != state.sampled {
        state.shadow_waiting = false;
    }

    if state
        .staged
        .as_ref()
        .is_some_and(|staged| staged.views.main.eye != views.main.eye)
    {
        state.staged = None;
    }

    // Finish the existing bounded CPU window while the new request is staged.
    // Authority revocation is enforced independently by the worker.
    if owner.request_worker_pending() {
        return;
    }
    let Some(staged) = state.staged.as_mut() else {
        return;
    };
    staged.retain_views(views);
    let retained = owner.current_window(&stream);
    if let Some(window) = &retained {
        if trace.enabled()
            && state
                .traced_publication
                .as_ref()
                .is_none_or(|previous| !window.matches_publication(previous))
        {
            debug!(target: LIFECYCLE, event = "window_published", frame = frame.0,
                room = ?scope.room, request = ?scope.request,
                roots = ?window.roots(), declined = ?window.declined(),
                "forest discovery lifecycle");
            state.traced_publication = Some(window.publication());
        }
        state
            .declined_tiers
            .extend(window.declined().iter().copied());
    } else {
        state.traced_publication = None;
    }
    let declined = &state.declined_tiers;
    let retained: &[HlodNode] = retained.as_ref().map_or(&[], |window| window.roots());
    let pages = stream.cooked_shadow_pages(
        &pilot.space,
        scope.room,
        &scope.source,
        views.main.eye.camera(),
    );
    let page_ready = |page| {
        pages
            .as_ref()
            .is_some_and(|pages| pages.ready_page(page).is_some())
    };
    let host_headroom = stream.forest_host_headroom();
    let gpu_ready = stream.allows_new_forest_standby();
    let shadow_visible = |bounds| {
        views
            .directional
            .iter()
            .flatten()
            .any(|view| view.visible(bounds))
    };
    let mut resumed = false;
    state.deferred_shadow_tiers.retain(|node, retry| {
        if !shadow_visible(retry.candidate.request.bounds) {
            debug!(target: LIFECYCLE, event = "directional_retry_removed", frame = frame.0,
                room = ?scope.room, ?node, reason = "outside_cascades", "forest discovery lifecycle");
            return false;
        }
        if retry.can_resume(&page_ready, host_headroom, gpu_ready, room_ready) {
            debug!(target: LIFECYCLE, event = "directional_retry_wake", frame = frame.0,
                room = ?scope.room, ?node,
                page_ready = retry.pages.iter().copied().any(page_ready),
                host_ready = retry.host_bytes != 0 && host_headroom >= retry.host_bytes,
                gpu_ready = retry.gpu_pressure && gpu_ready,
                room_ready = retry.room_pending && room_ready,
                "forest discovery lifecycle");
            resumed = true;
            return false;
        }
        true
    });
    let revision = pages.as_ref().map(|pages| pages.revision());
    let shadow_wake = !state.shadow_waiting || resumed || state.shadow_page_revision != revision;
    let products = products.as_deref();
    let product_revision = products.map_or(0, VisualForestProducts::progress_revision);
    let product_advanced = state.main_product_revision != product_revision;
    let spatially_changed = sampled
        .zip(state.sampled)
        .is_none_or(|(old, current)| !old.main.same_reach(current.main));
    let probe_main = runtime.is_some()
        && (product_advanced
            || spatially_changed
            || state.next_main_probe.is_none_or(|next| now >= next));
    if !shadow_wake && !probe_main {
        return;
    }
    if probe_main {
        state.next_main_probe = Some(now + MAIN_PROBE_INTERVAL);
        state.main_product_revision = product_revision;
    }
    for (scan, view) in staged.scans[..COLOR_VIEWS]
        .iter_mut()
        .zip([Some(staged.views.main), views.mirror])
    {
        if let Some(view) = view {
            scan.refine_declined(index, view, declined);
        }
    }
    let covered: BTreeSet<_> = runtime
        .as_ref()
        .into_iter()
        .flat_map(|runtime| {
            runtime.submitted_regional_nodes(
                views.main.eye.camera(),
                scope.room,
                scope.authority,
                scope.request,
            )
        })
        .collect();
    if state
        .sampled
        .is_some_and(|sampled| sampled.main == discovery_views.main)
        && state
            .main_covered
            .iter()
            .any(|node| !covered.contains(node))
    {
        debug!(target: LIFECYCLE, event = "main_coverage_withdrawn", frame = frame.0,
            room = ?scope.room, nodes = ?state.main_covered.difference(&covered).collect::<Vec<_>>(),
            "forest discovery lifecycle");
        // An earlier cursor segment may contain a newly withdrawn node.
        // Rediscover it without restarting either directional scan.
        staged.scans[0] = Scan::default();
    }
    state.main_covered = covered;
    let covered = &state.main_covered;
    let main_retry = MainRetryInputs {
        now,
        view: views.main,
        index,
        products,
        runtime: runtime.as_deref(),
        stream: &stream,
        pages: pages.as_ref(),
        revision,
        // Wait until discovery found no directional successor for the grant.
        // A gap between two rolling directional waves does not free the lane.
        directional_lane_free: state.shadow_wave.is_none() && !shadow_wake,
    };
    state.deferred_main.retain(|node, deferred| {
        let reason = covered
            .contains(node)
            .then_some("coverage_installed")
            .or_else(|| deferred.wake(*node, &main_retry));
        let Some(reason) = reason else {
            return true;
        };
        debug!(target: LIFECYCLE, event = "main_retry_removed", frame = frame.0,
            room = ?scope.room, ?node, reason,
            "forest discovery lifecycle");
        false
    });
    let mut hold_main = false;
    if let Some(mut wave) = state.main_wave.take() {
        hold_main = wave.retain_pending(covered, declined, retained, &main_retry)
            && !owner.request_rejected();
        if hold_main {
            state.main_wave = Some(wave);
        } else {
            let reason = if wave.candidates.is_empty() {
                "completed_or_ineligible"
            } else if owner.request_rejected() {
                "request_rejected"
            } else {
                "progress_stalled"
            };
            debug!(target: LIFECYCLE, event = "main_wave_ended", frame = frame.0,
                room = ?scope.room, reason, prepared = wave.prepared, ready = wave.ready,
                pending = ?wave.candidates.iter().map(|candidate| candidate.node).collect::<Vec<_>>(),
                "forest discovery lifecycle");
            for candidate in wave.candidates {
                main_retry.defer(&mut state.deferred_main, candidate, reason, false, &trace);
            }
        }
    }
    for candidate in &mut staged.scans[0].candidates {
        let bounds = candidate.request.bounds;
        candidate.in_view = views.main.visible(bounds);
        if let Ok(distance) = HlodDistance::to_bounds(views.main.position, bounds) {
            candidate.distance = distance;
        }
    }
    let main_eligible = |candidate: &Candidate| {
        let node = candidate.request.node;
        runtime.is_none()
            || (views
                .main
                .reach
                .map_or(candidate.in_view, |reach| candidate.distance <= reach.live)
                && !covered.contains(&node)
                && !state.deferred_main.contains_key(&node)
                && (candidate.in_view
                    || (candidate.intent == ForestDiscoveryIntent::Current
                        && node.level() == HlodLevel::Cell1024
                        && !product_ready(products, node))))
    };
    let main_current = runtime.is_some()
        && staged.scans[0].candidates.iter().any(|candidate| {
            candidate.intent == ForestDiscoveryIntent::Current && main_eligible(candidate)
        });
    let main_scan = &staged.scans[0];
    let color_wake = runtime.is_some()
        && !hold_main
        && (main_current || !main_scan.done || main_scan.cap.is_some());
    if !shadow_wake && !color_wake {
        return;
    }
    if shadow_wake {
        state.shadow_waiting = false;
    }
    state.shadow_page_revision = revision;
    if let Some(wave) = state.shadow_wave.as_mut() {
        wave.candidates.retain(|candidate| {
            if declined.contains(&candidate.request.node) {
                debug!(target: LIFECYCLE, event = "directional_candidate_declined", frame = frame.0,
                    room = ?scope.room, node = ?candidate.request.node,
                    "forest discovery lifecycle");
                shadow_progress.tiers.remove(&candidate.request.node);
                false
            } else {
                true
            }
        });
        let visible = wave
            .candidates
            .iter()
            .any(|candidate| shadow_visible(candidate.request.bounds));
        let published = wave
            .candidates
            .iter()
            .all(|candidate| retained.binary_search(&candidate.request.node).is_ok());
        if (published && !wave.published) || shadow_progress.progress != wave.progress {
            wave.published = published;
            wave.progress = shadow_progress.progress;
            wave.since = now;
        }
        if shadow_progress.mesh_work {
            wave.since = now;
        }
        for branch in shadow_progress.tiers.values_mut() {
            if branch.host_bytes != 0 && host_headroom >= branch.host_bytes {
                branch.host_bytes = 0;
                wave.since = now;
            }
            let pending = branch.pages.len();
            branch.pages.retain(|page| !page_ready(*page));
            if branch.pages.len() != pending {
                wave.since = now;
            }
        }
        // A color addition can fail while every incumbent shadow dependency
        // stays published in the prior window.
        let rejected = !published && owner.request_rejected();
        if visible
            && !rejected
            && (!published || now.duration_since(wave.since) < SHADOW_WAVE_STALL)
        {
            if published && color_wake && probe_main {
                if !main_current {
                    match staged.resume_main(index, &state.previous[0], scan_budget) {
                        Ok(true) => return,
                        Ok(false) => {}
                        Err(error) => warn!(%error, "forest main discovery continuation rejected"),
                    }
                }
                if let Some(requests) = color_with_pending_shadows(
                    &staged.scans[..COLOR_VIEWS],
                    &wave.candidates,
                    grant,
                    &main_eligible,
                    |node| owner.request_dependencies(node),
                ) && let Some(main_wave) =
                    MainWave::from_requests(&staged.scans[0], &requests, &main_eligible, now)
                    && main_wave.candidates.iter().any(|candidate| {
                        !state
                            .submitted
                            .iter()
                            .any(|request| request.node == candidate.node)
                    })
                    && let Some(admitted) =
                        owner.set_requests(&stream, &scope, requests.iter().copied())
                {
                    debug!(room = ?scope.room, main_submitted_regional = covered.len(),
                        pending_shadows = wave.candidates.len(), offered = requests.len(),
                        admitted, node_grant = grant, "forest discovery advanced main requests within shared wave");
                    trace.requested(
                        "main_added_to_directional_wave",
                        &state.submitted,
                        &requests,
                        &main_wave.candidates,
                        &wave.candidates,
                        admitted,
                    );
                    state.submitted = requests;
                    state.main_wave = Some(main_wave);
                }
            }
            return;
        }
        let reason = if !visible {
            "outside_cascades"
        } else if rejected {
            "request_rejected"
        } else {
            "progress_stalled"
        };
        debug!(target: LIFECYCLE, event = "directional_wave_ended", frame = frame.0,
            room = ?scope.room, reason, published, progress = wave.progress,
            candidates = ?wave.candidates.iter().map(|candidate| candidate.request.node).collect::<Vec<_>>(),
            "forest discovery lifecycle");
        for candidate in wave.candidates.iter().copied() {
            if !shadow_visible(candidate.request.bounds) {
                continue;
            }
            let node = candidate.request.node;
            let branch = shadow_progress.tiers.remove(&node).unwrap_or_default();
            let retry = ShadowRetry {
                candidate,
                pages: branch.pages,
                host_bytes: branch.host_bytes,
                gpu_pressure: !gpu_ready,
                room_pending: !room_ready,
            };
            if !rejected && retry.is_blocked() {
                debug!(target: LIFECYCLE, event = "directional_retry_deferred", frame = frame.0,
                    room = ?scope.room, ?node, reason, waiting_pages = retry.pages.len(),
                    waiting_host_bytes = retry.host_bytes, waiting_gpu = retry.gpu_pressure,
                    waiting_room = retry.room_pending, "forest discovery lifecycle");
                state.deferred_shadow_tiers.insert(node, retry);
            } else {
                debug!(target: LIFECYCLE, event = "directional_excluded", frame = frame.0,
                    room = ?scope.room, ?node, reason, "forest discovery lifecycle");
                state
                    .tried_shadow_tiers
                    .insert(node, candidate.request.bounds);
            }
        }
        state.shadow_wave = None;
    }
    let (color, shadow) = staged.scans.split_at(COLOR_VIEWS);
    state.tried_shadow_tiers.retain(|node, bounds| {
        let visible = shadow_visible(*bounds);
        if !visible {
            debug!(target: LIFECYCLE, event = "directional_exclusion_removed", frame = frame.0,
                room = ?scope.room, ?node, reason = "outside_cascades", "forest discovery lifecycle");
        }
        visible
    });
    let excluded = state
        .tried_shadow_tiers
        .keys()
        .copied()
        .chain(state.deferred_shadow_tiers.keys().copied())
        .chain(declined.iter().copied())
        .collect();
    let mut page_readiness = BTreeMap::new();
    let mut directional = Vec::new();
    if shadow_wake && pages.is_some() {
        let max_rows = owner.request_max_rows_per_node();
        for ((frozen, current), scan) in staged
            .views
            .directional
            .iter()
            .zip(views.directional)
            .zip(shadow)
        {
            let mut candidates = Vec::new();
            if let Some(view) =
                current.filter(|current| frozen.is_some_and(|frozen| frozen.eye == current.eye))
            {
                let regional_pass = match view.eye {
                    Eye::Directional {
                        camera,
                        light,
                        cascade: 3,
                        link: None,
                    } => Some(DirectionalForestPass {
                        eye: camera,
                        sun: light,
                        cascade: 3,
                        mirror_revision: None,
                    }),
                    _ => None,
                };
                let active_cut = regional_pass
                    .zip(independent_canopy.as_deref())
                    .filter(|(pass, regions)| regions.has_cut(*pass));
                let covered =
                    |node| active_cut.is_some_and(|(pass, regions)| regions.covers(pass, node));
                for candidate in &scan.candidates {
                    if covered(candidate.request.node) {
                        continue;
                    }
                    index.directional_subtrees(
                        candidate.request.node,
                        view.position,
                        max_rows,
                        |bounds| view.visible(bounds),
                        |page| {
                            *page_readiness
                                .entry(page)
                                .or_insert_with(|| page_ready(page))
                        },
                        |candidate, directional_rows| {
                            if !covered(candidate.node) {
                                candidates
                                    .push(Candidate::directional(candidate, directional_rows));
                            }
                        },
                    );
                }
            }
            directional.push(candidates);
        }
    }
    let wave = directional_window(
        color,
        &directional,
        retained,
        &excluded,
        &mut state.shadow_view_turn,
        grant,
        |node| owner.request_dependencies(node),
        &main_eligible,
    );
    let (requests, selected) = match wave {
        Some(wave) => wave,
        None => {
            if hold_main {
                return;
            }
            // A scan that exhausted its work grant keeps its cursor. Advance
            // the rest after the admitted batch, including on a fixed pose.
            if shadow_wake && pages.is_some() {
                match staged.resume_directional(index, scan_budget) {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(error) => {
                        warn!(%error, "forest directional discovery continuation rejected")
                    }
                }
            }
            if runtime.is_some() && !main_current {
                match staged.resume_main(index, &state.previous[0], scan_budget) {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(error) => warn!(%error, "forest main discovery continuation rejected"),
                }
            }
            (
                color_window(
                    &staged.scans[..COLOR_VIEWS],
                    retained,
                    grant,
                    &main_eligible,
                    |node| owner.request_dependencies(node),
                ),
                Vec::new(),
            )
        }
    };
    let main_wave = (runtime.is_some() && !hold_main)
        .then(|| MainWave::from_requests(&staged.scans[0], &requests, &main_eligible, now))
        .flatten();
    if requests == state.submitted && selected.is_empty() {
        if main_wave.is_some() {
            state.main_wave = main_wave;
        }
        state.shadow_waiting = true;
        *shadow_progress = DirectionalForestProgress::default();
        return;
    }
    if let Some(admitted) = owner.set_requests(&stream, &scope, requests.iter().copied()) {
        if let Some(held) = &mut state.main_wave {
            held.retain_supplied(&requests, |candidate| {
                main_retry.defer(
                    &mut state.deferred_main,
                    candidate,
                    "shared_window_displaced",
                    true,
                    &trace,
                );
            });
        }
        trace.requested(
            if selected.is_empty() {
                "color_window"
            } else {
                "directional_window"
            },
            &state.submitted,
            &requests,
            main_wave
                .as_ref()
                .or(state.main_wave.as_ref())
                .map_or(&[], |wave| wave.candidates.as_slice()),
            &selected,
            admitted,
        );
        let [main, mirror, shadow @ ..] = &staged.scans;
        debug!(room = ?scope.room,
            main_visits = main.visits, main_candidates = main.candidates.len(), main_cap = ?main.cap,
            main_submitted_regional = covered.len(), main_deferred = state.deferred_main.len(),
            mirror_visits = mirror.visits, mirror_candidates = mirror.candidates.len(), mirror_cap = ?mirror.cap,
            directional = ?staged.views.directional.iter().zip(shadow).zip(&directional).filter_map(|((view, scan), subtrees)| {
                Some((view.as_ref()?.eye, scan.visits, scan.candidates.len(), subtrees.len(), scan.cap.as_ref()))
            }).collect::<Vec<_>>(),
            shadow_tiers = ?selected.iter().map(|candidate| (candidate.request.node, candidate.directional_rows)).collect::<Vec<_>>(),
            offered = requests.len(), admitted, node_grant = grant,
            "forest discovery submitted shared view requests");
        state.submitted = requests;
        if main_wave.is_some() {
            state.main_wave = main_wave;
        }
        if selected.is_empty() {
            state.shadow_waiting = true;
            *shadow_progress = DirectionalForestProgress::default();
        } else {
            *shadow_progress = DirectionalForestProgress {
                tiers: selected
                    .iter()
                    .map(|candidate| (candidate.request.node, BranchProgress::default()))
                    .collect(),
                ..default()
            };
            state.shadow_wave = Some(ShadowWave {
                candidates: selected,
                since: now,
                published: false,
                progress: 0,
            });
        }
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    request: ForestTierRequest,
    intent: ForestDiscoveryIntent,
    distance: HlodDistance,
    directional_rows: u64,
    in_view: bool,
}

impl Candidate {
    fn directional(candidate: super::ForestDiscoveryCandidate, directional_rows: u64) -> Self {
        Self {
            request: ForestTierRequest {
                node: candidate.node,
                bounds: candidate.bounds,
                intent: ForestTierIntent::Current,
            },
            intent: candidate.intent,
            distance: candidate.distance,
            directional_rows,
            in_view: true,
        }
    }
}

#[derive(Debug)]
enum Cap {
    Visits,
    Candidates,
}

#[derive(Default)]
struct Scan {
    cursor: ForestDiscoveryCursor,
    candidates: Vec<Candidate>,
    visits: usize,
    updates: usize,
    done: bool,
    cap: Option<Cap>,
}

impl Scan {
    fn refine_declined(
        &mut self,
        index: &ForestDiscovery,
        view: View,
        declined: &BTreeSet<HlodNode>,
    ) {
        if !self
            .candidates
            .iter()
            .any(|candidate| declined.contains(&candidate.request.node))
        {
            return;
        }
        let mut pending = std::mem::take(&mut self.candidates);
        let mut retained = BTreeMap::<HlodNode, Candidate>::new();
        while let Some(candidate) = pending.pop() {
            let node = candidate.request.node;
            if !declined.contains(&node) {
                if retained
                    .get(&node)
                    .is_none_or(|old| candidate.request.intent <= old.request.intent)
                {
                    retained.insert(node, candidate);
                }
            } else if node.level() > HlodLevel::Cell256 {
                let children = node.children().expect("upper tier has children");
                pending.extend(children.into_iter().filter_map(|child| {
                    let bounds = index.nodes.get(&child)?.bounds;
                    let distance = HlodDistance::to_bounds(view.position, bounds).ok()?;
                    view.in_discovery_reach(bounds).then_some(Candidate {
                        request: ForestTierRequest {
                            node: child,
                            bounds,
                            intent: candidate.request.intent,
                        },
                        distance,
                        ..candidate
                    })
                }));
            }
        }
        self.candidates.extend(retained.into_values());
    }

    fn advance(
        &mut self,
        index: &ForestDiscovery,
        view: View,
        previous: &BTreeSet<HlodNode>,
        mut budget: ForestDiscoveryBudget,
    ) -> Result<(), WorldError> {
        if self.done {
            return Ok(());
        }
        let max_candidates = budget.max_candidates;
        budget.max_candidates = max_candidates.saturating_sub(self.candidates.len());
        let mut push = |candidate: super::ForestDiscoveryCandidate, directional_rows| {
            let intent = if candidate.intent == ForestDiscoveryIntent::Prefetch {
                ForestTierIntent::Prefetch
            } else {
                ForestTierIntent::Current
            };
            self.candidates.push(Candidate {
                request: ForestTierRequest {
                    node: candidate.node,
                    bounds: candidate.bounds,
                    intent,
                },
                intent: candidate.intent,
                distance: candidate.distance,
                directional_rows,
                in_view: true,
            });
        };
        let report = if matches!(view.eye, Eye::Directional { .. }) {
            index.query_directional(
                &mut self.cursor,
                view.position,
                budget,
                |bounds| view.visible(bounds),
                push,
            )?
        } else {
            index.query(
                &mut self.cursor,
                view.position,
                budget,
                matches!(view.eye, Eye::Main { .. }),
                |bounds| view.in_discovery_reach(bounds),
                |node| {
                    if previous.contains(&node) {
                        HlodCoverage::Proxy
                    } else {
                        HlodCoverage::Source
                    }
                },
                |candidate| {
                    push(candidate, 0);
                    true
                },
            )?
        };
        self.visits = self.visits.saturating_add(report.visited);
        self.updates += 1;
        if report.truncated {
            self.cap = if self.candidates.len() >= max_candidates {
                Some(Cap::Candidates)
            } else if self.updates == UPDATES_PER_SWEEP {
                Some(Cap::Visits)
            } else {
                None
            };
        }
        self.done = !report.truncated || self.cap.is_some();
        Ok(())
    }
}

struct Sweep {
    views: Views,
    scans: [Scan; VIEW_COUNT],
}

impl Sweep {
    fn retain_views(&mut self, live: Views) {
        let frozen = std::iter::once(&mut self.views.mirror).chain(&mut self.views.directional);
        for ((frozen, current), scan) in frozen.zip(&live.slots()[1..]).zip(&mut self.scans[1..]) {
            if frozen.is_some_and(|old| current.is_none_or(|new| new.eye != old.eye)) {
                *frozen = None;
                *scan = Scan::default();
            }
        }
    }

    fn resume_main(
        &mut self,
        index: &ForestDiscovery,
        previous: &BTreeSet<HlodNode>,
        budget: ForestDiscoveryBudget,
    ) -> Result<bool, WorldError> {
        let scan = &mut self.scans[0];
        if scan.cap.take().is_some() {
            scan.candidates.clear();
            scan.visits = 0;
            scan.updates = 0;
            scan.done = false;
        }
        if scan.done {
            return Ok(false);
        }
        scan.advance(index, self.views.main, previous, budget)?;
        Ok(true)
    }

    fn resume_directional(
        &mut self,
        index: &ForestDiscovery,
        budget: ForestDiscoveryBudget,
    ) -> Result<bool, WorldError> {
        let mut advanced = false;
        for (view, scan) in self
            .views
            .directional
            .iter()
            .copied()
            .zip(&mut self.scans[COLOR_VIEWS..])
        {
            let Some(view) = view else { continue };
            if scan.cap.take().is_some() {
                scan.candidates.clear();
                scan.visits = 0;
                scan.updates = 0;
                scan.done = false;
            }
            if !scan.done {
                scan.advance(index, view, &BTreeSet::new(), budget)?;
                advanced = true;
            }
        }
        Ok(advanced)
    }
}

fn discovery_budget(grant: usize, phase: StreamingPhase) -> ForestDiscoveryBudget {
    ForestDiscoveryBudget {
        max_visits: if phase.is_initial_loading() {
            usize::MAX
        } else {
            grant.saturating_mul(VISITS_PER_NODE_PER_UPDATE)
        },
        max_candidates: grant.saturating_mul(UPDATES_PER_SWEEP),
    }
}

fn advance(
    sampled: &mut Option<Views>,
    sweep: &mut Option<Sweep>,
    previous: &mut [BTreeSet<HlodNode>; VIEW_COUNT],
    staged: &mut Option<Sweep>,
    index: &ForestDiscovery,
    views: Views,
    budget: ForestDiscoveryBudget,
) -> Result<(), WorldError> {
    if sweep
        .as_ref()
        .is_some_and(|sweep| sweep.views.main.eye != views.main.eye)
    {
        *sweep = None;
    }
    if sweep.is_none() && *sampled == Some(views) {
        return Ok(());
    }
    let active = sweep.get_or_insert_with(|| Sweep {
        views,
        scans: default(),
    });
    active.retain_views(views);
    let prior = sampled.map_or([None; VIEW_COUNT], Views::slots);
    let empty = BTreeSet::new();
    let slots = active.views.slots();
    let mut done = true;
    let reuse_main = staged
        .as_ref()
        .is_some_and(|staged| staged.views.main.same_reach(active.views.main));
    for (slot, view) in slots.into_iter().enumerate() {
        if slot == 0 && reuse_main {
            continue;
        }
        let Some(view) = view else { continue };
        let previous = prior[slot]
            .filter(|old| old.eye == view.eye)
            .map_or(&empty, |_| &previous[slot]);
        let scan = &mut active.scans[slot];
        scan.advance(index, view, previous, budget)?;
        done &= scan.done;
    }
    if done {
        let mut result = sweep.take().expect("active discovery sweep");
        if reuse_main && let Some(staged) = staged {
            std::mem::swap(&mut staged.scans[0], &mut result.scans[0]);
        }
        // Hold CPU preparation intent through its authored exit band. The draw
        // consumer still relies on its independently applied coverage history.
        *previous = result.scans.each_ref().map(|scan| {
            scan.candidates
                .iter()
                .filter(|candidate| candidate.intent == ForestDiscoveryIntent::Current)
                .map(|candidate| candidate.request.node)
                .collect()
        });
        *sampled = Some(result.views);
        *staged = Some(result);
    }
    Ok(())
}

fn append_early_color(
    current: &[ForestTierRequest],
    early: ForestTierRequest,
    grant: usize,
    mut dependencies: impl FnMut(HlodNode) -> Option<Vec<HlodNode>>,
) -> Option<Vec<ForestTierRequest>> {
    let mut window = DependencyWindow::default();
    for request in current
        .iter()
        .copied()
        .filter(|request| request.intent == ForestTierIntent::Current)
    {
        if !window.offer(request, grant, &mut dependencies) {
            return None;
        }
    }
    if !window.offer(early, grant, &mut dependencies) {
        return None;
    }
    for request in current
        .iter()
        .copied()
        .filter(|request| request.intent == ForestTierIntent::Prefetch)
    {
        window.offer(request, grant, &mut dependencies);
    }
    Some(window.offers)
}

fn color_window(
    scans: &[Scan],
    retained: &[HlodNode],
    grant: usize,
    main_eligible: &impl Fn(&Candidate) -> bool,
    mut dependencies: impl FnMut(HlodNode) -> Option<Vec<HlodNode>>,
) -> Vec<ForestTierRequest> {
    let mut window = DependencyWindow::default();
    extend_views(scans, retained, main_eligible, |candidate| {
        window.offer(candidate.request, grant, &mut dependencies)
    });
    window.offers
}

fn color_with_pending_shadows(
    color: &[Scan],
    shadows: &[Candidate],
    grant: usize,
    main_eligible: &impl Fn(&Candidate) -> bool,
    mut dependencies: impl FnMut(HlodNode) -> Option<Vec<HlodNode>>,
) -> Option<Vec<ForestTierRequest>> {
    let mut window = DependencyWindow::default();
    for candidate in shadows {
        if !window.offer(candidate.request, grant, &mut dependencies) {
            return None;
        }
    }
    // The shadow wave already owns the required closures. Spend only the
    // remaining grant on current color, without reserving a prior color root.
    extend_views(color, &[], main_eligible, |candidate| {
        window.offer(candidate.request, grant, &mut dependencies)
    });
    Some(window.offers)
}

fn directional_window(
    color: &[Scan],
    shadow: &[Vec<Candidate>],
    retained: &[HlodNode],
    tried: &BTreeSet<HlodNode>,
    turn: &mut usize,
    grant: usize,
    mut dependencies: impl FnMut(HlodNode) -> Option<Vec<HlodNode>>,
    main_eligible: &impl Fn(&Candidate) -> bool,
) -> Option<(Vec<ForestTierRequest>, Vec<Candidate>)> {
    if shadow.is_empty() {
        return None;
    }
    let color_current = color.iter().enumerate().any(|(eye, scan)| {
        scan.candidates.iter().any(|candidate| {
            candidate.request.intent == ForestTierIntent::Current
                && (eye != 0 || main_eligible(candidate))
        })
    });
    let mut window = DependencyWindow::default();
    // A single free node can admit a leaf but cannot admit an independent
    // regional root. Reserve the actual closure before selecting new shadows.
    let primary = color.first().and_then(|scan| {
        scan.candidates
            .iter()
            .filter(|candidate| candidate.intent == ForestDiscoveryIntent::Current)
            .filter(|candidate| main_eligible(candidate))
            .min_by(|left, right| {
                right
                    .in_view
                    .cmp(&left.in_view)
                    .then_with(|| right.request.node.level().cmp(&left.request.node.level()))
                    .then_with(|| distance_order(left, right))
            })
            .filter(|candidate| window.offer(candidate.request, grant, &mut dependencies))
    });
    let limit = if let Some(primary) = primary {
        // Let a shadow nominate the same root and share its reserved closure.
        window.roots.remove(&primary.request.node);
        window.offers.clear();
        grant
    } else {
        grant.saturating_sub(usize::from(color_current))
    };
    let mut selected = Vec::<Candidate>::new();
    let mut ranked = shadow
        .iter()
        .map(|candidates| {
            let mut ordered = candidates
                .iter()
                .copied()
                .filter(|candidate| !tried.contains(&candidate.request.node))
                .collect::<Vec<_>>();
            ordered.sort_unstable_by(|left, right| {
                right
                    .directional_rows
                    .cmp(&left.directional_rows)
                    .then_with(|| right.request.node.level().cmp(&left.request.node.level()))
                    .then_with(|| distance_order(left, right))
            });
            ordered.into_iter()
        })
        .collect::<Vec<_>>();
    loop {
        let mut added = false;
        let start = *turn;
        for offset in 0..ranked.len() {
            let slot = (start + offset) % ranked.len();
            let next = ranked[slot].find(|candidate| {
                let node = candidate.request.node;
                !selected.iter().any(|other| {
                    let other = other.request.node;
                    is_in_tier(node, other) || is_in_tier(other, node)
                }) && window.offer(candidate.request, limit, &mut dependencies)
            });
            if let Some(next) = next {
                selected.push(next);
                *turn = (slot + 1) % ranked.len();
                added = true;
            }
        }
        if !added || window.nodes.len() == limit {
            break;
        }
    }
    if selected.is_empty() {
        return None;
    }
    if let Some(primary) = primary {
        window.offer(primary.request, grant, &mut dependencies);
    }
    extend_views(color, retained, main_eligible, |candidate| {
        window.offer(candidate.request, grant, &mut dependencies)
    });
    Some((window.offers, selected))
}

pub(crate) fn is_in_tier(node: HlodNode, tier: HlodNode) -> bool {
    std::iter::successors(Some(node), |node| node.parent()).any(|node| node == tier)
}

#[derive(Default)]
struct DependencyWindow {
    offers: Vec<ForestTierRequest>,
    roots: BTreeSet<HlodNode>,
    nodes: BTreeSet<HlodNode>,
    closures: BTreeMap<HlodNode, Option<Vec<HlodNode>>>,
}

impl DependencyWindow {
    fn offer(
        &mut self,
        request: ForestTierRequest,
        limit: usize,
        dependencies: &mut impl FnMut(HlodNode) -> Option<Vec<HlodNode>>,
    ) -> bool {
        if self.roots.contains(&request.node) {
            return false;
        }
        if !self.nodes.contains(&request.node) {
            if self.nodes.len() >= limit {
                return false;
            }
            let Some(local) = self
                .closures
                .entry(request.node)
                .or_insert_with(|| dependencies(request.node))
            else {
                return false;
            };
            let added = local
                .iter()
                .filter(|node| !self.nodes.contains(*node))
                .count();
            if added > limit - self.nodes.len() {
                return false;
            }
            self.nodes.extend(local.iter().copied());
        }
        self.roots.insert(request.node);
        self.offers.push(request);
        true
    }
}

fn extend_views(
    scans: &[Scan],
    retained: &[HlodNode],
    main_eligible: &impl Fn(&Candidate) -> bool,
    mut offer: impl FnMut(&Candidate) -> bool,
) {
    use ForestDiscoveryIntent::{Current, Near, Prefetch};
    use HlodLevel::{Cell256, Cell512, Cell1024};

    // Reserve the closest still-requested published root per eye before trying a
    // large new dependency closure. A pending window finishes before this swap.
    for (view, scan) in scans.iter().enumerate() {
        if let Some(candidate) = scan
            .candidates
            .iter()
            .filter(|candidate| {
                candidate.request.intent == ForestTierIntent::Current
                    && retained.binary_search(&candidate.request.node).is_ok()
                    && (view != 0 || main_eligible(candidate))
            })
            .min_by(|left, right| distance_order(left, right))
        {
            offer(candidate);
        }
    }
    // Interleave widths so an unaffordable wide closure does not crowd finer work out.
    let current = [
        (Current, Cell1024),
        (Current, Cell512),
        (Current, Cell256),
        (Near, Cell256),
    ];
    let prefetch = [
        (Prefetch, Cell1024),
        (Prefetch, Cell512),
        (Prefetch, Cell256),
    ];
    for bands in [&current[..], &prefetch[..]] {
        let mut ranked = bands
            .iter()
            .flat_map(|&(intent, level)| {
                scans.iter().enumerate().map(move |(view, scan)| {
                    let mut ordered = scan
                        .candidates
                        .iter()
                        .filter(|candidate| {
                            candidate.intent == intent
                                && candidate.request.node.level() == level
                                && (view != 0 || main_eligible(candidate))
                        })
                        .collect::<Vec<_>>();
                    ordered.sort_unstable_by(|left, right| {
                        right
                            .in_view
                            .cmp(&left.in_view)
                            .then_with(|| distance_order(left, right))
                    });
                    ordered.into_iter()
                })
            })
            .collect::<Vec<_>>();
        loop {
            let mut advanced = false;
            for band in &mut ranked {
                advanced |= band.any(&mut offer);
            }
            if !advanced {
                break;
            }
        }
    }
}

fn distance_order(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    left.distance
        .partial_cmp(&right.distance)
        .expect("finite candidate distance")
        .then_with(|| left.request.node.cmp(&right.request.node))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ForestDiscoveryIntent::{Current, Near, Prefetch};
    use mundus_vfs::ResourceFingerprint;
    use mundus_world::{
        PlacementPageId,
        hlod::{
            HlodLevel::{Cell256, Cell512, Cell1024},
            HlodRequest,
            selection::{HlodDistanceBand, HlodDistanceBands},
        },
    };

    fn candidate(
        level: HlodLevel,
        x: i128,
        intent: ForestDiscoveryIntent,
        distance: f64,
    ) -> Candidate {
        Candidate {
            request: ForestTierRequest {
                node: HlodNode::new(level, [x, 0]).unwrap(),
                bounds: Bounds {
                    min: [0.; 3],
                    max: [1.; 3],
                },
                intent: if intent == Prefetch {
                    ForestTierIntent::Prefetch
                } else {
                    ForestTierIntent::Current
                },
            },
            intent,
            distance: HlodDistance::from_meters(distance).unwrap(),
            directional_rows: 0,
            in_view: true,
        }
    }

    fn leaf_dependency(node: HlodNode) -> Option<Vec<HlodNode>> {
        Some(vec![node])
    }

    #[test]
    fn early_color_precedes_speculative_prefetch_without_displacing_current_work() {
        let current = candidate(Cell256, 4, Current, 650.).request;
        let prefetch = candidate(Cell256, 5, Prefetch, 710.).request;
        let early = candidate(Cell256, 6, Current, 720.).request;
        assert_eq!(
            append_early_color(&[current, prefetch], early, 2, leaf_dependency),
            Some(vec![current, early]),
        );
        assert_eq!(
            append_early_color(&[current, prefetch], early, 3, leaf_dependency),
            Some(vec![current, early, prefetch]),
        );
        assert!(append_early_color(&[current], early, 1, leaf_dependency).is_none());
    }

    #[test]
    fn main_wave_uses_spare_grant_without_taking_shadow_dependencies() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let shadow = candidate(Cell512, 1, Current, 1600.);
        let retained = candidate(Cell256, 4, Current, 650.);
        let next = candidate(Cell256, 6, Current, 710.);
        let distant = candidate(Cell1024, 8, Current, 4400.);
        let scans = [Scan {
            candidates: vec![retained, next, distant],
            ..default()
        }];
        let requests = color_with_pending_shadows(
            &scans,
            &[shadow],
            6,
            &|candidate| candidate.request.node != retained.request.node,
            |node| policy.dependency_window([node]).ok(),
        )
        .unwrap();
        assert_eq!(requests, [shadow.request, next.request]);
        let dependency_window = policy
            .dependency_window(requests.iter().map(|request| request.node))
            .unwrap();
        assert_eq!(dependency_window.len(), 6);
        assert!(
            policy
                .dependency_window([shadow.request.node])
                .unwrap()
                .iter()
                .all(|node| dependency_window.contains(node))
        );
    }

    #[test]
    fn main_window_advances_past_pinned_regions_and_can_rediscover_them() {
        let applied = candidate(Cell1024, 4, Current, 4100.);
        let next = candidate(Cell1024, 6, Current, 6200.);
        let retained = [applied.request.node];
        let scans = [
            Scan {
                candidates: vec![applied, next],
                ..default()
            },
            Scan {
                candidates: vec![applied],
                ..default()
            },
        ];
        let uncovered = |candidate: &Candidate| candidate.request.node != applied.request.node;
        assert_eq!(
            color_window(&scans[..1], &retained, 1, &uncovered, leaf_dependency),
            [next.request]
        );
        assert_eq!(
            color_window(&scans, &retained, 2, &uncovered, leaf_dependency),
            [applied.request, next.request]
        );
        assert_eq!(
            color_window(&scans[..1], &retained, 1, &|_| true, leaf_dependency),
            [applied.request]
        );
    }

    #[test]
    fn keeps_a_visible_retained_root_and_alternates_new_current_eyes() {
        let retained = candidate(Cell256, -1, Near, 70.0);
        let main = candidate(Cell1024, 10, Current, 4100.0);
        let mirror = candidate(Cell512, 7, Current, 1600.0);
        let second_main = candidate(Cell1024, 11, Current, 5000.0);
        let prefetch = candidate(Cell1024, 12, Prefetch, 3850.0);
        let scans = [
            Scan {
                candidates: vec![prefetch, second_main, retained, main],
                ..default()
            },
            Scan {
                candidates: vec![main, mirror, retained],
                ..default()
            },
        ];
        assert_eq!(
            color_window(
                &scans,
                &[retained.request.node],
                3,
                &|_| true,
                leaf_dependency
            ),
            [retained.request, main.request, mirror.request]
        );
        assert_eq!(
            color_window(
                &scans,
                &[retained.request.node],
                6,
                &|_| true,
                leaf_dependency
            ),
            [
                retained.request,
                main.request,
                mirror.request,
                second_main.request,
                prefetch.request
            ]
        );
    }

    #[test]
    fn dense_far_station_offers_all_affordable_current_widths() {
        let far = (0..46).map(|i| candidate(Cell1024, 30 + i, Current, 4100. + i as f64));
        let middle = (0..32).map(|i| candidate(Cell512, 22 + i, Current, 1600. + i as f64));
        let local = (0..40).map(|i| candidate(Cell256, 2 + i, Current, 700. + i as f64));
        let near = (0..7).map(|i| candidate(Cell256, -i, Near, 250. + i as f64));
        let scans = [
            Scan {
                candidates: far.chain(middle).chain(local).chain(near).collect(),
                ..default()
            },
            Scan::default(),
        ];

        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let offers = color_window(&scans, &[], policy.max_nodes(), &|_| true, |node| {
            policy.dependency_window([node]).ok()
        });
        assert_eq!(
            policy
                .dependency_window(offers.iter().map(|offer| offer.node))
                .unwrap()
                .len(),
            policy.max_nodes(),
        );
        assert_eq!(
            &offers[..4],
            &[
                candidate(Cell1024, 30, Current, 4100.).request,
                candidate(Cell512, 22, Current, 1600.).request,
                candidate(Cell256, 2, Current, 700.).request,
                candidate(Cell256, 0, Near, 250.).request,
            ],
        );
        // These disjoint footprints need 21 + 5 + 1 + 1 dependencies,
        // leaving four slots under the same grant for other affordable work.
        assert!(
            offers[2..4]
                .iter()
                .all(|leaf| leaf.node.parent() != Some(offers[1].node))
        );
        assert_ne!(offers[1].node.parent(), Some(offers[0].node));
    }

    #[test]
    fn reserves_a_coarse_color_closure_before_filling_the_shadow_window() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let color = candidate(Cell1024, 2, Current, 4500.);
        let mut wide_shadow = candidate(Cell1024, 3, Current, 4200.);
        wide_shadow.directional_rows = 6_000;
        let narrow_shadow = candidate(Cell512, 8, Current, 1600.);
        let scans = [Scan {
            candidates: vec![color],
            ..default()
        }];
        let (offered, selected) = directional_window(
            &scans,
            &[vec![wide_shadow, narrow_shadow]],
            &[],
            &BTreeSet::new(),
            &mut 0,
            policy.max_nodes(),
            |node| policy.dependency_window([node]).ok(),
            &|_| true,
        )
        .unwrap();
        assert_eq!(selected[0].request, narrow_shadow.request);
        assert_eq!(offered, [narrow_shadow.request, color.request]);
    }

    #[test]
    fn turning_preserves_main_acquisition_reach() {
        let eye = Eye::Main {
            camera: Entity::PLACEHOLDER,
            window: Entity::PLACEHOLDER,
        };
        let projection = Projection::Perspective(PerspectiveProjection {
            far: 1_000.0,
            ..default()
        });
        let view = |pose: Transform| {
            let pose = GlobalTransform::from(pose);
            let mut view = View::new(eye, &pose, &projection.compute_frustum(&pose));
            view.reach = MainReach::new(far_corner_meters(&projection));
            view
        };
        let forward = view(Transform::IDENTITY);
        let reverse = view(Transform::IDENTITY.looking_to(Vec3::Z, Vec3::Y));
        let bounds = Bounds {
            min: [-1., -1., -500.],
            max: [1., 1., -498.],
        };
        assert!(forward.visible(bounds));
        assert!(!reverse.visible(bounds));
        assert!(forward.in_reach(bounds) && reverse.in_reach(bounds));
        assert!(forward.same_reach(reverse));
    }

    fn test_main_view(x: f32, reach: f64) -> View {
        let pose = GlobalTransform::from(Transform::from_xyz(x, 0.0, 0.0));
        let mut view = View::new(
            Eye::Main {
                camera: Entity::PLACEHOLDER,
                window: Entity::PLACEHOLDER,
            },
            &pose,
            &Frustum::default(),
        );
        view.reach = MainReach::new(reach);
        view
    }

    #[test]
    fn a_stalled_main_view_reopens_on_cumulative_motion_or_a_band_change() {
        let anchor = test_main_view(0.0, 1000.0);
        let bounds = Bounds {
            min: [390.0, -1.0, -1.0],
            max: [400.0, 1.0, 1.0],
        };
        let band = HlodDistanceBand::new(320., 300., 300., 320.).unwrap();
        assert!(!retry_view_changed(anchor, anchor, bounds, band));
        for step in 1..8 {
            assert!(!retry_view_changed(
                anchor,
                test_main_view(step as f32, 1000.0),
                bounds,
                band,
            ));
        }
        assert!(retry_view_changed(
            anchor,
            test_main_view(8.0, 1000.0),
            bounds,
            band,
        ));
        let at_boundary = HlodDistanceBand::new(390., 370., 370., 390.).unwrap();
        assert!(retry_view_changed(
            anchor,
            test_main_view(1.0, 1000.0),
            bounds,
            at_boundary,
        ));
    }

    #[test]
    fn a_stalled_product_wakes_on_recovered_admission_or_its_own_new_backing() {
        let mesh = AssetId::default();
        let first = DiscoveryProduct::Ready([1; 32], mesh);
        let replacement = DiscoveryProduct::Ready([2; 32], mesh);
        assert!(!product_progressed(first, first));
        assert!(!product_progressed(
            DiscoveryProduct::Waiting,
            DiscoveryProduct::Waiting
        ));
        assert!(!product_progressed(
            DiscoveryProduct::Waiting,
            DiscoveryProduct::Working
        ));
        assert!(product_progressed(
            DiscoveryProduct::Waiting,
            DiscoveryProduct::Retryable
        ));
        assert!(product_progressed(DiscoveryProduct::Working, first));
        assert!(product_progressed(first, replacement));
    }

    #[test]
    fn a_shared_window_preserves_supplied_main_descendants_and_suspends_displaced_work() {
        let child = candidate(Cell256, 0, Current, 700.).request;
        let other = candidate(Cell256, 8, Current, 700.).request;
        let parent = ForestTierRequest {
            node: child.node.parent().unwrap(),
            ..child
        };
        let mut wave = MainWave {
            candidates: vec![child, other],
            since: Instant::now(),
            prepared: 0,
            ready: 0,
        };
        let mut displaced = Vec::new();
        wave.retain_supplied(&[parent], |request| displaced.push(request));
        assert_eq!(wave.candidates, [child]);
        assert_eq!(displaced, [other]);
    }

    #[test]
    fn branch_progress_keeps_a_main_wave_alive_without_new_prepared_or_ready_counts() {
        let start = Instant::now();
        let mut wave = MainWave {
            candidates: vec![candidate(Cell256, 0, Current, 700.).request],
            since: start,
            prepared: 1,
            ready: 1,
        };
        let last_progress = start + MAIN_WAVE_STALL + Duration::from_millis(5);
        assert!(wave.track_progress(last_progress, false, Some(last_progress)));
        assert!(!wave.track_progress(last_progress + MAIN_WAVE_STALL, false, Some(last_progress)));
    }

    #[test]
    fn an_idle_directional_lane_only_reopens_displaced_work_that_fits() {
        let mut deferred = DeferredMain {
            bounds: candidate(Cell256, 0, Current, 700.).request.bounds,
            view: test_main_view(0.0, 1000.0),
            product: DiscoveryProduct::Unavailable,
            source_revision: None,
            ready_pages: BTreeMap::new(),
            blocked_charge: None,
            displaced: true,
        };
        let no_memory_check = |_, _| panic!("no denied charge");
        assert_eq!(deferred.admission_wake(false, no_memory_check), None);
        assert_eq!(
            deferred.admission_wake(true, no_memory_check),
            Some("directional_lane_freed")
        );
        deferred.blocked_charge = Some((300, 600));
        assert_eq!(
            deferred.admission_wake(true, |gpu, host| gpu <= 300 && host <= 500),
            None
        );
        assert_eq!(
            deferred.admission_wake(false, |gpu, host| gpu <= 300 && host <= 600),
            Some("preparation_capacity_recovered")
        );
        deferred.blocked_charge = None;
        deferred.displaced = false;
        assert_eq!(deferred.admission_wake(true, no_memory_check), None);
    }

    #[test]
    fn source_page_loss_does_not_wake_but_ready_replacement_does() {
        let id = PlacementPageId {
            cell: [0, 0],
            shard: 0,
        };
        let first = BTreeMap::from([(id, Entity::PLACEHOLDER)]);
        let replacement = BTreeMap::from([(id, Entity::from_raw_u32(1).unwrap())]);
        let empty = BTreeMap::new();
        assert!(!gained_ready_pages(&first, &empty));
        assert!(!gained_ready_pages(&first, &first));
        assert!(gained_ready_pages(&empty, &first));
        assert!(gained_ready_pages(&first, &replacement));
    }

    #[test]
    fn short_motion_reuses_main_scan_until_time_or_distance_expires() {
        let now = Instant::now();
        let mut anchor = None;
        let first = test_main_view(0.0, 1000.0);
        assert_eq!(
            sample_main_view(&mut anchor, first, now).position,
            first.position
        );
        let moved = test_main_view(4.0, 1000.0);
        assert_eq!(
            sample_main_view(&mut anchor, moved, now).position,
            first.position
        );
        assert_eq!(
            sample_main_view(&mut anchor, moved, now + MAIN_PROBE_INTERVAL).position,
            moved.position,
        );
        let jumped = test_main_view(100.0, 1000.0);
        assert_eq!(
            sample_main_view(&mut anchor, jumped, now + MAIN_PROBE_INTERVAL).position,
            jumped.position,
        );
        let resized = test_main_view(101.0, 1001.0);
        assert_eq!(
            sample_main_view(&mut anchor, resized, now + MAIN_PROBE_INTERVAL).reach,
            resized.reach,
        );
    }

    #[test]
    fn main_discovery_envelope_covers_nearby_motion_without_admitting_out_of_reach_work() {
        let view = test_main_view(0.0, 1000.0);
        let bounds = Bounds {
            min: [1004.0, -1.0, -1.0],
            max: [1006.0, 1.0, 1.0],
        };
        assert!(view.in_discovery_reach(bounds));
        assert!(!view.in_reach(bounds));
        assert!(test_main_view(4.0, 1000.0).in_reach(bounds));
    }

    #[test]
    fn retained_main_scan_avoids_index_visits_during_local_travel() {
        let bands = HlodDistanceBands::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap();
        let index = ForestDiscovery::from_shards(
            ResourceFingerprint {
                len: 0,
                digest: [0; 32],
            },
            [1; 32],
            HlodRequest {
                source_generation: 1,
                sequence: 1,
            },
            bands,
            (0..24).map(|x| {
                let min_x = 256.0 * x as f32;
                (
                    PlacementPageId {
                        cell: [x, 0],
                        shard: 0,
                    },
                    Bounds {
                        min: [min_x, 0.0, 0.0],
                        max: [min_x + 20.0, 20.0, 20.0],
                    },
                    100,
                )
            }),
        )
        .unwrap();
        let now = Instant::now();
        let count_visits = |retain: bool| {
            let mut state = Dispatch::default();
            let mut visits = 0;
            for step in 0..24 {
                let live = test_main_view(step as f32 / 4.0, 3500.0);
                let main = if retain {
                    sample_main_view(
                        &mut state.main_anchor,
                        live,
                        now + Duration::from_millis(step),
                    )
                } else {
                    live
                };
                let previous = state.sampled;
                advance(
                    &mut state.sampled,
                    &mut state.sweep,
                    &mut state.previous,
                    &mut state.staged,
                    &index,
                    Views {
                        main,
                        mirror: None,
                        directional: [None; VIEW_COUNT - COLOR_VIEWS],
                    },
                    discovery_budget(256, StreamingPhase::Gameplay),
                )
                .unwrap();
                if state.sampled != previous {
                    visits += state.staged.as_ref().unwrap().scans[0].visits;
                }
            }
            visits
        };
        let retained = count_visits(true);
        let exact = count_visits(false);
        assert!(retained > 0);
        assert!(
            exact >= 4 * retained,
            "{exact} exact versus {retained} retained"
        );
    }

    #[test]
    fn a_shared_window_admits_independent_directional_tiers_and_current_color() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let color = candidate(Cell256, 2, Current, 700.);
        let mut c2 = candidate(Cell512, 23, Current, 1500.);
        c2.directional_rows = 1700;
        let mut c3 = candidate(Cell1024, 3, Current, 4100.);
        c3.directional_rows = 5700;
        let sibling = candidate(Cell256, 27, Current, 800.);
        let overlapping = candidate(Cell512, 7, Current, 1500.);
        let (offered, selected) = directional_window(
            &[Scan {
                candidates: vec![color],
                ..default()
            }],
            &[vec![c2, sibling], vec![c3, overlapping]],
            &[],
            &BTreeSet::new(),
            &mut 0,
            policy.max_nodes(),
            |node| policy.dependency_window([node]).ok(),
            &|_| true,
        )
        .unwrap();
        let nodes = |candidates: &[Candidate]| {
            candidates
                .iter()
                .map(|candidate| candidate.request.node)
                .collect::<Vec<_>>()
        };
        assert_eq!(nodes(&selected), nodes(&[c2, c3, sibling]));
        assert_eq!(
            offered,
            [c2.request, c3.request, sibling.request, color.request]
        );
        assert!(
            policy
                .dependency_window(offered.iter().map(|request| request.node))
                .unwrap()
                .len()
                <= policy.max_nodes()
        );
    }

    #[test]
    fn a_small_grant_uses_the_ready_child_when_the_wide_tier_will_not_fit() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let mut wide = candidate(Cell1024, 1, Current, 4100.);
        wide.directional_rows = 21;
        let leaf = candidate(Cell256, 4, Current, 700.);
        let color = candidate(Cell256, 0, Near, 250.);
        let (offered, selected) = directional_window(
            &[Scan {
                candidates: vec![color],
                ..default()
            }],
            &[vec![wide, leaf], vec![wide]],
            &[],
            &BTreeSet::new(),
            &mut 0,
            5,
            |node| policy.dependency_window([node]).ok(),
            &|_| true,
        )
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].request, leaf.request);
        assert_eq!(offered, [leaf.request, color.request]);
    }

    #[test]
    fn directional_window_spends_wide_closure_only_after_cold_entry() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let bands = HlodDistanceBands::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap();
        let first = HlodNode::new(Cell1024, [4, 0]).unwrap();
        let farther = HlodNode::new(Cell1024, [6, 0]).unwrap();
        let index = ForestDiscovery::from_shards(
            ResourceFingerprint {
                len: 0,
                digest: [0; 32],
            },
            [1; 32],
            HlodRequest {
                source_generation: 1,
                sequence: 1,
            },
            bands,
            [(16, 18_308), (24, 12_108)].map(|(x, rows)| {
                let min_x = 256. * x as f32;
                (
                    PlacementPageId {
                        cell: [x, 0],
                        shard: 0,
                    },
                    Bounds {
                        min: [min_x, 0., 0.],
                        max: [min_x + 20., 20., 20.],
                    },
                    rows,
                )
            }),
        )
        .unwrap();
        let current_color = candidate(Cell256, 0, Near, 100.);
        let color = [Scan {
            candidates: vec![current_color],
            ..default()
        }];
        let window = |x| {
            let mut nominations = Vec::new();
            for root in [first, farther] {
                index.directional_subtrees(
                    root,
                    [x, 0., 0.],
                    u64::from(policy.max_rows_per_node()),
                    |_| true,
                    |_| true,
                    |candidate, rows| nominations.push(Candidate::directional(candidate, rows)),
                );
            }
            directional_window(
                &color,
                &[nominations],
                &[],
                &BTreeSet::new(),
                &mut 0,
                policy.max_nodes(),
                |node| policy.dependency_window([node]).ok(),
                &|_| true,
            )
            .unwrap()
        };
        let (offered, selected) = window(256.);
        assert_eq!(
            selected.iter().map(|c| c.request.node).collect::<Vec<_>>(),
            [HlodNode::new(Cell512, [8, 0]).unwrap(), farther]
        );
        assert!(offered.contains(&current_color.request));
        assert_eq!(
            policy
                .dependency_window(offered.iter().map(|r| r.node))
                .unwrap()
                .len(),
            27
        );

        let (_, selected) = window(96.);
        assert_eq!(selected[0].request.node, first);
        assert!(
            !selected
                .iter()
                .any(|candidate| candidate.request.node == farther)
        );
    }

    #[test]
    fn a_parked_wave_requires_its_actual_page_or_budget_to_change() {
        let candidate = candidate(Cell1024, 1, Current, 4100.);
        let page = PlacementPageId {
            cell: [4, 0],
            shard: 0,
        };
        let retry = ShadowRetry {
            candidate,
            pages: BTreeSet::from([page]),
            host_bytes: 6400,
            gpu_pressure: false,
            room_pending: false,
        };
        assert!(!retry.can_resume(&|_| false, 6300, true, true));
        assert!(retry.can_resume(&|id| id == page, 0, false, false));
        assert!(retry.can_resume(&|_| false, 6400, false, false));
        let retry = ShadowRetry {
            candidate,
            pages: BTreeSet::new(),
            host_bytes: 0,
            gpu_pressure: true,
            room_pending: true,
        };
        assert!(!retry.can_resume(&|_| true, 9000, false, false));
        assert!(retry.can_resume(&|_| false, 0, true, false));
        assert!(retry.can_resume(&|_| false, 0, false, true));
    }

    #[test]
    fn directional_scan_keeps_casters_before_the_light_near_plane() {
        use bevy::shape::{HalfSpace, ViewFrustum};

        let light = GlobalTransform::from(
            Transform::IDENTITY.looking_to(Vec3::new(0.0, -0.087, -1.0), Vec3::Y),
        );
        // Use explicit inward-facing boundaries to exercise the named near
        // plane independently of Bevy's orthographic clip extraction.
        let frustum = Frustum(ViewFrustum {
            half_spaces: [
                Vec3::X.extend(1.0),
                Vec3::NEG_X.extend(1.0),
                Vec3::Y.extend(1.0),
                Vec3::NEG_Y.extend(1.0),
                Vec3::NEG_Z.extend(-1.0),
                Vec3::Z.extend(100.0),
            ]
            .map(|plane| {
                HalfSpace::new(
                    light
                        .affine()
                        .transform_vector3(plane.truncate())
                        .extend(plane.w),
                )
            }),
        });
        let camera = Entity::from_raw_u32(1).unwrap();
        let color = View::new(
            Eye::Main {
                camera,
                window: Entity::from_raw_u32(2).unwrap(),
            },
            &light,
            &frustum,
        );
        let shadow = View::new(
            Eye::Directional {
                camera,
                light: Entity::from_raw_u32(3).unwrap(),
                cascade: 3,
                link: None,
            },
            &light,
            &frustum,
        );
        let bounds_at = |z| {
            let center = light.affine().transform_point3(Vec3::new(0.0, 0.0, z));
            Bounds {
                min: (center - Vec3::splat(0.02)).to_array(),
                max: (center + Vec3::splat(0.02)).to_array(),
            }
        };
        assert!(!color.visible(bounds_at(5.0)));
        assert!(shadow.visible(bounds_at(5.0)));
        assert!(color.visible(bounds_at(-10.0)));
        assert!(shadow.visible(bounds_at(-10.0)));
        assert!(!shadow.visible(bounds_at(-105.0)));
    }

    #[test]
    fn continuously_moving_eye_finishes_the_bounded_frozen_sweep() {
        let band = HlodDistanceBand::new(600.0, 500.0, 550.0, 550.0).unwrap();
        let bands = HlodDistanceBands::new([band; 4]).unwrap();
        let index = ForestDiscovery::from_shards(
            ResourceFingerprint {
                len: 0,
                digest: [0; 32],
            },
            [1; 32],
            HlodRequest {
                source_generation: 1,
                sequence: 1,
            },
            bands,
            (-64..=-1).map(|z: i128| {
                let depth = z as f32 * 1024.;
                (
                    PlacementPageId {
                        cell: [0, z * 4],
                        shard: 0,
                    },
                    Bounds {
                        min: [0., -1., depth],
                        max: [1., 1., depth + 2.],
                    },
                    1,
                )
            }),
        )
        .unwrap();
        let eye = Eye::Main {
            camera: Entity::from_raw_u32(1).unwrap(),
            window: Entity::from_raw_u32(2).unwrap(),
        };
        let view = |x| {
            let camera = GlobalTransform::from(Transform::from_xyz(x, 0., 0.));
            let projection = PerspectiveProjection {
                far: 100_000.,
                near: 0.1,
                ..default()
            };
            Views {
                main: View::new(eye, &camera, &projection.compute_frustum(&camera)),
                mirror: None,
                directional: [None; VIEW_COUNT - COLOR_VIEWS],
            }
        };
        let mut state = Dispatch::default();
        for frame in 0..UPDATES_PER_SWEEP {
            advance(
                &mut state.sampled,
                &mut state.sweep,
                &mut state.previous,
                &mut state.staged,
                &index,
                view(frame as f32),
                discovery_budget(1, StreamingPhase::Gameplay),
            )
            .unwrap();
        }
        assert!(state.sampled == Some(view(0.)));
        assert!(state.sweep.is_none());
        let completed = state
            .staged
            .expect("bounded sweep must finish while the eye moves");
        let scan = &completed.scans[0];
        assert!(scan.visits <= VISITS_PER_NODE_PER_UPDATE * UPDATES_PER_SWEEP);
        match scan.cap {
            Some(Cap::Candidates) => assert_eq!(scan.candidates.len(), UPDATES_PER_SWEEP),
            Some(Cap::Visits) => {
                assert_eq!(scan.visits, VISITS_PER_NODE_PER_UPDATE * UPDATES_PER_SWEEP)
            }
            None => panic!("the occupied frontier exceeds one sweep's grant"),
        }
    }
}
