//! Early primary color requests from the immutable cooked visual catalogue.

use bevy::{
    camera::{
        CameraUpdateSystems,
        primitives::{Aabb, Frustum},
        visibility::VisibilitySystems,
    },
    math::Mat3A,
    tasks::IoTaskPool,
};
use mundus_cook::hlod::forest_visual::catalogue::{
    VisualForestCatalogue, VisualForestCell, VisualForestRegion,
};
use mundus_world::hlod::selection::HlodDistance;

use crate::{
    Pilot,
    forest_tier_startup::{
        ForestTierIntent, ForestTierRequest, ForestTierRequestScope, ForestTierStartup,
    },
    render::MainEye,
    stream::{CoverageIndex, Stream},
};

use super::*;

mod prediction;

struct Catalogue {
    products: Arc<VisualForestCatalogue>,
    index: CoverageIndex,
    _lease: Lease,
}

enum Load {
    Empty,
    Reading(Task<Result<Option<Catalogue>, WorldError>>),
    Deferred(Instant),
    Ready(Catalogue),
    Unavailable,
}

impl Load {
    fn deferred(now: Instant) -> Self {
        Self::Deferred(now + Duration::from_millis(125))
    }
}

pub(super) struct EarlyColors {
    scope: Option<ForestTierScope>,
    source: Weak<PlacementPages>,
    load: Load,
    leads: BTreeMap<HlodNode, ColorLeadProgress>,
    candidates: Vec<Candidate>,
    selected: HashSet<HlodNode>,
    view: Option<(Vec3, Mat3A, Mat4, Instant)>,
    prediction: Option<prediction::Prediction>,
}

#[derive(Clone, Copy)]
struct Candidate {
    node: HlodNode,
    distance: HlodDistance,
    avoidable_rows: u64,
    center_distance: f32,
}

impl Default for EarlyColors {
    fn default() -> Self {
        Self {
            scope: None,
            source: Weak::new(),
            load: Load::Empty,
            leads: BTreeMap::new(),
            candidates: Vec::new(),
            selected: HashSet::new(),
            view: None,
            prediction: None,
        }
    }
}

impl EarlyColors {
    pub(super) fn catalogue_identity(&self, node: HlodNode) -> Option<[u8; 32]> {
        let Load::Ready(catalogue) = &self.load else {
            return None;
        };
        Some(catalogue.products.region(node)?.fingerprint())
    }

    pub(super) fn startup_targets(&self, scope: ForestTierScope) -> Option<&HashSet<HlodNode>> {
        let evaluated = match self.load {
            Load::Ready(_) => self.view.is_some(),
            Load::Deferred(_) | Load::Unavailable => true,
            Load::Empty | Load::Reading(_) => false,
        };
        (self.scope == Some(scope) && evaluated).then_some(&self.selected)
    }

    pub(super) fn selected(&self, node: HlodNode) -> bool {
        self.selected.contains(&node)
    }

    pub(super) fn advance(&mut self, node: HlodNode, stage: ColorLeadStage) {
        if let Some(lead) = self.leads.get_mut(&node) {
            let previous = lead.stage;
            lead.advance(stage, Instant::now());
            if lead.stage != previous {
                debug!(?node, ?stage, "early visual forest stock lead advanced");
            }
        }
    }

    pub(super) fn observe_upload_ready(&mut self, node: HlodNode, now: Instant) {
        if let Some(prediction) = &mut self.prediction
            && node.level() == HlodLevel::Cell1024
        {
            prediction.ready(node, now);
            if let Some(lead) = self.leads.get(&node) {
                prediction.observe_latency(now.saturating_duration_since(lead.started));
            }
        }
    }

    fn awaiting_canonical(&self, now: Instant) -> impl Iterator<Item = HlodNode> + '_ {
        self.leads.iter().filter_map(move |(&node, lead)| {
            (lead.stage == ColorLeadStage::Ready && lead.current(now)).then_some(node)
        })
    }

    pub(super) fn reject(&mut self, node: HlodNode) {
        self.discard_prediction(node, "acquisition deferred");
        if let Some(lead) = self.leads.get_mut(&node) {
            lead.rejected = true;
        }
    }

    pub(super) fn observe_current_demand(
        &mut self,
        scope: ForestTierScope,
        node: HlodNode,
        now: Instant,
    ) {
        if let Some(prediction) = &mut self.prediction
            && self.scope == Some(scope)
            && node.level() == HlodLevel::Cell1024
        {
            prediction.demand(node, now);
        }
    }

    pub(super) fn discard_prediction(&mut self, node: HlodNode, reason: &'static str) {
        if let Some(prediction) = &mut self.prediction
            && node.level() == HlodLevel::Cell1024
        {
            prediction.discard(node, reason);
        }
    }

    pub(super) fn color_preparing(&self, node: HlodNode, now: Instant) -> bool {
        self.leads.get(&node).is_some_and(|lead| lead.current(now))
    }

    pub(super) fn cell(
        &self,
        room: Entity,
        source: &PlacementPages,
        cell: [i128; 2],
        now: Instant,
        mut physically_preparing: impl FnMut(HlodNode) -> bool,
    ) -> Option<&VisualForestCell> {
        if self.scope.is_none_or(|scope| scope.room != room)
            || !std::ptr::eq(source, self.source.as_ptr())
        {
            return None;
        }
        let Load::Ready(catalogue) = &self.load else {
            return None;
        };
        let node = HlodNode::new(HlodLevel::Cell256, cell).ok()?;
        let parent = node.parent();
        [parent.and_then(HlodNode::parent), parent, Some(node)]
            .into_iter()
            .flatten()
            .find_map(|node| {
                let lead = self.leads.get(&node)?;
                (lead.current(now) && physically_preparing(node)).then_some(())?;
                catalogue.products.region(node)?.cell(cell)
            })
    }

    pub(super) fn record_donor_color_progress(
        &self,
        ticket: u64,
        room: Entity,
        source: &PlacementPages,
        cell: [i128; 2],
        now: Instant,
        products: &VisualForestProducts,
    ) {
        let Some(leaf) = HlodNode::new(HlodLevel::Cell256, cell).ok() else {
            return;
        };
        let scope_matches = products.scope.is_some_and(|scope| scope.room == room)
            && std::ptr::eq(source, products.planned_source.as_ptr())
            && products.authority.editor.is_none()
            && products.authority.current();
        let catalogue = match &self.load {
            Load::Ready(catalogue)
                if self.scope.is_some_and(|scope| scope.room == room)
                    && std::ptr::eq(source, self.source.as_ptr()) =>
            {
                Some(catalogue)
            }
            _ => None,
        };
        let parent = leaf.parent();
        for node in [parent.and_then(HlodNode::parent), parent, Some(leaf)]
            .into_iter()
            .flatten()
        {
            let early = self.leads.get(&node);
            let tier = products.stock_leads.get(&node);
            let progress = |lead: &ColorLeadProgress| {
                (
                    lead.stage,
                    lead.ended(now),
                    now.duration_since(lead.started).as_micros(),
                    now.duration_since(lead.advanced).as_micros(),
                )
            };
            debug!(target: "mundus_viewer::placement_page_receipts",
                ticket, ?room, ?cell, ?node, scope_matches,
                catalogue_current = catalogue.is_some(),
                catalogue_cell = catalogue.and_then(|catalogue| catalogue.products.region(node))
                    .and_then(|region| region.cell(cell)).is_some(),
                selected = self.selected(node),
                worker = products.workers.contains_key(&node),
                uploading = products.uploads.contains_key(&node),
                backing_ready = products.ready(node).is_some(),
                unavailable = products.unavailable.contains(&node),
                retrying = products.retry.contains_key(&node),
                early = ?early.map(progress),
                tier = ?tier.map(|lead| (lead.current, progress(&lead.progress))),
                "placement donor color acquisition at dispatch");
        }
    }

    pub(super) fn canonical_request(
        &self,
        scope: &ForestTierRequestScope,
        now: Instant,
        needs: impl Fn(HlodNode, Bounds) -> bool,
        stage: impl Fn(HlodNode) -> Option<ColorLeadStage>,
    ) -> Option<ForestTierRequest> {
        let active = self.scope?;
        if active.room != scope.room
            || active.authority != scope.authority
            || active.request != scope.request
            || self.source.as_ptr() != Arc::as_ptr(&scope.source)
        {
            return None;
        }
        let Load::Ready(catalogue) = &self.load else {
            return None;
        };
        self.candidates
            .iter()
            .enumerate()
            .filter_map(|(rank, &candidate)| {
                let node = candidate.node;
                let lead = self.leads.get(&node)?;
                if !lead.current(now) {
                    return None;
                }
                let stage = stage(node)?;
                let bounds = catalogue.products.region(node)?.source_bounds();
                needs(node, bounds).then_some((
                    (
                        candidate.avoidable_rows == 0,
                        std::cmp::Reverse(stage),
                        rank,
                    ),
                    ForestTierRequest {
                        node,
                        bounds,
                        intent: ForestTierIntent::Current,
                    },
                ))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, request)| request)
    }

    fn prepare(
        &mut self,
        source: &Arc<PlacementPages>,
        prepared: &Arc<PreparedForest>,
        scope: ForestTierScope,
        account: &Account,
        phase: StreamingPhase,
    ) -> Option<&Catalogue> {
        if self.scope != Some(scope) || self.source.as_ptr() != Arc::as_ptr(source) {
            *self = Self {
                scope: Some(scope),
                source: Arc::downgrade(source),
                ..default()
            };
        }
        let now = Instant::now();
        if let Load::Reading(task) = &mut self.load
            && let Some(result) = block_on(poll_once(task))
        {
            self.load = match result {
                Ok(Some(catalogue)) => {
                    debug!(
                        regions = catalogue.products.regions().len(),
                        "authenticated visual forest catalogue ready"
                    );
                    Load::Ready(catalogue)
                }
                Ok(None) => Load::deferred(now),
                Err(error) => {
                    debug!(%error, "visual forest catalogue unavailable");
                    Load::Unavailable
                }
            };
        }
        self.request_load(now, phase, account, || {
            let products = prepared.visual_catalogue()?;
            let account = account.clone();
            Some(AsyncComputeTaskPool::get().spawn(async move { load(products, &account) }))
        });
        let Load::Ready(catalogue) = &self.load else {
            return None;
        };
        Some(catalogue)
    }

    fn request_load(
        &mut self,
        now: Instant,
        phase: StreamingPhase,
        account: &Account,
        spawn: impl FnOnce() -> Option<Task<Result<Option<Catalogue>, WorldError>>>,
    ) {
        let startup = phase.is_initial_loading();
        // A denied optional index leaves the held eye with ordinary demand.
        // Retry after presentation, when the ordinary readiness gate no longer waits on it.
        let may_start = matches!(self.load, Load::Empty)
            || !startup && matches!(self.load, Load::Deferred(after) if now >= after);
        if may_start {
            if account.allows_growth() {
                self.load = spawn().map_or(Load::Unavailable, Load::Reading);
            } else if startup {
                self.load = Load::deferred(now);
            }
        }
    }

    fn choose(
        &mut self,
        transform: &GlobalTransform,
        projection: Mat4,
        frustum: &Frustum,
        bands: RegionalLodBands,
        now: Instant,
        allow_stock_avoidance: impl Fn([i128; 2]) -> bool,
    ) {
        let Load::Ready(catalogue) = &self.load else {
            return;
        };
        let pos = transform.translation();
        let orientation = transform.affine().matrix3;
        if self
            .view
            .as_ref()
            .is_some_and(|(old_pos, old_orientation, old_projection, next)| {
                now < *next
                    && old_pos.distance_squared(pos) < 64.0
                    && orientation == *old_orientation
                    && projection == *old_projection
            })
        {
            return;
        }
        self.view = Some((
            pos,
            orientation,
            projection,
            now + Duration::from_millis(50),
        ));
        let visible = |bounds: Bounds| {
            frustum
                .intersects_obb_identity(&Aabb::from_min_max(bounds.min.into(), bounds.max.into()))
        };
        let clip_from_world = projection * Mat4::from(transform.affine().inverse());
        let regions = catalogue.products.regions();
        let mut avoidable = BTreeMap::new();
        self.candidates.clear();
        catalogue.index.visit_matching(
            visible,
            |i| regions[i].source_bounds(),
            |i| {
                let region = &regions[i];
                let node = region.node();
                if let Some(distance) = eligible_regional_color_distance(
                    node,
                    region.source_bounds(),
                    pos.to_array(),
                    bands,
                    self.selected.contains(&node),
                ) {
                    let avoidable_rows = region
                        .cells()
                        .iter()
                        .filter(|cell| {
                            *avoidable
                                .entry(cell.xz())
                                .or_insert_with(|| allow_stock_avoidance(cell.xz()))
                        })
                        .map(|cell| u64::from(cell.source_rows()))
                        .sum();
                    self.candidates.push(Candidate {
                        node,
                        distance,
                        avoidable_rows,
                        center_distance: if avoidable_rows == 0 {
                            0.0
                        } else {
                            center_distance(clip_from_world, region.source_bounds())
                        },
                    });
                }
                true
            },
        );
        rank_frontier(&mut self.candidates, &mut self.selected);
        self.leads.retain(|node, _| self.selected.contains(node));
    }

    fn predicted_node(
        &mut self,
        transform: &GlobalTransform,
        projection: Mat4,
        frustum: &Frustum,
        bands: RegionalLodBands,
        offset: Vec3,
        can_admit: impl Fn(&VisualForestRegion) -> bool,
    ) -> Option<HlodNode> {
        let Load::Ready(catalogue) = &self.load else {
            return None;
        };
        let at = transform.translation();
        let predicted = at + offset;
        let forward = Vec3::from(transform.affine().matrix3.z_axis).normalize_or_zero();
        if !self
            .prediction
            .as_mut()?
            .should_search(predicted, forward, projection)
        {
            return None;
        }
        let coarse = bands.coarse();
        let regions = catalogue.products.regions();
        let outside_current = |bounds: Bounds| {
            let extent = Aabb::from_min_max(bounds.min.into(), bounds.max.into());
            !frustum.contains_aabb_identity(&extent)
                || !HlodDistance::to_bounds(at.to_array(), bounds)
                    .is_ok_and(|distance| coarse.wants_proxy(distance, false))
        };
        let enters_next = |bounds: Bounds| {
            let min = Vec3::from_array(bounds.min) - offset;
            let max = Vec3::from_array(bounds.max) - offset;
            frustum.intersects_obb_identity(&Aabb::from_min_max(min, max))
        };
        let mut best = None;
        let mut eligible = 0;
        // A subtree entirely eligible in the current view cannot contain a
        // newly eligible region. Only evaluate the predicted boundary.
        catalogue.index.visit_matching(
            |bounds| enters_next(bounds) && outside_current(bounds),
            |index| regions[index].source_bounds(),
            |index| {
                let region = &regions[index];
                let node = region.node();
                if node.level() == HlodLevel::Cell1024
                    && !self.selected(node)
                    && let Ok(distance) =
                        HlodDistance::to_bounds(predicted.to_array(), region.source_bounds())
                    && coarse.wants_proxy(distance, false)
                {
                    eligible += 1;
                    if can_admit(region) && best.is_none_or(|previous| (distance, node) < previous)
                    {
                        best = Some((distance, node));
                    }
                }
                true
            },
        );
        debug!(target: "mundus_viewer::forest_visual_prediction", eligible,
            chosen = ?best.map(|(_, node)| node), "coarse prediction boundary");
        best.map(|(_, node)| node)
    }
}

fn center_distance(clip_from_world: Mat4, bounds: Bounds) -> f32 {
    // Use the projected footprint instead of the centroid. Two products
    // covering the center should compete on avoidable source work.
    let mut minimum = Vec2::splat(f32::INFINITY);
    let mut maximum = Vec2::splat(f32::NEG_INFINITY);
    for corner in 0..8 {
        let point = Vec3::from_array(std::array::from_fn(|axis| {
            if corner & (1 << axis) == 0 {
                bounds.min[axis]
            } else {
                bounds.max[axis]
            }
        }));
        let clip = clip_from_world * point.extend(1.0);
        if !clip.is_finite() || clip.w <= f32::EPSILON {
            return f32::INFINITY;
        }
        let projected = clip.truncate().truncate() / clip.w;
        minimum = minimum.min(projected);
        maximum = maximum.max(projected);
    }
    Vec2::ZERO.clamp(minimum, maximum).length_squared()
}

fn rank_frontier(candidates: &mut Vec<Candidate>, selected: &mut HashSet<HlodNode>) {
    // Coarseness breaks ownership ties inside one branch. It does not order
    // acquisition of spatially independent regions.
    candidates.sort_unstable_by_key(|candidate| {
        (std::cmp::Reverse(candidate.node.level()), candidate.node)
    });
    selected.clear();
    candidates.retain(|candidate| {
        let mut parent = candidate.node.parent();
        while let Some(ancestor) = parent {
            if selected.contains(&ancestor) {
                return false;
            }
            parent = ancestor.parent();
        }
        selected.insert(candidate.node)
    });
    candidates.sort_unstable_by(|left, right| {
        (left.avoidable_rows == 0)
            .cmp(&(right.avoidable_rows == 0))
            .then_with(|| {
                if left.avoidable_rows == 0 || right.avoidable_rows == 0 {
                    return std::cmp::Ordering::Equal;
                }
                left.center_distance
                    .total_cmp(&right.center_distance)
                    .then_with(|| right.avoidable_rows.cmp(&left.avoidable_rows))
            })
            .then_with(|| {
                left.distance
                    .partial_cmp(&right.distance)
                    .expect("finite catalogue distance")
            })
            .then_with(|| left.node.cmp(&right.node))
    });
}

fn load(
    products: Arc<VisualForestCatalogue>,
    account: &Account,
) -> Result<Option<Catalogue>, WorldError> {
    let peak = products.retained_bytes().saturating_mul(8);
    let Some(mut lease) = account.reserve_staged(0, peak, 0) else {
        return Ok(None);
    };
    let index = CoverageIndex::new(products.regions().len(), |i| {
        products.regions()[i].source_bounds()
    });
    let retained = products
        .retained_bytes()
        .saturating_add(index.retained_bytes());
    if retained > peak {
        return Err(WorldError::Invalid(
            "visual forest catalogue exceeded its staging reservation".into(),
        ));
    }
    lease.confirm_upload(retained, 0);
    Ok(Some(Catalogue {
        products,
        index,
        _lease: lease,
    }))
}

pub(super) fn install(app: &mut App) {
    app.add_systems(
        PostUpdate,
        acquire
            .after(CameraUpdateSystems)
            .after(VisibilitySystems::UpdateFrusta)
            .before(crate::forest_discovery::dispatch::DispatchForestDiscovery)
            .before(bevy::pbr::RequestStaticMeshPrimary)
            .before(crate::stream::admit_packed_pages),
    );
}

fn acquire(
    owner: Option<Res<ForestTierStartup>>,
    overrides: Res<crate::config::forest_lod::RegionalLodOverrides>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    phase: Option<Res<StreamingPhase>>,
    geometry: Res<MeshStream>,
    camera: Query<(Entity, &Camera, &GlobalTransform, &Frustum), With<MainEye>>,
    mut products: ResMut<VisualForestProducts>,
) {
    let Some(owner) = owner else { return };
    let phase = phase.as_deref().copied().unwrap_or_default();
    let Some(source) = owner
        .request_scope(&stream)
        .filter(|scope| scope.source.space().id == pilot.space)
    else {
        products.early = EarlyColors::default();
        return;
    };
    let (Some(geometry_manifest), Some(bands), Ok((eye, view, transform, frustum))) = (
        geometry.forest_geometry_manifest(),
        owner.request_distance_bands(&stream),
        camera.single(),
    ) else {
        return;
    };
    let bands = overrides.resolve(bands);
    if !view.is_active {
        return;
    }
    let scope = ForestTierScope {
        room: source.room,
        authority: source.authority,
        request: source.request,
        geometry_manifest,
    };
    let products = &mut *products;
    if products
        .early
        .prepare(
            &source.source,
            owner.prepared(),
            scope,
            &products.account,
            phase,
        )
        .is_none()
    {
        return;
    }
    // Enter the same scope used by ordinary plans. A later tier plan can
    // immediately consume this mesh if its canonical membership matches.
    products.enter_scope(scope, &source.source, None);
    if products.predictive_acquisition {
        products
            .early
            .prediction
            .get_or_insert_with(Default::default);
    }
    let now = Instant::now();
    products.early.choose(
        transform,
        view.clip_from_view(),
        frustum,
        bands,
        now,
        |cell| stream.can_avoid_forest_stock(&pilot.space, scope.room, cell),
    );
    let canonical = {
        let mut awaiting = products.early.awaiting_canonical(now).peekable();
        awaiting
            .peek()
            .and_then(|_| {
                let regular = owner.current_window(&stream);
                let early = owner.early_window(&stream);
                let (window, companion) = match regular {
                    Some(window) => (window, early),
                    None => (early?, None),
                };
                Some((window, companion))
            })
            .and_then(|(window, companion)| {
                window.with_companion(&stream, companion.as_ref(), |_, tiers| {
                    awaiting
                        .filter(|node| {
                            tiers
                                .plans
                                .get(node)
                                .is_some_and(|plan| products.ready_for(plan).is_some())
                        })
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default()
    };
    for node in canonical {
        products.early.advance(node, ColorLeadStage::Canonical);
    }
    let Load::Ready(catalogue) = &products.early.load else {
        return;
    };
    // Dormant acquisition uses spare capacity once the live eye has coverage.
    let retain_coarse = !phase.is_initial_loading()
        && stream.ready_forest_room(&pilot.space, eye) == Some(scope.room);
    let future_offset = if retain_coarse {
        products
            .early
            .prediction
            .as_mut()
            .and_then(|prediction| prediction.sample(transform.translation(), now))
    } else {
        None
    };
    if retain_coarse {
        products.retention.demand(
            scope,
            &catalogue.products,
            &catalogue.index,
            transform.translation(),
            bands,
        );
    }
    let workers = AsyncComputeTaskPool::get().thread_num();
    let limit = if phase.is_initial_loading() {
        workers
    } else {
        workers.div_ceil(2)
    }
    .max(1);
    let free = limit.saturating_sub(products.workers.len() + products.uploads.len());
    if free == 0 || !products.account.allows_growth() {
        if products.predictive_acquisition && retain_coarse {
            debug!(target: "mundus_viewer::forest_visual_prediction", free,
                "coarse prediction blocked before ordinary admission");
        }
        return;
    }
    let regions = catalogue.products.clone();
    let primary = products
        .early
        .candidates
        .iter()
        .copied()
        .filter(|candidate| {
            let node = &candidate.node;
            !products.workers.contains_key(node)
                && !products.uploads.contains_key(node)
                && !products.ready.contains_key(node)
                && !products.unavailable.contains(node)
                && !products.retry.contains_key(node)
        })
        .take(free)
        .collect::<Vec<_>>();
    for candidate in primary {
        let Candidate {
            node,
            distance,
            avoidable_rows,
            center_distance,
        } = candidate;
        let Some(region) = regions.region(node) else {
            continue;
        };
        let retained = products
            .residents
            .contains_key(&(node, region.fingerprint()));
        debug!(
            ?node,
            ?distance,
            avoidable_rows,
            center_distance,
            retained,
            "early visual forest product admitted"
        );
        products
            .early
            .leads
            .entry(node)
            .or_insert_with(|| ColorLeadProgress::new(now));
        spawn_product(
            products,
            &regions,
            owner.prepared(),
            scope.request,
            node,
            retained,
            false,
        );
    }
    if !retain_coarse || !products.retiring.is_empty() {
        if products.predictive_acquisition {
            debug!(target: "mundus_viewer::forest_visual_prediction", retain_coarse,
                retiring = products.retiring.len(), "coarse prediction waiting for coverage or retirement");
        }
        return;
    }
    let held = products
        .workers
        .values()
        .filter(|worker| worker.retained)
        .count()
        + products
            .uploads
            .values()
            .filter(|upload| upload.retained)
            .count();
    // Leave most worker slots available as the camera creates new visible work.
    let mut spare = limit
        .div_ceil(4)
        .saturating_sub(held)
        .min(limit.saturating_sub(products.workers.len() + products.uploads.len()));
    if products.predictive_acquisition && (spare == 0 || future_offset.is_none()) {
        debug!(target: "mundus_viewer::forest_visual_prediction", spare,
            motion_sample = future_offset.is_some(), "coarse prediction had no spare lane or motion forecast");
    }
    if spare > 0
        && let Some(offset) = future_offset
        && let Some(node) = products.early.predicted_node(
            transform,
            view.clip_from_view(),
            frustum,
            bands,
            offset,
            |region| {
                let node = region.node();
                let blocked = if let Some(worker) = products.workers.get(&node) {
                    Some(if worker.retained {
                        "wider_worker"
                    } else {
                        "worker"
                    })
                } else if let Some(upload) = products.uploads.get(&node) {
                    Some(if upload.retained {
                        "wider_upload"
                    } else {
                        "upload"
                    })
                } else if products.ready.contains_key(&node) {
                    Some("ready")
                } else if products.unavailable.contains(&node) {
                    Some("unavailable")
                } else if products.retry.contains_key(&node) {
                    Some("retry")
                } else if products
                    .residents
                    .contains_key(&(node, region.fingerprint()))
                {
                    Some("resident")
                } else {
                    None
                };
                if let Some(reason) = blocked {
                    debug!(target: "mundus_viewer::forest_visual_prediction", ?node, reason,
                        "coarse prediction candidate blocked");
                }
                blocked.is_none()
            },
        )
    {
        products
            .early
            .prediction
            .as_mut()
            .expect("forecast requires active prediction")
            .issue(node, now, offset.length());
        spawn_product(
            products,
            &regions,
            owner.prepared(),
            scope.request,
            node,
            false,
            true,
        );
        spare -= 1;
    }
    if products.retention.mode == CoarseRetentionMode::Local {
        return;
    }
    let mut submitted = 0;
    for _ in 0..spare.saturating_mul(8) {
        if submitted == spare {
            break;
        }
        let Some(node) = products.retention.next(products.backing_revision, now) else {
            break;
        };
        if products.workers.contains_key(&node) || products.uploads.contains_key(&node) {
            // The pending request can still fail before the next catalogue walk.
            products.retention.revisit_after(now);
            continue;
        }
        if products.ready.contains_key(&node) || products.unavailable.contains(&node) {
            continue;
        }
        if products
            .retry
            .get_mut(&node)
            .is_some_and(|retry| !retry.allows_work(now, &products.account))
        {
            products.retention.revisit_after(now);
            continue;
        }
        let Some(region) = regions.region(node) else {
            continue;
        };
        let retained = products
            .residents
            .contains_key(&(node, region.fingerprint()));
        spawn_product(
            products,
            &regions,
            owner.prepared(),
            scope.request,
            node,
            retained,
            true,
        );
        products.retention.revisit_after(now);
        submitted += 1;
    }
}

fn spawn_product(
    products: &mut VisualForestProducts,
    regions: &Arc<VisualForestCatalogue>,
    prepared: &Arc<PreparedForest>,
    request: HlodRequest,
    node: HlodNode,
    reuse_backing: bool,
    retained: bool,
) {
    let regions = regions.clone();
    let prepared = prepared.clone();
    let account = products.account.clone();
    let authority = products.authority.clone();
    let receipt = retention::track_worker(products, node, retained);
    let worker_receipt = receipt.clone();
    products.workers.insert(
        node,
        Worker {
            authority: authority.clone(),
            retained,
            receipt,
            task: IoTaskPool::get().spawn(async move {
                if !authority.current() {
                    return Ok(Preparation::Deferred(RetryCause::Cooldown));
                }
                let region = regions.region(node).expect("selected catalogue region");
                let result = read_product(
                    ProductRead {
                        node,
                        identity: region.fingerprint(),
                        coverage: Coverage {
                            request,
                            membership: region.membership(),
                        },
                        draws: region.draws().into(),
                        source_rows: region.source_rows(),
                        bytes: region.byte_len(),
                    },
                    || prepared.read_visual(node, region.byte_len()),
                    &account,
                    reuse_backing,
                    worker_receipt.as_deref(),
                    || authority.current(),
                );
                if let Some(receipt) = worker_receipt {
                    receipt.finish(&result);
                }
                result
            }),
        },
    );
}

pub(super) struct ProductRead {
    pub(super) node: HlodNode,
    pub(super) identity: [u8; 32],
    pub(super) coverage: Coverage,
    pub(super) draws: Arc<[usize]>,
    pub(super) source_rows: u32,
    pub(super) bytes: u64,
}

pub(super) fn read_product(
    ProductRead {
        node,
        identity,
        coverage,
        draws,
        source_rows,
        bytes,
    }: ProductRead,
    read: impl FnOnce() -> Result<VisualForestMesh, WorldError>,
    account: &Account,
    retained: bool,
    receipt: Option<&retention::WorkReceipt>,
    current: impl FnOnce() -> bool,
) -> Result<Preparation, WorldError> {
    if retained {
        return Ok(Preparation::Resident {
            coverage,
            identity,
            draws,
            source_rows,
        });
    }
    let host_peak = bytes.saturating_mul(4);
    let Some(mut cpu) = account.reserve_staged(0, host_peak, 0) else {
        return Ok(Preparation::Deferred(RetryCause::Capacity(WorkCharge {
            gpu_bytes: 0,
            host_peak,
        })));
    };
    if let Some(receipt) = receipt {
        receipt.stage(host_peak, 0);
    }
    let started = Instant::now();
    let mesh = read()?;
    if !current() {
        return Ok(Preparation::Deferred(RetryCause::Cooldown));
    }
    if let Some(receipt) = receipt {
        receipt.read(bytes);
    }
    debug!(?node, bytes, elapsed = ?started.elapsed(), "prepared visual forest mesh read");
    let vertices = u32::try_from(mesh.geometry.vertices.len())
        .map_err(|_| WorldError::Invalid("visual forest vertex count exceeds u32".into()))?;
    let index_count = u32::try_from(mesh.geometry.indices.len())
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or_else(|| WorldError::Invalid("invalid visual forest index count".into()))?;
    let bytes = mesh_bytes(vertices, index_count);
    if bytes > host_peak {
        return Err(WorldError::Invalid(
            "visual forest mesh exceeded its CPU lease".into(),
        ));
    }
    let upload_peak = bytes.saturating_mul(2);
    let Some(gpu) = account.reserve_staged(bytes, upload_peak, bytes) else {
        return Ok(Preparation::Deferred(RetryCause::Capacity(WorkCharge {
            gpu_bytes: bytes,
            host_peak: host_peak.saturating_add(upload_peak),
        })));
    };
    if let Some(receipt) = receipt {
        receipt.stage(host_peak.saturating_add(upload_peak), bytes);
    }
    let data = Metadata {
        node,
        origin: mesh.origin,
        bounds: mesh.bounds,
        identity,
        draws,
        source_rows,
        index_count,
        vertices,
    };
    let mesh = render_mesh(mesh);
    cpu.confirm_upload(bytes, 0);
    if let Some(receipt) = receipt {
        receipt.stage(bytes.saturating_add(upload_peak), bytes);
    }
    Ok(Preparation::Ready {
        coverage,
        data,
        mesh,
        cpu,
        gpu,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    #[test]
    fn denied_catalogue_admission_allows_stock_startup_for_its_scope() {
        let mut app = App::new();
        let (account, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                host_limit_bytes: NonZeroU64::new(1),
                ..Default::default()
            },
        );
        let geometry_manifest = mundus_vfs::ResourceFingerprint {
            len: 1,
            digest: [1; 32],
        };
        let catalogue = serde_json::from_value(serde_json::json!({
            "version": 1,
            "geometry_version": mundus_world::hlod::forest_visual::geometry::VISUAL_FOREST_GEOMETRY_VERSION,
            "world": "world",
            "space": "room",
            "placements": { "len": 1, "digest": geometry_manifest.digest },
            "geometry": { "len": 1, "digest": geometry_manifest.digest },
            "regions": []
        }))
        .unwrap();
        let scope = ForestTierScope {
            room: app.world_mut().spawn_empty().id(),
            authority: [2; 32],
            request: HlodRequest {
                source_generation: 1,
                sequence: 1,
            },
            geometry_manifest,
        };
        let mut early = EarlyColors {
            scope: Some(scope),
            ..EarlyColors::default()
        };
        assert!(early.startup_targets(scope).is_none());
        assert!(account.allows_growth());
        let pool = bevy::tasks::TaskPoolBuilder::new().num_threads(1).build();
        early.load = Load::Reading(pool.spawn(async move { load(Arc::new(catalogue), &account) }));
        assert!(early.startup_targets(scope).is_none());
        let Load::Reading(task) = std::mem::replace(&mut early.load, Load::Empty) else {
            unreachable!();
        };
        assert!(block_on(task).unwrap().is_none());
        early.load = Load::Deferred(Instant::now());
        let other = ForestTierScope {
            authority: [3; 32],
            ..scope
        };
        assert!(early.startup_targets(other).is_none());
        assert!(early.startup_targets(scope).is_some_and(HashSet::is_empty));
    }

    #[test]
    fn unavailable_growth_defers_the_index_until_gameplay() {
        let mut app = App::new();
        let limit = NonZeroU64::new(1024).unwrap();
        let (account, _) = crate::memory::install(
            &mut app,
            crate::memory::Settings {
                streaming_limit_bytes: Some(limit),
                ..Default::default()
            },
        );
        let occupy_budget = account.reserve(limit.get()).unwrap();
        assert!(!account.allows_growth());
        let scope = ForestTierScope {
            room: app.world_mut().spawn_empty().id(),
            authority: [2; 32],
            request: HlodRequest {
                source_generation: 1,
                sequence: 1,
            },
            geometry_manifest: mundus_vfs::ResourceFingerprint {
                len: 1,
                digest: [1; 32],
            },
        };
        let mut early = EarlyColors {
            scope: Some(scope),
            ..EarlyColors::default()
        };
        let now = Instant::now();
        early.request_load(now, StreamingPhase::InitialLoading, &account, || {
            panic!("index work must not spawn without growth")
        });
        assert!(early.startup_targets(scope).is_some_and(HashSet::is_empty));

        drop(occupy_budget);
        assert!(account.allows_growth());
        let later = now + Duration::from_secs(1);
        early.request_load(later, StreamingPhase::InitialLoading, &account, || {
            panic!("the same startup keeps the stock fallback until presentation")
        });
        let mut retried = false;
        early.request_load(later, StreamingPhase::Gameplay, &account, || {
            retried = true;
            None
        });
        assert!(retried);
    }

    #[test]
    fn nearby_eligible_product_leads_unrelated_coarser_work() {
        let far = HlodNode::new(HlodLevel::Cell1024, [3, 0]).unwrap();
        let near = HlodNode::new(HlodLevel::Cell512, [2, 1]).unwrap();
        let redundant = near.children().unwrap()[0];
        let mut candidates = vec![
            candidate(far, 4500.0, 0, 0.0),
            candidate(redundant, 2100.0, 0, 0.0),
            candidate(near, 2200.0, 0, 0.0),
        ];
        let mut selected = HashSet::new();
        rank_frontier(&mut candidates, &mut selected);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.node)
                .collect::<Vec<_>>(),
            vec![near, far]
        );
        assert!(!selected.contains(&redundant));
    }
    #[test]
    fn useful_primary_cohorts_lead_pages_that_still_need_stock() {
        let near_mandatory = HlodNode::new(HlodLevel::Cell256, [3, 0]).unwrap();
        let off_center = HlodNode::new(HlodLevel::Cell512, [3, 1]).unwrap();
        let centered = HlodNode::new(HlodLevel::Cell512, [3, 2]).unwrap();
        let centered_small = HlodNode::new(HlodLevel::Cell512, [3, 3]).unwrap();
        let mut candidates = vec![
            candidate(near_mandatory, 650.0, 0, 0.0),
            candidate(off_center, 1800.0, 2400, 0.9),
            candidate(centered, 2200.0, 1200, 0.01),
            candidate(centered_small, 2100.0, 80, 0.01),
        ];
        let mut selected = HashSet::new();
        rank_frontier(&mut candidates, &mut selected);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.node)
                .collect::<Vec<_>>(),
            vec![centered, centered_small, off_center, near_mandatory],
        );
    }

    #[test]
    fn regions_that_both_cover_the_view_center_rank_by_avoidable_rows() {
        let small = HlodNode::new(HlodLevel::Cell256, [1, 0]).unwrap();
        let useful = HlodNode::new(HlodLevel::Cell512, [2, 0]).unwrap();
        let small_distance = center_distance(
            Mat4::IDENTITY,
            Bounds {
                min: [-0.03, -0.03, 0.0],
                max: [0.03, 0.03, 0.5],
            },
        );
        let useful_distance = center_distance(
            Mat4::IDENTITY,
            Bounds {
                min: [-0.02, -0.10, 0.0],
                max: [0.40, 0.40, 0.5],
            },
        );
        let mut candidates = vec![
            candidate(small, 1600.0, 4, small_distance),
            candidate(useful, 2100.0, 4900, useful_distance),
        ];
        rank_frontier(&mut candidates, &mut HashSet::new());
        assert_eq!(candidates[0].node, useful);
        assert_eq!(
            center_distance(
                Mat4::IDENTITY,
                Bounds {
                    min: [0.5, -0.1, 0.0],
                    max: [0.7, 0.1, 0.5],
                }
            ),
            0.25
        );
    }

    fn candidate(
        node: HlodNode,
        distance: f64,
        avoidable_rows: u64,
        center_distance: f32,
    ) -> Candidate {
        Candidate {
            node,
            distance: HlodDistance::from_meters(distance).unwrap(),
            avoidable_rows,
            center_distance,
        }
    }
}
