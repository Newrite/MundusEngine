//! Color eyes and their directional cascades share one forest preparation window.

use std::collections::{BTreeMap, BTreeSet};

use bevy::{
    camera::{
        CameraProjection, CameraUpdateSystems, NormalizedRenderTarget, RenderTarget,
        primitives::{Aabb, CascadesFrusta, Frustum},
        visibility::{ViewVisibility, VisibilitySystems},
    },
    ecs::system::SystemParam,
    light::{Cascades, update_directional_light_frusta},
    math::Affine3A,
    pbr::{PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver, WaterEyeTarget},
    prelude::*,
    tasks::{AsyncComputeTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
use mundus_world::{
    Bounds, WorldError,
    hlod::{
        HlodLevel, HlodNode,
        selection::{HlodCoverage, HlodDistance},
    },
};

use super::{ForestDiscovery, ForestDiscoveryBudget, ForestDiscoveryCursor, ForestDiscoveryIntent};
use crate::{
    Pilot,
    config::ExteriorView,
    environment::AuthoredShadows,
    forest_tier_startup::{
        ForestTierIntent, ForestTierRequest, ForestTierRequestScope, ForestTierStartup,
    },
    forest_view::runtime::ForestRuntime,
    render::{MainEye, water::Mirror},
    stream::Stream,
};

// A sweep freezes the view for a short series of bounded cursor advances. A
// moving view gets a fresh snapshot after this sweep completes or reaches its cap.
const UPDATES_PER_SWEEP: usize = 4;
const VISITS_PER_NODE_PER_UPDATE: usize = 4;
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
}

#[derive(Default)]
struct Dispatch {
    scope: Option<ForestTierRequestScope>,
    index: Index,
    sampled: Option<Views>,
    sweep: Option<Sweep>,
    previous: [BTreeSet<HlodNode>; VIEW_COUNT],
    staged: Option<Sweep>,
    submitted: Vec<ForestTierRequest>,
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
}

impl PartialEq for View {
    fn eq(&self, other: &Self) -> bool {
        self.eye == other.eye
            && self.position == other.position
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
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DirectionalForestPass {
    pub(crate) eye: Entity,
    pub(crate) sun: Entity,
    pub(crate) cascade: u32,
    mirror_revision: Option<u64>,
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
struct Cameras<'w, 's> {
    window: Query<'w, 's, Entity, With<PrimaryWindow>>,
    main: Query<
        'w,
        's,
        (
            Entity,
            CameraView<'static>,
            Option<&'static PlanarWaterReceiver>,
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
            &'static ViewVisibility,
            &'static Cascades,
            &'static CascadesFrusta,
        ),
        With<AuthoredShadows>,
    >,
}

impl Cameras<'_, '_> {
    fn current(
        &self,
        mirror: Option<&Mirror>,
        scope: &ForestTierRequestScope,
        directional: bool,
    ) -> Option<Views> {
        let window = self.window.single().ok()?;
        let (eye, (main_camera, target, pose, frustum), receiver) = self.main.single().ok()?;
        if !main_camera.is_active
            || !matches!(target.normalize(Some(window)), Some(NormalizedRenderTarget::Window(target)) if target.entity() == window)
            || main_camera.physical_viewport_size()?.min_element() == 0
            || !pose.translation().is_finite()
        {
            return None;
        }
        let main = View::new(
            Eye::Main {
                camera: eye,
                window,
            },
            pose,
            frustum,
        );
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
                || recipe.root != scope.room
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
            self.directional(scope.room, [Some(main), capture.map(|(view, _)| view)])
        } else {
            [None; VIEW_COUNT - COLOR_VIEWS]
        };
        Some(Views {
            main,
            mirror,
            directional,
        })
    }

    fn directional(
        &self,
        room: Entity,
        views: [Option<View>; COLOR_VIEWS],
    ) -> [Option<View>; VIEW_COUNT - COLOR_VIEWS] {
        let mut suns = self.suns.iter().filter(|(_, parent, light, visible, ..)| {
            parent.parent() == room && light.shadow_maps_enabled && visible.get()
        });
        let (Some((light, _, _, _, cascades, frusta)), None) = (suns.next(), suns.next()) else {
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
            })
        })
    }
}

fn dispatch(
    mut owner: ResMut<ForestTierStartup>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    mirror: Option<Res<Mirror>>,
    runtime: Option<Res<ForestRuntime>>,
    exterior: Option<Res<ExteriorView>>,
    mut directional: ResMut<DirectionalForestViews>,
    cameras: Cameras,
    mut local: Local<Dispatch>,
) {
    let state = &mut *local;
    let Some(scope) = owner.request_scope(&stream) else {
        *state = Dispatch::default();
        *directional = DirectionalForestViews::default();
        return;
    };
    if state.scope.as_ref().is_none_or(|old| !old.same(&scope)) {
        *state = Dispatch {
            scope: Some(scope.clone()),
            ..default()
        };
    }
    let directional_enabled = runtime.is_some()
        && exterior
            .as_ref()
            .and_then(|exterior| exterior.shadows)
            .and_then(|shadows| shadows.forest_hlod)
            .is_some();
    let views = (scope.source.space().id == pilot.space)
        .then(|| cameras.current(mirror.as_deref(), &scope, directional_enabled))
        .flatten();
    let Some(views) = views else {
        *directional = DirectionalForestViews::default();
        state.sampled = None;
        state.sweep = None;
        state.staged = None;
        state.previous.iter_mut().for_each(BTreeSet::clear);
        if !state.submitted.is_empty() && owner.set_requests(&stream, &scope, []).is_some() {
            state.submitted.clear();
        }
        return;
    };
    if directional_enabled {
        directional.scope = Some(scope.clone());
        directional.views = views.directional;
    } else if directional.scope.is_some() {
        *directional = DirectionalForestViews::default();
    }

    if matches!(state.index, Index::Idle) {
        let Some(bands) = owner.request_distance_bands(&stream) else {
            return;
        };
        let bases = owner.request_placement_bases().clone();
        let source = scope.source.clone();
        let authority = scope.authority;
        let request = scope.request;
        state.index = Index::Building(AsyncComputeTaskPool::get().spawn(async move {
            ForestDiscovery::build(&source, &bases, bands, authority, request)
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
    let grant = owner.request_max_nodes();
    if let Err(error) = advance(
        &mut state.sampled,
        &mut state.sweep,
        &mut state.previous,
        &mut state.staged,
        index,
        views,
        grant,
    ) {
        warn!(room = ?scope.room, %error, "forest discovery view rejected");
        state.sweep = None;
        state.sampled = Some(views);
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
    let Some(mut staged) = state.staged.take() else {
        return;
    };
    staged.retain_views(views);
    let retained = owner.current_window(&stream);
    let requests = union_views(
        &staged.scans,
        retained.as_ref().map_or(&[], |window| window.roots()),
        grant,
        |node| owner.request_dependencies(node),
    );
    if requests == state.submitted {
        return;
    }
    if let Some(admitted) = owner.set_requests(&stream, &scope, requests.iter().copied()) {
        let [main, mirror, directional @ ..] = &staged.scans;
        debug!(room = ?scope.room,
            main_visits = main.visits, main_candidates = main.candidates.len(), main_cap = ?main.cap,
            mirror_visits = mirror.visits, mirror_candidates = mirror.candidates.len(), mirror_cap = ?mirror.cap,
            directional = ?staged.views.directional.iter().zip(directional).filter_map(|(view, scan)| {
                Some((view.as_ref()?.eye, scan.visits, scan.candidates.len(), scan.cap.as_ref()))
            }).collect::<Vec<_>>(),
            directional_current_roots = ?staged.views.directional.iter().zip(directional).filter_map(|(view, scan)| {
                let current = requests.iter().filter(|request| {
                    request.intent == ForestTierIntent::Current
                        && scan.candidates.iter().any(|candidate| candidate.request == **request)
                }).count();
                Some((view.as_ref()?.eye, current))
            }).collect::<Vec<_>>(),
            offered = requests.len(), admitted, node_grant = grant,
            "forest discovery submitted shared view requests");
        state.submitted = requests;
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    request: ForestTierRequest,
    intent: ForestDiscoveryIntent,
    distance: HlodDistance,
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
    fn advance(
        &mut self,
        index: &ForestDiscovery,
        view: View,
        previous: &BTreeSet<HlodNode>,
        grant: usize,
    ) -> Result<(), WorldError> {
        if self.done {
            return Ok(());
        }
        let max_candidates = grant.saturating_mul(UPDATES_PER_SWEEP);
        let report = index.query(
            &mut self.cursor,
            view.position,
            ForestDiscoveryBudget {
                max_visits: grant.saturating_mul(VISITS_PER_NODE_PER_UPDATE),
                max_candidates: max_candidates - self.candidates.len(),
            },
            |bounds| view.visible(bounds),
            |node| {
                if previous.contains(&node) {
                    HlodCoverage::Proxy
                } else {
                    HlodCoverage::Source
                }
            },
            |candidate| {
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
                });
                true
            },
        )?;
        self.visits = self.visits.saturating_add(report.visited);
        self.updates += 1;
        if report.truncated {
            self.cap = if self.candidates.len() == max_candidates {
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
}

fn advance(
    sampled: &mut Option<Views>,
    sweep: &mut Option<Sweep>,
    previous: &mut [BTreeSet<HlodNode>; VIEW_COUNT],
    staged: &mut Option<Sweep>,
    index: &ForestDiscovery,
    views: Views,
    grant: usize,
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
    for (slot, view) in slots.into_iter().enumerate() {
        let Some(view) = view else { continue };
        let previous = prior[slot]
            .filter(|old| old.eye == view.eye)
            .map_or(&empty, |_| &previous[slot]);
        let scan = &mut active.scans[slot];
        scan.advance(index, view, previous, grant)?;
        done &= scan.done;
    }
    if done {
        let result = sweep.take().expect("active discovery sweep");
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

fn union_views(
    scans: &[Scan],
    retained: &[HlodNode],
    grant: usize,
    mut dependencies: impl FnMut(HlodNode) -> Option<Vec<HlodNode>>,
) -> Vec<ForestTierRequest> {
    let (color, directional) = scans.split_at(scans.len().min(COLOR_VIEWS));
    let active: Vec<_> = directional
        .iter()
        .filter(|scan| {
            scan.candidates
                .iter()
                .any(|c| c.request.intent == ForestTierIntent::Current)
        })
        .collect();
    if active.is_empty() {
        let mut offers = Vec::new();
        let mut seen = BTreeSet::new();
        extend_views(scans, retained, true, |candidate| {
            if offers.len() == grant || !seen.insert(candidate.request.node) {
                return false;
            }
            offers.push(candidate.request);
            true
        });
        return offers;
    }

    // A root can own up to 21 units of this grant. Reserve the actual
    // dependencies for current views before spending the shared remainder.
    let mut window = DependencyWindow::default();
    extend_views(color, retained, false, |candidate| {
        window.offer(candidate.request, grant.div_ceil(2), &mut dependencies)
    });
    let views = active.len();
    for (index, scan) in active.into_iter().enumerate() {
        let used = window.nodes.len();
        let limit = used + (grant - used).div_ceil(views - index);
        extend_views(std::slice::from_ref(scan), retained, false, |candidate| {
            window.offer(candidate.request, limit, &mut dependencies)
        });
    }
    extend_views(scans, retained, true, |candidate| {
        window.offer(candidate.request, grant, &mut dependencies)
    });
    window.offers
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
    include_prefetch: bool,
    mut offer: impl FnMut(&Candidate) -> bool,
) {
    use ForestDiscoveryIntent::{Current, Near, Prefetch};
    use HlodLevel::{Cell256, Cell512, Cell1024};

    // Reserve the closest still-requested published root per eye before trying a
    // large new dependency closure. A pending window finishes before this swap.
    for scan in scans {
        if let Some(candidate) = scan
            .candidates
            .iter()
            .filter(|candidate| {
                candidate.request.intent == ForestTierIntent::Current
                    && retained.binary_search(&candidate.request.node).is_ok()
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
    for bands in [&current[..], &prefetch[..]]
        .into_iter()
        .take(1 + usize::from(include_prefetch))
    {
        let mut ranked = bands
            .iter()
            .flat_map(|&(intent, level)| {
                scans.iter().map(move |scan| {
                    let mut ordered = scan
                        .candidates
                        .iter()
                        .filter(|candidate| {
                            candidate.intent == intent && candidate.request.node.level() == level
                        })
                        .collect::<Vec<_>>();
                    ordered.sort_unstable_by(|left, right| distance_order(left, right));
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
        }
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
            union_views(&scans, &[retained.request.node], 3, |_| unreachable!(
                "color only"
            )),
            [retained.request, main.request, mirror.request]
        );
        assert_eq!(
            union_views(&scans, &[retained.request.node], 6, |_| unreachable!(
                "color only"
            )),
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

        let offers = union_views(&scans, &[], 32, |_| unreachable!("color only"));
        assert_eq!(offers.len(), 32);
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
    fn dependency_grants_reserve_current_work_for_color_and_both_shadow_cascades() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let grant = policy.max_nodes();
        let wide_color = candidate(Cell1024, 0, Current, 4100.);
        let color = (20..60).map(|x| candidate(Cell256, x, Current, 700. + x as f64));
        let wide_c2 = candidate(Cell1024, 30, Current, 4200.);
        let c2 = candidate(Cell512, 120, Current, 1800.);
        let c3 = candidate(Cell512, 121, Current, 2300.);
        let scans = [
            Scan {
                candidates: std::iter::once(wide_color).chain(color).collect(),
                ..default()
            },
            Scan::default(),
            Scan {
                candidates: vec![wide_c2, c2],
                ..default()
            },
            Scan {
                candidates: vec![c3],
                ..default()
            },
        ];
        let offered = union_views(&scans, &[], grant, |node| {
            policy.dependency_window([node]).ok()
        });
        assert!(offered.contains(&c2.request) && offered.contains(&c3.request));
        assert!(
            offered
                .iter()
                .any(|r| scans[0].candidates.iter().any(|c| c.request == *r))
        );
        assert!(!offered.contains(&wide_color.request));
        let dependencies = policy
            .dependency_window(offered.iter().map(|request| request.node))
            .unwrap();
        assert_eq!(dependencies.len(), grant);
    }

    #[test]
    fn shared_remainder_can_admit_a_wide_root_and_deduplicates_nested_coverage() {
        let policy = mundus_cook::hlod::forest_tiers::ForestTierPolicy::from_bytes(include_bytes!(
            "../../../../data/coastal-forest-tiers/settings/forest-tiers.json"
        ))
        .unwrap();
        let wide = candidate(Cell1024, 0, Current, 4100.);
        let leaf = candidate(Cell256, 0, Current, 700.);
        let scans = [
            Scan {
                candidates: vec![wide, leaf],
                ..default()
            },
            Scan::default(),
            Scan {
                candidates: vec![wide],
                ..default()
            },
            Scan {
                candidates: vec![wide, leaf],
                ..default()
            },
        ];
        let offered = union_views(&scans, &[], 21, |node| {
            policy.dependency_window([node]).ok()
        });
        assert_eq!(offered, [leaf.request, wide.request]);
        assert_eq!(
            policy
                .dependency_window(offered.iter().map(|request| request.node))
                .unwrap()
                .len(),
            21
        );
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
                1,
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
