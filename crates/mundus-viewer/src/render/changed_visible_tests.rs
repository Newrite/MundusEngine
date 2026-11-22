use bevy::{
    ecs::system::SystemState,
    platform::collections::HashSet,
    prelude::*,
    render::{
        camera::{DirtySpecializations, VisibleSpecializations},
        sync_world::{MainEntity, MainEntityHashSet},
        view::{RenderVisibleEntities, RenderVisibleEntitiesClass, RetainedViewEntity},
    },
};
use std::any::TypeId;

type Pair = (Entity, MainEntity);

fn check(world: &mut World, owner: Entity, view: RetainedViewEntity, pending: &HashSet<Pair>) {
    let mut state =
        SystemState::<(Res<DirtySpecializations>, Query<Ref<RenderVisibleEntities>>)>::new(world);
    let (dirty, views) = state.get(world).unwrap();
    let class = views
        .get(owner)
        .unwrap()
        .into_inner()
        .get::<Mesh3d>()
        .unwrap();
    let candidates =
        VisibleSpecializations::for_class::<Mesh3d>(&dirty, view, views.get(owner).unwrap())
            .unwrap();
    let wipe = dirty.views.contains(&view);
    let visible: Vec<_> = class
        .iter_visible()
        .map(|(render, main)| (*render, *main))
        .collect();
    let ordered = if wipe {
        visible.clone()
    } else {
        class
            .added_entities
            .iter()
            .copied()
            .chain(dirty.changed_renderables.iter().filter_map(|main| {
                // Linear oracle: CPU entries precede GPU entries in iter_visible.
                visible.iter().find(|(_, id)| id == main).copied()
            }))
            .collect()
    };
    let specialize: Vec<_> = ordered
        .iter()
        .copied()
        .chain(
            pending
                .iter()
                .copied()
                .filter(|pair| visible.contains(pair)),
        )
        .collect();
    let copy = |(r, m): (&Entity, &MainEntity)| (*r, *m);
    assert_eq!(
        candidates
            .iter_to_specialize(pending)
            .map(copy)
            .collect::<Vec<_>>(),
        specialize
    );
    let mut seen = MainEntityHashSet::default();
    let queue: Vec<_> = ordered
        .into_iter()
        .chain(pending.iter().copied())
        .filter(|(_, m)| seen.insert(*m))
        .collect();
    assert_eq!(
        candidates
            .iter_to_queue(pending, &mut seen)
            .map(copy)
            .collect::<Vec<_>>(),
        queue
    );
    let mut remove: Vec<_> = class.removed_entities.iter().map(|(_, m)| *m).collect();
    if wipe {
        remove.extend(visible.iter().map(|(_, m)| *m));
    } else {
        remove.extend(
            dirty
                .changed_renderables
                .iter()
                .chain(&dirty.removed_renderables)
                .copied(),
        );
    }
    assert_eq!(
        candidates.iter_to_dequeue().copied().collect::<Vec<_>>(),
        remove
    );
}

fn class_mut(world: &mut World, owner: Entity) -> &mut RenderVisibleEntitiesClass {
    world.increment_change_tick();
    world
        .get_mut::<RenderVisibleEntities>(owner)
        .unwrap()
        .into_inner()
        .classes
        .entry(TypeId::of::<Mesh3d>())
        .or_default()
}

#[test]
fn changed_visible_matches_ordered_candidates_across_owners_revisions_and_frames() {
    let pair = |render, main| {
        (
            Entity::from_bits(render),
            MainEntity::from(Entity::from_bits(main)),
        )
    };
    let a = pair(11, 1);
    let b = pair(12, 2);
    let c = pair(13, 3);
    let absent = pair(14, 4);
    let view = RetainedViewEntity::new(a.1, None, 0);
    let shadow = RetainedViewEntity::new(a.1, Some(b.1), 3);
    let pending = HashSet::from_iter([b, c, absent]);
    let mut world = World::new();
    world.init_resource::<DirtySpecializations>();
    let owner = world.spawn(RenderVisibleEntities::default()).id();
    class_mut(&mut world, owner);
    check(&mut world, owner, view, &pending);

    let class = class_mut(&mut world, owner);
    class.entities_cpu_culling.extend([a, b]);
    class
        .entities_cpu_culling
        .sort_unstable_by_key(|(_, main)| *main);
    class.entities_gpu_culling.extend([(b.1, c.0), (c.1, c.0)]);
    class.added_entities.push(b);
    class.removed_entities.push(absent);
    let mut dirty = world.resource_mut::<DirtySpecializations>();
    dirty.changed_renderables.extend([absent.1, c.1, b.1]);
    dirty.removed_renderables.extend([absent.1, b.1]);
    check(&mut world, owner, view, &pending);
    world
        .resource_mut::<DirtySpecializations>()
        .reuse_changed_visible = true;
    check(&mut world, owner, view, &pending);

    // A source update with the same cardinality must not reuse the old intersection.
    world.increment_change_tick();
    let mut dirty = world.resource_mut::<DirtySpecializations>();
    dirty.changed_renderables.remove(&c.1);
    dirty.changed_renderables.insert(a.1);
    check(&mut world, owner, view, &pending);

    // New frame, then a same-frame change to the render entity for a visible main ID.
    class_mut(&mut world, owner).prepare_for_new_frame();
    check(&mut world, owner, view, &pending);
    class_mut(&mut world, owner)
        .entities_cpu_culling
        .iter_mut()
        .find(|p| p.1 == b.1)
        .unwrap()
        .0 = absent.0;
    check(&mut world, owner, view, &pending);
    let other = world.spawn(RenderVisibleEntities::default()).id();
    class_mut(&mut world, other)
        .entities_gpu_culling
        .insert(a.1, b.0);
    check(&mut world, other, shadow, &pending);
    world
        .resource_mut::<DirtySpecializations>()
        .views
        .insert(shadow);
    check(&mut world, owner, shadow, &pending);
    check(&mut world, owner, view, &pending);
}
