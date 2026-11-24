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
pub(super) struct SourceWatch(EntityHashMap<WatchSlot>);
#[derive(Default)]
struct WatchSlot(Option<Watched>, usize);
struct Watched {
    planar: bool,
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
    eye: Entity,
    packet: Option<&StaticMeshPrimaryPacket>,
) -> (usize, Option<(u64, SourceBindings)>) {
    world.resource_scope(|world, mut watchers: Mut<SourceWatch>| {
        let mut watch = watchers.0.remove(&eye).unwrap_or_default();
        watch.1 = 0;
        let planar = world.get::<crate::PlanarWaterCapture>(eye).is_some();
        let result = (|| {
            if watch.0.as_ref().is_some_and(|w| {
                w.planar != planar || packet.is_none_or(|p| !p.same_source(&w.packet))
            }) {
                for e in watch.0.take().unwrap().observers {
                    let _ = world.despawn(e);
                }
            }
            let packet = packet?;
            let WatchSlot(slot, visits) = &mut watch;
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
                type Stock = (Mesh3d, MeshMaterial3d<StandardMaterial>);
                type Main = (Mesh3d, MeshMaterial3d<StandardMaterial>, MainViewMeshLod);
                let inserted = if planar {
                    Observer::new(move |_: On<Insert<Stock>>| {
                        on_insert.fetch_add(1, Ordering::Release);
                    })
                } else {
                    Observer::new(move |_: On<Insert<Main>>| {
                        on_insert.fetch_add(1, Ordering::Release);
                    })
                };
                let removed = if planar {
                    Observer::new(move |_: On<Remove<Stock>>| {
                        on_remove.fetch_add(1, Ordering::Release);
                    })
                } else {
                    Observer::new(move |_: On<Remove<Main>>| {
                        on_remove.fetch_add(1, Ordering::Release);
                    })
                };
                let inserted = world.spawn(inserted.with_entities(ids())).id();
                let removed = world.spawn(removed.with_entities(ids())).id();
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
                    planar,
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
                        if !planar && let Some(alternate) = e.get::<MainViewMeshLod>() {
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
        })();
        let visits = watch.1;
        if packet.is_some() {
            watchers.0.insert(eye, watch);
        }
        (visits, result)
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
        let (first, old) = current(&mut world, alias, Some(&p)).1.unwrap();
        let (same, retained) = current(&mut world, alias, Some(&p)).1.unwrap();
        assert_eq!(first, same);
        assert!(Arc::ptr_eq(&old, &retained));
        assert_eq!(world.resource::<SourceWatch>().0[&alias].1, 0);
        let other = world.spawn_empty().id();
        let q =
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [source.into()], [other.into()]).unwrap();
        assert!(current(&mut world, other, Some(&q)).1.is_some());
        // Retiring another eye's observers cannot detach this eye's authoring guard.
        assert!(current(&mut world, other, None).1.is_none());
        assert_eq!(current(&mut world, alias, Some(&p)).0, 0);
        world
            .entity_mut(source)
            .remove::<ManagedVisibilityCandidate>();
        assert!(current(&mut world, alias, Some(&p)).1.is_none());
        assert!(p.0.authority.withdrawn.load(Ordering::Acquire));
        assert!(current(&mut world, alias, None).1.is_none());
    }
}
