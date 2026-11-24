//! One bounded complete opaque forest bucket for the normal primary directional C3 pass.
use super::*;
use crate::config::ForestShadowPacketPolicy;
use crate::stream::forest_source::{ForestShadowAddress, shadow_pose_stamp};
use bevy::camera::visibility::VisibilityRange;
use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::pbr::{
    ForestShadowHeld, ForestShadowMember, ForestShadowPacket, ForestShadowRoster,
    ForestShadowStandby, OpaqueShadowSource, ShadowOverlayView, ViewLightEntities,
};
use bevy::render::{MainWorld, sync_world::MainEntity};
use std::{ops::Range, sync::Weak};
mod visibility;

#[derive(Resource)]
struct Trial {
    policy: ForestShadowPacketPolicy,
    held: Option<HeldTrial>,
    layout: Option<Layout>,
    attempted: Weak<()>,
    frame: Option<Offer>,
    source_checks: usize,
    reused_target: bool,
    admitted: u32,
    gate: (&'static str, Option<MainEntity>),
    previous: Option<(
        (&'static str, Option<MainEntity>),
        usize,
        Option<bevy::pbr::ForestShadowWork>,
    )>,
}

#[derive(Default)]
struct HeldTrial {
    key: Option<(ShadowOverlayView, Arc<ForestShadowRoster>)>,
    attempted: bool,
    stock_sample: bool,
    standby: Option<ForestShadowStandby>,
    physical: Option<ForestShadowHeld>,
    status: &'static str,
    failed_member: Option<MainEntity>,
    qualified: bool,
    retry: StockRetry,
}

#[derive(Default)]
struct StockRetry {
    last_failure: Option<u32>,
    delay: u32,
}
impl StockRetry {
    fn failed(&mut self, frame: u32) {
        self.last_failure = Some(frame);
        self.delay = (self.delay * 2).clamp(2, 64);
    }
    fn due(&self, frame: u32) -> bool {
        self.last_failure
            .is_some_and(|last| frame.wrapping_sub(last) >= self.delay)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum HeldPreparation {
    Full,
    StockChanged,
    TargetChanged,
    Reused,
}

impl HeldTrial {
    fn select(
        &mut self,
        world: &World,
        view: &ShadowOverlayView,
        roster: &Arc<ForestShadowRoster>,
        packet: &ForestShadowPacket,
        preparation: HeldPreparation,
    ) {
        self.stock_sample = false;
        self.qualified = false;
        if !self.key.as_ref().is_some_and(|(v, r)| {
            v.same_layout(view) && Arc::ptr_eq(r, roster) && v.frame.wrapping_add(1) == view.frame
        }) {
            *self = Self {
                key: Some((view.clone(), roster.clone())),
                status: "awaiting consecutive held layout",
                ..Default::default()
            };
            if let Some(member) = roster.first_without_static_rows() {
                self.attempted = true;
                self.status = "stock singleton has no independent static model";
                self.failed_member = Some(member);
            }
            return;
        }
        self.key.as_mut().unwrap().0 = view.clone();
        match preparation {
            HeldPreparation::Reused => {
                self.qualified = true;
                self.status = "fenced packet prepared from current independent stock restore";
                return;
            }
            HeldPreparation::StockChanged => {
                self.physical = None;
                self.standby = None;
                self.attempted = false;
                self.status = "stock restore dependencies changed";
                return;
            }
            HeldPreparation::TargetChanged => {
                self.physical = None;
                self.status = "awaiting physical receipt for changed target";
                return;
            }
            HeldPreparation::Full => {}
        }
        if !self.attempted || self.retry.due(view.frame) {
            self.stock_sample = true;
            self.attempted = true;
            self.status = "capturing complete original stock bins";
        } else if let Some(standby) = &self.standby {
            match standby.restore(world, view, roster) {
                Some(restore)
                    if self
                        .physical
                        .as_ref()
                        .is_some_and(|last| last.matches_inputs(packet, &restore)) =>
                {
                    self.qualified = self
                        .physical
                        .as_ref()
                        .is_some_and(ForestShadowHeld::completed);
                    self.status = if self.qualified {
                        "current fenced held packet and independent stock restore"
                    } else {
                        "awaiting prior physical packet submission fence"
                    };
                }
                Some(_) => {
                    self.physical = None;
                    self.status = "awaiting identical physically issued predecessor";
                }
                None => {
                    self.standby = None;
                    self.physical = None;
                    self.attempted = false;
                    self.status = "stock restore dependencies changed";
                }
            }
        }
    }
}

struct Layout {
    generation: Weak<()>,
    bucket: usize,
    addresses: Vec<ForestShadowAddress>,
    scratch: Vec<Member>,
    members: Vec<Member>,
    roster: Option<Arc<ForestShadowRoster>>,
}

struct Member {
    main: Entity,
    render: Entity,
    source: OpaqueShadowSource,
    poses: Option<Weak<[Affine3A]>>,
    root: Affine3A,
}
impl Member {
    fn same(&self, rhs: &Self) -> bool {
        self.main == rhs.main
            && self.render == rhs.render
            && self.source == rhs.source
            && self.root == rhs.root
            && match (&self.poses, &rhs.poses) {
                (None, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b),
                _ => false,
            }
    }
}

struct Offer {
    eye: Entity,
    eye_optics: Option<(Affine3A, Mat4)>,
    storage: MainEntity,
    target: OpaqueShadowSource,
    poses: Weak<[Affine3A]>,
    coverage: Arc<ForestShadowRoster>,
    ranges: Vec<Range<u32>>,
}

pub(crate) fn install(app: &mut App, policy: ForestShadowPacketPolicy) -> Result<(), String> {
    if policy.mesh_id.is_empty()
        || !(0.0..=90.0).contains(&policy.min_sun_elevation_degrees)
        || !policy.child_distance_m.is_finite()
        || !policy.parent_distance_m.is_finite()
        || policy.child_distance_m < 0.0
        || policy.parent_distance_m <= policy.child_distance_m
    {
        return Err("forest_shadow_packet requires an opaque mesh, finite sun elevation in [0,90] and increasing finite distance bands".into());
    }
    if !app.world().contains_resource::<ForestView>() {
        warn!("forest shadow packet unavailable without a mounted shared forest packet");
        return Ok(());
    }
    let held = policy.held_stock_standby;
    if policy.held_visibility_replay {
        if !held {
            return Err("held_visibility_replay requires held_stock_standby".into());
        }
        visibility::install(app, policy.max_source_draws.get() as usize);
    }
    let render = app.sub_app_mut(RenderApp);
    if held {
        render.add_systems(
            Render,
            observe_held.after(RenderSystems::Render).before(observe),
        );
    }
    render
        .insert_resource(Trial {
            policy,
            held: held.then(HeldTrial::default),
            layout: None,
            attempted: Weak::new(),
            frame: None,
            source_checks: 0,
            reused_target: false,
            previous: None,
            admitted: 0,
            gate: ("awaiting packet", None),
        })
        .init_resource::<ForestShadowPacket>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(Render, choose.in_set(RenderSystems::PrepareViews))
        .add_systems(
            Render,
            observe
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
    Ok(())
}

fn pose_key(pose: Affine3A) -> [u32; 12] {
    pose.to_cols_array().map(f32::to_bits)
}

// Only rematerialize the bounded multiset on transition. A current packed partition
// proves placement/base identity and draw membership; this also checks the live renderer poses.
fn exact_rows(
    members: &[Member],
    addresses: &[ForestShadowAddress],
    expected: &[Affine3A],
) -> bool {
    let mut actual = Vec::with_capacity(expected.len());
    for (m, address) in members.iter().zip(addresses) {
        if let Some(poses) = &m.poses {
            let Some(poses) = poses.upgrade() else {
                return false;
            };
            if m.root != Affine3A::IDENTITY || poses.len() != m.source.members as usize {
                return false;
            }
            if shadow_pose_stamp(poses.iter().copied()) != address.poses {
                return false;
            }
            actual.extend(poses.iter().copied().map(pose_key));
        } else {
            if m.source.members != 1 || shadow_pose_stamp(std::iter::once(m.root)) != address.poses
            {
                return false;
            }
            actual.push(pose_key(m.root));
        }
    }
    if actual.len() != expected.len() {
        return false;
    }
    let mut expected: Vec<_> = expected.iter().copied().map(pose_key).collect();
    expected.sort_unstable();
    actual.sort_unstable();
    actual == expected
}

fn extract(world: &mut World) {
    world.resource_scope(|world, mut trial: Mut<Trial>| {
        trial.frame = None;
        trial.source_checks = 0;
        let main = world.resource::<MainWorld>();
        let forest = main.resource::<ForestView>();
        let Some(node) = forest.node.as_ref() else {
            trial.layout = None;
            return;
        };
        let stream = main.resource::<Stream>();
        let startup = main.resource::<ForestStartup>();
        trial.frame = startup
            .with_current_main_packet(stream, |input| {
                prepare(main, node, stream, &input, &mut trial)
            })
            .flatten();
    });
}

fn prepare(
    main: &World,
    node: &Node,
    stream: &Stream,
    input: &CurrentForestPacket<'_>,
    trial: &mut Trial,
) -> Option<Offer> {
    let policy = &trial.policy;
    let partition = node.partition()?;
    if !Arc::ptr_eq(&node.packet, input.packet)
        || !partition.is_current(stream, input.request)
        || main.resource::<Pilot>().space != input.space
    {
        return None;
    }
    if trial
        .layout
        .as_ref()
        .is_none_or(|l| l.generation.as_ptr() != Arc::as_ptr(partition.generation()))
    {
        if trial.attempted.as_ptr() == Arc::as_ptr(partition.generation()) {
            return None;
        }
        trial.attempted = Arc::downgrade(partition.generation());
        trial.layout = None;
        let mut matching = node.packet.buckets().iter().enumerate().filter(|(_, b)| {
            b.mesh.id == policy.mesh_id
                && matches!(b.alpha, BaseAlpha::Opaque {})
                && b.parent.rows.len() <= policy.max_rows.get() as usize
        });
        let (bucket, _) = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        trial.layout = Some(Layout {
            generation: Arc::downgrade(partition.generation()),
            bucket,
            addresses: partition.shadow_bucket(
                stream,
                input.request,
                bucket,
                policy.max_source_draws.get() as usize,
            )?,
            members: Vec::new(),
            scratch: Vec::new(),
            roster: None,
        });
    }
    let layout = trial.layout.as_mut()?;
    let bucket = &node.packet.buckets()[layout.bucket];
    let poses = node.model_poses.as_ref()?.get(layout.bucket)?;
    let camera = main.get::<GlobalTransform>(node.eye)?;
    let distance =
        HlodDistance::to_bounds(camera.translation().to_array(), bucket.parent.bounds?).ok()?;
    let parent = distance >= HlodDistance::from_meters(policy.parent_distance_m).ok()?;
    if distance < HlodDistance::from_meters(policy.child_distance_m).ok()? {
        return None;
    }
    let aliases = if parent {
        node.parent.as_ref()?
    } else {
        node.children.as_ref()?
    };
    let binding = aliases.bindings.get(layout.bucket)?;
    let mesh_stream = main.resource::<MeshStream>();
    binding.image(
        bucket,
        mesh_stream,
        main.resource::<TextureStream>(),
        main.resource::<Assets<StandardMaterial>>(),
    )?;
    let geometry = main.resource::<SceneIndex>();
    if mesh_stream.shadow_mesh_bytes_tainted(*geometry.2.meshes.get(&bucket.mesh.id)?) {
        return None;
    }
    let storage = *aliases.storage.get(layout.bucket)?;
    if !main
        .get::<StaticMeshInstances>(storage)?
        .pose_lifetime()
        .ptr_eq(&Arc::downgrade(poses))
        || main.get::<GlobalTransform>(storage)?.affine() != Affine3A::IDENTITY
    {
        return None;
    }
    let current = &mut layout.scratch;
    current.clear();
    for a in &layout.addresses {
        trial.source_checks += 1;
        let (page, root, draw, entity, rows) = (a.page, a.root, a.draw, a.entity, a.rows);
        let (mesh, material) =
            stream.packed_shadow_draw(input.source, node.root, page, root, draw, entity)?;
        let mesh = mesh?;
        let source = main.get_entity(entity).ok()?;
        if source.get::<ChildOf>()?.parent() != root
            || source.contains::<SkinnedMesh>()
            || source.contains::<MeshMorphWeights>()
            || source.contains::<VisibilityRange>()
            || source.contains::<NotShadowCaster>()
            || !source.get::<InheritedVisibility>()?.get()
            || source.get::<Mesh3d>()?.id() != mesh
            || source.get::<MeshMaterial3d<StandardMaterial>>()?.id() != material
            || !matches!(
                main.resource::<Assets<StandardMaterial>>()
                    .get(material)?
                    .alpha_mode,
                AlphaMode::Opaque
            )
        {
            return None;
        }
        current.push(Member {
            main: entity,
            render: source.get::<RenderEntity>()?.id(),
            source: OpaqueShadowSource {
                mesh,
                material,
                members: rows,
            },
            root: source.get::<GlobalTransform>()?.affine(),
            poses: source
                .get::<StaticMeshInstances>()
                .map(StaticMeshInstances::pose_lifetime),
        });
    }
    if layout.members.len() != current.len()
        || !current.iter().zip(&layout.members).all(|(a, b)| a.same(b))
    {
        layout.roster = None;
        if !exact_rows(current, &layout.addresses, poses) {
            std::mem::swap(&mut layout.members, current);
            return None;
        }
        layout.roster = Some(Arc::new(ForestShadowRoster::new(
            current
                .iter()
                .map(|m| ForestShadowMember {
                    main: m.main.into(),
                    render: m.render,
                    source: m.source,
                    poses: m.poses.clone(),
                })
                .collect(),
            poses.len(),
        )?));
        std::mem::swap(&mut layout.members, current);
    }
    let ranges = if parent {
        vec![0..poses.len().try_into().ok()?]
    } else {
        bucket
            .children
            .iter()
            .map(|c| c.rows.start - bucket.parent.rows.start..c.rows.end - bucket.parent.rows.start)
            .collect()
    };
    Some(Offer {
        eye: main.get::<RenderEntity>(node.eye)?.id(),
        eye_optics: policy
            .held_visibility_replay
            .then(|| {
                main.get::<Projection>(node.eye)
                    .map(|projection| (camera.affine(), projection.get_clip_from_view()))
            })
            .flatten(),
        storage: storage.into(),
        target: OpaqueShadowSource {
            mesh: binding.mesh.id(),
            material: binding.material.id(),
            members: poses.len().try_into().ok()?,
        },
        poses: Arc::downgrade(poses),
        coverage: layout.roster.clone()?,
        ranges,
    })
}

fn choose(world: &mut World) {
    let mut gate = (
        "awaiting current source, coverage band and shared tier",
        None,
    );
    let mut selected_view = None;
    let mut preparation = HeldPreparation::Full;
    let ready = (|| {
        let trial = world.resource::<Trial>();
        let offer = trial.frame.as_ref()?;
        gate = ("current primary shadow view", None);
        let lights = world.get::<ViewLightEntities>(offer.eye)?;
        let mut eligible = lights
            .lights
            .iter()
            .filter_map(|&light| ShadowOverlayView::current(world, light))
            .filter(|v| v.retained.subview_index == 3);
        let view = eligible.next()?;
        let bevy::pbr::LightEntity::Directional { light_entity, .. } =
            world.get::<bevy::pbr::LightEntity>(view.view)?
        else {
            return None;
        };
        let light = world.get::<bevy::pbr::ExtractedDirectionalLight>(*light_entity)?;
        gate = ("authored sun elevation", None);
        let rays = light.transform.rotation() * Vec3::NEG_Z;
        if !light.shadow_maps_enabled
            || !rays.is_finite()
            || -rays.y < trial.policy.min_sun_elevation_degrees.to_radians().sin()
        {
            return None;
        }
        if eligible.next().is_some() {
            return None;
        }
        if trial.policy.held_visibility_replay
            && let Some(held) = &trial.held
            && let (Some(standby), Some(physical)) = (&held.standby, &held.physical)
            && physical.completed()
        {
            if let Some(restore) = standby.restore(world, &view, &offer.coverage) {
                if let Some(packet) = physical.prepare_from_restore(
                    world,
                    &restore,
                    offer.storage,
                    offer.target,
                    &offer.poses,
                    &offer.ranges,
                ) {
                    selected_view = Some(view);
                    preparation = HeldPreparation::Reused;
                    gate = ("fenced carrier and one current stock restore", None);
                    return Some(packet);
                }
                preparation = HeldPreparation::TargetChanged;
            } else {
                preparation = HeldPreparation::StockChanged;
            }
        }
        let mut packet = ForestShadowPacket::prepare(
            world,
            view.clone(),
            &offer.coverage,
            offer.storage,
            offer.target,
            &offer.poses,
            &offer.ranges,
            &mut gate,
        )?;
        if trial.held.is_some() {
            packet.observe_hold_inputs(world);
        }
        selected_view = Some(view);
        Some(packet)
    })();
    let offer = world.resource_scope(|world, mut trial: Mut<Trial>| {
        let trial = &mut *trial;
        trial.gate = gate;
        trial.reused_target = preparation == HeldPreparation::Reused;
        let offer = trial.policy.offer
            && trial
                .policy
                .revoke_after
                .is_none_or(|n| trial.admitted < n.get());
        if let Some(held) = &mut trial.held {
            if let (Some(view), Some(packet), Some(frame)) = (&selected_view, &ready, &trial.frame)
            {
                held.select(world, view, &frame.coverage, packet, preparation);
                return offer && !held.stock_sample;
            }
            *held = HeldTrial::default();
        }
        offer
    });
    let mut current = world.resource_mut::<ForestShadowPacket>();
    match ready {
        Some(packet) if offer => *current = packet,
        _ => current.withdraw(),
    }
}

fn observe_held(
    world: &mut World,
    mut last: Local<Option<(&'static str, Option<MainEntity>, bool)>>,
) {
    world.resource_scope(|world, mut trial: Mut<Trial>| {
        let Some(held) = trial.held.as_mut() else {
            return;
        };
        let packet = world.resource::<ForestShadowPacket>();
        if let Some((view, roster)) = &held.key {
            if held.stock_sample {
                let mut gate = ("stock capture", None);
                held.standby = ForestShadowStandby::capture(world, view, roster, &mut gate);
                (held.status, held.failed_member) = gate;
                if held.standby.is_some() {
                    held.retry = StockRetry::default();
                } else {
                    held.retry.failed(view.frame);
                }
            }
            if !packet.current_held_pass(world) {
                if held.physical.is_some() {
                    if packet.receipt().is_none() {
                        let mut gate = ("stock restoration", None);
                        let restored = ForestShadowStandby::capture(world, view, roster, &mut gate);
                        if restored.is_some() {
                            held.status =
                                "withdrawn and all original stock bins prepared this frame";
                            held.failed_member = None;
                        } else {
                            (held.status, held.failed_member) = gate;
                        }
                        held.standby = restored;
                    } else {
                        held.status = "current physical pass or preparation inputs changed";
                    }
                }
                held.physical = None;
            } else if held.standby.is_some() && held.physical.is_none() {
                held.physical = ForestShadowHeld::capture(world, packet);
            }
        }
        let status = (held.status, held.failed_member, held.physical.is_some());
        if *last != Some(status) {
            info!(
                frame = world.resource::<FrameCount>().0,
                ?status,
                retry_after = held
                    .retry
                    .last_failure
                    .map(|f| f.wrapping_add(held.retry.delay)),
                previsibility_omissions = 0u32,
                "forest C3 held standby qualification"
            );
            *last = Some(status);
        }
        if let Some(bridge) = world.get_resource::<visibility::Bridge>() {
            bridge.update(&trial);
        }
    });
}

fn observe(
    packet: Res<ForestShadowPacket>,
    mut trial: ResMut<Trial>,
    frame: Res<FrameCount>,
    queue: Res<RenderQueue>,
) {
    let state = packet.receipt();
    if trial.policy.held_visibility_replay {
        debug!(target:"forest_shadow_visibility", render_frame=frame.0,
            extraction_source_checks=trial.source_checks,
            reused_target=trial.reused_target,
            omitted_queue_bins=state.map(|w|w.omitted_source_bins),
            physical_packet_draws=state.map(|w|w.indexed_draws),
            "forest C3 extraction and queue");
    }
    if state.is_some_and(|work| work.indexed_draws > 0) {
        trial.admitted = trial.admitted.saturating_add(1);
    }
    let rows = trial
        .frame
        .as_ref()
        .map_or(0, |p| p.target.members as usize);
    let status = (trial.gate, rows, state);
    if trial.previous != Some(status) {
        let render_frame = frame.0;
        let target = trial
            .frame
            .as_ref()
            .map(|p| (p.target.mesh, p.storage, p.ranges.len()));
        let carrier = packet.carrier();
        let admitted = trial.admitted;
        info!(
            render_frame,
            ?target,
            ?carrier,
            ?status,
            admitted,
            "approximate forest primary C3 queue"
        );
        queue.on_submitted_work_done(move || {
            info!(
                render_frame,
                ?target,
                ?carrier,
                ?status,
                admitted,
                "approximate forest primary C3 completed"
            );
        });
        trial.previous = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_stock_capture_retries_across_wrap_at_a_bounded_rate() {
        let mut retry = StockRetry::default();
        assert!(!retry.due(0));
        retry.failed(u32::MAX);
        assert!(!retry.due(0));
        assert!(retry.due(1));
        let mut frame = 1u32;
        for delay in [4, 8, 16, 32, 64, 64, 64] {
            retry.failed(frame);
            assert!(!retry.due(frame.wrapping_add(delay - 1)));
            frame = frame.wrapping_add(delay);
            assert!(retry.due(frame));
        }
        assert!(!StockRetry::default().due(frame));
    }

    #[test]
    fn complete_pose_multiset_still_requires_each_source_owner() {
        let poses = [Affine3A::IDENTITY, Affine3A::from_translation(Vec3::X)];
        let mut members = poses.map(|root| Member {
            main: Entity::PLACEHOLDER,
            render: Entity::PLACEHOLDER,
            root,
            poses: None,
            source: OpaqueShadowSource {
                mesh: AssetId::default(),
                material: AssetId::default(),
                members: 1,
            },
        });
        let addresses = poses.map(|pose| ForestShadowAddress {
            page: mundus_world::PlacementPageId {
                cell: [0, 0],
                shard: 0,
            },
            root: Entity::PLACEHOLDER,
            draw: 0,
            entity: Entity::PLACEHOLDER,
            rows: 1,
            poses: shadow_pose_stamp(std::iter::once(pose)),
        });
        assert!(exact_rows(&members, &addresses, &poses));
        members.swap(0, 1);
        assert!(!exact_rows(&members, &addresses, &poses));
        members.swap(0, 1);
        assert!(!exact_rows(&members, &addresses, &[poses[0], poses[0]]));
    }
}
