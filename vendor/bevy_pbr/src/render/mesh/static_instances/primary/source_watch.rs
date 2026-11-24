use super::*;
use bevy_camera::visibility::{ListedVisibilityCandidate, ManagedVisibilityCandidate, Visibility};
use bevy_transform::components::Transform;

// Recheck the managed roster on source component changes, without an ECS
// Changed<T> query that would visit every original entity on stable frames.
type AuthoringComponents = (
    ManagedVisibilityCandidate,
    ListedVisibilityCandidate,
    ChildOf,
    StaticMeshInstances,
    SkinnedMesh,
    Lightmap,
    VisibilityRange,
    NoCpuCulling,
    Transform,
    Visibility,
    RenderLayers,
    Aabb,
);
pub(super) type SourceBindings = Arc<SourceRoster>;
pub(super) struct SourceRoster {
    pub(super) draws: MainEntityHashMap<(AssetId<Mesh>, AssetId<StandardMaterial>)>,
    pub(super) meshes: Box<[AssetId<Mesh>]>,
    pub(super) materials: Box<[AssetId<StandardMaterial>]>,
}
impl SourceRoster {
    fn new(
        draws: MainEntityHashMap<(AssetId<Mesh>, AssetId<StandardMaterial>)>,
        mut meshes: Vec<AssetId<Mesh>>,
    ) -> Self {
        meshes.extend(draws.values().map(|x| x.0));
        let mut materials: Vec<_> = draws.values().map(|x| x.1).collect();
        meshes.sort_unstable();
        meshes.dedup();
        materials.sort_unstable();
        materials.dedup();
        Self {
            draws,
            meshes: meshes.into(),
            materials: materials.into(),
        }
    }
}

#[derive(Default, Resource)]
pub(super) struct SourceWatch(Option<Watched>, pub(super) usize);
struct Watched {
    packet: StaticMeshPrimaryPacket,
    observers: [Entity; 4],
    parents: Vec<(
        Entity,
        Option<bevy_ecs::change_detection::Tick>,
        Option<bevy_ecs::change_detection::Tick>,
    )>,
    revision: Arc<AtomicU64>,
    checked: u64,
    source: Option<SourceBindings>,
}

pub(super) fn current(
    world: &mut World,
    packet: Option<&StaticMeshPrimaryPacket>,
) -> Option<(u64, SourceBindings)> {
    world.resource_scope(|world, mut watch: Mut<SourceWatch>| {
        watch.1 = 0;
        if watch
            .0
            .as_ref()
            .is_some_and(|w| packet.is_none_or(|p| !p.same_source(&w.packet)))
        {
            for e in watch.0.take().unwrap().observers {
                let _ = world.despawn(e);
            }
        }
        let packet = packet?;
        let SourceWatch(slot, visits) = &mut *watch;
        if slot.is_none()
            && packet.0.sources.iter().any(|id| {
                *visits += 1;
                !world.entities().contains(id.id())
            })
        {
            return None;
        }
        let w = slot.get_or_insert_with(|| {
            let revision = Arc::new(AtomicU64::new(1));
            let on_insert = revision.clone();
            let on_remove = revision.clone();
            let ids = || packet.0.sources.iter().map(|e| e.id());
            let inserted = world
                .spawn(
                    Observer::new(
                        move |_: On<
                            Insert<(Mesh3d, MeshMaterial3d<StandardMaterial>, MainViewMeshLod)>,
                        >| {
                            on_insert.fetch_add(1, Ordering::Release);
                        },
                    )
                    .with_entities(ids()),
                )
                .id();
            let removed = world
                .spawn(
                    Observer::new(
                        move |_: On<
                            Remove<(Mesh3d, MeshMaterial3d<StandardMaterial>, MainViewMeshLod)>,
                        >| {
                            on_remove.fetch_add(1, Ordering::Release);
                        },
                    )
                    .with_entities(ids()),
                )
                .id();
            let on_author_insert = packet.clone();
            let on_author_remove = packet.clone();
            let ai = world
                .spawn(
                    Observer::new(move |_: On<Insert<AuthoringComponents>>| {
                        on_author_insert.withdraw_steady()
                    })
                    .with_entities(ids()),
                )
                .id();
            let ar = world
                .spawn(
                    Observer::new(move |_: On<Remove<AuthoringComponents>>| {
                        on_author_remove.withdraw_steady()
                    })
                    .with_entities(ids()),
                )
                .id();
            let roots: EntityHashSet = ids()
                .filter_map(|id| world.get::<ChildOf>(id).map(ChildOf::parent))
                .collect();
            let parents = roots
                .into_iter()
                .map(|id| {
                    let e = world.get_entity(id).ok();
                    (
                        id,
                        e.and_then(|e| e.get_change_ticks::<GlobalTransform>())
                            .map(|t| t.changed),
                        e.and_then(|e| {
                            e.get_change_ticks::<bevy_camera::visibility::InheritedVisibility>()
                        })
                        .map(|t| t.changed),
                    )
                })
                .collect();
            Watched {
                packet: packet.clone(),
                observers: [inserted, removed, ai, ar],
                parents,
                revision,
                checked: 0,
                source: None,
            }
        });
        if w.packet.0.authority.withdrawn.load(Ordering::Acquire)
            || w.parents.iter().any(|&(id, transform, visibility)| {
                world.get_entity(id).map_or(true, |e| {
                    e.get_change_ticks::<GlobalTransform>().map(|t| t.changed) != transform
                        || e.get_change_ticks::<bevy_camera::visibility::InheritedVisibility>()
                            .map(|t| t.changed)
                            != visibility
                })
            })
        {
            w.packet.withdraw_steady();
            return None;
        }
        let epoch = w.revision.load(Ordering::Acquire);
        if epoch != w.checked {
            w.checked = epoch;
            let mut alternatives = Vec::new();
            w.source = packet
                .0
                .sources
                .iter()
                .map(|&id| {
                    *visits += 1;
                    let e = world.get_entity(id.id()).ok()?;
                    if !e.contains::<ManagedVisibilityCandidate>()
                        || e.contains::<ListedVisibilityCandidate>()
                        || e.contains::<NoCpuCulling>()
                        || e.contains::<SkinnedMesh>()
                        || e.contains::<VisibilityRange>()
                        || e.contains::<Lightmap>()
                    {
                        return None;
                    }
                    let mesh = e.get::<Mesh3d>()?.id();
                    let material = e.get::<MeshMaterial3d<StandardMaterial>>()?.id();
                    if let Some(alternate) = e.get::<MainViewMeshLod>() {
                        if alternate.0.source != mesh || alternate.0.material != material {
                            return None;
                        }
                        alternatives.push(alternate.0.target);
                    }
                    Some((id, (mesh, material)))
                })
                .collect::<Option<_>>()
                .map(|draws| Arc::new(SourceRoster::new(draws, alternatives)));
        }
        Some((epoch, w.source.clone()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_roster_visits_no_source_and_component_removal_rechecks_ownership() {
        let mut world = World::new();
        world.init_resource::<SourceWatch>();
        let source = world
            .spawn((
                ManagedVisibilityCandidate,
                Mesh3d(default()),
                MeshMaterial3d::<StandardMaterial>(default()),
            ))
            .id();
        let alias = world.spawn_empty().id();
        let p = StaticMeshPrimaryPacket::new(
            NonZeroU64::new(9).unwrap(),
            [source.into()],
            [alias.into()],
        )
        .unwrap();
        let (first, old) = current(&mut world, Some(&p)).unwrap();
        let (same, retained) = current(&mut world, Some(&p)).unwrap();
        assert_eq!(first, same);
        assert!(Arc::ptr_eq(&old, &retained));
        assert_eq!(world.resource::<SourceWatch>().1, 0);
        world
            .entity_mut(source)
            .remove::<ManagedVisibilityCandidate>();
        assert!(current(&mut world, Some(&p)).is_none());
        assert!(p.0.authority.withdrawn.load(Ordering::Acquire));
        assert!(current(&mut world, None).is_none());
    }
}
