//! A direct G-buffer packet can retain its actual device bindings across the
//! main-world visibility check. It never retains the camera's uniform offset.
use super::asset_watch::{AssetScope, ScopeClock};
use super::source_watch::{self, SourceBindings, SourceRoster, SourceWatch};
use super::*;
use bevy_app::{App, PostUpdate};
use bevy_asset::{Asset, AssetEvent};
use bevy_camera::visibility::{ListedVisibilityCandidate, ManagedVisibilityCandidate};
use bevy_camera::visibility::{VisibilitySystems, VisibleEntities};
use bevy_ecs::change_detection::Tick;
use bevy_math::Mat4;
use bevy_render::render_phase::{
    AddRenderCommand, BinnedRenderPhaseType, CachedRenderPipelinePhaseItem, DrawFunctions,
};
use bevy_render::{Render, RenderApp, RenderSystems};
use core::ops::Range;

/// Author current room and asset intent after Update and before primary visibility selection.
#[derive(SystemSet, Clone, Debug, PartialEq, Eq, Hash)]
pub struct RequestStaticMeshPrimary;
mod promotion;
mod successor;
pub use promotion::StaticMeshPromotionStatus;

/// A current main-world request. The caller must reissue it after validating
/// the room, immutable source partition, real textures and selected footprint
/// for the current FrameCount. Source residency stays owned during recovery.
#[derive(Component, Clone)]
pub struct StaticMeshPrimaryIntent {
    pub(super) packet: StaticMeshPrimaryPacket,
    frame: u32,
    pub(super) frontier: StaticMeshRangeFrontier,
    planar: Option<PlanarRequest>,
    motion_support: Option<Arc<StaticMeshStockMotionSupport>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PlanarRequest {
    link: crate::PlanarWaterLink,
    world_from_view: Mat4,
    clip_from_view: Mat4,
    size: UVec2,
}

impl StaticMeshPrimaryIntent {
    pub(super) fn is_planar(&self) -> bool {
        self.planar.is_some()
    }

    pub(super) fn matches_packet(&self, p: &StaticMeshPrimaryPacket) -> bool {
        Arc::ptr_eq(&self.packet.0, &p.0)
    }
    pub fn new(
        packet: &StaticMeshPrimaryPacket,
        frame: u32,
        frontier: StaticMeshRangeFrontier,
    ) -> Self {
        Self {
            packet: packet.clone(),
            frame,
            frontier,
            planar: None,
            motion_support: None,
        }
    }

    pub fn planar(
        packet: &StaticMeshPrimaryPacket,
        frame: u32,
        frontier: StaticMeshRangeFrontier,
        link: crate::PlanarWaterLink,
        world_from_view: Mat4,
        clip_from_view: Mat4,
        size: UVec2,
    ) -> Self {
        Self {
            packet: packet.clone(),
            frame,
            frontier,
            planar: Some(PlanarRequest {
                link,
                world_from_view,
                clip_from_view,
                size,
            }),
            motion_support: None,
        }
    }

    /// Permit the exact packet to keep using hardware clipping while its
    /// bounded ordinary work support still pays each deferred phase.
    pub fn with_stock_motion_support(mut self, support: Arc<StaticMeshStockMotionSupport>) -> Self {
        if support.owns(&self.packet) {
            self.motion_support = Some(support);
        }
        self
    }
}

#[derive(PartialEq)]
struct PlanarOptics {
    request: PlanarRequest,
    receiver_pose: Mat4,
    receiver_clip: Mat4,
    receiver_target: Tick,
}

impl PlanarOptics {
    fn current(world: &World, eye: Entity, request: PlanarRequest) -> Option<Self> {
        use crate::{PlanarWaterReceiver, WaterEyeTarget};
        use bevy_camera::{Camera3d, Camera3dDepthLoadOp, Hdr, RenderTarget};
        let link = request.link;
        let mirror = world.get_entity(eye).ok()?;
        let receiver = world.get_entity(link.eye).ok()?;
        if receiver.contains::<crate::CompactPlanarReceiver>() {
            return None;
        }
        let a = receiver.get::<Camera>()?;
        let b = mirror.get::<Camera>()?;
        let origin = receiver.get::<GlobalTransform>()?;
        let reflected = mirror.get::<GlobalTransform>()?;
        let a_size = a.physical_viewport_size()?;
        let receiver_target = receiver.get::<RenderTarget>()?;
        let target_matches = match link.eye_target {
            WaterEyeTarget::Image(id) => receiver_target
                .as_image()
                .is_some_and(|image| image.id() == id),
            WaterEyeTarget::Window(id) => {
                receiver_target.targets_window(&world.get_entity(id).ok()?)
            }
        };
        if link.eye == eye
            || link.mirror != eye
            || receiver.get::<PlanarWaterReceiver>()?.0 != link
            || !target_matches
            || link.eye_target == WaterEyeTarget::Image(link.mirror_target)
            || !matches!(mirror.get::<RenderTarget>()?, RenderTarget::Image(i) if i.handle.id() == link.mirror_target)
            || !a.is_active
            || !b.is_active
            || a.invert_culling
            || b.invert_culling
            || b.order >= a.order
            || !mirror.contains::<Hdr>()
            || !receiver.contains::<Hdr>()
            || !receiver.contains::<Camera3d>()
            || !matches!(
                mirror.get::<Camera3d>()?.depth_load_op,
                Camera3dDepthLoadOp::Clear(0.0)
            )
            || b.viewport.is_some()
            || b.physical_viewport_size()? != request.size
            || UVec2::new(a_size.x.div_ceil(2), a_size.y.div_ceil(2)) != request.size
            || reflected.to_matrix() != request.world_from_view
            || b.clip_from_view() != request.clip_from_view
            || !crate::opaque_snapshot::matches_mirror_optics(
                origin,
                a.clip_from_view(),
                reflected,
                b.clip_from_view(),
                link.plane_height,
            )
        {
            return None;
        }
        Some(Self {
            request,
            receiver_pose: origin.to_matrix(),
            receiver_clip: a.clip_from_view(),
            receiver_target: tick::<RenderTarget>(&receiver)?,
        })
    }
}

#[derive(PartialEq)]
struct PhysicalInputs {
    main: Entity,
    viewport: UVec2,
    target_size: UVec2,
    camera_recipe: [Option<Tick>; 7],
    clip_from_view: Mat4,
    // A whole grazing color range uses hardware clip only. Reusing its
    // measured stock cost requires the same physical camera and viewport.
    forced_clip_camera: Option<(Option<Mat4>, UVec2)>,
    motion_support: Option<Arc<StaticMeshStockMotionSupport>>,
    planar: Option<PlanarOptics>,
    scope: AssetScope,
    assets: [usize; 5],
    source_epoch: u64,
    representatives: Box<[RepresentativeInputs]>,
}

#[derive(PartialEq)]
struct RepresentativeInputs {
    entity: Entity,
    owner: Entity,
    entity_bindings: [Option<Tick>; 16],
    owner_bindings: [Option<Tick>; 16],
    camera_layer_visible: Option<bool>,
}

fn tick<T: Component>(e: &EntityRef) -> Option<Tick> {
    e.get_change_ticks::<T>().map(|t| t.changed)
}

fn binding_ticks(e: &EntityRef) -> [Option<Tick>; 16] {
    [
        tick::<Mesh3d>(e),
        tick::<MeshMaterial3d<StandardMaterial>>(e),
        tick::<GlobalTransform>(e),
        tick::<StaticMeshInstances>(e),
        tick::<StaticMeshInstanceRange>(e),
        tick::<Aabb>(e),
        tick::<bevy_camera::visibility::Visibility>(e),
        tick::<NoAutomaticBatching>(e),
        tick::<NoAutoAabb>(e),
        tick::<NotShadowCaster>(e),
        tick::<NotShadowReceiver>(e),
        tick::<TransmittedShadowReceiver>(e),
        tick::<MeshTag>(e),
        tick::<RenderLayers>(e),
        tick::<bevy_camera::visibility::InheritedVisibility>(e),
        tick::<VisibilityRange>(e),
    ]
}

fn event_watermark<A: Asset>(world: &World) -> Option<usize> {
    let msgs = world.get_resource::<Messages<AssetEvent<A>>>()?;
    msgs.oldest_message_count().checked_add(msgs.len())
}

impl PhysicalInputs {
    fn sample(
        world: &World,
        main: Entity,
        aliases: &[MainEntity],
        source_epoch: u64,
        source: &SourceRoster,
        clock: &mut ScopeClock,
        planar: Option<PlanarRequest>,
        motion_support: Option<&Arc<StaticMeshStockMotionSupport>>,
        regional: bool,
        authoritative: bool,
    ) -> Option<Self> {
        let eye = world.get_entity(main).ok()?;
        let camera = eye.get::<Camera>()?;
        if !camera.is_active
            || !eye.contains::<NoIndirectDrawing>()
            || !eye.contains::<DeferredPrepass>()
            || eye.get::<Msaa>() != Some(&Msaa::Off)
            || eye.contains::<NoCpuCulling>()
            || regional && eye.contains::<crate::PlanarWaterCapture>()
        {
            return None;
        }
        let selected = eye.get::<VisibleEntities>()?.get(TypeId::of::<Mesh3d>());
        let optics = match (eye.get::<crate::PlanarWaterCapture>(), planar) {
            (None, None) => None,
            (Some(capture), Some(request)) if capture.0 == request.link => {
                Some(PlanarOptics::current(world, main, request)?)
            }
            _ => return None,
        };
        let mut scope = AssetScope::new(source);
        if let Some(request) = planar {
            scope.image(request.link.mirror_target);
        }

        let mut forced_clip = false;
        let camera_layers = authoritative.then(|| eye.get::<RenderLayers>().unwrap_or_default());
        let representatives = aliases
            .iter()
            .map(|id| {
                if !authoritative && selected.binary_search(&id.id()).is_err() {
                    return None;
                }
                let alias = world.get_entity(id.id()).ok()?;
                forced_clip |= alias.contains::<NoFrustumCulling>();
                if !alias.contains::<ManagedVisibilityCandidate>()
                    || !alias.contains::<ListedVisibilityCandidate>()
                {
                    return None;
                }
                scope.add(
                    alias.get::<Mesh3d>()?.id(),
                    alias.get::<MeshMaterial3d<StandardMaterial>>()?.id(),
                );
                let owner_id = alias.get::<StaticMeshInstanceRange>()?.storage_owner();
                let owner = world.get_entity(owner_id).ok()?;
                if owner.contains::<DormantStaticMeshInstances>() {
                    return None;
                }
                for entity in [&alias, &owner] {
                    if entity.contains::<SkinnedMesh>()
                        || entity.contains::<Lightmap>()
                        || entity.contains::<VisibilityRange>()
                        || entity.contains::<NoCpuCulling>()
                    {
                        return None;
                    }
                }
                Some(RepresentativeInputs {
                    entity: id.id(),
                    owner: owner_id,
                    entity_bindings: binding_ticks(&alias),
                    owner_bindings: binding_ticks(&owner),
                    camera_layer_visible: camera_layers.map(|layers| {
                        layers.intersects(alias.get::<RenderLayers>().unwrap_or_default())
                    }),
                })
            })
            .collect::<Option<_>>()?;
        scope.finish(world)?;
        let [mesh, image, material] = clock.sample(world, &scope)?;
        let assets = [
            mesh,
            image,
            material,
            event_watermark::<Shader>(world)?,
            event_watermark::<bevy_render::storage::ShaderBuffer>(world)?,
        ];
        let motion_support = motion_support.filter(|_| forced_clip && !regional);
        if let Some(support) = motion_support
            && (!support.current(StaticMeshStockSupportEpoch {
                source: source_epoch,
                assets,
            }) || !support.proves(eye.get::<bevy_camera::primitives::Frustum>()?))
        {
            return None;
        }
        let clip_from_view = if motion_support.is_some() {
            optics
                .as_ref()
                .map_or(camera.clip_from_view(), |o| o.receiver_clip)
        } else {
            camera.clip_from_view()
        };
        let optics = optics.map(|mut optics| {
            if motion_support.is_some() {
                // Actual current reflected optics were checked above. The
                // receiver lens and exact link stay fixed across motion.
                optics.request.world_from_view = Mat4::IDENTITY;
                optics.request.clip_from_view = optics.receiver_clip;
                optics.receiver_pose = Mat4::IDENTITY;
            }
            optics
        });
        Some(Self {
            scope,
            main,
            viewport: camera.physical_viewport_size()?,
            target_size: camera.physical_target_size()?,
            camera_recipe: [
                tick::<bevy_camera::RenderTarget>(&eye),
                tick::<Msaa>(&eye),
                tick::<DepthPrepass>(&eye),
                tick::<NormalPrepass>(&eye),
                tick::<MotionVectorPrepass>(&eye),
                tick::<DeferredPrepass>(&eye),
                // A regional cut tracks its own effective layer membership.
                // An unrelated layer change cannot alter its physical inputs.
                (!authoritative)
                    .then(|| tick::<RenderLayers>(&eye))
                    .flatten(),
            ],
            clip_from_view,
            // Regional geometry uses bounded, independently selected footprints.
            // The owner keeps crossing regions nominated and hardware clips them.
            forced_clip_camera: if forced_clip && !regional {
                let pose = if motion_support.is_some() {
                    None
                } else {
                    Some(eye.get::<GlobalTransform>()?.to_matrix())
                };
                Some((pose, camera.physical_viewport_rect()?.min))
            } else {
                None
            },
            motion_support: motion_support.cloned(),
            planar: optics,
            assets,
            source_epoch,
            representatives,
        })
    }
}

#[cfg(test)]
#[test]
fn regional_layer_sample_tracks_alias_membership_without_unrelated_layers() {
    use bevy_asset::Assets;
    use bevy_camera::RenderTargetInfo;
    use bevy_math::Affine3A;
    use bevy_render::storage::ShaderBuffer;

    let mut world = World::new();
    world.init_resource::<Messages<AssetEvent<Mesh>>>();
    world.init_resource::<Messages<AssetEvent<bevy_image::Image>>>();
    world.init_resource::<Messages<AssetEvent<StandardMaterial>>>();
    world.init_resource::<Messages<AssetEvent<Shader>>>();
    world.init_resource::<Messages<AssetEvent<ShaderBuffer>>>();
    let mut materials = Assets::<StandardMaterial>::default();
    let material = materials.add(StandardMaterial::default());
    world.insert_resource(materials);
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: UVec2::splat(16),
        ..default()
    });
    let eye = world
        .spawn((
            camera,
            NoIndirectDrawing,
            DeferredPrepass,
            Msaa::Off,
            RenderLayers::layer(2).with(9),
            VisibleEntities::default(),
        ))
        .id();
    let owner = world.spawn_empty().id();
    let storage = StaticMeshInstances::new(Arc::new([Affine3A::IDENTITY])).unwrap();
    let mesh = Mesh3d::default();
    let range =
        StaticMeshInstanceRange::new(owner, eye, &storage, mesh.id(), material.id(), 0..1).unwrap();
    let alias = world
        .spawn((
            mesh,
            MeshMaterial3d(material),
            range,
            RenderLayers::layer(2),
            ManagedVisibilityCandidate,
            ListedVisibilityCandidate,
        ))
        .id();
    world
        .get_mut::<VisibleEntities>(eye)
        .unwrap()
        .get_mut(TypeId::of::<Mesh3d>())
        .push(alias);
    let source = SourceRoster {
        world_bounds: None,
        draws: MainEntityHashMap::default(),
        meshes: Box::new([]),
        materials: Box::new([]),
    };
    let sample = |world: &World, clock: &mut ScopeClock, authoritative| {
        PhysicalInputs::sample(
            world,
            eye,
            &[alias.into()],
            0,
            &source,
            clock,
            None,
            None,
            true,
            authoritative,
        )
        .unwrap()
    };
    let mut regional_clock = ScopeClock::default();
    let mut ordinary_clock = ScopeClock::default();
    let initial = sample(&world, &mut regional_clock, true);
    let ordinary = sample(&world, &mut ordinary_clock, false);

    world.increment_change_tick();
    world.entity_mut(eye).insert(RenderLayers::layer(2));
    assert!(sample(&world, &mut regional_clock, true) == initial);
    assert!(sample(&world, &mut ordinary_clock, false) != ordinary);

    world.increment_change_tick();
    world.entity_mut(eye).insert(RenderLayers::layer(9));
    assert!(sample(&world, &mut regional_clock, true) != initial);
}

#[derive(Resource, Default)]
struct Trial {
    eyes: HashMap<Address, (StaticMeshPrimaryIntent, bool)>,
    scoped: HashMap<Address, StaticMeshPrimaryPacket>,
    promotions: HashMap<Address, (StaticMeshPromotionCandidate, bool)>,
}

fn propose(
    frame: Res<FrameCount>,
    mut trial: ResMut<Trial>,
    mut eyes: Query<
        (
            Entity,
            &Camera,
            Has<NoIndirectDrawing>,
            Option<&StaticMeshPrimaryPacket>,
            Option<&StaticMeshPrimaryIntent>,
            Option<&mut CpuVisibilitySelection>,
            Option<&StaticMeshPrimaryCut>,
            Option<&mut CpuVisibilityScopes>,
        ),
        Or<(With<CpuVisibilitySelection>, With<CpuVisibilityScopes>)>,
    >,
) {
    let previous = core::mem::take(&mut trial.eyes);
    trial.scoped.clear();
    trial.promotions.clear();
    for (eye, camera, direct, packet, intent, flat, cut, scopes) in &mut eyes {
        if let Some(mut scopes) = scopes {
            if let Some(cut) = cut {
                for (&key, slot) in &cut.slots {
                    trial.scoped.insert((eye, Some(key)), slot.packet.clone());
                    let (desired, valid) = proposed_selection(
                        eye,
                        frame.0,
                        camera.is_active && direct,
                        &slot.packet,
                        slot.intent.as_ref(),
                    );
                    if scopes.get(key).is_none_or(|s| !s.same_selection(desired)) {
                        scopes.set(key, desired.clone());
                    }
                    if let Some(intent) = valid {
                        trial.eyes.insert(
                            (eye, Some(key)),
                            (
                                intent.clone(),
                                slot.packet.steady_recovery(desired).is_some(),
                            ),
                        );
                    }
                    let staged = slot
                        .successor
                        .as_ref()
                        .filter(|s| valid.is_some() && s.intent.frame == frame.0)
                        .map(|s| {
                            if desired.same_selection(&slot.packet.0.overlap) {
                                &s.added
                            } else {
                                &s.staged
                            }
                        })
                        .or_else(|| slot.preview.as_ref().map(|p| &p.0.selection));
                    scopes.set_staged(key, staged);
                    scopes.set_additional_footprint(key, slot.added.as_ref());
                    scopes.set_footprint(key, &slot.complete);
                    let mut residual = &slot.residual;
                    if let (Some(p), Some(i)) = (&slot.preview, valid)
                        && slot.promotion_frame == Some(frame.0)
                        && !p
                            .0
                            .delta_watch
                            .0
                            .authority
                            .withdrawn
                            .load(Ordering::Acquire)
                        && i.frontier == p.proposal().outgoing().frontier()
                    {
                        let omit = slot.packet.steady_recovery(desired).is_some()
                            && p.0.hint.load(Ordering::Acquire);
                        if omit {
                            residual = &p.0.remaining;
                        }
                        trial.promotions.insert((eye, Some(key)), (p.clone(), omit));
                    }
                    scopes.set_residual(key, residual.clone());
                }
                continue;
            } else if scopes.has_footprints() {
                scopes.clear();
            }
        }
        let Some(mut selection) = flat else { continue };
        if let Some((old, _)) = previous.get(&(eye, None))
            && old.packet.steady_recovery(&selection).is_some()
            && packet.is_none_or(|p| !p.same_source(&old.packet))
        {
            *selection =
                packet.map_or_else(|| old.packet.overlap_selection(), |p| p.overlap_selection());
        }
        let Some(packet) = packet.filter(|p| p.bind_scope(None)) else {
            continue;
        };
        if !selection.same_selection(&packet.0.overlap)
            && packet.steady_recovery(&selection).is_none()
        {
            continue;
        }
        let (desired, valid) =
            proposed_selection(eye, frame.0, direct && camera.is_active, packet, intent);
        if !selection.same_selection(desired) {
            *selection = desired.clone()
        }
        if let Some(intent) = valid {
            trial.eyes.insert(
                (eye, None),
                (intent.clone(), packet.steady_recovery(desired).is_some()),
            );
        }
    }
}

fn proposed_selection<'p, 'i>(
    eye: Entity,
    frame: u32,
    active: bool,
    packet: &'p StaticMeshPrimaryPacket,
    intent: Option<&'i StaticMeshPrimaryIntent>,
) -> (
    &'p CpuVisibilitySelection,
    Option<&'i StaticMeshPrimaryIntent>,
) {
    let valid = intent.filter(|i| {
        active
            && packet.0.authority.bind_eye(eye)
            && !packet.0.authority.withdrawn.load(Ordering::Acquire)
            && i.frame == frame
            && i.matches_packet(packet)
    });
    let hint =
        StaticMeshRangeFrontier::from_hint(packet.0.authority.offer_hint.load(Ordering::Acquire));
    (
        match (valid, hint) {
            (Some(i), Some(old)) => packet.steady_selection(old, i.frontier),
            _ => &packet.0.overlap,
        },
        valid,
    )
}

fn restore_overlap(
    main: &mut World,
    eye: Entity,
    scope: Option<StaticMeshCutScope>,
    packet: &StaticMeshPrimaryPacket,
) {
    if let Some(key) = scope {
        let current = main
            .get::<StaticMeshPrimaryCut>(eye)
            .and_then(|c| c.slots.get(&key))
            .map(|s| {
                (
                    s.packet.overlap_selection(),
                    s.complete.clone(),
                    s.residual.clone(),
                    s.added.clone(),
                )
            });
        if let Some(mut sections) = main.get_mut::<CpuVisibilityScopes>(eye) {
            if let Some((overlap, complete, residual, added)) = current {
                sections.set_additional_footprint(key, added.as_ref());
                sections.set(key, overlap);
                sections.set_footprint(key, &complete);
                sections.set_residual(key, residual);
            } else {
                sections.remove(key);
            }
        }
    } else if let Ok(mut e) = main.get_entity_mut(eye) {
        e.insert(packet.overlap_selection());
    }
}

fn repair_visibility(
    main: &mut World,
    eye: Entity,
    scope: Option<StaticMeshCutScope>,
    packet: &StaticMeshPrimaryPacket,
    work: &mut StaticMeshPrimaryWork,
) {
    restore_overlap(main, eye, scope, packet);
    if let Some(key) = scope {
        let slot = main
            .get::<StaticMeshPrimaryCut>(eye)
            .and_then(|c| c.slots.get(&key));
        let ids = CpuVisibilitySelection::new(packet.0.overlap.candidates().iter().copied().chain(
            slot.into_iter().flat_map(|s| {
                s.packet
                    .0
                    .overlap
                    .candidates()
                    .iter()
                    .chain(s.complete.candidates())
                    .copied()
            }),
        ));
        if let Some(count) =
            bevy_camera::visibility::CpuVisibilityRecovery::repair_members(main, eye, ids)
        {
            work.recovery_candidates += count;
            return;
        }
    }
    work.full_eye_recheck = true;
    bevy_camera::visibility::CpuVisibilityRecovery::restore_current(main, eye);
}

#[cfg(test)]
#[test]
fn independent_eye_intents_with_shared_sources_recover_only_the_withdrawn_eye() {
    use StaticMeshRangeFrontier::{Children, Parent};
    let mut world = World::new();
    world.init_resource::<Trial>();
    world.insert_resource(FrameCount(31));
    let source = MainEntity::from(world.spawn_empty().id());
    let mut add = |tier: StaticMeshRangeFrontier| {
        let child = world.spawn_empty().id().into();
        let parent = world.spawn_empty().id().into();
        let packet = StaticMeshPrimaryPacket::with_tier_aliases(
            NonZeroU64::MIN,
            [source],
            [child],
            [parent],
        )
        .unwrap();
        packet
            .0
            .authority
            .offer_hint
            .store(tier.hint(), Ordering::Release);
        let e = world
            .spawn((
                Camera::default(),
                NoIndirectDrawing,
                packet.clone(),
                packet.overlap_selection(),
                StaticMeshPrimaryIntent::new(&packet, 31, tier),
            ))
            .id();
        (e, packet)
    };
    let (first, p) = add(Children);
    let (second, q) = add(Parent);
    let mut scheduler = Schedule::default();
    scheduler.add_systems(propose);
    scheduler.run(&mut world);
    assert_eq!(world.resource::<Trial>().eyes.len(), 2);
    assert!(
        world
            .get::<CpuVisibilitySelection>(first)
            .unwrap()
            .same_selection(p.steady_selection(Children, Children))
    );
    assert!(
        world
            .get::<CpuVisibilitySelection>(second)
            .unwrap()
            .same_selection(q.steady_selection(Parent, Parent))
    );
    assert!(!p.0.authority.bind_eye(second));
    world.entity_mut(second).remove::<StaticMeshPrimaryIntent>();
    scheduler.run(&mut world);
    assert_eq!(world.resource::<Trial>().eyes.len(), 1);
    assert!(
        world
            .get::<CpuVisibilitySelection>(first)
            .unwrap()
            .same_selection(p.steady_selection(Children, Children))
    );
    assert!(
        world
            .get::<CpuVisibilitySelection>(second)
            .unwrap()
            .same_selection(&q.overlap_selection())
    );
}

fn completed(
    previous: Option<&FrameDraws>,
    offer: &Arc<Published>,
    rows: &StaticMeshInstanceBuffers,
) -> bool {
    let old_frontier = if let Some(active) = previous {
        if !Arc::ptr_eq(&active.proof, offer) {
            return false;
        }
        active.frontier
    } else {
        let Some(old) = rows
            .primary
            .eyes
            .get(&offer.packet.address(offer.eye))
            .and_then(|c| c.state.selected)
        else {
            return false;
        };
        old
    };
    if previous.is_some_and(|active| !active.has_visible_bucket()) {
        return false;
    }
    offer.buckets.iter().enumerate().all(|(index, b)| {
        if previous.is_some_and(|active| !active.visible(index)) {
            return true;
        }
        let receipt = if let Some(f) = previous {
            f.receipt(b.main)
        } else {
            rows.partition_receipt(b.main, offer.eye)
        };
        let mask = match old_frontier {
            StaticMeshRangeFrontier::Parent => 16,
            StaticMeshRangeFrontier::Children => b
                .children
                .iter()
                .enumerate()
                .fold(0, |m, (i, r)| m | (u32::from(!r.is_empty()) << i)),
        };
        let phase = if b.masked { 3 } else { 2 };
        receipt.is_some_and(|r| {
            r.masks[phase] == mask
                && r.draws[phase] == mask.count_ones()
                && r.index_references[phase]
                    == u64::from(b.indices.end - b.indices.start)
                        * u64::from(b.parent.end - b.parent.start)
                && r.model_buffer == b.model_buffer
                && r.model_writes == b.model_writes
        })
    })
}

fn guard(main: &mut World, render: &mut World) {
    #[cfg(feature = "trace")]
    let _zone = tracing::info_span!("streaming.primary.guard").entered();
    let trial = main.resource::<Trial>();
    let trials = trial.eyes.clone();
    let promotions = trial.promotions.clone();
    let cold_changed: Vec<_> = trial
        .scoped
        .iter()
        .filter(|(key, packet)| {
            if trials.contains_key(*key) {
                return false;
            }
            !main
                .get::<StaticMeshPrimaryCut>(key.0)
                .and_then(|c| c.slots.get(&key.1?))
                .is_some_and(|slot| Arc::ptr_eq(&slot.packet.0, &packet.0))
        })
        .map(|(&key, p)| (key, p.clone()))
        .collect();
    for ((eye, scope), old) in cold_changed {
        repair_visibility(
            main,
            eye,
            scope,
            &old,
            &mut StaticMeshPrimaryWork::default(),
        );
    }
    render.resource_scope(|render, mut leases: Mut<StaticMeshPrimarySteady>| {
        let mut removed = Vec::new();
        leases.eyes.retain(|&(render_eye, scope), state| {
            let keep = state.main_eye.is_some_and(|eye| {
                trials.contains_key(&(eye, scope))
                    && main
                        .get::<RenderEntity>(eye)
                        .is_some_and(|mapped| mapped.id() == render_eye)
            });
            if !keep {
                if let Some(active) = state.effective() {
                    removed.push((render_eye, active.proof.clone()));
                    active.packet.clear_receipts();
                }
                if let Some(eye) = state.main_eye {
                    source_watch::current_at(main, (eye, scope), None);
                    source_watch::current_delta(main, (eye, scope), None);
                    if let Some(p) = &state.promotion.candidate {
                        p.clear();
                    }
                }
                if let Some(proof) = &state.offer {
                    proof
                        .packet
                        .0
                        .authority
                        .offer_hint
                        .store(0, Ordering::Release);
                    proof.packet.clear_receipts();
                }
            }
            keep
        });
        for (eye, proof) in removed {
            leases.drop_routes(eye, &proof);
        }
        for ((eye, scope), (intent, omitted)) in trials {
            let Some(render_eye) = main.get::<RenderEntity>(eye).map(|e| e.id()) else {
                if omitted {
                    repair_visibility(
                        main,
                        eye,
                        scope,
                        &intent.packet,
                        &mut StaticMeshPrimaryWork::default(),
                    );
                }
                if let Some((p, true)) = promotions.get(&(eye, scope)) {
                    promotion::restore_delta(main, eye, scope, p);
                }
                continue;
            };
            let state = leases.eyes.entry((render_eye, scope)).or_default();
            let old = state.effective().map(|f| f.proof.clone());
            state.main_eye = Some(eye);
            let substituted = state.promotion.last_complete(state.active.as_ref(), render)
                && state.promotion.draw.as_ref().is_some_and(|f| {
                    f.proof
                        .sample
                        .planar
                        .as_ref()
                        .is_none_or(|p| state.confirmed == Some(p.request.link))
                });
            let verify_incumbent = scope.is_some_and(|key| {
                main.get::<StaticMeshPrimaryCut>(eye)
                    .and_then(|cut| cut.slots.get(&key))
                    .is_some_and(|slot| slot.successor.is_some())
            });
            let incumbent_receipt = verify_incumbent
                .then(|| state.active.as_ref())
                .flatten()
                .and_then(|active| {
                    if !active.has_visible_bucket() {
                        return Some(None);
                    }
                    render
                        .get_resource::<StaticMeshInstanceBuffers>()
                        .is_some_and(|rows| completed(Some(active), &active.proof, rows))
                        .then_some(Some(active.application_frame))
                });
            let per_tree_receipt = scope.and_then(|key| {
                let candidate = main
                    .get::<StaticMeshPrimaryCut>(eye)?
                    .slots
                    .get(&key)?
                    .successor
                    .as_ref()?
                    .per_tree
                    .as_ref()?;
                successor::measure_per_tree_incumbent(
                    state,
                    render.get_resource::<StaticMeshInstanceBuffers>()?,
                    candidate,
                )
            });
            guard_eye(main, render, eye, &intent, omitted, state, substituted);
            if verify_incumbent {
                successor::guard(
                    main,
                    render,
                    eye,
                    scope.unwrap(),
                    &intent,
                    state,
                    incumbent_receipt,
                    per_tree_receipt,
                );
            } else {
                state.successor = None;
            }
            promotion::guard(
                main,
                render,
                eye,
                &intent,
                state,
                promotions.get(&(eye, scope)),
            );
            let next = state.effective().map(|f| f.proof.clone());
            if !old
                .as_ref()
                .zip(next.as_ref())
                .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
            {
                if let Some(old) = old {
                    leases.drop_routes(render_eye, &old);
                }
                if let Some(next) = next {
                    for b in &next.buckets {
                        leases.routes.insert((render_eye, b.main), scope);
                    }
                }
            }
        }
    });
}

fn guard_eye(
    main: &mut World,
    render: &World,
    eye: Entity,
    intent: &StaticMeshPrimaryIntent,
    omitted: bool,
    state: &mut EyeLease,
    substituted: bool,
) {
    let (source_binding_checks, roster) =
        source_watch::current_at(main, intent.packet.address(eye), Some(&intent.packet));
    state.work = StaticMeshPrimaryWork {
        source_binding_checks,
        ..default()
    };
    let prior = state.active.take();
    let old = state.offer.take();
    let incoming = state.next.take();
    let confirmed = state.confirmed.take();
    state.sample = None;
    let packet = &intent.packet;
    let scope = packet.address(eye).1;
    let (selection, current_packet, current_intent) = if let Some(key) = scope {
        let slot = main
            .get::<StaticMeshPrimaryCut>(eye)
            .and_then(|c| c.slots.get(&key));
        (
            main.get::<CpuVisibilityScopes>(eye)
                .and_then(|s| s.get(key)),
            slot.map(|s| &s.packet),
            slot.and_then(|s| s.intent.as_ref()),
        )
    } else {
        (
            main.get::<CpuVisibilitySelection>(eye),
            main.get::<StaticMeshPrimaryPacket>(eye),
            main.get::<StaticMeshPrimaryIntent>(eye),
        )
    };
    let recovery = selection.and_then(|s| packet.steady_recovery(s)).cloned();
    let overlap = selection.is_some_and(|s| s.same_selection(&packet.0.overlap));
    let current = current_packet.is_some_and(|p| Arc::ptr_eq(&p.0, &packet.0))
        && (overlap || recovery.is_some())
        && current_intent.is_some_and(|i| {
            i.frame == intent.frame
                && i.frontier == intent.frontier
                && i.planar == intent.planar
                && i.matches_packet(packet)
        });
    let mut inputs: [Option<Arc<PhysicalInputs>>; 2] = [None, None];
    if current && let Some((epoch, source)) = &roster {
        for tier in [
            StaticMeshRangeFrontier::Children,
            StaticMeshRangeFrontier::Parent,
        ] {
            if packet.0.tier_aliases.is_none() && tier == StaticMeshRangeFrontier::Parent {
                inputs[1] = inputs[0].clone();
                continue;
            }
            let allowed = overlap
                || selection.is_some_and(|s| {
                    s.same_selection(&packet.0.proxy_only)
                        || packet
                            .0
                            .tier_visibility
                            .as_ref()
                            .is_some_and(|ts| s.same_selection(&ts[tier.slot()].0))
                });
            if allowed && let Some(ids) = packet.frontier_aliases(tier) {
                inputs[tier.slot()] = PhysicalInputs::sample(
                    main,
                    eye,
                    ids,
                    *epoch,
                    source,
                    &mut state.clocks[tier.slot()],
                    intent.planar,
                    intent.motion_support.as_ref(),
                    packet.regional_coverage(tier).is_some(),
                    packet.is_authoritative_regional(),
                )
                .map(Arc::new);
            }
        }
    }
    let mut rebound = None;
    let reason = if !current || packet.0.authority.withdrawn.load(Ordering::Acquire) {
        Some("changed source request")
    } else if roster.is_none() {
        Some("unsupported source entities")
    } else if recovery.is_none() {
        Some("overlap warmup")
    } else if intent
        .planar
        .is_some_and(|request| confirmed != Some(request.link))
    {
        Some("previous reciprocal mirror binding unconfirmed")
    } else if let Some(proof) = &old {
        let input = inputs[proof.tier.slot()].as_ref();
        if packet.is_authoritative_regional() {
            match proof.refresh_regional_bindings(render, packet, input) {
                Ok(replacement) => {
                    rebound = replacement;
                    None
                }
                Err(reason) => Some(reason),
            }
        } else {
            proof.rejection(render, packet, input).or_else(|| {
                (!proof.packet.is_authoritative_regional()
                    && !substituted
                    && !render
                        .get_resource::<StaticMeshInstanceBuffers>()
                        .is_some_and(|rows| completed(prior.as_ref(), proof, rows)))
                .then_some("prior physical output incomplete")
            })
        }
    } else {
        Some("warming deferred bindings")
    };
    if let Some(reason) = reason {
        packet.clear_receipts();
        state.last_reason = reason;
        if reason != "overlap warmup" {
            packet.0.authority.offer_hint.store(0, Ordering::Release);
        }
        if !current && (omitted || scope.is_some()) {
            repair_visibility(main, eye, scope, packet, &mut state.work);
        } else if let Some(recovery) = recovery {
            if let Some(checked) = match scope {
                Some(key) => recovery.restore_scope(main, eye, key),
                None => recovery.restore(main, eye),
            } {
                state.work.recovery_candidates = checked.requested;
            } else {
                repair_visibility(main, eye, scope, packet, &mut state.work);
            }
        } else if omitted {
            repair_visibility(main, eye, scope, packet, &mut state.work);
        }
    } else {
        let old = old.unwrap();
        let proof = incoming
            .filter(|p| {
                p.tier == intent.frontier
                    && p.rejection(render, packet, inputs[p.tier.slot()].as_ref())
                        .is_none()
            })
            .or(rebound)
            .unwrap_or(old);
        let frontier = if packet.0.tier_aliases.is_some() {
            proof.tier
        } else {
            intent.frontier
        };
        let receipts = (0..proof.buckets.len())
            .map(|_| DrawCount::default())
            .collect();
        let visible = packet
            .is_authoritative_regional()
            .then(|| regional_visibility(main, eye, &proof));
        packet
            .0
            .authority
            .offer_hint
            .store(frontier.hint(), Ordering::Release);
        state.active = Some(FrameDraws {
            application_frame: intent.frame,
            packet: packet.clone(),
            proof: proof.clone(),
            frontier,
            receipts,
            visible,
        });
        state.offer = Some(proof);
        if packet.is_authoritative_regional() {
            packet
                .0
                .regional_coverage_frame
                .store(u64::from(intent.frame) + 1, Ordering::Release);
        }
        state.last_reason = if frontier == intent.frontier {
            "exclusive deferred"
        } else {
            "warming requested tier"
        };
    }
    if current && let Some((_, roster)) = roster {
        state.sample = Some((eye, packet.clone(), inputs, roster));
    }
}

fn regional_visibility(world: &World, eye: Entity, proof: &Published) -> Box<[bool]> {
    let selected = world
        .get::<VisibleEntities>(eye)
        .map(|visible| visible.get(TypeId::of::<Mesh3d>()));
    let frustum = world.get::<bevy_camera::primitives::Frustum>(eye);
    proof
        .buckets
        .iter()
        .map(|bucket| {
            let entity = bucket.main.id();
            selected.is_some_and(|selected| selected.binary_search(&entity).is_ok())
                && frustum
                    .zip(world.get::<Aabb>(entity))
                    .zip(world.get::<GlobalTransform>(entity))
                    .is_some_and(|((clip, bounds), transform)| {
                        clip.intersects_obb(bounds, &transform.affine(), true, true)
                    })
        })
        .collect()
}

// Equal local pose storage and row intervals only imply equal world-space
// coverage under the same model transform, uniform flags and authored tag.
fn same_model_cover<K: PartialEq>(a: &[(K, ModelProperties)], b: &[(K, ModelProperties)]) -> bool {
    a == b
}

#[cfg(test)]
#[test]
fn tier_successor_requires_identical_world_model_inputs() {
    let model = ModelProperties {
        transform: Affine3A::IDENTITY,
        flags: 0,
        tag: None,
    };
    let rows = [(0..8, model)];
    assert!(same_model_cover(&rows, &rows));
    for changed in [
        ModelProperties {
            transform: Affine3A::from_translation(Vec3::X),
            ..model
        },
        ModelProperties { flags: 1, ..model },
        ModelProperties {
            tag: Some(1),
            ..model
        },
    ] {
        assert!(!same_model_cover(&rows, &[(0..8, changed)]));
    }
}

#[derive(Clone)]
struct Bucket {
    canonical: Option<StaticMeshCanonicalRows>,
    model_space: ModelProperties,
    poses: Arc<[Affine3A]>,
    relative: Range<u32>,
    main: MainEntity,
    owner: MainEntity,
    model_generation: Arc<()>,
    mesh_id: AssetId<Mesh>,
    mesh_upload_generation: Option<u64>,
    material_id: AssetId<StandardMaterial>,
    render: Entity,
    masked: bool,
    batch: OpaqueNoLightmap3dBatchSetKey,
    bin: OpaqueNoLightmap3dBinKey,
    pipeline: RenderPipeline,
    model: Arc<BindGroup>,
    material: BindGroup,
    vertex: Buffer,
    vertex_offset: u64,
    base_vertex: i32,
    index: Buffer,
    index_format: IndexFormat,
    indices: Range<u32>,
    parent: Range<u32>,
    children: [Range<u32>; 4],
    model_buffer: BufferId,
    model_writes: u64,
    model_bytes_written: u64,
}

impl StaticMeshPacketPhases<'_, '_> {
    fn lease_bucket(
        &self,
        current: &Current,
        rows: &StaticMeshInstanceBuffers,
        id: MainEntity,
    ) -> Result<Bucket, &'static str> {
        self.prepared_alias(current, rows, id)?;
        let c = rows
            .ranges
            .get(&id)
            .and_then(Option::as_ref)
            .ok_or("alias model range unavailable")?;
        let group = rows
            .groups
            .get(&c.owner)
            .ok_or("alias model owner unavailable")?;
        let prepared = group
            .prepared
            .as_ref()
            .map_err(|_| "alias model binding preparing")?;
        let mesh_id = c.source.mesh.ok_or("alias range mesh unavailable")?;
        let geometry = ShadowDrawGeometry::get(mesh_id, &self.meshes, &self.allocator)
            .ok_or("alias mesh backing unavailable")?;
        let (mesh, vertex, index) = geometry
            .stock_indexed()
            .ok_or("alias index backing unavailable")?;
        if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
            return Err("alias geometry is not a triangle list");
        }
        let RenderMeshBufferInfo::Indexed {
            count,
            index_format,
        } = mesh.buffer_info
        else {
            return Err("alias mesh is not indexed");
        };
        let end = index
            .range
            .start
            .checked_add(count)
            .ok_or("alias index offsets overflow")?;
        if count == 0 || end > index.range.end {
            return Err("alias index range does not fit allocation");
        }
        let (vertex_offset, verts) = super::super::local_vertex_stream(
            vertex.range.clone(),
            mesh.layout.0.layout().array_stride,
        );
        let (material_id, material_group) = (
            c.source
                .material
                .ok_or("alias range material unavailable")?
                .untyped(),
            self.material_instances
                .bind_group(id, &self.materials, &self.bindings)
                .ok_or("alias material binding unavailable")?,
        );
        let material = self
            .materials
            .get(material_id)
            .ok_or("alias prepared material unavailable")?;
        let (_, cached, draw_function) = *self
            .specialized
            .get(&current.view)
            .and_then(|view| view.get(&id))
            .ok_or("alias specialization unavailable")?;
        let batch = OpaqueNoLightmap3dBatchSetKey {
            pipeline: cached,
            draw_function,
            material_bind_group_index: Some(material.binding.group.0),
            slabs: self
                .allocator
                .mesh_slabs(&mesh_id)
                .ok_or("alias mesh allocation unavailable")?,
        };
        let bin = OpaqueNoLightmap3dBinKey {
            asset_id: mesh_id.untyped(),
        };
        let masked = matches!(
            material.properties.render_phase_type,
            RenderPhaseType::AlphaMask
        );
        let render = if masked {
            self.masked
                .get(&current.view)
                .and_then(|view| view.non_mesh_items.get(&(batch.clone(), bin.clone())))
                .and_then(|items| items.entities.get(&id))
                .ok_or("alias phase item unavailable")?
        } else {
            self.opaque
                .get(&current.view)
                .and_then(|view| view.non_mesh_items.get(&(batch.clone(), bin.clone())))
                .and_then(|items| items.entities.get(&id))
                .ok_or("alias phase item unavailable")?
        };
        let (model_buffer, model_writes, model_bytes_written) = rows
            .range_model_binding(id, current.eye)
            .ok_or("alias range model binding unavailable")?;
        let parent = c.ready.clone().ok_or("alias instance range preparing")?;
        let relative = parent
            .start
            .checked_sub(group.range.start)
            .ok_or("alias range starts before its owner")?
            ..parent
                .end
                .checked_sub(group.range.start)
                .ok_or("alias range starts before its owner")?;
        Ok(Bucket {
            canonical: c.canonical.clone(),
            model_space: c.source.model,
            main: id,
            poses: group.poses.clone(),
            relative,
            owner: c.owner,
            model_generation: rows
                .depth_generation(c.owner)
                .ok_or("alias model storage generation unavailable")?,
            mesh_id,
            mesh_upload_generation: self.allocator.mesh_content_generation(mesh_id),
            material_id: c
                .source
                .material
                .ok_or("alias range material unavailable")?,
            render: *render,
            masked,
            batch,
            bin,
            pipeline: self
                .pipelines
                .get_render_pipeline(cached)
                .ok_or("alias pipeline compiling")?
                .clone(),
            model: prepared.bind_group.clone(),
            material: material_group.clone(),
            vertex: vertex.buffer.clone(),
            vertex_offset,
            base_vertex: verts
                .start
                .try_into()
                .map_err(|_| "alias base vertex does not fit")?,
            index: index.buffer.clone(),
            index_format,
            indices: index.range.start..end,
            parent: c.ready.clone().ok_or("alias instance range preparing")?,
            children: c
                .partition_rows()
                .ok_or("alias partition rows unavailable")?,
            model_buffer,
            model_writes,
            model_bytes_written,
        })
    }
}

pub(super) struct Published {
    tier: StaticMeshRangeFrontier,
    packet: StaticMeshPrimaryPacket,
    view: RetainedViewEntity,
    eye: Entity,
    sample: Arc<PhysicalInputs>,
    buckets: Box<[Bucket]>,
}

struct FrameDraws {
    application_frame: u32,
    packet: StaticMeshPrimaryPacket,
    proof: Arc<Published>,
    frontier: StaticMeshRangeFrontier,
    receipts: Box<[DrawCount]>,
    visible: Option<Box<[bool]>>,
}

impl Published {
    fn capture(
        packet: &StaticMeshPrimaryPacket,
        tier: StaticMeshRangeFrontier,
        input: &Arc<PhysicalInputs>,
        current: &Current,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        incumbent: Option<&Self>,
    ) -> Option<Self> {
        let eye = current.eye;
        if !Arc::ptr_eq(&current.packet.0, &packet.0) {
            return None;
        }
        if phases.allocator.content_generation().is_none() {
            tracing::trace!(target: "bevy_pbr::regional_successor",
                ?eye, generation = %packet.generation(),
                "primary mesh upload generation unavailable");
            return None;
        }
        let incumbent = incumbent.filter(|old| {
            old.eye == eye
                && old.sample.main == input.main
                && old.view == current.view
                && old.sample.camera_recipe == input.camera_recipe
                && old.sample.clip_from_view == input.clip_from_view
                && old.sample.viewport == input.viewport
                && old.sample.target_size == input.target_size
        });
        let buckets = packet
            .frontier_aliases(tier)?
            .iter()
            .map(|&alias| {
                // The live lease replaced the stock deferred entry with its own
                // draw item. Keep its proven binding for unchanged shared aliases.
                if let Some(bucket) = incumbent.and_then(|old| old.retained_binding(input, alias)) {
                    return Ok(bucket.clone());
                }
                phases.lease_bucket(current, rows, alias).map_err(|reason| {
                    tracing::trace!(target: "bevy_pbr::regional_successor",
                    ?eye, generation = %packet.generation(), ?alias, reason,
                    "primary alias capture pending");
                })
            })
            .collect::<Result<Box<[_]>, _>>()
            .ok()?;
        let proof = Self {
            tier,
            packet: packet.clone(),
            view: current.view,
            eye,
            sample: input.clone(),
            buckets,
        };
        if let Some(coverage) = packet.regional_coverage(tier) {
            if coverage.bindings.len() != proof.buckets.len() {
                tracing::trace!(target: "bevy_pbr::regional_successor",
                    ?eye, generation = %packet.generation(),
                    "primary alias count differs from regional certificate");
                return None;
            }
            if let Some((binding, _)) =
                coverage
                    .bindings
                    .iter()
                    .zip(&proof.buckets)
                    .find(|(binding, bucket)| {
                        binding.representative != bucket.main
                            || binding.mesh != bucket.mesh_id
                            || binding.material != bucket.material_id
                            || binding.instance_rows.get()
                                != bucket.parent.end - bucket.parent.start
                    })
            {
                tracing::trace!(target: "bevy_pbr::regional_successor",
                    ?eye, generation = %packet.generation(), alias = ?binding.representative,
                    "primary alias binding differs from regional certificate");
                return None;
            }
        }
        Some(proof)
    }

    fn retained_binding(&self, input: &PhysicalInputs, alias: MainEntity) -> Option<&Bucket> {
        fn representative(
            input: &PhysicalInputs,
            alias: MainEntity,
        ) -> Option<&RepresentativeInputs> {
            input
                .representatives
                .binary_search_by_key(&alias.id(), |entry| entry.entity)
                .ok()
                .and_then(|index| input.representatives.get(index))
        }

        let old = representative(&self.sample, alias)?;
        let new = representative(input, alias)?;
        if old != new {
            return None;
        }
        let index = self.buckets.binary_search_by_key(&alias, |bucket| bucket.main).ok()?;
        self.buckets.get(index)
    }

    fn rows(&self) -> Option<u64> {
        self.buckets.iter().try_fold(0u64, |n, b| {
            n.checked_add(u64::from(b.parent.end - b.parent.start))
        })
    }

    fn cost(&self) -> Option<(usize, u64)> {
        self.cost_for(self.tier)
    }
    fn cost_for(&self, frontier: StaticMeshRangeFrontier) -> Option<(usize, u64)> {
        self.buckets
            .iter()
            .try_fold((0usize, 0u64), |(draws, indices), b| {
                let commands = match frontier {
                    StaticMeshRangeFrontier::Children => {
                        b.children.iter().filter(|r| !r.is_empty()).count()
                    }
                    StaticMeshRangeFrontier::Parent => 1,
                };
                Some((
                    draws.checked_add(commands)?,
                    indices.checked_add(
                        u64::from(b.indices.end - b.indices.start)
                            * u64::from(b.parent.end - b.parent.start),
                    )?,
                ))
            })
    }

    // Both real model allocations must represent the same authored CPU rows.
    // Matching a count alone cannot distinguish two equally-sized forests.
    fn same_cover(&self, other: &Self) -> bool {
        let cover = |p: &Self| {
            let mut spans: Vec<_> = p
                .buckets
                .iter()
                .map(|b| {
                    (
                        (
                            b.poses.as_ptr() as usize,
                            b.material_id,
                            b.relative.start,
                            b.relative.end,
                        ),
                        b.model_space,
                    )
                })
                .collect();
            spans.sort_unstable_by_key(|(span, _)| *span);
            spans
        };
        let a = cover(self);
        !a.windows(2).any(|s| {
            let (l, r) = (s[0].0, s[1].0);
            l.0 == r.0 && l.1 == r.1 && l.3 > r.2
        }) && same_model_cover(&a, &cover(other))
    }

    fn valid_successor(&self, other: &Self) -> bool {
        if !self.packet.same_source(&other.packet)
            || self.eye != other.eye
            || self.view != other.view
            || self.tier == other.tier
        {
            return false;
        }
        let exact_cover = if self.packet.regional_coverage(self.tier).is_some()
            || other.packet.regional_coverage(other.tier).is_some()
        {
            self.has_canonical_cover() && other.has_canonical_cover()
        } else {
            self.same_cover(other)
        };
        if !exact_cover {
            return false;
        }
        let (child, parent) = if self.tier == StaticMeshRangeFrontier::Children {
            (self, other)
        } else {
            (other, self)
        };
        child
            .cost()
            .zip(parent.cost())
            .is_some_and(|(c, p)| p.0 < c.0 && p.1 < c.1)
    }

    fn has_canonical_cover(&self) -> bool {
        if self.packet.regional_coverage(self.tier).is_some() {
            return true;
        }
        let Some(stock) = self.packet.0.canonical_stock.as_ref() else {
            return false;
        };
        self.buckets
            .iter()
            .map(|bucket| Some((bucket.material_id, bucket.canonical.as_ref()?)))
            .collect::<Option<Vec<_>>>()
            .is_some_and(|draws| stock.matches_rows(draws))
    }

    fn rejection(
        &self,
        render: &World,
        packet: &StaticMeshPrimaryPacket,
        input: Option<&Arc<PhysicalInputs>>,
    ) -> Option<&'static str> {
        self.sample_rejection(render, packet, input)
            .or_else(|| self.check_bindings(render, false).err())
    }

    fn refresh_regional_bindings(
        &self,
        render: &World,
        packet: &StaticMeshPrimaryPacket,
        input: Option<&Arc<PhysicalInputs>>,
    ) -> Result<Option<Arc<Self>>, &'static str> {
        if let Some(reason) = self.sample_rejection(render, packet, input) {
            return Err(reason);
        }
        Ok(self.check_bindings(render, true)?.map(|buckets| {
            Arc::new(Self {
                tier: self.tier,
                packet: packet.clone(),
                view: self.view,
                eye: self.eye,
                sample: self.sample.clone(),
                buckets,
            })
        }))
    }

    fn sample_rejection(
        &self,
        render: &World,
        packet: &StaticMeshPrimaryPacket,
        input: Option<&Arc<PhysicalInputs>>,
    ) -> Option<&'static str> {
        let Some(input) = input else {
            return Some("view or selected aliases incomplete");
        };
        if !self.packet.same_tier(packet, self.tier) || self.sample.main != input.main {
            return Some("changed packet");
        }
        if let Some(i) = self
            .sample
            .assets
            .iter()
            .zip(&input.assets)
            .position(|(old, new)| old != new)
        {
            return Some(
                [
                    "mesh asset events",
                    "image asset events",
                    "material asset events",
                    "shader asset events",
                    "shader buffer asset events",
                ][i],
            );
        }
        if self.sample.as_ref() != input.as_ref() {
            return Some("changed bindings or view layout");
        }
        if let Some(reason) = input.scope.pending(render) {
            return Some(reason);
        }
        if !bevy_render::render_asset::PrepareNextFrameAssets::<bevy_render::storage::GpuShaderBuffer>::is_quiescent(render) {
            return Some("shader buffer GPU retry");
        }
        // Live allocator regions are disjoint. Unrelated growth can replace a slab
        // buffer, but cannot overwrite this mesh's range in a retained buffer.
        // Same-mesh writes are guarded by its own extraction messages/retries.
        // Refuse writable allocator configurations with external GPU producers.
        if render
            .get_resource::<MeshAllocator>()
            .and_then(MeshAllocator::content_generation)
            .is_none()
        {
            return Some("mesh allocator cannot certify immutable bytes");
        }
        None
    }

    fn check_bindings(
        &self,
        world: &World,
        refresh_regional: bool,
    ) -> Result<Option<Box<[Bucket]>>, &'static str> {
        let unavailable = "render binding resources unavailable";
        let rows = world
            .get_resource::<StaticMeshInstanceBuffers>()
            .ok_or(unavailable)?;
        let allocator = world.get_resource::<MeshAllocator>().ok_or(unavailable)?;
        let meshes = world
            .get_resource::<RenderAssets<RenderMesh>>()
            .ok_or(unavailable)?;
        let materials = world
            .get_resource::<ErasedRenderAssets<PreparedMaterial>>()
            .ok_or(unavailable)?;
        let instances = world
            .get_resource::<RenderMaterialInstances>()
            .ok_or(unavailable)?;
        let bindings = world
            .get_resource::<bevy_render::material_bind_groups::MaterialBindGroupAllocators>()
            .ok_or(unavailable)?;
        let pipelines = world.get_resource::<PipelineCache>().ok_or(unavailable)?;
        let mut rebound: Option<Box<[Bucket]>> = None;
        for (index, b) in self.buckets.iter().enumerate() {
            let model_changed = "model buffer or bind group changed";
            let material_changed = "prepared material bind group changed";
            let mesh_changed = "indexed mesh allocation changed";
            let g = rows.groups.get(&b.owner).ok_or(model_changed)?;
            let prepared_model = g.prepared.as_ref().map_err(|_| model_changed)?;
            let geometry =
                ShadowDrawGeometry::get(b.mesh_id, meshes, allocator).ok_or(mesh_changed)?;
            let (mesh, v, i) = geometry.stock_indexed().ok_or(mesh_changed)?;
            let material = if self.packet.is_authoritative_regional() {
                RenderMaterialInstances::bind_group_for_asset(
                    b.material_id.untyped(),
                    materials,
                    bindings,
                )
            } else {
                if instances.mesh_material(b.main) != Some(b.material_id.untyped()) {
                    return Err("representative material changed");
                }
                instances.bind_group(b.main, materials, bindings)
            }
            .ok_or(material_changed)?;
            let RenderMeshBufferInfo::Indexed {
                count,
                index_format,
            } = mesh.buffer_info
            else {
                return Err(mesh_changed);
            };
            let (offset, verts) = super::super::local_vertex_stream(
                v.range.clone(),
                geometry.mesh.layout.0.layout().array_stride,
            );
            if !Arc::ptr_eq(
                &rows.depth_generation(b.owner).ok_or(model_changed)?,
                &b.model_generation,
            ) || !Arc::ptr_eq(&prepared_model.bind_group, &b.model)
                || rows
                    .pages
                    .get(&g.page)
                    .and_then(|page| page.buffer.as_ref())
                    .map(|buffer| buffer.id())
                    != Some(b.model_buffer)
            {
                return Err(model_changed);
            }
            if material.id() != b.material.id() {
                if !refresh_regional {
                    return Err(material_changed);
                }
                let current = materials
                    .get(b.material_id.untyped())
                    .ok_or(material_changed)?;
                let same_phase = match current.properties.render_phase_type {
                    RenderPhaseType::Opaque => !b.masked,
                    RenderPhaseType::AlphaMask => b.masked,
                    _ => false,
                };
                if !same_phase
                    || current.properties.render_method != OpaqueRendererMethod::Deferred
                    || b.batch.material_bind_group_index != Some(current.binding.group.0)
                    || prepared_model.key.material_group != current.binding.group
                    || prepared_model.key.rows.material_slot != current.binding.slot
                {
                    return Err(material_changed);
                }
                // The same material and model slot can survive a rebuild of
                // the descriptor array shared by this bindless slab.
                let buckets = rebound.get_or_insert_with(|| self.buckets.clone());
                buckets[index].material = material.clone();
            }
            if pipelines
                .get_render_pipeline(b.batch.pipeline)
                .map(|p| p.id())
                != Some(b.pipeline.id())
            {
                return Err("deferred pipeline changed");
            }
            let base_vertex = i32::try_from(verts.start).map_err(|_| mesh_changed)?;
            if v.buffer.id() != b.vertex.id()
                || offset != b.vertex_offset
                || i.buffer.id() != b.index.id()
                || base_vertex != b.base_vertex
                || count != b.indices.end - b.indices.start
                || index_format != b.index_format
                || i.range.start != b.indices.start
                || b.indices.end > i.range.end
            {
                if !refresh_regional
                    || b.mesh_upload_generation.is_none()
                    || allocator.mesh_content_generation(b.mesh_id) != b.mesh_upload_generation
                    || mesh.primitive_topology() != PrimitiveTopology::TriangleList
                    || count != b.indices.end - b.indices.start
                    || index_format != b.index_format
                {
                    return Err(mesh_changed);
                }
                let end = i.range.start.checked_add(count).ok_or(mesh_changed)?;
                if end > i.range.end {
                    return Err(mesh_changed);
                }
                let slabs = allocator.mesh_slabs(&b.mesh_id).ok_or(mesh_changed)?;
                let buckets = rebound.get_or_insert_with(|| self.buckets.clone());
                let moved = &mut buckets[index];
                moved.batch.slabs = slabs;
                moved.vertex = v.buffer.clone();
                moved.vertex_offset = offset;
                moved.base_vertex = base_vertex;
                moved.index = i.buffer.clone();
                moved.indices = i.range.start..end;
            }
        }
        Ok(rebound)
    }
}

#[derive(Default)]
struct DrawCount {
    mask: core::sync::atomic::AtomicU32,
    count: core::sync::atomic::AtomicU32,
    indices: AtomicU64,
}

impl FrameDraws {
    fn visible(&self, index: usize) -> bool {
        self.visible.as_ref().is_none_or(|visible| visible[index])
    }

    fn has_visible_bucket(&self) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|visible| visible.iter().any(|v| *v))
    }

    fn receipt(&self, id: MainEntity) -> Option<StaticMeshRangeReceipt> {
        let i = self
            .proof
            .buckets
            .binary_search_by_key(&id, |b| b.main)
            .ok()?;
        let b = &self.proof.buckets[i];
        let count = &self.receipts[i];
        let phase = if b.masked { 3 } else { 2 };
        let mut receipt = StaticMeshRangeReceipt {
            draws: [0; 6],
            masks: [0; 6],
            index_references: [0; 6],
            model_buffer: b.model_buffer,
            model_writes: b.model_writes,
            model_bytes_written: b.model_bytes_written,
        };
        receipt.draws[phase] = count.count.load(Ordering::Relaxed);
        receipt.masks[phase] = count.mask.load(Ordering::Relaxed);
        receipt.index_references[phase] = count.indices.load(Ordering::Relaxed);
        Some(receipt)
    }
    fn lookup(&self, eye: Entity, id: MainEntity) -> Option<(&Bucket, &DrawCount)> {
        if self.proof.eye != eye {
            return None;
        }
        let i = self
            .proof
            .buckets
            .binary_search_by_key(&id, |b| b.main)
            .ok()?;
        self.visible(i)
            .then(|| (&self.proof.buckets[i], &self.receipts[i]))
    }
}

/// Optional physical proof, scoped to one camera and one immutable packet.
/// No extra GPU buffers, model uploads, render targets or passes are created.
#[derive(Resource, Default)]
pub struct StaticMeshPrimarySteady {
    eyes: HashMap<Address, EyeLease>,
    routes: HashMap<(Entity, MainEntity), Option<StaticMeshCutScope>>,
}

#[derive(Default)]
struct EyeLease {
    promotion: promotion::PromotionLease,
    successor: Option<successor::StagedLease>,
    main_eye: Option<Entity>,
    confirmed: Option<crate::PlanarWaterLink>,
    clocks: [ScopeClock; 2],
    work: StaticMeshPrimaryWork,
    sample: Option<(
        Entity,
        StaticMeshPrimaryPacket,
        [Option<Arc<PhysicalInputs>>; 2],
        SourceBindings,
    )>,
    offer: Option<Arc<Published>>,
    next: Option<Arc<Published>>,
    active: Option<FrameDraws>,
    last_reason: &'static str,
    target_reason: &'static str,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct StaticMeshPrimaryWork {
    pub source_binding_checks: usize,
    pub stage_source_inputs: usize,
    pub recovery_candidates: usize,
    pub full_eye_recheck: bool,
}

impl StaticMeshPrimarySteady {
    pub fn stock_support_epoch(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        frontier: StaticMeshRangeFrontier,
    ) -> Option<StaticMeshStockSupportEpoch> {
        let (_, sampled, inputs, _) = self.eyes.get(&packet.address(eye))?.sample.as_ref()?;
        if !Arc::ptr_eq(&sampled.0, &packet.0) {
            return None;
        }
        let input = inputs[frontier.slot()].as_ref()?;
        Some(StaticMeshStockSupportEpoch {
            source: input.source_epoch,
            assets: input.assets,
        })
    }

    pub fn using_stock_motion_support(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        frontier: StaticMeshRangeFrontier,
        support: &Arc<StaticMeshStockMotionSupport>,
    ) -> bool {
        self.eyes
            .get(&packet.address(eye))
            .and_then(|current| current.sample.as_ref())
            .is_some_and(|(_, sampled, inputs, _)| {
                Arc::ptr_eq(&sampled.0, &packet.0)
                    && inputs[frontier.slot()]
                        .as_ref()
                        .and_then(|input| input.motion_support.as_ref())
                        .is_some_and(|current| Arc::ptr_eq(current, support))
            })
    }

    fn drop_routes(&mut self, eye: Entity, proof: &Published) {
        for b in &proof.buckets {
            let id = (eye, b.main);
            if self.routes.get(&id) == Some(&proof.packet.scope()) {
                self.routes.remove(&id);
            }
        }
    }
    pub(in crate::render::mesh) fn planar_source_packets(
        &self,
        eye: Entity,
        link: crate::PlanarWaterLink,
    ) -> impl Iterator<Item = &StaticMeshPrimaryPacket> + Clone {
        self.eyes
            .iter()
            .filter(move |(k, _)| k.0 == eye)
            .flat_map(|(_, s)| [s.active.as_ref(), s.promotion.draw.as_ref()])
            .flatten()
            .filter_map(move |f| {
                (f.proof.sample.planar.as_ref()?.request.link == link).then_some(&f.proof.packet)
            })
    }
    fn active(&self, eye: Entity, id: MainEntity) -> Option<&FrameDraws> {
        self.eyes
            .get(&(eye, *self.routes.get(&(eye, id))?))?
            .effective()
    }
    pub fn frontier(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
    ) -> Option<StaticMeshRangeFrontier> {
        self.eyes.get(&packet.address(eye))?.frontier(eye, packet)
    }
    /// Snapshot one actually submitted frontier in canonical row coordinates.
    /// Only needed when the view owner constructs a different-coverage
    /// successor. Does not enumerate covered ordinary draws or retain GPU buffers.
    pub fn submitted_canonical_cover(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
    ) -> Option<StaticMeshSubmittedCover> {
        let state = self.eyes.get(&packet.address(eye))?;
        if !state.submitted_current(eye, packet, rows) {
            return None;
        }
        let f = state.active.as_ref()?;
        if f.proof.packet.regional_coverage(f.frontier).is_some() {
            return StaticMeshSubmittedCover::from_regional(
                Arc::downgrade(&f.proof),
                eye,
                f.application_frame,
                f.frontier,
                &f.packet,
            );
        }
        let basis = f.proof.buckets.first()?.canonical.as_ref()?.basis();
        let draws = f
            .proof
            .buckets
            .iter()
            .map(|b| Some((b.material_id, b.canonical.as_ref()?)))
            .collect::<Option<Vec<_>>>()?;
        let token = StaticMeshSubmittedCover::from_draws(
            Arc::downgrade(&f.proof),
            eye,
            f.application_frame,
            f.frontier,
            packet,
            basis,
            draws,
        )?;
        packet
            .0
            .canonical_stock
            .as_ref()?
            .certifies(&token)
            .then_some(token)
    }

    /// Validate the receipt against the actual outgoing lease for this eye.
    /// A completed historical frame alone cannot authorize a new transaction.
    pub fn promotion_outgoing_current(&self, proposal: &StaticMeshPromotionCoverage) -> bool {
        let from = proposal.outgoing();
        let Some(f) = self
            .eyes
            .get(&from.packet.address(from.eye))
            .and_then(|s| s.active.as_ref())
        else {
            return false;
        };
        f.frontier == from.frontier
            && from.proof.ptr_eq(&Arc::downgrade(&f.proof))
            && !from.packet.0.authority.withdrawn.load(Ordering::Acquire)
    }

    /// Revalidate preparation for the exact dark target. This receipt cannot
    /// change the selected frontier. Only the newly covered stock is inspected.
    /// The caller validates current authored asset authority just as for stage().
    pub fn prepared_promotion(
        &self,
        candidate: &StaticMeshPromotionCandidate,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        stock: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> Option<StaticMeshPromotionPreparation> {
        self.promotion_buckets(candidate, rows, phases, stock, None)
            .map(|(report, _)| report)
    }

    fn promotion_buckets(
        &self,
        candidate: &StaticMeshPromotionCandidate,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        stock: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
        roster: Option<&SourceRoster>,
    ) -> Option<(StaticMeshPromotionPreparation, Box<[Bucket]>)> {
        let proposal = candidate.proposal();
        if !self.promotion_outgoing_current(proposal) {
            return None;
        }
        let origin = proposal.outgoing();
        let address = origin.packet.address(origin.eye);
        let (view, preview) = rows.primary.previews.get(&address)?;
        let current = rows.primary.eyes.get(&address)?;
        if !preview.same(candidate)
            || current.view != *view
            || !Arc::ptr_eq(&current.packet.0, &origin.packet.0)
        {
            return None;
        }
        let bound: Vec<_> = stock
            .into_iter()
            .take(proposal.delta().len().checked_add(1)?)
            .collect();
        if bound.len() != proposal.delta().len() {
            return None;
        }
        for &(id, mesh, mat, count) in &bound {
            if roster.is_some_and(|r| {
                r.draws
                    .get(&id)
                    .is_none_or(|&(m, a)| Some(m) != mesh || a != mat)
            }) {
                return None;
            }
            let i = proposal
                .delta()
                .binary_search_by_key(&id, |d| d.draw)
                .ok()?;
            let expected = &proposal.delta()[i];
            if mat != expected.material || count != expected.rows.row_count() {
                return None;
            }
        }
        if !phases
            .recipes_for(&proposal.delta_ids, bound.iter().copied())?
            .all_deferred()
        {
            return None;
        }
        let (visible, culled) = phases.ready_for(
            current,
            rows,
            &proposal.delta_ids,
            bound.iter().copied(),
            None,
        )?;
        let state = self.eyes.get(&address)?;
        let active = state.active.as_ref()?;
        if active
            .proof
            .sample
            .planar
            .as_ref()
            .is_some_and(|p| state.confirmed != Some(p.request.link))
        {
            return None;
        }
        // In this narrow path all incoming representatives must preserve the
        // same world model transform, flags and tag as the submitted aliases.
        let model = active.proof.buckets.first()?.model_space;
        if active.proof.buckets.iter().any(|b| b.model_space != model) {
            return None;
        }
        let buckets = candidate
            .aliases()
            .iter()
            .map(|&id| phases.lease_bucket(current, rows, id).ok())
            .collect::<Option<Vec<_>>>()?;
        if buckets.iter().any(|b| b.model_space != model) {
            return None;
        }
        let actual = buckets
            .iter()
            .map(|b| Some((b.material_id, b.canonical.as_ref()?)))
            .collect::<Option<Vec<_>>>()?;
        if !proposal.matches(actual) {
            return None;
        }
        let mut indices = 0u64;
        for b in &buckets {
            indices = indices.checked_add(
                u64::from(b.parent.end - b.parent.start)
                    .checked_mul(u64::from(b.indices.end - b.indices.start))?,
            )?;
        }
        Some((
            StaticMeshPromotionPreparation {
                application_frame: active.application_frame,
                preparing_aliases: buckets.len(),
                candidate_indices: indices,
                visible_stock: visible,
                culled_stock: culled,
            },
            buckets.into_boxed_slice(),
        ))
    }

    pub fn is_exclusive(&self, eye: Entity, packet: &StaticMeshPrimaryPacket) -> bool {
        self.frontier(eye, packet).is_some()
    }
    pub fn receipt(&self, eye: Entity, id: MainEntity) -> Option<StaticMeshRangeReceipt> {
        self.active(eye, id)?.receipt(id)
    }
    pub fn submitted_current(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
    ) -> bool {
        self.eyes
            .get(&packet.address(eye))
            .is_some_and(|s| s.submitted_current(eye, packet, rows))
    }
    pub fn reason(&self, eye: Entity) -> &'static str {
        self.eyes
            .get(&(eye, None))
            .map_or("source selected", |s| s.last_reason)
    }
    pub fn reason_for(&self, eye: Entity, packet: &StaticMeshPrimaryPacket) -> &'static str {
        self.eyes
            .get(&packet.address(eye))
            .map_or("source selected", |s| s.last_reason)
    }
    pub fn target_reason(&self, eye: Entity) -> &'static str {
        self.eyes
            .get(&(eye, None))
            .map_or("source selected", |s| s.target_reason)
    }
    pub fn target_reason_for(&self, eye: Entity, packet: &StaticMeshPrimaryPacket) -> &'static str {
        self.eyes
            .get(&packet.address(eye))
            .map_or("source selected", |s| s.target_reason)
    }
    pub fn work(&self, eye: Entity) -> StaticMeshPrimaryWork {
        self.eyes
            .get(&(eye, None))
            .map_or_else(Default::default, |s| s.work)
    }
    pub fn work_for(&self, eye: Entity, packet: &StaticMeshPrimaryPacket) -> StaticMeshPrimaryWork {
        self.eyes
            .get(&packet.address(eye))
            .map_or_else(Default::default, |s| s.work)
    }

    /// Called only after the owner has verified this frame's reciprocal stock
    /// PlanarBinding, physical view/target pair and ready G-buffer.
    pub fn confirm_planar(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        link: crate::PlanarWaterLink,
        binding: &crate::PlanarBinding,
    ) -> bool {
        if binding.producer != link {
            return false;
        }
        let Some(s) = self.eyes.get_mut(&packet.address(eye)) else {
            return false;
        };
        let Some((_, sampled, inputs, _)) = s.sample.as_ref() else {
            return false;
        };
        if !Arc::ptr_eq(&sampled.0, &packet.0)
            || !inputs
                .iter()
                .flatten()
                .any(|i| i.planar.as_ref().is_some_and(|p| p.request.link == link))
        {
            return false;
        }
        s.confirmed = Some(link);
        true
    }

    pub fn stage_target(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        wanted: StaticMeshRangeFrontier,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
    ) -> bool {
        self.eyes
            .get_mut(&packet.address(eye))
            .is_some_and(|s| s.stage_target(eye, packet, wanted, rows, phases))
    }
    pub fn stage(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> bool {
        let address = packet.address(eye);
        let Some(tier) = rows
            .primary
            .eyes
            .get(&address)
            .and_then(|current| current.state.selected)
        else {
            return false;
        };
        if packet.regional_coverage(tier).is_some() {
            return false;
        }
        let Some(state) = self.eyes.get_mut(&address) else {
            return false;
        };
        let Ok(proof) = state.capture_offer(eye, packet, tier, rows, phases, sources) else {
            return false;
        };
        state.set_offer(proof);
        true
    }

    /// Validate both sides of a regional handoff before changing the emitting
    /// representation. Source visibility may be omitted on a subsequent frame
    /// once the physical draw receipt confirms the offer.
    pub fn stage_regional(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        tier: StaticMeshRangeFrontier,
        rows: &mut StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> bool {
        if packet.regional_coverage(tier).is_none() || packet.is_authoritative_regional() {
            return false;
        }
        let Some(state) = self.eyes.get_mut(&packet.address(eye)) else {
            return false;
        };
        let proof = match state.capture_offer(eye, packet, tier, rows, phases, sources) {
            Ok(proof) => proof,
            Err(reason) => {
                state.target_reason = reason;
                return false;
            }
        };
        if !rows.commit_primary_ranges_checked(eye, packet, tier, phases) {
            state.target_reason = "regional range selection changed";
            return false;
        }
        state.set_offer(proof);
        state.target_reason = "regional draw staged";
        true
    }

    /// Warm the verified backing of an authoritative regional packet. This
    /// does not change the current frame's owner. The next extraction guard
    /// rechecks the offer before granting coverage, and restores affected stock
    /// visibility before extraction if the offer no longer matches.
    pub fn stage_authoritative_regional(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
    ) -> bool {
        if !packet.is_authoritative_regional() {
            return false;
        }
        let Some(state) = self.eyes.get_mut(&packet.address(eye)) else {
            return false;
        };
        let tier = StaticMeshRangeFrontier::Parent;
        let proof = state
            .offer_inputs(eye, packet, tier, rows)
            .and_then(|(current, input, _)| {
                Published::capture(packet, tier, input, current, rows, phases, None)
                    .ok_or("draw ranges, geometry, pipeline or material pending")
            });
        match proof {
            Ok(proof) => {
                state.set_offer(proof);
                state.target_reason = "regional backing ready";
                true
            }
            Err(reason) => {
                state.target_reason = reason;
                false
            }
        }
    }
}

impl EyeLease {
    fn effective(&self) -> Option<&FrameDraws> {
        self.promotion.draw.as_ref().or(self.active.as_ref())
    }

    /// The representation actually emitting this frame (a pending requested
    /// tier can differ while its independent bindings are being prepared).
    pub fn frontier(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
    ) -> Option<StaticMeshRangeFrontier> {
        let active = self.active.as_ref()?;
        (active.proof.eye == eye && active.proof.packet.same_tier(packet, active.proof.tier))
            .then_some(active.frontier)
    }

    /// Prewarm a distinct target without admitting any original draw. Invoke
    /// after the owner's positive current authored texture and geometry checks
    /// and PrepareStaticMeshInstances. A failed attempt leaves the outgoing
    /// lease intact. The next extraction rechecks both complete sets.
    pub fn stage_target(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        wanted: StaticMeshRangeFrontier,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
    ) -> bool {
        self.target_reason = "no active deferred lease";
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        self.target_reason = "different eye, source or requested tier";
        if packet.0.tier_aliases.is_none()
            || active.frontier == wanted
            || self.frontier(eye, packet).is_none()
            || packet.0.authority.withdrawn.load(Ordering::Acquire)
        {
            return false;
        }
        self.target_reason = "incoming physical camera sample pending";
        let Some((_, sampled, inputs, _)) = &self.sample else {
            return false;
        };
        if !Arc::ptr_eq(&sampled.0, &packet.0) {
            return false;
        }
        let Some(input) = inputs[wanted.slot()].as_ref() else {
            return false;
        };
        let Some(current) = rows.primary.eyes.get(&packet.address(eye)) else {
            return false;
        };
        self.target_reason = "incoming stock material, pipeline or model binding pending";
        if input
            .planar
            .as_ref()
            .is_some_and(|p| self.confirmed != Some(p.request.link))
        {
            return false;
        }
        let Some(next) = Published::capture(packet, wanted, input, current, rows, phases, None)
        else {
            return false;
        };
        self.target_reason = "incoming authored row cover or strictly cheaper parent failed";
        if !active.proof.valid_successor(&next) {
            return false;
        }
        self.next = Some(Arc::new(next));
        self.target_reason = "complete target staged";
        true
    }
    pub fn is_exclusive(&self, eye: Entity, packet: &StaticMeshPrimaryPacket) -> bool {
        self.active
            .as_ref()
            .is_some_and(|f| f.proof.eye == eye && f.proof.packet.same_tier(packet, f.proof.tier))
    }
    pub fn submitted_current(
        &self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        rows: &StaticMeshInstanceBuffers,
    ) -> bool {
        self.active.as_ref().is_some_and(|active| {
            self.is_exclusive(eye, packet)
                && (!packet.is_authoritative_regional() || Arc::ptr_eq(&active.packet.0, &packet.0))
                && active
                    .proof
                    .sample
                    .planar
                    .as_ref()
                    .is_none_or(|p| self.confirmed == Some(p.request.link))
                && completed(Some(active), &active.proof, rows)
        })
    }

    fn offer_inputs<'a, 'b>(
        &'a self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        tier: StaticMeshRangeFrontier,
        rows: &'b StaticMeshInstanceBuffers,
    ) -> Result<(&'b Current, &'a Arc<PhysicalInputs>, &'a SourceRoster), &'static str> {
        let (main, sampled, inputs, roster) = self
            .sample
            .as_ref()
            .ok_or("no current source and view sample")?;
        let current = rows
            .primary
            .eyes
            .get(&packet.address(eye))
            .ok_or("no extracted cut")?;
        if packet.0.authority.withdrawn.load(Ordering::Acquire)
            || self.active.is_some()
            || !current.overlap
            || *main != current.view.main_entity.id()
            || !Arc::ptr_eq(&sampled.0, &packet.0)
        {
            return Err("source, view or overlap changed");
        }
        let input = inputs[tier.slot()]
            .as_ref()
            .ok_or("view or selected aliases incomplete")?;
        if input
            .planar
            .as_ref()
            .is_some_and(|p| self.confirmed != Some(p.request.link))
        {
            return Err("reciprocal mirror binding unconfirmed");
        }
        Ok((current, input, roster))
    }

    fn capture_offer(
        &mut self,
        eye: Entity,
        packet: &StaticMeshPrimaryPacket,
        tier: StaticMeshRangeFrontier,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        sources: impl IntoIterator<
            Item = (
                MainEntity,
                Option<AssetId<Mesh>>,
                AssetId<StandardMaterial>,
                u32,
            ),
        >,
    ) -> Result<Published, &'static str> {
        let (current, input, roster) = self.offer_inputs(eye, packet, tier, rows)?;
        let proof = Published::capture(packet, tier, input, current, rows, phases, None)
            .ok_or("draw ranges, geometry, pipeline or material pending")?;
        let sources: Vec<_> = sources
            .into_iter()
            .take(roster.draws.len().saturating_add(1))
            .collect();
        let regional = packet.regional_coverage(tier).is_some();
        if !regional {
            let source_rows = sources
                .iter()
                .try_fold(0u64, |sum, (_, _, _, count)| {
                    sum.checked_add(u64::from(*count))
                })
                .ok_or("source row count overflow")?;
            if proof.rows() != Some(source_rows) {
                return Err("instanced source and draw row counts differ");
            }
        }
        if sources.len() != roster.draws.len()
            || sources.iter().any(|&(id, mesh, mat, count)| {
                packet
                    .0
                    .canonical_stock
                    .as_ref()
                    .is_some_and(|stock| !stock.binding(id, mat, count))
                    || !roster
                        .draws
                        .get(&id)
                        .is_some_and(|&(m, a)| Some(m) == mesh && a == mat)
            })
        {
            return Err("source bindings differ from the covered roster");
        }
        self.work.stage_source_inputs += sources.len();
        if !phases
            .source_recipes(eye, packet, rows, sources.iter().copied())
            .is_some_and(|r| r.all_deferred())
        {
            return Err("source deferred recipes pending or unsupported");
        }
        if phases.source_ready(eye, packet, rows, sources).is_none() {
            return Err("visible stock source phase pending");
        }
        if packet.0.tier_aliases.is_some()
            && tier == StaticMeshRangeFrontier::Parent
            && (!regional
                || packet
                    .frontier_aliases(StaticMeshRangeFrontier::Children)
                    .is_some())
        {
            let children = StaticMeshRangeFrontier::Children;
            let child = self
                .offer_inputs(eye, packet, children, rows)
                .ok()
                .and_then(|(current, i, _)| {
                    Published::capture(packet, children, i, current, rows, phases, None)
                })
                .ok_or("child draw ranges or resources pending")?;
            if !child.valid_successor(&proof) {
                return Err("parent does not improve the same cover");
            }
        }
        Ok(proof)
    }

    fn set_offer(&mut self, proof: Published) {
        proof
            .packet
            .0
            .authority
            .offer_hint
            .store(proof.tier.hint(), Ordering::Release);
        self.offer = Some(Arc::new(proof));
    }
}

struct SetLeasePipeline;
impl<P: PhaseItem> RenderCommand<P> for SetLeasePipeline {
    type Param = SRes<StaticMeshPrimarySteady>;
    type ViewQuery = Entity;
    type ItemQuery = ();
    fn render<'w>(
        item: &P,
        eye: Entity,
        _: Option<()>,
        state: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some((b, _)) = state
            .into_inner()
            .active(eye, item.main_entity())
            .and_then(|a| a.lookup(eye, item.main_entity()))
        else {
            return RenderCommandResult::Skip;
        };
        if pass.is_diagnostic_replay() {
            pass.set_item_pipeline(b.batch.pipeline, &b.pipeline);
        } else {
            pass.set_render_pipeline(&b.pipeline);
        }
        RenderCommandResult::Success
    }
}

struct DrawLeaseRows;
impl<P: PhaseItem> RenderCommand<P> for DrawLeaseRows {
    type Param = SRes<StaticMeshPrimarySteady>;
    type ViewQuery = Entity;
    type ItemQuery = ();
    fn render<'w>(
        item: &P,
        eye: Entity,
        _: Option<()>,
        state: SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some(active) = state.into_inner().active(eye, item.main_entity()) else {
            return RenderCommandResult::Skip;
        };
        let Some((b, c)) = active.lookup(eye, item.main_entity()) else {
            return RenderCommandResult::Skip;
        };
        pass.set_bind_group(2, &*b.model, &[]);
        pass.set_bind_group(3, &b.material, &[]);
        pass.set_vertex_buffer(0, b.vertex.slice(b.vertex_offset..));
        pass.set_index_buffer(b.index.slice(..), b.index_format);
        let observe = !pass.is_diagnostic_replay();
        let mut draw = |bit: u32, r: &Range<u32>| {
            pass.draw_indexed(b.indices.clone(), b.base_vertex, r.clone());
            #[cfg(feature = "render-debug")]
            if let Some(receipt) = pass.submitted_geometry() {
                receipt.draws.push(bevy_render::render_phase::SubmittedMesh {
                    entity: b.owner,
                    ownership: bevy_render::render_phase::GeometryOwnership::ProxyStorage,
                    source: b.mesh_id,
                    emitted: b.mesh_id,
                    owner: match (active.packet.is_authoritative_regional(), bit == 4) {
                        (true, true) => "regional_lease_parent",
                        (true, false) => "regional_lease_child",
                        (false, true) => "lease_parent",
                        (false, false) => "lease_child",
                    },
                    rows: r.clone(),
                    index_count: b.indices.end - b.indices.start,
                    vertex_count: 0,
                    generation: Some(active.packet.generation().get()),
                    lod: None,
                    group_bounds: None,
                    rigid_bounds_issue: None,
                });
            }
            if observe {
                c.mask.fetch_or(1 << bit, Ordering::Relaxed);
                c.count.fetch_add(1, Ordering::Relaxed);
                c.indices.fetch_add(
                    u64::from(b.indices.end - b.indices.start) * u64::from(r.end - r.start),
                    Ordering::Relaxed,
                );
            }
        };
        match active.frontier {
            StaticMeshRangeFrontier::Parent => draw(4, &b.parent),
            StaticMeshRangeFrontier::Children => {
                for (i, r) in b.children.iter().enumerate() {
                    if !r.is_empty() {
                        draw(i as u32, r)
                    }
                }
            }
        }
        RenderCommandResult::Success
    }
}

type DrawLease = (
    SetLeasePipeline,
    crate::prepass::SetPrepassViewBindGroup<0>,
    crate::prepass::SetPrepassViewEmptyBindGroup<1>,
    DrawLeaseRows,
);

#[cfg(feature = "render-debug")]
pub(in crate::render::mesh) fn deferred_lease_draw_function<P: PhaseItem>(
    world: &World,
) -> Option<bevy_render::render_phase::DrawFunctionId> {
    world.get_resource::<DrawFunctions<P>>()?.read().get_id::<DrawLease>()
}

fn record_submitted_frontier(
    state: Res<StaticMeshPrimarySteady>,
    rows: Res<StaticMeshInstanceBuffers>,
) {
    for s in state.eyes.values() {
        s.promotion.record(s, &rows);
        let Some(f) = &s.active else {
            continue;
        };
        let valid = f
            .proof
            .sample
            .planar
            .as_ref()
            .is_none_or(|p| s.confirmed == Some(p.request.link))
            && !f.packet.0.authority.withdrawn.load(Ordering::Acquire)
            && completed(Some(f), &f.proof, &rows);
        let value = if valid {
            (u64::from(f.application_frame) << 2) | u64::from(f.frontier.hint())
        } else {
            0
        };
        f.packet.completed_slot().store(value, Ordering::Release);
    }
}

/// Returns the actual bound standard material of a current leased masked
/// deferred command. A similarly named entity or unrecognized draw callback
/// cannot qualify stand-alone phase coverage instrumentation.
pub fn leased_deferred_mask_material(
    world: &World,
    eye: Entity,
    item: &AlphaMask3dDeferred,
) -> Option<AssetId<StandardMaterial>> {
    leased_deferred_material(world, eye, item, &item.bin_key, true)
}

/// Current opaque material for a prepared item from the exact leased emitter.
pub fn leased_deferred_opaque_material(
    world: &World,
    eye: Entity,
    item: &Opaque3dDeferred,
) -> Option<AssetId<StandardMaterial>> {
    leased_deferred_material(world, eye, item, &item.bin_key, false)
}

fn leased_deferred_material<P: PhaseItem + CachedRenderPipelinePhaseItem>(
    world: &World,
    eye: Entity,
    item: &P,
    bin: &OpaqueNoLightmap3dBinKey,
    masked: bool,
) -> Option<AssetId<StandardMaterial>> {
    let f = world
        .get_resource::<StaticMeshPrimarySteady>()?
        .active(eye, item.main_entity())?;
    let id = world
        .get_resource::<DrawFunctions<P>>()?
        .read()
        .get_id::<DrawLease>()?;
    let (bucket, _) = f.lookup(eye, item.main_entity())?;
    (bucket.masked == masked
        && item.draw_function() == id
        && item.entity() == bucket.render
        && item.cached_pipeline() == bucket.batch.pipeline
        && bin == &bucket.bin)
        .then_some(bucket.material_id)
}

fn queue_lease(
    state: Res<StaticMeshPrimarySteady>,
    mut opaque: ResMut<ViewBinnedRenderPhases<Opaque3dDeferred>>,
    mut masked: ResMut<ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    opaque_draw: Res<DrawFunctions<Opaque3dDeferred>>,
    masked_draw: Res<DrawFunctions<AlphaMask3dDeferred>>,
    frame: Res<bevy_diagnostic::FrameCount>,
) {
    let started =
        tracing::enabled!(target: "bevy_render::frame_preparation", tracing::Level::DEBUG)
            .then(bevy_platform::time::Instant::now);
    for active in state.eyes.values().filter_map(EyeLease::effective) {
        let (Some(opaque), Some(masked)) = (
            opaque.get_mut(&active.proof.view),
            masked.get_mut(&active.proof.view),
        ) else {
            continue;
        };
        let od = opaque_draw.read().id::<DrawLease>();
        let md = masked_draw.read().id::<DrawLease>();
        for (index, b) in active.proof.buckets.iter().enumerate() {
            if !active.visible(index) {
                if opaque.queued_batch(b.main).is_some() {
                    opaque.remove(b.main);
                }
                if masked.queued_batch(b.main).is_some() {
                    masked.remove(b.main);
                }
                continue;
            }
            let mut batch = b.batch.clone();
            batch.draw_function = if b.masked { md } else { od };
            let key = (batch.clone(), b.bin.clone());
            let exists = if b.masked {
                masked.non_mesh_items.get(&key)
            } else {
                opaque.non_mesh_items.get(&key)
            }
            .is_some_and(|items| items.entities.get(&b.main) == Some(&b.render));
            if exists {
                continue;
            }
            opaque.remove(b.main);
            masked.remove(b.main);
            let item = (b.render, b.main);
            if b.masked {
                masked.add(
                    batch,
                    b.bin.clone(),
                    item,
                    InputUniformIndex(0),
                    BinnedRenderPhaseType::NonMesh,
                );
            } else {
                opaque.add(
                    batch,
                    b.bin.clone(),
                    item,
                    InputUniformIndex(0),
                    BinnedRenderPhaseType::NonMesh,
                );
            }
        }
    }
    if let Some(started) = started {
        tracing::debug!(target: "bevy_render::frame_preparation",
            frame = frame.0, cpu_us = started.elapsed().as_micros() as u64, "queue primary forest draws");
    }
}

/// Installs the optional primary packet guard only when the backend and
/// handoff are available. The ordinary camera/renderer do not install it.
pub fn install_static_mesh_primary_steady(app: &mut App) -> bool {
    let Some(render) = app.get_sub_app_mut(RenderApp) else {
        return false;
    };
    if render
        .world()
        .contains_resource::<StaticMeshPrimarySteady>()
    {
        return render
            .world()
            .get_resource::<bevy_render::RenderExtractionGuard>()
            .is_some_and(|installed| {
                core::ptr::fn_addr_eq(installed.0, guard as fn(&mut World, &mut World))
            });
    }
    if render
        .world()
        .contains_resource::<bevy_render::RenderExtractionGuard>()
    {
        return false;
    }
    render
        .insert_resource(bevy_render::RenderExtractionGuard(guard))
        .init_resource::<StaticMeshPrimarySteady>()
        .add_systems(
            bevy_render::RenderStartup,
            |mut state: ResMut<StaticMeshPrimarySteady>| *state = default(),
        )
        .add_systems(
            Render,
            record_submitted_frontier.in_set(RenderSystems::Cleanup),
        )
        .add_render_command::<Opaque3dDeferred, DrawLease>()
        .add_render_command::<AlphaMask3dDeferred, DrawLease>()
        .add_systems(
            Render,
            queue_lease
                .in_set(RenderSystems::QueueMeshes)
                .after(crate::prepass::queue_prepass_material_meshes),
        );
    app.init_resource::<bevy_camera::visibility::CpuVisibilityScopeStock>()
        .add_systems(
            PostUpdate,
            bevy_camera::visibility::update_cpu_visibility_scope_stock
                .after(propose)
                .before(VisibilitySystems::CheckVisibility),
        )
        .init_resource::<Trial>()
        .init_resource::<SourceWatch>()
        .add_systems(
            PostUpdate,
            propose
                .after(RequestStaticMeshPrimary)
                .before(VisibilitySystems::CheckVisibility),
        );
    source_watch::install(app.world_mut());
    true
}
