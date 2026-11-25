//! Transient light-query hits from the owner's persistent spatial hierarchy.
//! The renderer retains ordinary visibility predicates and stock fallbacks.
use crate::directional_shadow_candidates::DirectionalShadowView;
use bevy_camera::primitives::{Aabb, Frustum, Sphere};
use bevy_ecs::{
    entity::{EntityHashMap, EntityHashSet},
    prelude::*,
    system::SystemParam,
};
use std::{collections::BTreeMap, sync::Arc};

mod local_visibility;
pub use local_visibility::{LocalShadowVisibility, LocalShadowWork};

/// A rigid bounded draw indexed by this page. Independent of replacement geometry.
#[derive(Component)]
#[relationship(relationship_target = ShadowPageCasters)]
pub struct ShadowCasterPage(pub Entity);

/// ECS-maintained roster of a page's spatially indexed casters.
#[derive(Component)]
#[relationship_target(relationship = ShadowCasterPage)]
pub struct ShadowPageCasters(EntityHashSet);

/// The room generation entity owning this page's world-space bounds.
#[derive(Component)]
#[relationship(relationship_target = ShadowDomainPages)]
pub struct ShadowPageDomain(pub Entity);

/// ECS-maintained roots for a domain that needs stock fallback.
#[derive(Component)]
#[relationship_target(relationship = ShadowPageDomain)]
pub struct ShadowDomainPages(EntityHashSet);

/// Revision of the room's indexed bounds and membership. Advance before any
/// change that could invalidate a previously published cut, including changes
/// to a rejected page. Withdraw unverified members until their bounds are current.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShadowSpatialGeneration(pub u64);

/// Publish current complete cuts after bounds/transform and light-frustum updates.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PrepareShadowCasterCuts;

/// Complete domain cuts for this visibility check. Empty hit lists are valid;
/// missing publications use stock traversal. Each physical view keeps its own frusta.
#[derive(Resource, Default)]
pub struct ShadowCasterCuts {
    pub(crate) directional: BTreeMap<DirectionalShadowView, DirectionalCut>,
    pub(crate) local: BTreeMap<LocalShadowMap, DirectionalCut>,
    local_work: BTreeMap<LocalShadowMap, LocalShadowWork>,
}

/// A local shadow map is shared by all cameras seeing its light.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum LocalShadowMap {
    Point(Entity),
    Spot(Entity),
}

impl LocalShadowMap {
    fn faces(self) -> usize {
        match self {
            Self::Point(_) => 6,
            Self::Spot(_) => 1,
        }
    }
}

/// A physical cascade receiver region. The page owner certifies that a bounded
/// member's entire stock raster lies in the supplied world-space box.
pub trait ShadowReceiverRegion: Send + Sync {
    /// True when the entire world bound misses the guarded caster region.
    fn outside(&self, bounds: &Aabb) -> bool;
    /// Certifies that no enclosed member can be rejected by this receiver region.
    fn contains(&self, _bounds: &Aabb) -> bool {
        false
    }
}

/// Whether this light has a bounded fixed-tap sampling radius.
pub fn fixed_directional_shadow_filter(light: &crate::DirectionalLight) -> bool {
    #[cfg(feature = "experimental_pbr_pcss")]
    {
        light.soft_shadow_size.is_none()
    }
    #[cfg(not(feature = "experimental_pbr_pcss"))]
    {
        let _ = light;
        true
    }
}

pub(crate) struct DirectionalCut {
    frusta: Vec<Frustum>,
    domains: EntityHashMap<PageCut>,
    pub(crate) receiver: Option<(usize, Arc<dyn ShadowReceiverRegion>)>,
    pub(crate) receiver_interior: EntityHashSet,
    range_sphere: Option<[f32; 4]>,
}

struct PageCut {
    generation: u64,
    hits: Vec<(Entity, u8)>,
}

impl ShadowCasterCuts {
    /// Publish all intersecting pages of one indexed room. Bit i denotes a
    /// potentially intersecting cascade i. Pages must be unique, each with a
    /// nonzero in-range mask. Omitting any intersecting page is incorrect.
    /// Invalid masks or duplicate roots withdraw the domain's prior publication.
    /// Root ownership, room generation and the physical frusta are rechecked
    /// by the consumer. A failed check uses stock visibility.
    pub fn publish_directional(
        &mut self,
        view: DirectionalShadowView,
        frusta: &[Frustum],
        domain: Entity,
        generation: u64,
        pages: Vec<(Entity, u8)>,
    ) -> bool {
        publish(
            &mut self.directional,
            view,
            frusta,
            None,
            domain,
            generation,
            pages,
        )
    }

    /// Also test boundary members inside the already-published page cut.
    /// The producer supplies the same receiver region used to prune whole pages.
    pub fn set_directional_receiver(
        &mut self,
        view: DirectionalShadowView,
        cascade: usize,
        region: Arc<dyn ShadowReceiverRegion>,
        interior_pages: impl IntoIterator<Item = Entity>,
    ) {
        if let Some(cut) = self.directional.get_mut(&view) {
            cut.receiver = Some((cascade, region));
            cut.receiver_interior.extend(interior_pages);
        }
    }

    /// Exact visibility work from the most recent check for this physical light.
    pub fn local_work(&self, map: LocalShadowMap) -> Option<&LocalShadowWork> {
        self.local_work.get(&map)
    }

    /// Publish a room's complete intersecting local-light pages. Point masks use
    /// the stock cube-face order and spot masks use bit zero. Both include the
    /// near and far planes. The consumer checks the actual frusta and range sphere.
    pub fn publish_local(
        &mut self,
        map: LocalShadowMap,
        frusta: &[Frustum],
        sphere: &Sphere,
        domain: Entity,
        generation: u64,
        pages: Vec<(Entity, u8)>,
    ) -> bool {
        if frusta.len() != map.faces()
            || !sphere.center.is_finite()
            || !sphere.radius.is_finite()
            || sphere.radius < 0.
        {
            self.local.remove(&map);
            return false;
        }
        publish(
            &mut self.local,
            map,
            frusta,
            Some(sphere.center.extend(sphere.radius).to_array()),
            domain,
            generation,
            pages,
        )
    }
}

fn publish<K: Ord>(
    cuts: &mut BTreeMap<K, DirectionalCut>,
    key: K,
    frusta: &[Frustum],
    range_sphere: Option<[f32; 4]>,
    domain: Entity,
    generation: u64,
    mut pages: Vec<(Entity, u8)>,
) -> bool {
    let Some(full) = lane_mask(frusta.len()) else {
        cuts.remove(&key);
        return false;
    };
    let cut = cuts.entry(key).or_insert_with(|| DirectionalCut {
        frusta: frusta.to_vec(),
        domains: Default::default(),
        receiver: None,
        receiver_interior: Default::default(),
        range_sphere,
    });
    if !cut.matches(frusta) || cut.range_sphere != range_sphere {
        cut.range_sphere = range_sphere;
        cut.domains.clear();
        cut.receiver = None;
        cut.receiver_interior.clear();
        cut.frusta = frusta.to_vec();
    }
    cut.domains.remove(&domain);
    pages.sort_unstable_by_key(|(page, _)| *page);
    if pages
        .iter()
        .any(|(_, mask)| *mask == 0 || mask & !full != 0)
        || pages.windows(2).any(|pair| pair[0].0 == pair[1].0)
    {
        return false;
    }
    cut.domains.insert(
        domain,
        PageCut {
            generation,
            hits: pages,
        },
    );
    true
}

fn lane_mask(count: usize) -> Option<u8> {
    (1..=8)
        .contains(&count)
        .then(|| ((1u16 << count) - 1) as u8)
}

impl DirectionalCut {
    pub(crate) fn current(&self, frusta: &[Frustum]) -> bool {
        !self.domains.is_empty() && self.matches(frusta)
    }

    fn matches(&self, frusta: &[Frustum]) -> bool {
        self.frusta.len() == frusta.len() && self.frusta.iter().zip(frusta).all(|(a, b)| a.0 == b.0)
    }
}

/// No per-page membership reads for rejected subtrees of an authorized room.
#[derive(SystemParam)]
pub(crate) struct SpatialPages<'w, 's> {
    domains: Query<
        'w,
        's,
        (
            Entity,
            &'static ShadowDomainPages,
            Option<&'static ShadowSpatialGeneration>,
        ),
    >,
    owners: Query<'w, 's, &'static ShadowPageDomain>,
    rosters: Query<'w, 's, (Entity, &'static ShadowPageCasters)>,
    orphans: Query<'w, 's, Entity, (With<ShadowPageCasters>, Without<ShadowPageDomain>)>,
    selected: Local<'s, EntityHashMap<(u8, bool)>>,
}

impl SpatialPages<'_, '_> {
    /// Visit sparse hits for each complete domain, otherwise its stock pages.
    pub(crate) fn visit(
        &mut self,
        cut: &DirectionalCut,
        full: u8,
        page: impl Fn(Entity, &EntityHashSet, u8, bool) + Send + Sync,
    ) {
        let selected = &mut *self.selected;
        selected.clear();
        for (domain, roots, generation) in &self.domains {
            let valid = cut.domains.get(&domain).filter(|cut| {
                generation.is_some_and(|version| version.0 == cut.generation)
                    && cut.hits.iter().all(|(root, _)| {
                        self.owners.get(*root).is_ok_and(|owner| owner.0 == domain)
                    })
            });
            if let Some(valid) = valid {
                selected.extend(valid.hits.iter().map(|&(root, mask)| (root, (mask, true))));
            } else {
                selected.extend(roots.0.iter().map(|&root| (root, (full, false))));
            }
        }
        selected.extend(self.orphans.iter().map(|root| (root, (full, false))));
        if !selected.is_empty() {
            self.rosters
                .par_iter_many(selected.keys().copied())
                .for_each(|roster| {
                    if let Ok((root, members)) = roster {
                        let (mask, hit) = selected[&root];
                        page(root, &members.0, mask, hit);
                    }
                });
        }
    }
}
