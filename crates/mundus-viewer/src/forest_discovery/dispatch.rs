//! Color eyes and their directional cascades share one forest preparation window.

use std::collections::BTreeSet;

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

pub(crate) fn install(app: &mut App) {
    app.add_systems(
        PostUpdate,
        dispatch
            .after(CameraUpdateSystems)
            .after(VisibilitySystems::UpdateFrusta)
            .after(update_directional_light_frusta),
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

#[derive(Clone, Copy, PartialEq)]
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
}

impl PartialEq for View {
    fn eq(&self, other: &Self) -> bool {
        self.eye == other.eye
            && self.position == other.position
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
        let (eye, (camera, target, pose, frustum), receiver) = self.main.single().ok()?;
        if !camera.is_active
            || !matches!(target.normalize(Some(window)), Some(NormalizedRenderTarget::Window(target)) if target.entity() == window)
            || camera.physical_viewport_size()?.min_element() == 0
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
        let mirror = (|| {
            let recipe = mirror?.forest_capture()?;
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
                || capture.0 != link
                || target.as_image()?.id() != link.mirror_target
                || camera.viewport.is_some()
                || camera.physical_viewport_size()? != recipe.size
                || pose.to_matrix() != GlobalTransform::from(recipe.pose).to_matrix()
                || camera.clip_from_view() != recipe.projection.get_clip_from_view()
            {
                return None;
            }
            Some(View::new(Eye::Mirror(link), pose, frustum))
        })();
        let directional = if directional {
            self.directional(scope.room, [Some(main), mirror])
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
    cameras: Cameras,
    mut local: Local<Dispatch>,
) {
    let state = &mut *local;
    let Some(scope) = owner.request_scope(&stream) else {
        *state = Dispatch::default();
        return;
    };
    if state.scope.as_ref().is_none_or(|old| !old.same(&scope)) {
        *state = Dispatch {
            scope: Some(scope.clone()),
            ..default()
        };
    }
    let views = (scope.source.space().id == pilot.space)
        .then(|| cameras.current(mirror.as_deref(), &scope, runtime.is_some()))
        .flatten();
    let Some(views) = views else {
        state.sampled = None;
        state.sweep = None;
        state.staged = None;
        state.previous.iter_mut().for_each(BTreeSet::clear);
        if !state.submitted.is_empty() && owner.set_requests(&stream, &scope, []).is_some() {
            state.submitted.clear();
        }
        return;
    };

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
    );
    if requests == state.submitted {
        return;
    }
    if let Some(admitted) = owner.set_requests(&stream, &scope, requests.iter().copied()) {
        let [main, mirror, directional @ ..] = &staged.scans;
        debug!(room = ?scope.room,
            main_visits = main.visits, main_candidates = main.candidates.len(), main_cap = ?main.cap,
            mirror_visits = mirror.visits, mirror_candidates = mirror.candidates.len(), mirror_cap = ?mirror.cap,
            directional_visits = directional.iter().map(|scan| scan.visits).sum::<usize>(),
            directional_candidates = directional.iter().map(|scan| scan.candidates.len()).sum::<usize>(),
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

fn union_views(scans: &[Scan], retained: &[HlodNode], grant: usize) -> Vec<ForestTierRequest> {
    use ForestDiscoveryIntent::{Current, Near, Prefetch};
    use HlodLevel::{Cell256, Cell512, Cell1024};

    let mut offers = Vec::new();
    let mut seen = BTreeSet::new();
    let mut offer = |candidate: &Candidate| {
        if offers.len() == grant || !seen.insert(candidate.request.node) {
            return false;
        }
        offers.push(candidate.request);
        true
    };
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
    // The worker only examines one grant-sized prefix. Interleave levels so
    // an unaffordable second wide closure does not crowd finer work out of it.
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
    offers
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
            union_views(&scans, &[retained.request.node], 3),
            [retained.request, main.request, mirror.request]
        );
        assert_eq!(
            union_views(&scans, &[retained.request.node], 6),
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

        let offers = union_views(&scans, &[], 32);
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
    fn directional_scan_keeps_casters_before_the_light_near_plane() {
        let light = GlobalTransform::from(
            Transform::IDENTITY.looking_to(Vec3::new(0.0, -0.087, -1.0), Vec3::Y),
        );
        let projection = OrthographicProjection {
            near: 1.0,
            far: 100.0,
            ..OrthographicProjection::default_3d()
        };
        let frustum = projection.compute_frustum(&light);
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
