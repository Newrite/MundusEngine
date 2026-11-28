//! Positive stock visibility replay after a physical directional group draw.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::Instant,
};

use bevy::{
    camera::visibility::CascadesVisibleEntities,
    diagnostic::FrameCount,
    light::{
        Cascades, check_dir_light_mesh_visibility,
        directional_shadow_candidates::{
            DirectionalShadowCandidateOf, DirectionalShadowCandidateScopes, DirectionalShadowScope,
            DirectionalShadowScopeReader, DirectionalShadowView,
        },
    },
    prelude::*,
};
use mundus_world::hlod::HlodNode;

use crate::forest_discovery::dispatch::DispatchForestDiscovery;

use super::{
    DirectionalForestView, DirectionalForestViews, Driver, ForestTierStartup, Group, Stream,
};

pub(in crate::forest_view::runtime) type CasterLists<'w, 's> =
    Query<'w, 's, (&'static Cascades, &'static CascadesVisibleEntities)>;

pub(super) struct CasterList<'a> {
    primary: &'a [Entity],
    shared: &'a [Entity],
}

impl<'a> CasterList<'a> {
    pub(super) fn current(lists: &'a CasterLists, view: DirectionalForestView) -> Option<Self> {
        let pass = view.pass;
        let index = pass.cascade as usize;
        let (cascades, lists) = lists.get(pass.sun).ok()?;
        let cascade = cascades.cascades.get(&pass.eye)?.get(index)?;
        if cascade.clip_from_world.to_cols_array().map(f32::to_bits) != view.clip_from_world {
            return None;
        }
        let entities = |eye| Some(lists.entities.get(&eye)?.get(index)?.entities.as_slice());
        Some(Self {
            primary: entities(pass.eye)?,
            shared: cascade.shared_with.and_then(entities).unwrap_or_default(),
        })
    }

    fn contains(&self, entity: Entity) -> bool {
        self.primary.binary_search(&entity).is_ok() || self.shared.binary_search(&entity).is_ok()
    }

    pub(super) fn missing(
        &self,
        group: &Arc<Group>,
        previous: Option<&MissingCaster>,
    ) -> Option<MissingCaster> {
        if let Some(previous) = previous
            && std::ptr::eq(previous.group.as_ptr(), Arc::as_ptr(group))
            && !self.contains(previous.entity)
        {
            return Some(previous.clone());
        }
        let entity = group
            .source
            .covered
            .iter()
            .copied()
            .find(|&entity| !self.contains(entity))?;
        Some(MissingCaster {
            group: Arc::downgrade(group),
            entity,
        })
    }

    pub(super) fn recovered(&self, witness: &MissingCaster) -> bool {
        self.contains(witness.entity)
    }
}

#[derive(Clone)]
pub(super) struct MissingCaster {
    pub(super) group: Weak<Group>,
    entity: Entity,
}

type Address = (HlodNode, AssetId<StandardMaterial>);

#[derive(Resource, Default)]
struct VisibilityOwner {
    scopes: BTreeMap<Address, MemberScope>,
    views: BTreeSet<DirectionalShadowView>,
}

struct MemberScope {
    root: Entity,
    owner: ScopeOwner,
    ids: Box<[Entity]>,
    replays: BTreeMap<DirectionalShadowView, Replay>,
}

struct Replay {
    cascades: Box<[usize]>,
    scope: Option<DirectionalShadowScope>,
}

struct ScopeOwner(Arc<Group>, usize);

impl ScopeOwner {
    fn same(&self, other: &Self) -> bool {
        self.1 == other.1 && Arc::ptr_eq(&self.0, &other.0)
    }

    fn source_ids(&self) -> Box<[Entity]> {
        self.0.materials[self.1]
            .stock
            .draws()
            .map(|draw| draw.id())
            .collect()
    }
}

struct Desired {
    owner: ScopeOwner,
    views: BTreeMap<DirectionalShadowView, BTreeSet<usize>>,
}

pub(in crate::forest_view::runtime) fn install(app: &mut App) {
    app.init_resource::<DirectionalShadowCandidateScopes>()
        .init_resource::<VisibilityOwner>()
        .add_systems(
            PostUpdate,
            (bind, publish)
                .chain()
                .after(DispatchForestDiscovery)
                .before(check_dir_light_mesh_visibility),
        )
        .add_systems(PostUpdate, observe.after(check_dir_light_mesh_visibility));
}

fn desired(world: &World) -> Option<BTreeMap<Address, Desired>> {
    let driver = world.get_resource::<Driver>()?;
    let frame = world.get_resource::<FrameCount>()?.0;
    let policy = driver.directional_policy()?;
    let scope = world
        .get_resource::<ForestTierStartup>()?
        .request_scope(world.get_resource::<Stream>()?)?;
    let views = world.get_resource::<DirectionalForestViews>()?;
    let mut result = BTreeMap::new();
    if !policy.visibility_replay {
        return Some(result);
    }
    for view in views.current(&scope) {
        let mut remaining = policy.max_source_draws.get() as usize;
        let cascade = usize::try_from(view.pass.cascade).ok()?;
        let shadow_view = DirectionalShadowView {
            camera: view.pass.eye,
            light: view.pass.sun,
        };
        for ((pass, _), cut) in driver
            .directional()
            .cuts
            .iter()
            .chain(&driver.directional().incumbents)
        {
            if *pass != view.pass {
                continue;
            }
            if cut.source_draws > remaining
                || cut
                    .receipt
                    .frame()
                    .is_none_or(|issued| frame.wrapping_sub(issued) > 1)
            {
                continue;
            }
            remaining -= cut.source_draws;
            for group in &*cut.groups {
                if !view.intersects(group.bounds) {
                    continue;
                }
                for (index, part) in group.materials.iter().enumerate() {
                    result
                        .entry((group.node, part.material))
                        .or_insert_with(|| Desired {
                            owner: ScopeOwner(group.clone(), index),
                            views: BTreeMap::new(),
                        })
                        .views
                        .entry(shadow_view)
                        .or_default()
                        .insert(cascade);
                }
            }
        }
    }
    Some(result)
}

fn bind(world: &mut World) {
    let wanted = desired(world).unwrap_or_default();
    world.resource_scope(|world, mut owner: Mut<VisibilityOwner>| {
        owner.scopes.retain(|key, scope| {
            if wanted
                .get(key)
                .is_some_and(|next| next.owner.same(&scope.owner))
            {
                return true;
            }
            world.despawn(scope.root);
            false
        });
        for (key, next) in wanted {
            use std::collections::btree_map::Entry;
            let scope = match owner.scopes.entry(key) {
                Entry::Occupied(scope) => scope.into_mut(),
                Entry::Vacant(slot) => {
                    let mut ids = next.owner.source_ids();
                    ids.sort_unstable();
                    if ids.iter().any(|&id| {
                        world.get_entity(id).is_err()
                            || world.get::<DirectionalShadowCandidateOf>(id).is_some()
                    }) {
                        continue;
                    }
                    let root = world.spawn_empty().id();
                    for &id in &ids {
                        world
                            .entity_mut(id)
                            .insert(DirectionalShadowCandidateOf(root));
                    }
                    slot.insert(MemberScope {
                        root,
                        owner: next.owner,
                        ids,
                        replays: BTreeMap::new(),
                    })
                }
            };
            scope
                .replays
                .retain(|view, _| next.views.contains_key(view));
            for (view, cascades) in next.views {
                let cascades: Box<[_]> = cascades.into_iter().collect();
                let replay = scope.replays.entry(view).or_insert_with(|| Replay {
                    cascades: Box::new([]),
                    scope: None,
                });
                if replay.cascades != cascades {
                    *replay = Replay {
                        cascades,
                        scope: None,
                    };
                }
            }
        }
    });
}

fn publish(
    reader: DirectionalShadowScopeReader,
    mut selections: ResMut<DirectionalShadowCandidateScopes>,
    mut owner: ResMut<VisibilityOwner>,
) {
    let started = Instant::now();
    let VisibilityOwner { scopes, views } = &mut *owner;
    views.clear();
    for scope in scopes.values_mut() {
        for (&view, replay) in &mut scope.replays {
            if replay.scope.is_none() {
                // Only the first matching source generation gathers bounds.
                // A later move is handled by the stock per-entity test.
                replay.scope = reader.prepare_enclosed_replay(
                    scope.root,
                    view,
                    replay.cascades.clone(),
                    &scope.ids,
                    scope.ids.len(),
                );
            }
            let Some(prepared) = replay.scope.as_ref() else {
                continue;
            };
            if reader.publish(&mut selections, view, prepared, None) {
                views.insert(view);
            } else {
                replay.scope = None;
            }
        }
    }
    if !scopes.is_empty() {
        debug!(
            scopes = scopes.len(),
            views = views.len(),
            publish_us = started.elapsed().as_micros() as u64,
            "directional forest visibility scopes"
        );
    }
}

fn observe(
    frame: Res<FrameCount>,
    selections: Res<DirectionalShadowCandidateScopes>,
    owner: Res<VisibilityOwner>,
) {
    for &view in &owner.views {
        if let Some(stats) = selections.stats(view) {
            debug!(
                frame = frame.0,
                ?view,
                ?stats,
                "directional forest stock visibility work"
            );
        }
    }
}
