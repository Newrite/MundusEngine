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
    pub(super) world_bounds: Option<Aabb>,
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
            world_bounds: None,
            draws,
            meshes: meshes.into(),
            materials: materials.into(),
        }
    }
}

#[derive(Default, Resource)]
pub(super) struct SourceWatch(HashMap<(Address, bool), WatchSlot>);

/// Shared lifecycle subscriptions. Every event targets only the retained
/// scopes actually interested in that entity. No ECS entity per region.
#[derive(Resource, Default)]
struct SourceSubscriptions(EntityHashMap<Vec<(Address, bool)>>);

pub(super) fn install(world: &mut World) {
    if world.contains_resource::<SourceSubscriptions>() {
        return;
    }
    world.init_resource::<SourceSubscriptions>();
    type Stock = (Mesh3d, MeshMaterial3d<StandardMaterial>);
    world.add_observer(
        |e: On<Insert<Stock>>, ids: Res<SourceSubscriptions>, w: Res<SourceWatch>| {
            w.changed(&ids, e.entity, false, false)
        },
    );
    world.add_observer(
        |e: On<Remove<Stock>>, ids: Res<SourceSubscriptions>, w: Res<SourceWatch>| {
            w.changed(&ids, e.entity, false, false)
        },
    );
    world.add_observer(
        |e: On<Insert<MainViewMeshLod>>, ids: Res<SourceSubscriptions>, w: Res<SourceWatch>| {
            w.changed(&ids, e.entity, true, false)
        },
    );
    world.add_observer(
        |e: On<Remove<MainViewMeshLod>>, ids: Res<SourceSubscriptions>, w: Res<SourceWatch>| {
            w.changed(&ids, e.entity, true, false)
        },
    );
    world.add_observer(
        |e: On<Insert<AuthoringComponents>>, ids: Res<SourceSubscriptions>, w: Res<SourceWatch>| {
            w.changed(&ids, e.entity, false, true)
        },
    );
    world.add_observer(
        |e: On<Remove<AuthoringComponents>>, ids: Res<SourceSubscriptions>, w: Res<SourceWatch>| {
            w.changed(&ids, e.entity, false, true)
        },
    );
}
impl SourceWatch {
    fn changed(
        &self,
        sources: &SourceSubscriptions,
        entity: Entity,
        main_only: bool,
        withdraw: bool,
    ) {
        let Some(scopes) = sources.0.get(&entity) else {
            return;
        };
        for address in scopes {
            if let Some(w) = self.0.get(address).and_then(|slot| slot.0.as_ref()) {
                if withdraw {
                    w.packet.withdraw_steady();
                } else if !main_only || !w.planar {
                    w.revision.fetch_add(1, Ordering::Release);
                }
            }
        }
    }
}

#[derive(Default)]
struct WatchSlot(Option<Watched>, usize);
struct Watched {
    planar: bool,
    packet: StaticMeshPrimaryPacket,
    parents: Vec<(
        Entity,
        Option<bevy_ecs::change_detection::Tick>,
        Option<bevy_ecs::change_detection::Tick>,
    )>,
    revision: Arc<AtomicU64>,
    checked: u64,
    source: Option<SourceBindings>,
}

// Expanded world-space union. Used only for a newly covered ordinary
// tranche to certify its previously qualified stock remains within the view.
fn include_world_bounds(entity: &EntityRef, current: Option<Aabb>) -> Option<Aabb> {
    let a = entity.get::<Aabb>()?;
    let transform = entity.get::<GlobalTransform>()?.affine();
    let center = transform.transform_point3a(a.center);
    let half = transform.matrix3.abs() * a.half_extents;
    if !center.is_finite() || !half.is_finite() || a.half_extents.min_element() < 0.0 {
        return None;
    }
    let pad = (center.abs() + half + bevy_math::Vec3A::ONE) * (16.0 * f32::EPSILON);
    let lo = center - half - pad;
    let hi = center + half + pad;
    let (lo, hi) = current.map_or((lo, hi), |b| (lo.min(b.min()), hi.max(b.max())));
    let mut bounds = Aabb::from_min_max(lo.into(), hi.into());
    bounds.half_extents +=
        (bounds.center.abs() + bounds.half_extents + bevy_math::Vec3A::ONE) * (4.0 * f32::EPSILON);
    (bounds.center.is_finite() && bounds.half_extents.is_finite()).then_some(bounds)
}

#[cfg(test)]
fn current(
    world: &mut World,
    eye: Entity,
    packet: Option<&StaticMeshPrimaryPacket>,
) -> (usize, Option<(u64, SourceBindings)>) {
    current_at(world, (eye, None), packet)
}
pub(super) fn current_at(
    world: &mut World,
    address: Address,
    packet: Option<&StaticMeshPrimaryPacket>,
) -> (usize, Option<(u64, SourceBindings)>) {
    current_lane(world, address, false, packet)
}
/// Same-roster handoff keeps the source epoch and the live observer
/// subscriptions. Call only after verifying identical whole-draw membership.
pub(super) fn retarget_current(
    world: &mut World,
    address: Address,
    old: &StaticMeshPrimaryPacket,
    next: &StaticMeshPrimaryPacket,
    epoch: u64,
) -> bool {
    let Some(mut watches) = world.get_resource_mut::<SourceWatch>() else {
        return false;
    };
    let Some(watch) = watches
        .0
        .get_mut(&(address, false))
        .and_then(|slot| slot.0.as_mut())
    else {
        return false;
    };
    if !watch.packet.same_source(old)
        || watch.revision.load(Ordering::Acquire) != epoch
        || watch.checked != epoch
        || watch.source.is_none()
        || old.0.authority.withdrawn.load(Ordering::Acquire)
    {
        return false;
    }
    watch.packet = next.clone();
    true
}

pub(super) fn current_delta(
    world: &mut World,
    address: Address,
    packet: Option<&StaticMeshPrimaryPacket>,
) -> (usize, Option<(u64, SourceBindings)>) {
    current_lane(world, address, true, packet)
}
fn current_lane(
    world: &mut World,
    address: Address,
    delta: bool,
    packet: Option<&StaticMeshPrimaryPacket>,
) -> (usize, Option<(u64, SourceBindings)>) {
    let eye = address.0;
    let address = (address, delta);
    let authoritative = packet.is_some_and(StaticMeshPrimaryPacket::is_authoritative_regional);
    world.resource_scope(|world, mut watchers: Mut<SourceWatch>| {
        let mut watch = watchers.0.remove(&address).unwrap_or_default();
        watch.1 = 0;
        let planar = world.get::<crate::PlanarWaterCapture>(eye).is_some();
        let result = (|| {
            if watch.0.as_ref().is_some_and(|w| {
                w.planar != planar || packet.is_none_or(|p| !p.same_source(&w.packet))
            }) {
                let old = watch.0.take().unwrap();
                let mut subscriptions = world.resource_mut::<SourceSubscriptions>();
                for id in old.packet.source_ids() {
                    if let Some(owners) = subscriptions.0.get_mut(&id.id()) {
                        owners.retain(|o| *o != address);
                        if owners.is_empty() {
                            subscriptions.0.remove(&id.id());
                        }
                    }
                }
            }
            let packet = packet?;
            if authoritative {
                // Logical membership belongs to the placement owner. Stock mesh and
                // material events do not invalidate an independently cooked product.
                static EMPTY: std::sync::OnceLock<SourceBindings> = std::sync::OnceLock::new();
                let source = EMPTY.get_or_init(|| {
                    Arc::new(SourceRoster::new(MainEntityHashMap::default(), Vec::new()))
                });
                return Some((0, source.clone()));
            }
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
                let ids = || packet.source_ids().iter().map(|id| id.id());
                {
                    let mut subscriptions = world.resource_mut::<SourceSubscriptions>();
                    for id in ids() {
                        subscriptions.0.entry(id).or_default().push(address);
                    }
                }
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
                let mut bounds = None;
                let mut bound_delta = address.1;
                w.source = packet
                    .0
                    .sources
                    .iter()
                    .map(|&id| {
                        *visits += 1;
                        let e = world.get_entity(id.id()).ok()?;
                        if bound_delta {
                            bounds = include_world_bounds(&e, bounds);
                            bound_delta = bounds.is_some();
                        }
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
                    .map(|draws| {
                        let mut source = SourceRoster::new(draws, alternatives);
                        source.world_bounds = bounds;
                        Arc::new(source)
                    });
            }
            Some((epoch, w.source.clone()?))
        })();
        let visits = watch.1;
        if packet.is_some() && !authoritative {
            watchers.0.insert(address, watch);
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
        install(&mut world);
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
        assert_eq!(
            world.resource::<SourceWatch>().0[&((alias, None), false)].1,
            0
        );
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
    #[test]
    fn deferred_second_eye_declaration_keeps_both_source_subscriptions() {
        let mut world = World::new();
        world.init_resource::<SourceWatch>();
        install(&mut world);
        let source = world
            .spawn((
                ManagedVisibilityCandidate,
                Mesh3d(default()),
                MeshMaterial3d::<StandardMaterial>(default()),
            ))
            .id();
        let [main, mirror, main_alias, mirror_alias] =
            core::array::from_fn(|_| world.spawn_empty().id());
        world
            .entity_mut(mirror)
            .insert(crate::PlanarWaterCapture(crate::PlanarWaterLink {
                eye: main,
                mirror,
                eye_target: crate::WaterEyeTarget::Window(main),
                mirror_target: AssetId::default(),
                plane_height: 0.0,
                revision: 1,
            }));
        let packet = |alias| {
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [source.into()], [alias]).unwrap()
        };
        let old = packet(main_alias.into());
        let incoming = packet(mirror_alias.into());
        let (_, main_watch) = current(&mut world, main, Some(&old));
        let (_, mirror_watch) = current(&mut world, mirror, Some(&incoming));
        let (main_epoch, main_roster) = main_watch.unwrap();
        let (mirror_epoch, mirror_roster) = mirror_watch.unwrap();

        let mut queue = bevy_ecs::world::CommandQueue::default();
        let mut commands = Commands::new(&mut queue, &world);
        for _ in [main, mirror] {
            commands
                .entity(source)
                .insert_if_new(ManagedVisibilityCandidate);
        }
        queue.apply(&mut world);

        for (eye, packet, epoch, roster) in [
            (main, &old, main_epoch, &main_roster),
            (mirror, &incoming, mirror_epoch, &mirror_roster),
        ] {
            let (visits, current) = current(&mut world, eye, Some(packet));
            let (current_epoch, current_roster) = current.unwrap();
            assert_eq!(visits, 0);
            assert_eq!(current_epoch, epoch);
            assert!(Arc::ptr_eq(&current_roster, roster));
        }
        assert!(current(&mut world, mirror, None).1.is_none());
        assert!(world.get::<ManagedVisibilityCandidate>(source).is_some());
        assert!(current(&mut world, main, Some(&old)).1.is_some());

        assert!(current(&mut world, mirror, Some(&incoming)).1.is_some());
        world
            .entity_mut(source)
            .insert(Transform::from_xyz(1.0, 0.0, 0.0));
        assert!(current(&mut world, main, Some(&old)).1.is_none());
        assert!(current(&mut world, mirror, Some(&incoming)).1.is_none());
    }

    #[test]
    fn retiring_or_revoking_promotion_tranche_never_rechecks_the_incumbent() {
        let mut w = World::new();
        w.init_resource::<SourceWatch>();
        install(&mut w);
        let mut stock = || {
            w.spawn((
                ManagedVisibilityCandidate,
                Mesh3d(default()),
                MeshMaterial3d::<StandardMaterial>(default()),
            ))
            .id()
        };
        let s = stock();
        let d = stock();
        let eye = w.spawn_empty().id();
        let target = w.spawn_empty().id();
        let alias = w.spawn_empty().id();
        let key = (eye, Some(NonZeroU64::MIN));
        let old =
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [s.into()], [alias.into()]).unwrap();
        let incoming =
            StaticMeshPrimaryPacket::new(NonZeroU64::MIN, [d.into()], [target.into()]).unwrap();
        let (_, first) = current_at(&mut w, key, Some(&old));
        assert!(first.is_some());
        assert!(current_delta(&mut w, key, Some(&incoming)).1.is_some());
        assert_eq!(current_at(&mut w, key, Some(&old)).0, 0);
        w.entity_mut(d).remove::<ManagedVisibilityCandidate>();
        assert!(current_delta(&mut w, key, Some(&incoming)).1.is_none());
        assert!(incoming.0.authority.withdrawn.load(Ordering::Acquire));
        assert!(!old.0.authority.withdrawn.load(Ordering::Acquire));
        assert_eq!(current_at(&mut w, key, Some(&old)).0, 0);
        current_delta(&mut w, key, None);
        assert!(Arc::ptr_eq(
            &first.unwrap().1,
            &current_at(&mut w, key, Some(&old)).1.unwrap().1
        ));
    }
}
