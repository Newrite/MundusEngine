//! Optional CPU shadow visibility scopes for directional-light cascades.

use bevy_camera::{
    primitives::{Aabb, CascadesFrusta, Frustum},
    visibility::{
        InheritedVisibility, NoCpuCulling, NoFrustumCulling, RenderLayers, SetViewVisibility, VisibilityRange,
        VisibleEntityRanges, VisibleMeshEntities,
    },
};
use bevy_ecs::{
    change_detection::{DetectChanges, Tick},
    entity::{EntityHashMap, EntityHashSet},
    prelude::*,
    system::SystemParam,
};
use bevy_math::{Affine3A, Vec3A};
use bevy_mesh::Mesh3d;
use bevy_shape::ViewFrustum;
use bevy_transform::components::GlobalTransform;
use bevy_utils::Parallel;
use core::mem;
use std::{collections::BTreeMap, sync::Arc};

use crate::{
    DirectionalLight, NotShadowCaster,
    shadow_spatial::{
        DirectionalCut, DirectionalRegionalCasters, PairedDirectionalFrusta, RegionalShadowPage,
        ShadowCasterCuts, ShadowCasterPage, ShadowPageCasters, SpatialPages,
    },
};

/// A stock directional shadow caster belonging to an aggregate scope entity.
/// This relationship does not change its ordinary ECS hierarchy.
#[derive(Component)]
#[relationship(relationship_target = DirectionalShadowCandidates)]
pub struct DirectionalShadowCandidateOf(pub Entity);

/// Current stock casters of a scope, maintained by the ECS relationship.
#[derive(Component)]
#[relationship_target(relationship = DirectionalShadowCandidateOf)]
pub struct DirectionalShadowCandidates(EntityHashSet);

/// A physical camera and directional light pair.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DirectionalShadowView {
    /// Main-world camera entity.
    pub camera: Entity,
    /// Main-world directional-light entity.
    pub light: Entity,
}

/// A rigid placement draw warming its color pipelines with `NoFrustumCulling`.
/// The named directional view specializes the draw without forcing it into the cascade.
#[derive(Component)]
pub struct DirectionalShadowWarmup(pub DirectionalShadowView);

impl DirectionalShadowWarmup {
    pub(super) fn culls(
        &self,
        view: DirectionalShadowView,
        bounds: &Aabb,
        transform: &GlobalTransform,
    ) -> bool {
        self.0 == view
            && transform.affine() == Affine3A::IDENTITY
            && bounds.center.is_finite()
            && bounds.half_extents.is_finite()
            && bounds.half_extents.min_element() >= 0.0
    }
}

/// Retained ordinary residuals for an exact scope membership revision.
/// Obtain it from [`DirectionalShadowScopeReader::prepare`].
#[derive(Clone)]
pub struct DirectionalShadowScope {
    root: Entity,
    changed: Tick,
    member_count: usize,
    cascade_count: usize,
    residuals: Arc<BTreeMap<usize, Arc<[Entity]>>>,
    replay: Option<Arc<VisibleBounds>>,
}

// A positive stock frustum result for the exact geometry. Other stock eligibility
// predicates (including layers, visibility range and parent visibility) stay live.
struct VisibleBounds {
    view: DirectionalShadowView,
    proof: BoundsProof,
    sources: EntityHashMap<(Aabb, Affine3A)>,
}

enum BoundsProof {
    Exact {
        cascade: usize,
        frustum: Frustum,
    },
    Enclosed {
        cascades: Box<[usize]>,
        bounds: Aabb,
    },
}

impl BoundsProof {
    fn matches_view(&self, frusta: &[Frustum]) -> bool {
        match self {
            Self::Exact { cascade, frustum } => {
                frusta.get(*cascade).is_some_and(|f| f.0 == frustum.0)
            }
            Self::Enclosed { .. } => true,
        }
    }

    fn accepts(
        &self,
        cascade: usize,
        frustum: &Frustum,
        stats: &mut DirectionalShadowScopeStats,
    ) -> bool {
        match self {
            Self::Exact { cascade: held, .. } => *held == cascade,
            Self::Enclosed { cascades, bounds } => {
                if cascades.binary_search(&cascade).is_err() {
                    return false;
                }
                stats.aggregate_tests += 1;
                frustum.half_spaces.iter().enumerate().all(|(i, plane)| {
                    i == ViewFrustum::NEAR_PLANE_IDX || bounds.is_in_half_space_identity(plane)
                })
            }
        }
    }
}

/// Authenticates residuals against the current ECS scope membership.
#[derive(SystemParam)]
pub struct DirectionalShadowScopeReader<'w, 's> {
    scopes: Query<'w, 's, Ref<'static, DirectionalShadowCandidates>>,
    lights: Query<'w, 's, &'static CascadesFrusta, With<DirectionalLight>>,
    geometry: Query<
        'w,
        's,
        (&'static Aabb, &'static GlobalTransform),
        (CasterFilter, Without<NoFrustumCulling>),
    >,
}

impl DirectionalShadowScopeReader<'_, '_> {
    /// Prepare the ordinary residuals of authorized replacement cascades.
    /// An empty list expressly replaces the entire scope for that cascade.
    /// Missing cascades use the scope's stock originals. Input indices must be
    /// unique and in range. Lists must be sorted and unique. Their total length
    /// must fit `candidate_limit`.
    pub fn prepare(
        &self,
        root: Entity,
        cascade_count: usize,
        mut candidate_limit: usize,
        residuals: impl IntoIterator<Item = (usize, Arc<[Entity]>)>,
    ) -> Option<DirectionalShadowScope> {
        let members = self.scopes.get(root).ok()?;
        let mut retained = BTreeMap::new();
        for (cascade, ids) in residuals {
            candidate_limit = candidate_limit.checked_sub(ids.len())?;
            if cascade >= cascade_count
                || !ids.windows(2).all(|pair| pair[0] < pair[1])
                || !ids.iter().all(|id| members.0.contains(id))
                || retained.insert(cascade, ids).is_some()
            {
                return None;
            }
        }
        Some(DirectionalShadowScope {
            root,
            changed: members.last_changed(),
            member_count: members.0.len(),
            cascade_count,
            residuals: Arc::new(retained),
            replay: None,
        })
    }

    /// Capture only a complete, bounded roster of stock casters currently inside
    /// this cascade. The caller supplies sorted, unique IDs and its row grant.
    /// A later caster edit runs the exact ordinary test for that caster.
    pub fn prepare_visible_replay(
        &self,
        root: Entity,
        view: DirectionalShadowView,
        cascade: usize,
        ids: &[Entity],
        limit: usize,
    ) -> Option<DirectionalShadowScope> {
        let members = self.scopes.get(root).ok()?;
        let frusta = self.lights.get(view.light).ok()?.frusta.get(&view.camera)?;
        let frustum = *frusta.get(cascade)?;
        if ids.is_empty()
            || ids.len() > limit
            || ids.len() != members.0.len()
            || !ids.windows(2).all(|w| w[0] < w[1])
        {
            return None;
        }
        let mut sources = EntityHashMap::with_capacity(ids.len());
        for &id in ids {
            if !members.0.contains(&id) {
                return None;
            }
            let (aabb, transform) = self.geometry.get(id).ok()?;
            let affine = transform.affine();
            if !frustum.intersects_obb(aabb, &affine, false, true) {
                return None;
            }
            sources.insert(id, (*aabb, affine));
        }
        let mut scope = self.prepare(root, frusta.len(), 0, [])?;
        scope.replay = Some(Arc::new(VisibleBounds {
            view,
            proof: BoundsProof::Exact { cascade, frustum },
            sources,
        }));
        Some(scope)
    }

    /// Build an aggregate positive visibility proof for immutable world-space
    /// stock casters. Each frame performs one aggregate test per chosen cascade.
    /// A changed source falls back to its exact ordinary test in that frame.
    pub fn prepare_enclosed_replay(
        &self,
        root: Entity,
        view: DirectionalShadowView,
        cascades: Box<[usize]>,
        ids: &[Entity],
        limit: usize,
    ) -> Option<DirectionalShadowScope> {
        let members = self.scopes.get(root).ok()?;
        let frusta = self.lights.get(view.light).ok()?.frusta.get(&view.camera)?;
        if ids.is_empty()
            || ids.len() > limit
            || ids.len() != members.0.len()
            || !ids.windows(2).all(|w| w[0] < w[1])
            || cascades.is_empty()
            || !cascades.windows(2).all(|w| w[0] < w[1])
            || cascades[cascades.len() - 1] >= frusta.len()
        {
            return None;
        }
        let mut sources = EntityHashMap::with_capacity(ids.len());
        let mut lo = Vec3A::splat(f32::INFINITY);
        let mut hi = Vec3A::splat(f32::NEG_INFINITY);
        for &id in ids {
            let (aabb, transform) = self.geometry.get(id).ok()?;
            let affine = transform.affine();
            if !members.0.contains(&id)
                || affine != Affine3A::IDENTITY
                || !aabb.center.is_finite()
                || !aabb.half_extents.is_finite()
                || aabb.half_extents.min_element() < 0.0
            {
                return None;
            }
            lo = lo.min(aabb.min());
            hi = hi.max(aabb.max());
            sources.insert(id, (*aabb, affine));
        }
        // Keep the enclosing box conservative through f32 center, extent and
        // half-space rounding, including relatively large world coordinates.
        let padding = lo.abs().max(hi.abs()).max(Vec3A::ONE) * (8.0 * f32::EPSILON);
        let bounds = Aabb::from_min_max((lo - padding).into(), (hi + padding).into());
        if !bounds.center.is_finite() || !bounds.half_extents.is_finite() {
            return None;
        }
        let mut scope = self.prepare(root, frusta.len(), 0, [])?;
        scope.replay = Some(Arc::new(VisibleBounds {
            view,
            proof: BoundsProof::Enclosed { cascades, bounds },
            sources,
        }));
        Some(scope)
    }

    /// Publish a prepared scope for the current physical view and its exact
    /// cascade frusta. The caller owns replacement coverage and aggregate
    /// bounds. When supplied, the bounds must enclose every bounded caster in
    /// the scope. The most recent publication for the root and view wins.
    pub fn publish(
        &self,
        selections: &mut DirectionalShadowCandidateScopes,
        view: DirectionalShadowView,
        scope: &DirectionalShadowScope,
        bounds: Option<Aabb>,
    ) -> bool {
        let Ok(members) = self.scopes.get(scope.root) else {
            return false;
        };
        let Some(frusta) = self
            .lights
            .get(view.light)
            .ok()
            .and_then(|light| light.frusta.get(&view.camera))
        else {
            return false;
        };
        if frusta.len() != scope.cascade_count
            || !scope.matches(&members)
            || scope.replay.as_ref().is_some_and(|r| {
                r.view != view || !r.proof.matches_view(frusta) || bounds.is_some()
            })
        {
            return false;
        }
        let bounds = bounds.filter(|bound| {
            bound.center.is_finite()
                && bound.half_extents.is_finite()
                && bound.half_extents.min_element() >= 0.
        });
        selections.pending.entry(view).or_default().insert(
            scope.root,
            Publication {
                scope: scope.clone(),
                bounds,
                frusta: frusta.clone(),
            },
        );
        true
    }
}

impl DirectionalShadowScope {
    fn matches(&self, members: &Ref<DirectionalShadowCandidates>) -> bool {
        members.last_changed() == self.changed && members.0.len() == self.member_count
    }
}

struct Publication {
    scope: DirectionalShadowScope,
    bounds: Option<Aabb>,
    frusta: Vec<Frustum>,
}

/// Per-pass opt-in directional shadow candidate publications and diagnostics.
///
/// Publish in `PostUpdate` after [`crate::SimulationLightSystems::UpdateLightFrusta`]
/// and before [`crate::check_dir_light_mesh_visibility`]. The check consumes
/// publications once. The owner publishes current replacement coverage and
/// world-space aggregate bounds enclosing every bounded caster in the scope.
/// Pass no bounds when that proof is unavailable. Ordinary camera, point, and
/// spot-light visibility continue independently.
#[derive(Resource, Default)]
pub struct DirectionalShadowCandidateScopes {
    pending: BTreeMap<DirectionalShadowView, EntityHashMap<Publication>>,
    stats: BTreeMap<DirectionalShadowView, DirectionalShadowScopeStats>,
}

impl DirectionalShadowCandidateScopes {
    /// Work recorded for the view in the most recent scoped check.
    pub fn stats(&self, view: DirectionalShadowView) -> Option<&DirectionalShadowScopeStats> {
        self.stats.get(&view)
    }
}

/// CPU candidate work recorded per physical camera/light pair.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DirectionalShadowScopeStats {
    /// The two logical visibility lists were collected in one traversal. Physical work
    /// is charged to the first canonical eye and is zero on its companion.
    pub paired: bool,
    /// Traversal plus list publication time, sampled only when the visibility census is enabled.
    pub traversal_us: u64,
    /// OBB results reused for the second logical eye in the same traversal.
    pub paired_frustum_reuses: usize,
    /// Rows visited by the unmanaged and stock-exception query.
    pub stock_visits: usize,
    /// Nonempty page rosters selected by the hierarchy.
    pub spatial_hit_pages: usize,
    /// Nonempty page rosters visited because the room has no current cut.
    pub spatial_fallback_pages: usize,
    /// Page member IDs looked up, including stock exceptions on a visited page.
    pub spatial_member_visits: usize,
    /// Surviving indexed members tested against their physical cascade receivers.
    pub receiver_tests: usize,
    /// Caster/cascade jobs removed before ordinary geometry visibility testing.
    pub receiver_rejected: usize,
    /// Indexed C3 stock groups handed off to ready regional depth.
    pub regional_deferred_groups: usize,
    /// Indexed members covered by a whole-page receiver proof.
    pub receiver_interior_members: usize,
    /// Aggregate-cascade tests before selecting lists.
    pub aggregate_tests: usize,
    /// Stock scope IDs visited once for all unresolved cascades.
    pub original_visits: usize,
    /// Residual IDs visited in the published cascade lists.
    pub residual_visits: usize,
    /// Entity frustum tests in the scoped check.
    pub frustum_tests: usize,
    /// Covered stock bounds checked against the held cascade witness.
    pub replay_bounds_checks: usize,
    /// Exact stock intersection tests avoided in that cascade.
    pub replay_frustum_hits: usize,
    /// Changed covered bounds sent to the ordinary intersection test.
    pub replay_frustum_misses: usize,
}

type Caster<'w> = (
    Entity,
    &'w InheritedVisibility,
    Option<&'w RenderLayers>,
    Option<&'w Aabb>,
    Option<&'w GlobalTransform>,
    bool,
    bool,
    Option<&'w DirectionalShadowCandidateOf>,
    Option<&'w DirectionalShadowWarmup>,
);

type CasterData = (
    Entity,
    &'static InheritedVisibility,
    Option<&'static RenderLayers>,
    Option<&'static Aabb>,
    Option<&'static GlobalTransform>,
    Has<VisibilityRange>,
    Has<NoFrustumCulling>,
    Option<&'static DirectionalShadowCandidateOf>,
    Option<&'static DirectionalShadowWarmup>,
);

type CasterFilter = (
    Without<NotShadowCaster>,
    Without<DirectionalLight>,
    Without<NoCpuCulling>,
    With<Mesh3d>,
);

#[derive(Default)]
struct Visible {
    lists: Vec<Vec<Entity>>,
    shared: Vec<Entity>,
    stats: DirectionalShadowScopeStats,
    deferred: Vec<RegionalShadowPage>,
}

#[derive(SystemParam)]
pub struct DirectionalShadowScopeVisibility<'w, 's> {
    selections: Option<ResMut<'w, DirectionalShadowCandidateScopes>>,
    sparse: Option<ResMut<'w, ShadowCasterCuts>>,
    regional: Option<ResMut<'w, DirectionalRegionalCasters>>,
    regional_rosters: Query<'w, 's, Ref<'static, ShadowPageCasters>>,
    spatial: PageVisibility<'w, 's>,
    scopes: Query<'w, 's, (Entity, Ref<'static, DirectionalShadowCandidates>)>,
    stock: Query<
        'w,
        's,
        CasterData,
        (
            CasterFilter,
            Or<(
                Without<DirectionalShadowCandidateOf>,
                With<NoFrustumCulling>,
                Without<Aabb>,
                Without<GlobalTransform>,
            )>,
        ),
    >,
    bounded: Query<
        'w,
        's,
        CasterData,
        (
            CasterFilter,
            With<DirectionalShadowCandidateOf>,
            With<Aabb>,
            With<GlobalTransform>,
            Without<NoFrustumCulling>,
        ),
    >,
    queues: Local<'s, Parallel<Visible>>,
}

#[derive(SystemParam)]
struct PageVisibility<'w, 's> {
    pages: SpatialPages<'w, 's>,
    stock: Query<
        'w,
        's,
        CasterData,
        (
            CasterFilter,
            Or<(
                Without<ShadowCasterPage>,
                With<NoFrustumCulling>,
                Without<Aabb>,
                Without<GlobalTransform>,
            )>,
        ),
    >,
    bounded: Query<
        'w,
        's,
        CasterData,
        (
            CasterFilter,
            With<ShadowCasterPage>,
            With<Aabb>,
            With<GlobalTransform>,
            Without<NoFrustumCulling>,
        ),
    >,
}

pub(super) struct FrameScopes {
    forest: BTreeMap<DirectionalShadowView, EntityHashMap<Publication>>,
    pages: BTreeMap<DirectionalShadowView, DirectionalCut>,
    regional: BTreeMap<DirectionalShadowView, EntityHashMap<RegionalShadowPage>>,
}

impl DirectionalShadowScopeVisibility<'_, '_> {
    pub(super) fn begin(&mut self) -> FrameScopes {
        let pending = self
            .selections
            .as_deref_mut()
            .map_or_else(BTreeMap::new, |state| {
                state.stats.clear();
                mem::take(&mut state.pending)
            });
        FrameScopes {
            forest: pending,
            pages: self
                .sparse
                .as_deref_mut()
                .map_or_else(BTreeMap::new, |cuts| mem::take(&mut cuts.directional)),
            regional: self.regional.as_deref_mut().map_or_else(BTreeMap::new, |regional| {
                regional.begin(&self.regional_rosters)
            }),
        }
    }

    pub(super) fn check(
        &mut self,
        frame: &FrameScopes,
        view: DirectionalShadowView,
        mask: &RenderLayers,
        frusta: &[Frustum],
        ranges: Option<&VisibleEntityRanges>,
        output: &mut [VisibleMeshEntities],
        shared: &Parallel<Vec<Entity>>,
    ) -> bool {
        let spatial = frame.pages.get(&view).filter(|cut| cut.current(frusta));
        let published = frame.forest.get(&view);
        if published.is_none() && spatial.is_none() {
            return false;
        }
        let started = traversal_timer();
        let current: EntityHashMap<_> = published
            .into_iter()
            .flatten()
            .filter_map(|(&root, publication)| {
                let (_, members) = self.scopes.get(root).ok()?;
                (publication.scope.matches(&members)
                    && publication.frusta.len() == frusta.len()
                    && publication
                        .frusta
                        .iter()
                        .zip(frusta)
                        .all(|(a, b)| a.0 == b.0))
                .then_some((root, publication))
            })
            .collect();
        if current.is_empty() && spatial.is_none() {
            return false;
        }
        let world = View {
            identity: view,
            mask,
            frusta,
            ranges,
        };
        let queues = &*self.queues;
        if let Some(cut) = spatial {
            let proposed = frame.regional.get(&view);
            self.spatial.collect(&world, cut, &current, proposed, queues);
            if proposed.is_some() && let Some(regional) = self.regional.as_deref_mut() {
                let deferred: Vec<_> = self.queues.iter_mut()
                    .flat_map(|queue| queue.deferred.drain(..))
                    .collect();
                if !deferred.is_empty() {
                    regional.deferred.insert(view, deferred);
                }
            }
        } else {
            self.stock.par_iter().for_each_init(
                || {
                    let mut queue = queues.borrow_local_mut();
                    queue.lists.resize(frusta.len(), Vec::new());
                    queue
                },
                |queue, item| {
                    queue.stats.stock_visits += 1;
                    let entity = item.0;
                    let policy = item.7.and_then(|owner| current.get(&owner.0));
                    world.admit(
                        item,
                        (0..frusta.len()).filter(|cascade| {
                            policy
                                .and_then(|p| p.scope.residuals.get(cascade))
                                .is_none_or(|ids| ids.binary_search(&entity).is_ok())
                        }),
                        queue,
                        None,
                    );
                },
            );
            {
                let mut queue = self.queues.borrow_local_mut();
                queue.lists.resize(frusta.len(), Vec::new());
                let mut ordinary = Vec::new();
                let mut residuals = Vec::new();
                let mut replayed = Vec::new();
                for (root, members) in &self.scopes {
                    ordinary.clear();
                    residuals.clear();
                    replayed.clear();
                    let policy = current.get(&root);
                    let replay = policy.and_then(|p| p.scope.replay.as_deref());
                    for (cascade, frustum) in frusta.iter().enumerate() {
                        if let Some(bounds) = policy.and_then(|p| p.bounds.as_ref()) {
                            queue.stats.aggregate_tests += 1;
                            if !frustum.intersects_obb(bounds, &Affine3A::IDENTITY, false, true) {
                                continue;
                            }
                        }
                        if let Some(ids) = policy.and_then(|p| p.scope.residuals.get(&cascade)) {
                            residuals.push((cascade, ids));
                        } else {
                            ordinary.push(cascade);
                            if replay.is_some_and(|r| {
                                r.proof.accepts(cascade, frustum, &mut queue.stats)
                            }) {
                                replayed.push(cascade);
                            }
                        }
                    }
                    if !ordinary.is_empty() {
                        for &id in &members.0 {
                            queue.stats.original_visits += 1;
                            if let Ok(item) = self.bounded.get(id) {
                                world.admit(
                                    item,
                                    ordinary.iter().copied(),
                                    &mut queue,
                                    replay.map(|proof| (proof, &replayed[..])),
                                );
                            }
                        }
                    }
                    for &(cascade, ids) in &residuals {
                        for &id in ids.iter() {
                            queue.stats.residual_visits += 1;
                            if let Ok(item) = self.bounded.get(id) {
                                world.admit(item, [cascade], &mut queue, None);
                            }
                        }
                    }
                }
            }
        }
        let mut stats = self.finish(&mut [output], shared);
        stats.traversal_us = started.map_or(0, |t| t.elapsed().as_micros() as u64);
        if let Some(state) = self.selections.as_deref_mut() {
            state.stats.insert(view, stats);
        }
        true
    }

    fn finish(
        &mut self,
        outputs: &mut [&mut [VisibleMeshEntities]],
        shared: &Parallel<Vec<Entity>>,
    ) -> DirectionalShadowScopeStats {
        for list in outputs.iter_mut().flat_map(|o| o.iter_mut()) {
            list.entities.clear();
        }
        let mut shared = shared.borrow_local_mut();
        let mut stats = DirectionalShadowScopeStats::default();
        for queue in self.queues.iter_mut() {
            for (list, found) in outputs
                .iter_mut()
                .flat_map(|o| o.iter_mut())
                .zip(&mut queue.lists)
            {
                list.entities.append(found);
            }
            shared.append(&mut queue.shared);
            let recorded = mem::take(&mut queue.stats);
            stats.stock_visits += recorded.stock_visits;
            stats.spatial_hit_pages += recorded.spatial_hit_pages;
            stats.spatial_fallback_pages += recorded.spatial_fallback_pages;
            stats.spatial_member_visits += recorded.spatial_member_visits;
            stats.receiver_tests += recorded.receiver_tests;
            stats.receiver_rejected += recorded.receiver_rejected;
            stats.regional_deferred_groups += recorded.regional_deferred_groups;
            stats.receiver_interior_members += recorded.receiver_interior_members;
            stats.aggregate_tests += recorded.aggregate_tests;
            stats.original_visits += recorded.original_visits;
            stats.residual_visits += recorded.residual_visits;
            stats.frustum_tests += recorded.frustum_tests;
            stats.paired_frustum_reuses += recorded.paired_frustum_reuses;
            stats.replay_bounds_checks += recorded.replay_bounds_checks;
            stats.replay_frustum_hits += recorded.replay_frustum_hits;
            stats.replay_frustum_misses += recorded.replay_frustum_misses;
        }
        for list in outputs.iter_mut().flat_map(|o| o.iter_mut()) {
            list.shrink();
            list.entities.sort_unstable();
        }
        stats
    }

    pub(super) fn check_pair(
        &mut self,
        frame: &FrameScopes,
        light: Entity,
        pair: &PairedDirectionalFrusta,
        frusta: &CascadesFrusta,
        mask: &RenderLayers,
        ranges: Option<&VisibleEntityRanges>,
        outputs: [&mut Vec<VisibleMeshEntities>; 2],
        shared: &Parallel<Vec<Entity>>,
    ) -> bool {
        let views = pair
            .eyes
            .map(|camera| DirectionalShadowView { camera, light });
        // A scoped residual/replay or a receiver refinement belongs to its logical eye.
        // Their independent cuts remain available for an exact stock evaluation.
        let [Some(left), Some(right)] = views.map(|view| {
            frame.pages.get(&view).filter(|cut| {
                cut.current(&frusta.frusta[&view.camera])
                    && cut.receiver.is_none()
                    && !frame.forest.contains_key(&view)
                    && !frame.regional.contains_key(&view)
            })
        }) else {
            return false;
        };
        let world = views.map(|identity| View {
            identity,
            mask,
            ranges,
            frusta: &frusta.frusta[&identity.camera],
        });
        let started = traversal_timer();
        self.spatial
            .collect_pair(&world, [left, right], &self.queues);
        let [left, right] = outputs;
        let mut work = self.finish(&mut [left.as_mut_slice(), right.as_mut_slice()], shared);
        work.traversal_us = started.map_or(0, |t| t.elapsed().as_micros() as u64);
        if let Some(state) = self.selections.as_deref_mut() {
            state.stats.insert(
                views[0],
                DirectionalShadowScopeStats {
                    paired: true,
                    ..work
                },
            );
            state.stats.insert(
                views[1],
                DirectionalShadowScopeStats {
                    paired: true,
                    ..Default::default()
                },
            );
        }
        true
    }
}

/// Repair the ordinary C3 visibility for any handoff that the current renderer
/// could not pin. Called before normal mesh and light extraction.
pub fn restore_deferred_regional_casters(
    world: &mut World,
    mut committed: impl FnMut(DirectionalShadowView, [u8; 32]) -> bool,
) {
    let Some(mut regional) = world.get_resource_mut::<DirectionalRegionalCasters>() else {
        return;
    };
    let mut deferred = mem::take(&mut regional.deferred);
    deferred.retain(|&view, pages| {
        pages.retain(|page| !committed(view, page.region));
        !pages.is_empty()
    });
    if deferred.is_empty() {
        return;
    }
    let mut casters = world.query_filtered::<CasterData, CasterFilter>();
    let mut visible = world.query::<&mut bevy_camera::visibility::ViewVisibility>();
    for (identity, pages) in deferred {
        let Some(frustum) = world.get::<CascadesFrusta>(identity.light)
            .and_then(|frusta| frusta.frusta.get(&identity.camera)?.get(3))
        else {
            continue;
        };
        let mask = world.get::<RenderLayers>(identity.light).cloned().unwrap_or_default();
        let view = View {
            identity,
            mask: &mask,
            frusta: core::slice::from_ref(frustum),
            ranges: world.get_resource::<VisibleEntityRanges>(),
        };
        let mut restored = Vec::new();
        for page in pages {
            for item in casters.iter_many(world, page.members.iter().copied()).flatten() {
                if view.accepts(item)
                    && view.bounds(item).is_none_or(|(bounds, transform)| {
                        frustum.intersects_obb(bounds, &transform, false, true)
                    })
                {
                    restored.push(item.0);
                }
            }
        }
        if restored.is_empty() {
            continue;
        }
        if let Some(mut sets) = world.get_mut::<bevy_camera::visibility::CascadesVisibleEntities>(identity.light)
            && let Some(c3) = sets.entities.get_mut(&identity.camera).and_then(|sets| sets.get_mut(3))
        {
            c3.entities.extend(restored.iter().copied());
            c3.entities.sort_unstable();
            c3.entities.dedup();
            let mut query = visible.iter_many_mut(world, restored).matched();
            while let Some(mut value) = query.fetch_next() {
                value.set_visible();
            }
        }
    }
}

fn traversal_timer() -> Option<bevy_platform::time::Instant> {
    tracing::enabled!(target: "bevy_light::directional_shadow_candidates", tracing::Level::DEBUG)
        .then(bevy_platform::time::Instant::now)
}

/// The forest policy is orthogonal to spatial membership. Evaluate aggregate
/// and positive replay evidence once for the view, then apply residual IDs to
/// whichever enumerator actually visits a caster. Never rewalk forest rosters.
struct ForestPolicy<'a> {
    publication: &'a Publication,
    intersects: u8,
    replayed: Vec<usize>,
}

impl PageVisibility<'_, '_> {
    fn collect_pair(
        &mut self,
        views: &[View; 2],
        cuts: [&DirectionalCut; 2],
        queues: &Parallel<Visible>,
    ) {
        self.stock.par_iter().for_each_init(
            || {
                let mut queue = queues.borrow_local_mut();
                queue.lists.resize_with(8, Vec::new);
                queue
            },
            |queue, item| {
                queue.stats.stock_visits += 1;
                admit_pair(views, item, [0b1111; 2], queue);
            },
        );
        self.pages.visit_pair(cuts, |members, hits| {
            let mut queue = queues.borrow_local_mut();
            queue.lists.resize_with(8, Vec::new);
            let fallback = hits.iter().any(|&(mask, hit)| mask != 0 && !hit);
            queue.stats.spatial_fallback_pages += usize::from(fallback);
            queue.stats.spatial_hit_pages += usize::from(!fallback);
            for &entity in members {
                queue.stats.spatial_member_visits += 1;
                if let Ok(item) = self.bounded.get(entity) {
                    admit_pair(views, item, hits.map(|(lanes, _)| lanes), &mut queue);
                }
            }
        });
    }

    fn collect(
        &mut self,
        view: &View,
        cut: &DirectionalCut,
        forest: &EntityHashMap<&Publication>,
        regional: Option<&EntityHashMap<RegionalShadowPage>>,
        queues: &Parallel<Visible>,
    ) {
        let full = ((1u16 << view.frusta.len()) - 1) as u8;
        let policies: EntityHashMap<_> = {
            let mut queue = queues.borrow_local_mut();
            forest
                .iter()
                .map(|(&root, &publication)| {
                    let mut intersects = full;
                    let mut replayed = Vec::new();
                    for (cascade, frustum) in view.frusta.iter().enumerate() {
                        if let Some(bounds) = &publication.bounds {
                            queue.stats.aggregate_tests += 1;
                            if !frustum.intersects_obb(bounds, &Affine3A::IDENTITY, false, true) {
                                intersects &= !(1 << cascade);
                                continue;
                            }
                        }
                        if !publication.scope.residuals.contains_key(&cascade)
                            && publication.scope.replay.as_ref().is_some_and(|replay| {
                                replay.proof.accepts(cascade, frustum, &mut queue.stats)
                            })
                        {
                            replayed.push(cascade);
                        }
                    }
                    (
                        root,
                        ForestPolicy {
                            publication,
                            intersects,
                            replayed,
                        },
                    )
                })
                .collect()
        };
        let admit = |item: Caster, mut lanes: u8, queue: &mut Visible| {
            let policy = item.7.and_then(|owner| policies.get(&owner.0));
            let bounded = item.3.is_some() && item.4.is_some() && !item.6;
            if let Some(policy) = policy
                && bounded
            {
                lanes &= policy.intersects;
            }
            let entity = item.0;
            let cascades = (0..view.frusta.len()).filter(|cascade| {
                lanes & (1 << cascade) != 0
                    && policy
                        .and_then(|policy| policy.publication.scope.residuals.get(cascade))
                        .is_none_or(|ids| ids.binary_search(&entity).is_ok())
            });
            let replay = policy.and_then(|p| {
                Some((
                    p.publication.scope.replay.as_deref()?,
                    p.replayed.as_slice(),
                ))
            });
            view.admit(item, cascades, queue, replay);
        };
        self.stock.par_iter().for_each_init(
            || {
                let mut queue = queues.borrow_local_mut();
                queue.lists.resize(view.frusta.len(), Vec::new());
                queue
            },
            |queue, item| {
                queue.stats.stock_visits += 1;
                admit(item, full, queue);
            },
        );
        self.pages.visit(cut, full, |root, members, lanes, hit| {
            let mut queue = queues.borrow_local_mut();
            queue.lists.resize(view.frusta.len(), Vec::new());
            queue.stats.spatial_hit_pages += usize::from(hit);
            queue.stats.spatial_fallback_pages += usize::from(!hit);
            let region = regional.and_then(|regional| regional.get(&root))
                .filter(|_| hit && lanes & 0b1000 != 0 && view.frusta.len() == 4);
            if let Some(region) = region {
                queue.deferred.push(region.clone());
                queue.stats.regional_deferred_groups += region.members.len();
            }
            let whole = region.is_some_and(|region| region.members.len() == members.len());
            let lanes = if whole { lanes & !0b1000 } else { lanes };
            if lanes == 0 {
                return;
            }
            let mut boundary = cut
                .receiver
                .as_ref()
                .filter(|(cascade, _)| hit && lanes & (1 << cascade) != 0);
            if boundary.is_some() && cut.receiver_interior.contains(&root) {
                queue.stats.receiver_interior_members += members.len();
                boundary = None;
            }
            for &entity in members {
                queue.stats.spatial_member_visits += 1;
                let mut lanes = lanes;
                if !whole && region.is_some_and(|region| {
                    region.members.binary_search(&entity).is_ok()
                }) {
                    lanes &= !0b1000;
                    if lanes == 0 {
                        continue;
                    }
                }
                if let Ok(item) = self.bounded.get(entity) {
                    if let Some((cascade, receiver)) = boundary
                        && lanes & (1 << cascade) != 0
                        && let Some(bounds) = item.3
                        && item.4.is_some_and(|t| t.affine() == Affine3A::IDENTITY)
                        && item.8.is_none()
                    {
                        queue.stats.receiver_tests += 1;
                        if receiver.outside(bounds) {
                            queue.stats.receiver_rejected += 1;
                            lanes &= !(1 << cascade);
                        }
                    }
                    admit(item, lanes, &mut queue);
                }
            }
        });
    }
}

struct View<'a> {
    identity: DirectionalShadowView,
    mask: &'a RenderLayers,
    frusta: &'a [Frustum],
    ranges: Option<&'a VisibleEntityRanges>,
}

/// Each logical eye applies its own range, warmup and lane membership. Only an actual
/// OBB intersection with an identical fitted far frustum can be reused by its peer.
fn admit_pair(views: &[View; 2], item: Caster, lanes: [u8; 2], output: &mut Visible) {
    let mut far_hits = [None; 2];
    let mut any = false;
    for (eye, view) in views.iter().enumerate() {
        if lanes[eye] == 0 || !view.accepts(item) {
            continue;
        }
        let bounds = view.bounds(item);
        for cascade in 0usize..4 {
            if lanes[eye] & (1 << cascade) == 0 {
                continue;
            }
            if let Some((aabb, transform)) = &bounds {
                let cached = cascade.checked_sub(2).and_then(|far| far_hits[far]);
                let hit = if let Some(hit) = cached {
                    output.stats.paired_frustum_reuses += 1;
                    hit
                } else {
                    output.stats.frustum_tests += 1;
                    let hit = view.frusta[cascade].intersects_obb(aabb, transform, false, true);
                    if cascade >= 2 {
                        far_hits[cascade - 2] = Some(hit);
                    }
                    hit
                };
                if !hit {
                    continue;
                }
            }
            output.lists[eye * 4 + cascade].push(item.0);
            any = true;
        }
    }
    if any {
        output.shared.push(item.0);
    }
}

impl View<'_> {
    fn accepts(&self, item: Caster) -> bool {
        let (entity, inherited, layers, _, _, has_range, _, _, _) = item;
        inherited.get()
            && self.mask.intersects(layers.unwrap_or_default())
            && !(has_range
                && self.ranges.is_some_and(|ranges| {
                    !ranges.entity_is_in_range_of_view(entity, self.identity.camera)
                }))
    }

    fn bounds<'a>(&self, item: Caster<'a>) -> Option<(&'a Aabb, Affine3A)> {
        let (_, _, _, aabb, transform, _, no_culling, _, warmup) = item;
        aabb.zip(transform)
            .filter(|(bounds, transform)| {
                !no_culling
                    || warmup.is_some_and(|warmup| warmup.culls(self.identity, bounds, transform))
            })
            .map(|(aabb, transform)| (aabb, transform.affine()))
    }

    fn admit(
        &self,
        item: Caster,
        cascades: impl IntoIterator<Item = usize>,
        output: &mut Visible,
        replay: Option<(&VisibleBounds, &[usize])>,
    ) {
        let entity = item.0;
        if !self.accepts(item) {
            return;
        }
        let bounds = self.bounds(item);
        let mut any = false;
        for cascade in cascades {
            if let Some((aabb, transform)) = &bounds {
                let hit = replay
                    .filter(|(_, eligible)| eligible.contains(&cascade))
                    .is_some_and(|(r, _)| {
                        output.stats.replay_bounds_checks += 1;
                        let hit = r
                            .sources
                            .get(&entity)
                            .is_some_and(|(bound, affine)| bound == *aabb && affine == transform);
                        output.stats.replay_frustum_hits += usize::from(hit);
                        output.stats.replay_frustum_misses += usize::from(!hit);
                        hit
                    });
                if !hit {
                    output.stats.frustum_tests += 1;
                }
                if !hit && !self.frusta[cascade].intersects_obb(aabb, transform, false, true) {
                    continue;
                }
            }
            output.lists[cascade].push(entity);
            any = true;
        }
        if any {
            output.shared.push(entity);
        }
    }
}

#[cfg(test)]
mod tests {
    use bevy_app::{App, PostUpdate, TaskPoolPlugin};
    use bevy_camera::visibility::{CascadesVisibleEntities, ViewVisibility};
    use bevy_ecs::system::SystemState;
    use bevy_math::{Vec3, Vec3A, Vec4};
    use bevy_shape::{HalfSpace, ViewFrustum};

    use super::*;
    use crate::check_dir_light_mesh_visibility;

    fn frustum(center_x: f32) -> Frustum {
        Frustum(ViewFrustum {
            half_spaces: [
                Vec4::new(1., 0., 0., 4. - center_x),
                Vec4::new(-1., 0., 0., 4. + center_x),
                Vec4::new(0., 1., 0., 4.),
                Vec4::new(0., -1., 0., 4.),
                Vec4::new(0., 0., -1., -5.),
                Vec4::new(0., 0., 1., 100.),
            ]
            .map(HalfSpace::new),
        })
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(TaskPoolPlugin::default())
            .init_resource::<DirectionalShadowCandidateScopes>()
            .add_systems(PostUpdate, check_dir_light_mesh_visibility);
        app
    }

    fn light(app: &mut App, views: impl IntoIterator<Item = (Entity, Vec<Frustum>)>) -> Entity {
        app.world_mut()
            .spawn((
                DirectionalLight {
                    shadow_maps_enabled: true,
                    ..Default::default()
                },
                CascadesFrusta {
                    frusta: views.into_iter().collect(),
                },
                ViewVisibility::VISIBLE,
            ))
            .id()
    }

    fn caster(app: &mut App, root: Entity, x: f32) -> Entity {
        app.world_mut()
            .spawn((
                Mesh3d::default(),
                DirectionalShadowCandidateOf(root),
                Aabb {
                    center: Vec3A::ZERO,
                    half_extents: Vec3A::splat(0.25),
                },
                GlobalTransform::from_translation(Vec3::new(x, 0., 0.)),
                InheritedVisibility::VISIBLE,
                ViewVisibility::HIDDEN,
            ))
            .id()
    }

    fn prepare(
        app: &mut App,
        root: Entity,
        count: usize,
        residuals: impl IntoIterator<Item = (usize, Arc<[Entity]>)>,
    ) -> DirectionalShadowScope {
        let mut state = SystemState::<DirectionalShadowScopeReader>::new(app.world_mut());
        state
            .get(app.world())
            .unwrap()
            .prepare(root, count, 16, residuals)
            .unwrap()
    }

    fn publish(app: &mut App, view: DirectionalShadowView, scope: &DirectionalShadowScope) -> bool {
        let mut state = SystemState::<(
            DirectionalShadowScopeReader,
            ResMut<DirectionalShadowCandidateScopes>,
        )>::new(app.world_mut());
        let (reader, mut selections) = state.get_mut(app.world_mut()).unwrap();
        reader.publish(
            &mut selections,
            view,
            scope,
            Some(Aabb {
                center: Vec3A::ZERO,
                half_extents: Vec3A::splat(2.),
            }),
        )
    }

    fn visible(app: &App, view: DirectionalShadowView, cascade: usize, caster: Entity) -> bool {
        app.world()
            .get::<CascadesVisibleEntities>(view.light)
            .unwrap()
            .entities[&view.camera][cascade]
            .entities
            .contains(&caster)
    }

    #[test]
    fn rigid_warmup_keeps_directional_geometry_culled_in_the_named_view() {
        let mut app = app();
        let camera = app.world_mut().spawn_empty().id();
        let other_eye = app.world_mut().spawn_empty().id();
        let sun = light(
            &mut app,
            [
                (camera, vec![frustum(0.), frustum(20.)]),
                (other_eye, vec![frustum(0.), frustum(20.)]),
            ],
        );
        let view = DirectionalShadowView { camera, light: sun };
        let other_view = DirectionalShadowView {
            camera: other_eye,
            light: sun,
        };
        let root = app.world_mut().spawn_empty().id();
        let warming = caster(&mut app, root, 20.);
        app.world_mut().entity_mut(warming).insert((
            DirectionalShadowWarmup(view),
            NoFrustumCulling,
            GlobalTransform::IDENTITY,
            Aabb {
                center: Vec3A::new(20., 0., 0.),
                half_extents: Vec3A::splat(0.25),
            },
        ));
        let unbounded = caster(&mut app, root, 20.);
        app.world_mut()
            .entity_mut(unbounded)
            .insert((DirectionalShadowWarmup(view), NoFrustumCulling))
            .remove::<Aabb>();

        app.update();
        assert!(!visible(&app, view, 0, warming));
        assert!(visible(&app, view, 1, warming));
        assert!(visible(&app, other_view, 0, warming));
        assert!(visible(&app, view, 0, unbounded));

        let scope = prepare(&mut app, root, 2, []);
        assert!(publish(&mut app, view, &scope));
        app.update();
        assert!(!visible(&app, view, 0, warming));
        assert!(visible(&app, view, 1, warming));
        assert!(visible(&app, view, 0, unbounded));
    }

    #[test]
    fn held_frustum_result_preserves_ordinary_lists_and_rechecks_a_late_move() {
        let mut app = app();
        let camera = app.world_mut().spawn_empty().id();
        let root = app.world_mut().spawn_empty().id();
        let sun = light(&mut app, [(camera, vec![frustum(0.), frustum(0.)])]);
        let a = caster(&mut app, root, 0.);
        let b = caster(&mut app, root, 1.);
        let view = DirectionalShadowView { camera, light: sun };
        let mut ids = [a, b];
        ids.sort_unstable();
        let mut state = SystemState::<(
            DirectionalShadowScopeReader,
            ResMut<DirectionalShadowCandidateScopes>,
        )>::new(app.world_mut());
        let (reader, mut selections) = state.get_mut(app.world_mut()).unwrap();
        assert!(
            reader
                .prepare_visible_replay(root, view, 1, &ids, 1)
                .is_none()
        );
        let proof = reader
            .prepare_visible_replay(root, view, 1, &ids, 2)
            .unwrap();
        assert!(reader.publish(&mut selections, view, &proof, None));
        app.update();
        assert!(
            visible(&app, view, 0, a) && visible(&app, view, 1, a) && visible(&app, view, 1, b)
        );
        assert_eq!(
            app.world()
                .resource::<DirectionalShadowCandidateScopes>()
                .stats(view)
                .unwrap()
                .replay_frustum_hits,
            2
        );

        let (reader, mut selections) = state.get_mut(app.world_mut()).unwrap();
        assert!(reader.publish(&mut selections, view, &proof, None));
        *app.world_mut().get_mut::<GlobalTransform>(b).unwrap() =
            GlobalTransform::from_translation(Vec3::X * 40.);
        app.update();
        assert!(!visible(&app, view, 1, b));
        assert!(visible(&app, view, 1, a));
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!(
            (stats.replay_frustum_hits, stats.replay_frustum_misses),
            (1, 1)
        );
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&camera)
            .unwrap()[1] = frustum(40.);
        let (reader, mut selections) = state.get_mut(app.world_mut()).unwrap();
        assert!(!reader.publish(&mut selections, view, &proof, None));
        app.update();
        assert!(visible(&app, view, 1, b));
        assert!(!visible(&app, view, 1, a));
    }

    #[test]
    fn enclosing_bounds_replay_rechecks_each_changed_cascade_and_caster() {
        let mut app = app();
        let camera = app.world_mut().spawn_empty().id();
        let root = app.world_mut().spawn_empty().id();
        let sun = light(&mut app, [(camera, vec![frustum(0.); 3])]);
        let a = caster(&mut app, root, 0.);
        let b = caster(&mut app, root, 0.);
        app.world_mut().get_mut::<Aabb>(b).unwrap().center = Vec3A::X;
        let view = DirectionalShadowView { camera, light: sun };
        let mut ids = [a, b];
        ids.sort_unstable();
        let mut state = SystemState::<(
            DirectionalShadowScopeReader,
            ResMut<DirectionalShadowCandidateScopes>,
        )>::new(app.world_mut());
        let (reader, mut selections) = state.get_mut(app.world_mut()).unwrap();
        let proof = reader
            .prepare_enclosed_replay(root, view, Box::new([1, 2]), &ids, 2)
            .unwrap();
        assert!(reader.publish(&mut selections, view, &proof, None));
        app.update();
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!((stats.aggregate_tests, stats.replay_frustum_hits), (2, 4));

        app.world_mut().get_mut::<Aabb>(b).unwrap().center = Vec3A::X * 40.;
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&camera)
            .unwrap()[2] = frustum(40.);
        let (reader, mut selections) = state.get_mut(app.world_mut()).unwrap();
        assert!(reader.publish(&mut selections, view, &proof, None));
        app.update();
        assert!(visible(&app, view, 1, a));
        assert!(!visible(&app, view, 1, b));
        assert!(!visible(&app, view, 2, a));
        assert!(visible(&app, view, 2, b));
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!(
            (
                stats.aggregate_tests,
                stats.replay_frustum_hits,
                stats.replay_frustum_misses
            ),
            (2, 1, 1)
        );
    }

    #[test]
    fn a_current_scope_only_replaces_its_published_cascade_and_preserves_shared_visibility() {
        let mut app = app();
        let camera = app.world_mut().spawn_empty().id();
        let other_eye = app.world_mut().spawn_empty().id();
        let root = app.world_mut().spawn_empty().id();
        let other_root = app.world_mut().spawn_empty().id();
        let sun = light(
            &mut app,
            [
                (camera, vec![frustum(20.), frustum(0.), frustum(0.)]),
                (other_eye, vec![frustum(0.)]),
            ],
        );
        let other_sun = light(&mut app, [(camera, vec![frustum(0.)])]);
        let first = caster(&mut app, root, -1.);
        let residual = caster(&mut app, root, 1.);
        let unrelated = caster(&mut app, other_root, 0.);
        assert!(!frustum(0.).intersects_obb(
            app.world().get::<Aabb>(first).unwrap(),
            &app.world().get::<GlobalTransform>(first).unwrap().affine(),
            true,
            true
        ));

        let view = DirectionalShadowView { camera, light: sun };
        let scope = prepare(&mut app, root, 3, [(2, Arc::from([residual]))]);
        assert!(publish(&mut app, view, &scope));
        app.update();

        assert!(!visible(&app, view, 0, first));
        assert!(visible(&app, view, 1, first));
        assert!(!visible(&app, view, 2, first));
        assert!(visible(&app, view, 2, residual));
        assert!(visible(&app, view, 2, unrelated));
        assert!(visible(
            &app,
            DirectionalShadowView {
                camera: other_eye,
                light: sun
            },
            0,
            first
        ));
        assert!(visible(
            &app,
            DirectionalShadowView {
                camera,
                light: other_sun
            },
            0,
            first
        ));
        assert!(app.world().get::<ViewVisibility>(first).unwrap().get());
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!(
            (
                stats.aggregate_tests,
                stats.original_visits,
                stats.residual_visits
            ),
            (3, 3, 1)
        );

        app.update();
        assert!(visible(&app, view, 2, first));
        assert!(
            app.world()
                .resource::<DirectionalShadowCandidateScopes>()
                .stats(view)
                .is_none()
        );
    }

    #[test]
    fn outside_aggregate_avoids_original_visits_and_stale_membership_restores_stock() {
        let mut app = app();
        let camera = app.world_mut().spawn_empty().id();
        let root = app.world_mut().spawn_empty().id();
        let sun = light(&mut app, [(camera, vec![frustum(20.), frustum(0.)])]);
        let first = caster(&mut app, root, -1.);
        let exception = caster(&mut app, root, 1.);
        app.world_mut()
            .entity_mut(exception)
            .insert(NoFrustumCulling);
        let view = DirectionalShadowView { camera, light: sun };
        let scope = prepare(&mut app, root, 2, [(1, Arc::from([]))]);
        assert!(publish(&mut app, view, &scope));
        app.update();

        assert!(visible(&app, view, 0, exception));
        assert!(!visible(&app, view, 1, exception));
        assert!(!visible(&app, view, 1, first));
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!(
            (
                stats.stock_visits,
                stats.original_visits,
                stats.residual_visits
            ),
            (1, 0, 0)
        );

        assert!(publish(&mut app, view, &scope));
        let late = caster(&mut app, root, 0.);
        app.update();
        assert!(visible(&app, view, 1, first));
        assert!(visible(&app, view, 1, late));
        assert!(
            app.world()
                .resource::<DirectionalShadowCandidateScopes>()
                .stats(view)
                .is_none()
        );

        let scope = prepare(&mut app, root, 2, [(1, Arc::from([]))]);
        assert!(publish(&mut app, view, &scope));
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&camera)
            .unwrap()[0] = frustum(0.);
        app.update();
        assert!(visible(&app, view, 0, first));
        assert!(visible(&app, view, 1, first));
        assert!(
            app.world()
                .resource::<DirectionalShadowCandidateScopes>()
                .stats(view)
                .is_none()
        );
    }
    fn ordinary_caster(app: &mut App, x: f32) -> Entity {
        app.world_mut()
            .spawn((
                Mesh3d::default(),
                Aabb {
                    center: Vec3A::ZERO,
                    half_extents: Vec3A::splat(0.25),
                },
                GlobalTransform::from_translation(Vec3::new(x, 0., 0.)),
                InheritedVisibility::VISIBLE,
                ViewVisibility::HIDDEN,
            ))
            .id()
    }

    fn visible_sets(app: &App, view: DirectionalShadowView) -> Vec<Vec<Entity>> {
        app.world()
            .get::<CascadesVisibleEntities>(view.light)
            .unwrap()
            .entities[&view.camera]
            .iter()
            .map(|list| {
                let mut entities = list.entities.clone();
                entities.sort_unstable();
                entities
            })
            .collect()
    }

    fn offer_pages(
        app: &mut App,
        view: DirectionalShadowView,
        domain: Entity,
        generation: u64,
        hits: Vec<(Entity, u8)>,
    ) -> bool {
        let frusta = app
            .world()
            .get::<CascadesFrusta>(view.light)
            .unwrap()
            .frusta[&view.camera]
            .clone();
        app.world_mut()
            .resource_mut::<ShadowCasterCuts>()
            .publish_directional(view, &frusta, domain, generation, hits)
    }

    #[test]
    fn regional_handoff_preserves_mixed_page_members_and_repairs_refused_stock() {
        use crate::shadow_spatial::{ShadowPageDomain, ShadowSpatialGeneration};

        let mut app = app();
        app.init_resource::<ShadowCasterCuts>()
            .init_resource::<DirectionalRegionalCasters>();
        let camera = app.world_mut().spawn_empty().id();
        let light = light(&mut app, [(camera, vec![frustum(100.), frustum(100.), frustum(100.), frustum(0.)])]);
        let view = DirectionalShadowView { camera, light };
        let room = app.world_mut().spawn(ShadowSpatialGeneration(1)).id();
        let page = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let covered = ordinary_caster(&mut app, 0.);
        let residual = ordinary_caster(&mut app, 0.);
        let unindexed = ordinary_caster(&mut app, 0.);
        for entity in [covered, residual] {
            app.world_mut().entity_mut(entity).insert(ShadowCasterPage(page));
        }
        let region = [13; 32];
        let mut members = [covered, unindexed];
        members.sort_unstable();
        let members: Arc<[_]> = members.into();
        let publish = |app: &mut App| {
            assert!(offer_pages(app, view, room, 1, vec![(page, 0b1000)]));
            app.world_mut().resource_mut::<DirectionalRegionalCasters>().replace(
                view,
                [RegionalShadowPage { page, region, members: members.clone() }],
            );
        };

        publish(&mut app);
        app.update();
        assert!(!visible(&app, view, 3, covered));
        assert!(visible(&app, view, 3, residual));
        assert!(visible(&app, view, 3, unindexed));
        assert!(!app.world().get::<ViewVisibility>(covered).unwrap().get());
        restore_deferred_regional_casters(app.world_mut(), |_, _| false);
        assert!(visible(&app, view, 3, covered));
        assert!(app.world().get::<ViewVisibility>(covered).unwrap().get());

        publish(&mut app);
        app.update();
        restore_deferred_regional_casters(app.world_mut(), |seen_view, seen_region| {
            (seen_view, seen_region) == (view, region)
        });
        assert!(!visible(&app, view, 3, covered));
        assert!(visible(&app, view, 3, residual));

        // Stale page cuts leave stock visible before any extraction handoff.
        app.world_mut().entity_mut(room).insert(ShadowSpatialGeneration(2));
        publish(&mut app);
        app.update();
        assert!(visible(&app, view, 3, covered));
        assert!(visible(&app, view, 3, residual));
        assert!(app.world().resource::<DirectionalRegionalCasters>().deferred().next().is_none());
    }

    #[test]
    fn paired_pages_share_visits_preserve_both_lists_and_reject_stale_fits() {
        use crate::{
            cascade::Cascade,
            shadow_spatial::{ShadowPageDomain, ShadowSpatialGeneration},
        };
        use bevy_camera::{Camera, visibility::check_visibility_ranges};

        let mut app = app();
        app.init_resource::<ShadowCasterCuts>()
            .init_resource::<VisibleEntityRanges>()
            .add_systems(
                PostUpdate,
                check_visibility_ranges.before(check_dir_light_mesh_visibility),
            );
        let a = app
            .world_mut()
            .spawn((Camera::default(), GlobalTransform::IDENTITY))
            .id();
        let b = app
            .world_mut()
            .spawn((
                Camera::default(),
                GlobalTransform::from_translation(Vec3::X * 100.),
            ))
            .id();
        let sun = light(
            &mut app,
            [
                (
                    a,
                    vec![frustum(0.), frustum(20.), frustum(0.), frustum(20.)],
                ),
                (
                    b,
                    vec![frustum(20.), frustum(0.), frustum(0.), frustum(20.)],
                ),
            ],
        );
        let views = [a, b].map(|camera| DirectionalShadowView { camera, light: sun });
        let room = app.world_mut().spawn(ShadowSpatialGeneration(1)).id();
        let page = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let forest = app.world_mut().spawn_empty().id();
        let indexed = caster(&mut app, forest, 0.);
        app.world_mut()
            .entity_mut(indexed)
            .insert(ShadowCasterPage(page));
        let warm = ordinary_caster(&mut app, 0.);
        app.world_mut().entity_mut(warm).insert((
            Aabb {
                center: Vec3A::splat(100.),
                half_extents: Vec3A::ONE,
            },
            NoFrustumCulling,
            DirectionalShadowWarmup(views[0]),
        ));
        let ranged = ordinary_caster(&mut app, 0.);
        app.world_mut()
            .entity_mut(ranged)
            .insert(VisibilityRange::abrupt(0., 10.));
        let excluded = ordinary_caster(&mut app, 0.);
        app.world_mut()
            .entity_mut(excluded)
            .insert(RenderLayers::layer(1));
        let offer = |app: &mut App| {
            for view in views {
                assert!(offer_pages(app, view, room, 1, vec![(page, 15)]));
            }
        };
        offer(&mut app);
        app.update();
        let expected = views.map(|v| visible_sets(&app, v));
        assert!(expected[0][2].contains(&ranged) && !expected[1][2].contains(&ranged));
        assert!(!expected[0][3].contains(&warm) && expected[1][3].contains(&warm));
        assert!(expected[0][0].contains(&indexed) && !expected[1][0].contains(&indexed));
        for lists in &expected {
            assert!(lists.iter().all(|list| !list.contains(&excluded)));
        }
        let fits = [a, b].map(|eye| {
            let peer = if eye == a { b } else { a };
            let mut maps = vec![Cascade::default(); 4];
            for cascade in &mut maps[2..] {
                cascade.shared_with = Some(peer);
            }
            (eye, maps)
        });
        app.world_mut().entity_mut(sun).insert(crate::Cascades {
            cascades: fits.into_iter().collect(),
        });
        offer(&mut app);
        app.update();
        assert_eq!(views.map(|v| visible_sets(&app, v)), expected);
        let stats = app.world().resource::<DirectionalShadowCandidateScopes>();
        let pair = views.map(|view| *stats.stats(view).unwrap());
        assert!(pair.iter().all(|s| s.paired));
        assert_eq!(
            pair.iter().map(|s| s.spatial_member_visits).sum::<usize>(),
            1
        );
        assert_eq!(pair.iter().map(|s| s.stock_visits).sum::<usize>(), 3);
        assert_eq!(
            pair.iter().map(|s| s.paired_frustum_reuses).sum::<usize>(),
            2
        );
        assert!(app.world().get::<ViewVisibility>(warm).unwrap().get());

        // A logical scope changing one eye's list must retain its independent evaluator.
        let scope = prepare(&mut app, forest, 4, [(2, Arc::from([]))]);
        assert!(publish(&mut app, views[0], &scope));
        offer(&mut app);
        app.update();
        assert!(!visible(&app, views[0], 2, indexed));
        assert!(visible(&app, views[1], 2, indexed));
        assert!(
            !app.world()
                .resource::<DirectionalShadowCandidateScopes>()
                .stats(views[0])
                .unwrap()
                .paired
        );

        // An edit invalidates even an empty cut. The current member transform wins.
        for view in views {
            assert!(offer_pages(&mut app, view, room, 1, vec![]));
        }
        app.world_mut()
            .entity_mut(room)
            .insert(ShadowSpatialGeneration(2));
        app.world_mut()
            .entity_mut(indexed)
            .insert(GlobalTransform::from_translation(Vec3::X * 20.));
        app.update();
        assert!(views.iter().all(|&view| visible(&app, view, 3, indexed)));
        assert!(views.iter().all(|&view| !visible(&app, view, 2, indexed)));

        // Keep the old reciprocal markers but change one actual plane to break the fit.
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&b)
            .unwrap()[3] = frustum(100.);
        for view in views {
            assert!(offer_pages(&mut app, view, room, 2, vec![(page, 15)]));
        }
        app.update();
        assert!(visible(&app, views[0], 3, indexed));
        assert!(!visible(&app, views[1], 3, indexed));
        let stats = app.world().resource::<DirectionalShadowCandidateScopes>();
        assert!(views.iter().all(|&v| !stats.stats(v).unwrap().paired));
    }

    #[test]
    fn sparse_pages_match_stock_and_forest_for_two_eyes_without_rejected_member_visits() {
        use crate::shadow_spatial::{ShadowPageDomain, ShadowSpatialGeneration};
        let mut app = app();
        app.init_resource::<ShadowCasterCuts>();
        let eye = app.world_mut().spawn_empty().id();
        let mirror = app.world_mut().spawn_empty().id();
        let sun = light(
            &mut app,
            [
                (
                    eye,
                    vec![frustum(0.), frustum(20.), frustum(0.), frustum(20.)],
                ),
                (mirror, vec![frustum(100.); 4]),
            ],
        );
        let view = DirectionalShadowView {
            camera: eye,
            light: sun,
        };
        let reflected = DirectionalShadowView {
            camera: mirror,
            light: sun,
        };
        let room = app.world_mut().spawn(ShadowSpatialGeneration(7)).id();
        let main_page = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let mirror_page = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let outside = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let forest = app.world_mut().spawn_empty().id();
        let dual = caster(&mut app, forest, 0.);
        app.world_mut()
            .entity_mut(dual)
            .insert(ShadowCasterPage(main_page));
        let upstream = ordinary_caster(&mut app, 0.);
        let from_sun = GlobalTransform::from_translation(Vec3::new(0., 0., 500.));
        assert!(!frustum(0.).intersects_obb(
            app.world().get::<Aabb>(upstream).unwrap(),
            &from_sun.affine(),
            true,
            true
        ));
        app.world_mut()
            .entity_mut(upstream)
            .insert((from_sun, ShadowCasterPage(main_page)));
        let reflected_only = ordinary_caster(&mut app, 100.);
        app.world_mut()
            .entity_mut(reflected_only)
            .insert(ShadowCasterPage(mirror_page));
        for _ in 0..32 {
            let hidden = ordinary_caster(&mut app, 300.);
            app.world_mut()
                .entity_mut(hidden)
                .insert(ShadowCasterPage(outside));
        }
        let exception = ordinary_caster(&mut app, 300.);
        app.world_mut()
            .entity_mut(exception)
            .insert((ShadowCasterPage(outside), NoFrustumCulling));
        // Stock geometry plus the current forest replacement on C2 is the control.
        let scope = prepare(&mut app, forest, 4, [(2, Arc::from([]))]);
        assert!(publish(&mut app, view, &scope));
        app.update();
        let expected = visible_sets(&app, view);
        let expected_reflected = visible_sets(&app, reflected);
        assert!(expected[0].contains(&upstream) && expected[2].contains(&upstream));
        assert!(expected[0].contains(&dual) && !expected[2].contains(&dual));
        assert!(expected.iter().all(|s| s.contains(&exception)));
        assert!(
            expected_reflected
                .iter()
                .all(|s| s.contains(&reflected_only))
        );
        assert!(publish(&mut app, view, &scope));
        assert!(offer_pages(
            &mut app,
            view,
            room,
            7,
            vec![(main_page, 0b0101)]
        ));
        assert!(offer_pages(
            &mut app,
            reflected,
            room,
            7,
            vec![(mirror_page, 0b1111)]
        ));
        app.update();
        assert_eq!(visible_sets(&app, view), expected);
        assert_eq!(visible_sets(&app, reflected), expected_reflected);
        let stats = app.world().resource::<DirectionalShadowCandidateScopes>();
        for (key, visits) in [(view, 2), (reflected, 1)] {
            let stats = stats.stats(key).unwrap();
            assert_eq!(
                (
                    stats.spatial_hit_pages,
                    stats.spatial_fallback_pages,
                    stats.spatial_member_visits,
                    stats.stock_visits
                ),
                (1, 0, visits, 1)
            );
        }
        assert!(app.world().get::<ViewVisibility>(upstream).unwrap().get());
    }

    #[test]
    fn receiver_filters_indexed_members_before_stock_visibility_and_withdraws_in_one_frame() {
        use crate::shadow_spatial::{
            ShadowPageDomain, ShadowReceiverRegion, ShadowSpatialGeneration,
        };
        struct Right;
        impl ShadowReceiverRegion for Right {
            fn outside(&self, bounds: &Aabb) -> bool {
                bounds.center.x < 0.0
            }
        }
        let mut app = app();
        app.init_resource::<ShadowCasterCuts>();
        let eye = app.world_mut().spawn_empty().id();
        let sun = light(&mut app, [(eye, vec![frustum(0.); 4])]);
        let view = DirectionalShadowView {
            camera: eye,
            light: sun,
        };
        let room = app.world_mut().spawn(ShadowSpatialGeneration(1)).id();
        let page = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let left = ordinary_caster(&mut app, 0.);
        app.world_mut().entity_mut(left).insert((
            Aabb {
                center: Vec3A::new(-0.5, 0., 0.),
                half_extents: Vec3A::splat(0.1),
            },
            ShadowCasterPage(page),
        ));
        let other = ordinary_caster(&mut app, 0.);
        app.world_mut()
            .entity_mut(other)
            .insert(ShadowCasterPage(page));
        assert!(offer_pages(&mut app, view, room, 1, vec![(page, 15)]));
        app.world_mut()
            .resource_mut::<ShadowCasterCuts>()
            .set_directional_receiver(view, 3, Arc::new(Right), []);
        app.update();
        assert!(!visible(&app, view, 3, left));
        assert!(visible(&app, view, 2, left));
        assert!(visible(&app, view, 3, other));
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!((stats.receiver_tests, stats.receiver_rejected), (2, 1));
        struct Everywhere;
        impl ShadowReceiverRegion for Everywhere {
            fn outside(&self, _: &Aabb) -> bool {
                panic!("enclosed page should skip every member receiver test");
            }
        }
        assert!(offer_pages(&mut app, view, room, 1, vec![(page, 15)]));
        app.world_mut()
            .resource_mut::<ShadowCasterCuts>()
            .set_directional_receiver(view, 3, Arc::new(Everywhere), [page]);
        app.update();
        let work = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!(
            (work.receiver_tests, work.receiver_interior_members),
            (0, 2)
        );
        assert!(visible(&app, view, 3, left));
        assert!(offer_pages(&mut app, view, room, 1, vec![(page, 15)]));
        app.update();
        assert!(visible(&app, view, 3, left));
    }

    #[test]
    fn sparse_empty_domain_is_distinct_from_stale_missing_and_invalid_authority() {
        use crate::shadow_spatial::{ShadowPageDomain, ShadowSpatialGeneration};
        let mut app = app();
        app.init_resource::<ShadowCasterCuts>();
        let eye = app.world_mut().spawn_empty().id();
        let sun = light(&mut app, [(eye, vec![frustum(0.)])]);
        let view = DirectionalShadowView {
            camera: eye,
            light: sun,
        };
        let room = app.world_mut().spawn(ShadowSpatialGeneration(3)).id();
        let page = app.world_mut().spawn(ShadowPageDomain(room)).id();
        let moved = ordinary_caster(&mut app, 40.);
        app.world_mut()
            .entity_mut(moved)
            .insert(ShadowCasterPage(page));
        let other = app.world_mut().spawn(ShadowSpatialGeneration(4)).id();
        let other_page = app.world_mut().spawn(ShadowPageDomain(other)).id();
        let far = ordinary_caster(&mut app, 200.);
        app.world_mut()
            .entity_mut(far)
            .insert(ShadowCasterPage(other_page));

        assert!(offer_pages(&mut app, view, room, 3, vec![]));
        assert!(offer_pages(&mut app, view, other, 4, vec![]));
        app.update();
        assert_eq!(
            app.world()
                .resource::<DirectionalShadowCandidateScopes>()
                .stats(view)
                .unwrap()
                .spatial_member_visits,
            0
        );

        assert!(offer_pages(&mut app, view, room, 3, vec![]));
        assert!(offer_pages(&mut app, view, other, 4, vec![]));
        app.world_mut()
            .entity_mut(room)
            .insert(ShadowSpatialGeneration(4));
        app.world_mut()
            .entity_mut(moved)
            .insert(GlobalTransform::IDENTITY);
        app.update();
        assert!(visible(&app, view, 0, moved));
        let stats = app
            .world()
            .resource::<DirectionalShadowCandidateScopes>()
            .stats(view)
            .unwrap();
        assert_eq!(
            (stats.spatial_fallback_pages, stats.spatial_member_visits),
            (1, 1)
        );

        for invalid in [vec![(page, 0)], vec![(page, 2)], vec![(page, 1), (page, 1)]] {
            assert!(offer_pages(&mut app, view, room, 4, vec![]));
            assert!(!offer_pages(&mut app, view, room, 4, invalid));
            assert!(offer_pages(&mut app, view, other, 4, vec![]));
            app.update();
            assert!(visible(&app, view, 0, moved));
        }
        assert!(offer_pages(&mut app, view, room, 4, vec![(other_page, 1)]));
        app.update();
        assert!(visible(&app, view, 0, moved));
        // A moved light/eye must not consume an otherwise current empty cut.
        assert!(offer_pages(&mut app, view, other, 4, vec![]));
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&eye)
            .unwrap()[0] = frustum(200.);
        app.update();
        assert!(visible(&app, view, 0, far));
        app.world_mut()
            .get_mut::<CascadesFrusta>(sun)
            .unwrap()
            .frusta
            .get_mut(&eye)
            .unwrap()[0] = frustum(0.);
        app.world_mut()
            .entity_mut(room)
            .remove::<ShadowSpatialGeneration>();
        assert!(offer_pages(&mut app, view, room, 4, vec![]));
        app.update();
        assert!(visible(&app, view, 0, moved));
        app.update();
        assert!(visible(&app, view, 0, moved));
    }
}
