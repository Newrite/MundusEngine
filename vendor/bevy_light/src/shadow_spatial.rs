//! Transient light-query hits from the owner's persistent spatial hierarchy.
//! The renderer retains ordinary visibility predicates and stock fallbacks.
use crate::directional_shadow_candidates::DirectionalShadowView;
use bevy_camera::primitives::Frustum;
use bevy_ecs::{
    entity::{EntityHashMap, EntityHashSet},
    prelude::*,
    system::SystemParam,
};
use std::collections::BTreeMap;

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
}

pub(crate) struct DirectionalCut {
    frusta: Vec<Frustum>,
    domains: EntityHashMap<PageCut>,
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
        mut pages: Vec<(Entity, u8)>,
    ) -> bool {
        let Some(full) = lane_mask(frusta.len()) else {
            self.directional.remove(&view);
            return false;
        };
        let cut = self
            .directional
            .entry(view)
            .or_insert_with(|| DirectionalCut {
                frusta: frusta.to_vec(),
                domains: Default::default(),
            });
        if !cut.matches(frusta) {
            cut.domains.clear();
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
        page: impl Fn(&EntityHashSet, u8, bool) + Send + Sync,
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
                        page(&members.0, mask, hit);
                    }
                });
        }
    }
}
