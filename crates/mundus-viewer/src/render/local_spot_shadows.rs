use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use bevy::{
    camera::{
        MainPassResolutionOverride,
        primitives::Frustum,
        visibility::{RenderLayers, VisibilitySystems},
    },
    diagnostic::FrameCount,
    light::{DirectionalLightShadowMap, SimulationLightSystems},
    pbr::{
        CORE_3D_SHADOW_MAP_FORMAT, LightEntity, MAX_CASCADES_PER_LIGHT, MAX_DIRECTIONAL_LIGHTS,
        PointAndSpotLightViewEntities, Shadow, ShadowView, SpotShadowFade, SpotShadowFades,
        SunVolumetricFog, ViewShadowBindings,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems,
        render_phase::ViewBinnedRenderPhases,
        renderer::{RenderAdapter, RenderDevice},
        sync_world::MainEntity,
        view::ExtractedView,
    },
};

use super::lighting::volumetric_fog;

use crate::{
    config::{LocalSpotShadows, lighting::LightingSettings},
    environment::AuthoredShadows,
    frame_budget::{FrameBudget, StreamingPhase},
    stream::Stream,
};

/// Marks an authored shadow intent owned by the current Stream room.
#[derive(Component)]
pub(crate) struct ManagedSpot;

#[derive(Resource)]
pub(crate) struct Policy {
    active: BTreeMap<Entity, Lease>,
    requested: BTreeMap<Entity, Entity>,
    scan: Option<Scan>,
    debt: Duration,
    reported: Option<(Availability, u64, usize)>,
}

struct Lease {
    owner: Entity,
    since: Instant,
    fade: Option<Fade>,
}

struct Fade {
    gpu: SpotShadowFade,
    motion: FadeMotion,
}

struct FadeMotion {
    desired: bool,
    opacity: f64,
    write: Option<u64>,
    sampled_at: Instant,
}

impl FadeMotion {
    fn entering(now: Instant) -> Self {
        Self {
            desired: true,
            opacity: 0.0,
            write: None,
            sampled_at: now,
        }
    }

    fn advance(&mut self, desired: bool, write: Option<u64>, now: Instant, duration: Duration) {
        let dt = now.saturating_duration_since(self.sampled_at);
        self.sampled_at = now;
        if desired && write != self.write {
            self.opacity = 0.0;
        } else if desired == self.desired {
            let step = dt.as_secs_f64() / duration.as_secs_f64();
            if !desired {
                self.opacity = (self.opacity - step).max(0.0);
            } else if write.is_some() {
                self.opacity = (self.opacity + step).min(1.0);
            }
        }
        self.desired = desired;
        self.write = write;
    }

    fn visibility(&self) -> u8 {
        (self.opacity * f64::from(u8::MAX)).round() as u8
    }
}

impl Policy {
    pub(crate) fn admits(&self, entity: Entity, owner: Entity) -> bool {
        self.active
            .get(&entity)
            .is_some_and(|lease| lease.owner == owner)
    }

    // Unmanaged spots and stock admissions still use normal fog eligibility.
    pub(super) fn spot_can_supply_fog(&self, entity: Entity) -> bool {
        self.active
            .get(&entity)
            .and_then(|lease| lease.fade.as_ref())
            .is_none_or(|fade| fade.motion.desired && fade.gpu.completed_revision().is_some())
    }
}

#[derive(Clone)]
struct ViewDemand {
    entity: Entity,
    layers: RenderLayers,
    eye: Vec3,
    pixels: f64,
    frustum: Frustum,
    projection_area_scale: f64,
    perspective: bool,
}

struct Room {
    owner: Entity,
    spots: Arc<[Entity]>,
}

#[derive(Clone, Copy)]
struct Candidate {
    entity: Entity,
    owner: Entity,
    interest: f64,
}

struct Scan {
    started: Instant,
    views: Vec<ViewDemand>,
    rooms: Vec<Room>,
    room: usize,
    spot: usize,
    best: Vec<Candidate>,
    capacity: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Availability {
    Ready,
    NoView,
    InsufficientDepthBytes,
    UnsupportedComparisonArray,
    UnmanagedShadowedSpot,
}

pub(crate) fn install(app: &mut App, config: LocalSpotShadows) {
    app.insert_resource(config)
        .insert_resource(Policy {
            active: BTreeMap::new(),
            requested: BTreeMap::new(),
            scan: None,
            debt: Duration::ZERO,
            reported: None,
        })
        .add_systems(
            PostUpdate,
            (
                select.before(crate::stream::local_lights::PublishLocalShadowCoverage),
                volumetric_fog::apply
                    .after(crate::stream::local_lights::PublishLocalShadowCoverage),
            )
                .after(VisibilitySystems::UpdateFrusta)
                .after(VisibilitySystems::VisibilityPropagate)
                .before(SimulationLightSystems::AssignLightsToClusters),
        );
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        if config.fade_ms != 0 {
            render.insert_resource(SpotShadowFades);
        }
        if config.receipts {
            render.add_systems(
                Render,
                observe_prepared
                    .after(RenderSystems::Prepare)
                    .before(RenderSystems::Render),
            );
        }
    }
}

type ManagedLights<'w, 's> = Query<
    'w,
    's,
    (
        &'static ChildOf,
        &'static Name,
        &'static GlobalTransform,
        &'static RenderLayers,
        &'static AuthoredShadows,
        &'static InheritedVisibility,
        &'static mut SpotLight,
    ),
    With<ManagedSpot>,
>;

type CameraDemand<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Camera,
        &'static Projection,
        &'static GlobalTransform,
        &'static Frustum,
        Option<&'static RenderLayers>,
        Option<&'static MainPassResolutionOverride>,
    ),
    With<Camera3d>,
>;

#[expect(
    clippy::too_many_arguments,
    reason = "disjoint lights, view inputs and native capabilities"
)]
fn select(
    mut commands: Commands,
    mut policy: ResMut<Policy>,
    config: Res<LocalSpotShadows>,
    phase: Option<Res<StreamingPhase>>,
    stream: Res<Stream>,
    lighting: Res<LightingSettings>,
    frame: Res<FrameCount>,
    cameras: CameraDemand,
    fog: Option<Single<(Entity, &SunVolumetricFog), With<super::MainEye>>>,
    map: Res<DirectionalLightShadowMap>,
    adapter: Option<Res<RenderAdapter>>,
    device: Option<Res<RenderDevice>>,
    mut lights: ManagedLights,
    unmanaged: Query<
        (&SpotLight, Option<&crate::stream::local_lights::RoomLight>),
        Without<ManagedSpot>,
    >,
) {
    let phase = phase.as_deref().copied().unwrap_or_default();
    let start = Instant::now();
    let views: Vec<_> = cameras
        .iter()
        .filter_map(
            |(entity, camera, projection, pose, frustum, layers, resolution)| {
                if !camera.is_active || camera.physical_target_size()?.min_element() == 0 {
                    return None;
                }
                let viewport = camera.physical_viewport_size()?;
                let size = resolution.map_or(viewport, |size| size.0);
                if size.min_element() == 0 {
                    return None;
                }
                let lens = camera.clip_from_view();
                Some(ViewDemand {
                    entity,
                    layers: layers.cloned().unwrap_or_default(),
                    eye: pose.translation(),
                    pixels: f64::from(size.x) * f64::from(size.y),
                    frustum: *frustum,
                    projection_area_scale: (f64::from(lens.x_axis.x) * f64::from(lens.y_axis.y))
                        .abs(),
                    perspective: projection.is_perspective(),
                })
            },
        )
        .collect();
    let (availability, plane_bytes, slots) = capacity(
        config.active_depth_bytes,
        &map,
        adapter.as_deref().zip(device.as_deref()),
        !views.is_empty(),
        unmanaged.iter().any(|(spot, room)| {
            room.map_or(spot.shadow_maps_enabled, |room| {
                room.unmanaged_request(spot.shadow_maps_enabled)
            })
        }),
    );
    let owners: BTreeMap<_, _> = stream
        .managed_spot_rooms()
        .map(|(space, root, _)| (root, space))
        .collect();

    // This bounded set has already been published. Revoke lost visibility/ownership
    // and enforce capacity even when optional ranking has no allowance left.
    let pinned = fog.and_then(|fog| {
        let (camera, fog) = *fog;
        let settings = lighting.volumetric_fog;
        if slots == 0
            || !settings.enabled
            || settings.extinction_per_meter == 0.0
            || settings.local_light_budget != 1
        {
            return None;
        }
        let view = views.iter().find(|view| view.entity == camera)?;
        let entity = fog.local_spot?;
        let lease = policy.active.get(&entity)?;
        let (parent, _, pose, layers, authored, visible, light) = lights.get(entity).ok()?;
        if !owners.contains_key(&lease.owner)
            || parent.parent() != lease.owner
            || !authored.0
            || !visible.get()
            || !light.shadow_maps_enabled
            || !view.layers.intersects(layers)
        {
            return None;
        }
        volumetric_fog::spot_score(
            view.eye,
            &view.frustum,
            settings.distance_meters,
            light,
            pose.translation(),
        )?;
        Some(entity)
    });
    let mut live: Vec<_> = policy
        .active
        .iter()
        .filter(|(_, lease)| slots > 0 && owners.contains_key(&lease.owner))
        .filter_map(|(&entity, lease)| {
            candidate(entity, lease.owner, &views, &lights).or_else(|| {
                (Some(entity) == pinned).then_some(Candidate {
                    entity,
                    owner: lease.owner,
                    interest: 0.0,
                })
            })
        })
        .collect();
    let order = |a: &Candidate, b: &Candidate| ordered(a, b, &lights, &owners);
    live.sort_unstable_by(order);
    let pin = pinned.and_then(|id| live.iter().find(|entry| entry.entity == id).copied());
    let safe = choose(slots, pin, [], live.iter().copied());
    let fade_time = (config.fade_ms != 0).then(|| Duration::from_millis(config.fade_ms));
    let mut target = if fade_time.is_some() {
        let mut requested = policy.requested.clone();
        requested.retain(|&entity, &mut owner| {
            owners.contains_key(&owner) && candidate(entity, owner, &views, &lights).is_some()
        });
        if let Some(pin) = pin {
            requested.insert(pin.entity, pin.owner);
        }
        requested
    } else {
        safe.clone()
    };
    let safety_time = start.elapsed();
    let mut optional_time = Duration::ZERO;
    let mut optional_limit = Duration::ZERO;
    let mut scan_age = None;
    let mut inspected = 0;
    let mut completed = false;
    if slots == 0 || owners.is_empty() {
        target.clear();
        policy.scan = None;
        policy.debt = Duration::ZERO;
    } else if let Some(allowance) = phase.repay(
        &mut policy.debt,
        Duration::from_micros(config.selection_budget_us.get()),
    ) {
        optional_limit = allowance;
        let optional_start = Instant::now();
        let mut budget = FrameBudget::new(allowance, Instant::now);
        let mut scan = policy
            .scan
            .take()
            .filter(|scan| scan.capacity == slots)
            .unwrap_or_else(|| Scan {
                started: start,
                views: views.clone(),
                rooms: stream
                    .managed_spot_rooms()
                    .map(|(_, owner, spots)| Room {
                        owner,
                        spots: Arc::clone(spots),
                    })
                    .collect(),
                room: 0,
                spot: 0,
                best: Vec::new(),
                capacity: slots,
            });
        scan_age = Some(start.saturating_duration_since(scan.started).as_micros() as u64);
        while !scan.exhausted()
            && (budget.completed == 0 || optional_start.elapsed() < allowance)
            && budget
                .run(|| {
                    scan.inspect(
                        &owners,
                        |entity, owner, views| {
                            prioritize(
                                candidate(entity, owner, views, &lights),
                                &policy.active,
                                config.priority_margin,
                            )
                        },
                        order,
                    )
                })
                .is_some()
        {
            inspected += 1;
        }
        if scan.exhausted()
            && (budget.completed == 0 || optional_start.elapsed() < allowance)
            && budget
                .run(|| {
                    // The sweep samples a frozen view so continuous motion cannot
                    // restart it. Eligibility and score at commit are current.
                    let mut best: Vec<_> = scan
                        .best
                        .iter()
                        .filter(|entry| owners.contains_key(&entry.owner))
                        .filter_map(|entry| {
                            prioritize(
                                candidate(entry.entity, entry.owner, &views, &lights),
                                &policy.active,
                                config.priority_margin,
                            )
                        })
                        .collect();
                    best.extend(live.iter().copied().filter_map(|entry| {
                        prioritize(Some(entry), &policy.active, config.priority_margin)
                    }));
                    best.sort_unstable_by(order);
                    let held = live.iter().copied().filter(|entry| {
                        let lease = &policy.active[&entry.entity];
                        lease.fade.as_ref().is_none_or(|fade| fade.motion.desired)
                            && start.saturating_duration_since(lease.since)
                                < Duration::from_millis(config.minimum_residency_ms)
                    });
                    target = choose(slots, pin, held, best.into_iter());
                    Some(())
                })
                .is_some()
        {
            completed = true;
        } else {
            policy.scan = Some(scan);
        }
        optional_time = optional_start.elapsed();
    }

    let publish_start = Instant::now();
    let (added, removed) = if let Some(duration) = fade_time {
        policy.requested = target;
        publish_fades(
            &mut policy,
            safe,
            slots,
            &mut lights,
            &mut commands,
            start,
            duration,
        )
    } else {
        publish(&mut policy.active, target, &mut lights, start)
    };
    let publish_time = publish_start.elapsed();
    if completed {
        optional_time += publish_time;
    }
    policy.debt += optional_time.saturating_sub(optional_limit);
    let room_change = (availability, plane_bytes, slots);
    if policy.reported != Some(room_change) {
        info!(
            ?availability,
            plane_bytes,
            slots,
            requested_bytes = config.active_depth_bytes,
            "authored spot shadow capacity"
        );
        policy.reported = Some(room_change);
    }
    if config.receipts {
        let selected: Vec<_> = policy
            .active
            .iter()
            .filter_map(|(&entity, lease)| {
                lights
                    .get(entity)
                    .ok()
                    .map(|(_, name, ..)| (owners[&lease.owner], lease.owner, entity, name.as_str()))
            })
            .collect();
        let view_receipt: Vec<_> = views
            .iter()
            .map(|view| (view.entity, &view.layers, view.eye))
            .collect();
        let fades: Vec<_> = policy
            .active
            .iter()
            .filter_map(|(&entity, lease)| {
                let fade = lease.fade.as_ref()?;
                Some((
                    entity,
                    fade.motion.desired,
                    fade.motion.visibility(),
                    fade.gpu.completed_revision(),
                ))
            })
            .collect();
        info!(
            // Last advances FrameCount before the render app extracts it.
            frame = frame.0.wrapping_add(1),
            ?availability,
            plane_bytes,
            slots,
            added,
            removed,
            inspected,
            completed,
            scan_age_us = ?scan_age,
            ?view_receipt,
            ?pinned,
            ?selected,
            ?fades,
            active_plane_bytes = plane_bytes * policy.active.len() as u64,
            safety_us = safety_time.as_micros() as u64,
            optional_us = optional_time.as_micros() as u64,
            allowance_us = u64::try_from(optional_limit.as_micros()).unwrap_or(u64::MAX),
            publish_us = publish_time.as_micros() as u64,
            debt_us = policy.debt.as_micros() as u64,
            "authored spot shadow selection"
        );
    }
}

// Set the same component that normal Bevy extraction reads. Release first.
fn publish(
    active: &mut BTreeMap<Entity, Lease>,
    target: BTreeMap<Entity, Entity>,
    lights: &mut ManagedLights,
    since: Instant,
) -> (usize, usize) {
    let mut removed = 0;
    active.retain(|entity, lease| {
        if target.get(entity) == Some(&lease.owner) {
            return true;
        }
        if let Ok((_, _, _, _, _, _, mut spot)) = lights.get_mut(*entity) {
            spot.shadow_maps_enabled = false;
        }
        removed += 1;
        false
    });
    let mut added = 0;
    for (entity, owner) in target {
        if let std::collections::btree_map::Entry::Vacant(entry) = active.entry(entity)
            && let Ok((parent, _, _, _, authored, _, mut spot)) = lights.get_mut(entity)
            && parent.parent() == owner
            && authored.0
        {
            spot.shadow_maps_enabled = true;
            entry.insert(Lease {
                owner,
                since,
                fade: None,
            });
            added += 1;
        }
    }
    (added, removed)
}

/// A fade-out keeps its lease until it reaches zero. Invalid or over-capacity
/// owners lose their lease in this frame before a successor can reserve it.
fn publish_fades(
    policy: &mut Policy,
    safe: BTreeMap<Entity, Entity>,
    slots: usize,
    lights: &mut ManagedLights,
    commands: &mut Commands,
    now: Instant,
    duration: Duration,
) -> (usize, usize) {
    let mut removed = 0;
    policy.active.retain(|&entity, lease| {
        let desired = policy.requested.get(&entity) == Some(&lease.owner);
        if safe.get(&entity) == Some(&lease.owner)
            && let Some(fade) = &mut lease.fade
        {
            let revision = fade.gpu.completed_revision();
            fade.motion.advance(desired, revision, now, duration);
            if desired || fade.motion.opacity > 0.0 {
                if fade.gpu.set_visibility(fade.motion.visibility()) {
                    commands.entity(entity).insert(fade.gpu.clone());
                }
                return true;
            }
        }
        if let Ok((_, _, _, _, _, _, mut spot)) = lights.get_mut(entity) {
            spot.shadow_maps_enabled = false;
            commands.entity(entity).remove::<SpotShadowFade>();
        }
        removed += 1;
        false
    });

    let mut added = 0;
    for (&entity, &owner) in &policy.requested {
        if policy.active.len() >= slots {
            break;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = policy.active.entry(entity)
            && let Ok((parent, _, _, _, authored, _, mut spot)) = lights.get_mut(entity)
            && parent.parent() == owner
            && authored.0
        {
            let gpu = SpotShadowFade::default();
            spot.shadow_maps_enabled = true;
            commands.entity(entity).insert(gpu.clone());
            entry.insert(Lease {
                owner,
                since: now,
                fade: Some(Fade {
                    gpu,
                    motion: FadeMotion::entering(now),
                }),
            });
            added += 1;
        }
    }
    (added, removed)
}

fn capacity(
    bytes: u64,
    map: &DirectionalLightShadowMap,
    renderer: Option<(&RenderAdapter, &RenderDevice)>,
    has_view: bool,
    unmanaged: bool,
) -> (Availability, u64, usize) {
    let unavailable = (Availability::UnsupportedComparisonArray, 0, 0);
    let Some((adapter, device)) = renderer else {
        return unavailable;
    };
    if cfg!(target_arch = "wasm32")
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::COMPARISON_SAMPLERS)
        || !adapter
            .get_texture_format_features(CORE_3D_SHADOW_MAP_FORMAT)
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING)
    {
        return unavailable;
    }
    let limits = device.limits();
    let Ok(width) = u32::try_from(map.size) else {
        return unavailable;
    };
    if width == 0 || width > limits.max_texture_dimension_2d {
        return unavailable;
    }
    let plane = depth_bytes(width, width, 1);
    // The stock directional/spot array is shared across views. Reserve room for
    // the maximum directional allocation, independent of current room makeup.
    let max_spot_layers = (limits.max_texture_array_layers as usize)
        .saturating_sub(MAX_DIRECTIONAL_LIGHTS * MAX_CASCADES_PER_LIGHT);
    if max_spot_layers == 0 {
        return unavailable;
    }
    let Some(slots) = shadow_slots(bytes, plane, max_spot_layers) else {
        return (Availability::InsufficientDepthBytes, plane, 0);
    };
    if unmanaged {
        return (Availability::UnmanagedShadowedSpot, plane, 0);
    }
    if !has_view {
        return (Availability::NoView, plane, 0);
    }
    (Availability::Ready, plane, slots)
}

fn depth_bytes(width: u32, height: u32, layers: u32) -> u64 {
    u64::from(width) * u64::from(height) * u64::from(layers) * 4
}

fn shadow_slots(bytes: u64, plane: u64, max_layers: usize) -> Option<usize> {
    let slots = (bytes / plane).min(max_layers as u64) as usize;
    (slots != 0).then_some(slots)
}

impl Scan {
    fn exhausted(&self) -> bool {
        self.room == self.rooms.len()
    }

    fn inspect(
        &mut self,
        current_owners: &BTreeMap<Entity, &str>,
        assess: impl FnOnce(Entity, Entity, &[ViewDemand]) -> Option<Candidate>,
        order: impl Fn(&Candidate, &Candidate) -> std::cmp::Ordering,
    ) -> Option<()> {
        let room = self.rooms.get(self.room)?;
        if !current_owners.contains_key(&room.owner) {
            self.room += 1;
            self.spot = 0;
            return Some(());
        }
        let result = assess(room.spots[self.spot], room.owner, &self.views);
        self.spot += 1;
        if self.spot == room.spots.len() {
            self.room += 1;
            self.spot = 0;
        }
        if let Some(value) = result {
            let pos = self.best.partition_point(|old| order(old, &value).is_lt());
            if pos < self.capacity {
                if self.best.len() == self.capacity {
                    self.best.pop();
                }
                self.best.insert(pos, value);
            }
        }
        // An ineligible candidate still consumes elapsed ranking time.
        Some(())
    }
}

fn candidate(
    entity: Entity,
    owner: Entity,
    views: &[ViewDemand],
    lights: &ManagedLights,
) -> Option<Candidate> {
    let (parent, _, pose, layers, authored, visible, light) = lights.get(entity).ok()?;
    if parent.parent() != owner || !authored.0 || !visible.get() {
        return None;
    }
    let apex = pose.translation();
    let axis = *pose.forward();
    let range = light.range;
    let radius = f64::from(range) * f64::from(light.outer_angle).tan();
    let color = light.color.to_linear();
    let luma = 0.2126 * color.red + 0.7152 * color.green + 0.0722 * color.blue;
    let power = f64::from(light.intensity) * f64::from(luma);
    if !apex.is_finite()
        || !axis.is_finite()
        || !range.is_finite()
        || range <= 0.0
        || !radius.is_finite()
        || radius <= 0.0
        || !power.is_finite()
        || power <= 0.0
    {
        return None;
    }
    let interest = views
        .iter()
        .filter(|view| {
            layers.intersects(&view.layers)
                && cone_intersects(&view.frustum, apex, axis, range, radius)
        })
        .map(|view| {
            let distance = view.eye.as_dvec3().distance(apex.as_dvec3()).max(1.0);
            let distance_squared = distance * distance;
            let perspective = if view.perspective {
                distance_squared
            } else {
                1.0
            };
            let footprint =
                (f64::from(range) * radius * view.projection_area_scale / perspective).min(1.0);
            power / distance_squared * view.pixels * footprint
        })
        .filter(|score| score.is_finite() && *score > 0.0)
        .max_by(f64::total_cmp)?;
    Some(Candidate {
        entity,
        owner,
        interest,
    })
}

fn cone_intersects(frustum: &Frustum, apex: Vec3, axis: Vec3, range: f32, radius: f64) -> bool {
    let apex = apex.as_dvec3();
    let axis = axis.as_dvec3();
    let range = f64::from(range);
    frustum.0.half_spaces.iter().all(|plane| {
        let normal = Vec3::from(plane.normal()).as_dvec3();
        let offset = f64::from(plane.d());
        let distance = normal.dot(apex) + offset;
        let along = normal.dot(axis);
        let radial = (normal.length_squared() - along * along).max(0.0).sqrt();
        let support = distance + (along * range + radial * radius).max(0.0);
        let tolerance = f64::from(f32::EPSILON)
            * 16.0
            * (apex.abs().dot(normal.abs()) + offset.abs() + range + radius);
        // Keep tangent planes and non-finite planes (e.g. an infinite far plane).
        let outside = |distance: f64| distance.partial_cmp(&-tolerance).is_some_and(|x| x.is_lt());
        !outside(support) && !outside(distance + range * normal.length())
    })
}

fn prioritize(
    candidate: Option<Candidate>,
    incumbents: &BTreeMap<Entity, Lease>,
    margin: f32,
) -> Option<Candidate> {
    let mut candidate = candidate?;
    if incumbents.get(&candidate.entity).is_some_and(|lease| {
        lease.owner == candidate.owner && lease.fade.as_ref().is_none_or(|fade| fade.motion.desired)
    }) {
        candidate.interest *= 1.0 + f64::from(margin);
    }
    Some(candidate)
}

fn ordered(
    left: &Candidate,
    right: &Candidate,
    lights: &ManagedLights,
    owners: &BTreeMap<Entity, &str>,
) -> std::cmp::Ordering {
    right
        .interest
        .total_cmp(&left.interest)
        .then_with(|| {
            let name = |entity| lights.get(entity).ok().map(|(_, name, ..)| name.as_str());
            name(left.entity).cmp(&name(right.entity))
        })
        .then_with(|| owners.get(&left.owner).cmp(&owners.get(&right.owner)))
        .then(left.entity.cmp(&right.entity))
}

fn choose(
    slots: usize,
    pinned: Option<Candidate>,
    held: impl IntoIterator<Item = Candidate>,
    ranked: impl Iterator<Item = Candidate>,
) -> BTreeMap<Entity, Entity> {
    let mut owners = BTreeMap::new();
    for next in pinned.into_iter().chain(held).chain(ranked) {
        if owners.len() == slots {
            break;
        }
        owners.entry(next.entity).or_insert(next.owner);
    }
    owners
}

fn observe_prepared(
    frame: Res<FrameCount>,
    views: Query<&ViewShadowBindings>,
    phases: Res<ViewBinnedRenderPhases<Shadow>>,
    shadows: Query<(&LightEntity, &ShadowView, &ExtractedView)>,
    lights: Query<(Entity, &MainEntity, &PointAndSpotLightViewEntities)>,
) {
    let mut backing = BTreeSet::new();
    for bindings in &views {
        let texture = &bindings.directional_light_depth_texture;
        let cube = &bindings.point_light_depth_texture;
        if backing.insert(texture.id()) {
            info!(
                frame = frame.0, texture = ?texture.id(), width = texture.width(), height = texture.height(),
                layers = texture.depth_or_array_layers(), format = ?texture.format(),
                directional_spot_depth_bytes = depth_bytes(texture.width(), texture.height(), texture.depth_or_array_layers()),
                point_depth_bytes = depth_bytes(cube.width(), cube.height(), cube.depth_or_array_layers()),
                "authored spot stock shadow backing"
            );
        }
    }
    for (owner, light, children) in &lights {
        for &shadow in children.iter() {
            if let Ok((LightEntity::Spot { light_entity }, pass, view)) = shadows.get(shadow)
                && *light_entity == owner
                && phases.contains_key(&view.retained_view_entity)
            {
                info!(
                    frame = frame.0, light = ?Some(light), ?shadow, pass = %pass.pass_name,
                    "authored spot stock shadow prepared pass"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use bevy::{camera::CameraProjection, ecs::system::RunSystemOnce};

    use super::*;

    fn id(value: u32) -> Entity {
        Entity::from_raw_u32(value).unwrap()
    }

    fn ranked(entity: u32, interest: f64) -> Candidate {
        Candidate {
            entity: id(entity),
            owner: id(entity + 10),
            interest,
        }
    }

    #[test]
    fn side_and_byte_caps_are_separate_from_dwell_and_fog_pin() {
        let plane = depth_bytes(2048, 2048, 1);
        assert_eq!(plane, 16 * 1024 * 1024);
        assert_eq!(depth_bytes(4096, 4096, 1), 4 * plane);
        assert_eq!(shadow_slots(plane - 1, plane, 8), None);
        assert_eq!(shadow_slots(9 * plane, plane, 1), Some(1));

        let incumbent = ranked(1, 20.0);
        let challenger = ranked(2, 22.0);
        let fog = ranked(3, 1.0);
        assert_eq!(
            choose(0, Some(fog), [incumbent], [challenger].into_iter()).len(),
            0
        );
        assert_eq!(
            choose(1, Some(fog), [incumbent], [challenger].into_iter()),
            BTreeMap::from([(fog.entity, fog.owner)])
        );
        assert_eq!(
            choose(1, None, [incumbent], [challenger].into_iter()),
            BTreeMap::from([(incumbent.entity, incumbent.owner)])
        );
        assert_eq!(
            choose(1, None, [], [challenger].into_iter()),
            BTreeMap::from([(challenger.entity, challenger.owner)])
        );

        let leases = BTreeMap::from([(
            incumbent.entity,
            Lease {
                owner: incumbent.owner,
                since: Instant::now(),
                fade: None,
            },
        )]);
        let biased = prioritize(Some(incumbent), &leases, 0.15).unwrap();
        assert!(biased.interest > challenger.interest);
    }

    #[test]
    fn a_miss_spends_time_and_the_next_update_resumes_the_same_room_cursor() {
        let start = Instant::now();
        let now = Cell::new(start);
        let allowance = Duration::from_micros(100);
        let mut scan = Scan {
            started: start,
            views: Vec::new(),
            rooms: vec![Room {
                owner: id(10),
                spots: Arc::from([id(1), id(2)]),
            }],
            room: 0,
            spot: 0,
            best: Vec::new(),
            capacity: 1,
        };
        let owners = BTreeMap::from([(id(10), "lab")]);
        let order = |a: &Candidate, b: &Candidate| b.interest.total_cmp(&a.interest);
        let mut first = FrameBudget::new(allowance, || now.get());
        assert_eq!(
            first.run(|| scan.inspect(
                &owners,
                |entity, owned_by, _| {
                    assert_eq!((entity, owned_by), (id(1), id(10)));
                    now.set(now.get() + allowance + Duration::from_micros(7));
                    None
                },
                order,
            )),
            Some(())
        );
        assert_eq!(
            first.run(|| scan.inspect(
                &owners,
                |_, _, _| panic!("cursor advanced during debt"),
                order
            )),
            None
        );
        assert_eq!((scan.room, scan.spot), (0, 1));
        let mut debt = first.spent.saturating_sub(first.limit);
        assert_eq!(
            StreamingPhase::Gameplay.repay(&mut debt, allowance),
            Some(Duration::from_micros(93))
        );

        let mut second = FrameBudget::new(Duration::from_micros(93), || now.get());
        assert_eq!(
            second.run(|| scan.inspect(
                &owners,
                |entity, owner, _| {
                    assert_eq!((entity, owner), (id(2), id(10)));
                    Some(Candidate {
                        entity,
                        owner,
                        interest: 1.0,
                    })
                },
                order,
            )),
            Some(())
        );
        assert!(scan.exhausted());
        assert_eq!(scan.best[0].entity, id(2));
    }

    #[test]
    fn stock_flags_follow_exact_roots_on_transfer_and_lights_keep_emitting() {
        #[derive(Default, Resource)]
        struct Leases(BTreeMap<Entity, Lease>);

        let mut world = World::new();
        world.init_resource::<Leases>();
        let west = world.spawn_empty().id();
        let east = world.spawn_empty().id();
        let add = |world: &mut World, root, layer| {
            world
                .spawn((
                    ChildOf(root),
                    Name::new("same-authored-id"),
                    ManagedSpot,
                    AuthoredShadows(true),
                    InheritedVisibility::VISIBLE,
                    GlobalTransform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
                    RenderLayers::layer(layer),
                    SpotLight {
                        intensity: 120_000.0,
                        range: 10.0,
                        outer_angle: 0.3,
                        ..default()
                    },
                ))
                .id()
        };
        let a = add(&mut world, west, 1);
        let b = add(&mut world, east, 2);
        world
            .run_system_once(
                move |mut lights: ManagedLights, mut leases: ResMut<Leases>| {
                    let view = ViewDemand {
                        entity: id(1000),
                        layers: RenderLayers::layer(1),
                        eye: Vec3::ZERO,
                        pixels: 1000.0,
                        frustum: Frustum::default(),
                        projection_area_scale: 1.0,
                        perspective: true,
                    };
                    let scope = std::slice::from_ref(&view);
                    assert!(candidate(a, west, scope, &lights).is_some());
                    assert!(candidate(a, east, scope, &lights).is_none());
                    assert!(candidate(b, east, scope, &lights).is_none());
                    assert_eq!(
                        publish(
                            &mut leases.0,
                            BTreeMap::from([(a, west)]),
                            &mut lights,
                            Instant::now()
                        ),
                        (1, 0)
                    );
                },
            )
            .unwrap();
        assert!(world.get::<SpotLight>(a).unwrap().shadow_maps_enabled);
        assert!(!world.get::<SpotLight>(b).unwrap().shadow_maps_enabled);

        world
            .run_system_once(
                move |mut lights: ManagedLights, mut leases: ResMut<Leases>| {
                    assert_eq!(
                        publish(
                            &mut leases.0,
                            BTreeMap::from([(a, east), (b, east)]),
                            &mut lights,
                            Instant::now()
                        ),
                        (1, 1)
                    );
                },
            )
            .unwrap();
        assert!(!world.get::<SpotLight>(a).unwrap().shadow_maps_enabled);
        assert!(world.get::<SpotLight>(b).unwrap().shadow_maps_enabled);
        assert_eq!(world.get::<SpotLight>(a).unwrap().intensity, 120_000.0);
        assert_eq!(world.get::<SpotLight>(b).unwrap().intensity, 120_000.0);
        assert_eq!(
            world.get::<Name>(a).unwrap().as_str(),
            world.get::<Name>(b).unwrap().as_str()
        );
    }

    #[test]
    fn fade_uses_elapsed_time_after_the_current_write_and_reverses_without_a_jump() {
        let start = Instant::now();
        let now = |ms| start + Duration::from_millis(ms);
        let duration = Duration::from_millis(80);
        let mut fade = FadeMotion::entering(start);
        fade.advance(true, None, now(500), duration);
        assert_eq!(fade.visibility(), 0);
        fade.advance(true, Some(4), now(600), duration);
        assert_eq!(fade.visibility(), 0);
        fade.advance(true, Some(4), now(640), duration);
        assert_eq!(fade.visibility(), 128);
        fade.advance(false, Some(4), now(660), duration);
        assert_eq!(fade.visibility(), 128);
        fade.advance(false, Some(4), now(680), duration);
        assert_eq!(fade.visibility(), 64);
        fade.advance(true, Some(4), now(700), duration);
        assert_eq!(fade.visibility(), 64);
        fade.advance(true, Some(4), now(760), duration);
        assert_eq!(fade.visibility(), 255);
        fade.advance(true, Some(8), now(780), duration);
        assert_eq!(fade.visibility(), 0);
        fade.advance(true, Some(8), now(860), duration);
        assert_eq!(fade.visibility(), 255);
    }

    #[test]
    fn a_retiring_map_keeps_the_only_slot_until_its_weight_reaches_zero() {
        let start = Instant::now();
        let duration = Duration::from_millis(100);
        let mut world = World::new();
        let owner = world.spawn_empty().id();
        let add = |world: &mut World, name, mapped| {
            world
                .spawn((
                    ChildOf(owner),
                    Name::new(name),
                    ManagedSpot,
                    AuthoredShadows(true),
                    InheritedVisibility::VISIBLE,
                    GlobalTransform::default(),
                    RenderLayers::layer(1),
                    SpotLight {
                        shadow_maps_enabled: mapped,
                        ..default()
                    },
                ))
                .id()
        };
        let outgoing = add(&mut world, "west", true);
        let incoming = add(&mut world, "east", false);
        let gpu = SpotShadowFade::default();
        let mut motion = FadeMotion::entering(start);
        motion.opacity = 1.0;
        world.insert_resource(Policy {
            active: BTreeMap::from([(
                outgoing,
                Lease {
                    owner,
                    since: start,
                    fade: Some(Fade { gpu, motion }),
                },
            )]),
            requested: BTreeMap::from([(incoming, owner)]),
            scan: None,
            debt: Duration::ZERO,
            reported: None,
        });

        for (ms, expected) in [(1, (0, 0)), (50, (0, 0)), (150, (1, 1))] {
            world
                .run_system_once(
                    move |mut commands: Commands,
                          mut policy: ResMut<Policy>,
                          mut lights: ManagedLights| {
                        assert_eq!(
                            publish_fades(
                                &mut policy,
                                BTreeMap::from([(outgoing, owner)]),
                                1,
                                &mut lights,
                                &mut commands,
                                start + Duration::from_millis(ms),
                                duration,
                            ),
                            expected
                        );
                        assert_eq!(policy.active.len(), 1);
                        assert!(
                            !policy.spot_can_supply_fog(outgoing)
                                || !policy.active.contains_key(&outgoing)
                        );
                        assert!(
                            !policy.active.contains_key(&incoming)
                                || !policy.spot_can_supply_fog(incoming)
                        );
                    },
                )
                .unwrap();
        }
        assert!(
            !world
                .get::<SpotLight>(outgoing)
                .unwrap()
                .shadow_maps_enabled
        );
        assert!(
            world
                .get::<SpotLight>(incoming)
                .unwrap()
                .shadow_maps_enabled
        );
        assert!(world.get::<SpotShadowFade>(outgoing).is_none());
        assert!(world.get::<SpotShadowFade>(incoming).is_some());
    }

    #[test]
    fn outside_cone_can_be_rejected_even_if_the_attenuation_sphere_reaches_the_eye() {
        let projection = Projection::Perspective(PerspectiveProjection {
            fov: 0.2,
            aspect_ratio: 1.0,
            ..default()
        });
        let frustum = projection.compute_frustum(&GlobalTransform::IDENTITY);
        let apex = Vec3::new(3.0, 0.0, -3.0);
        let range = 8.0;
        let radius = f64::from(range) * 0.2_f64.tan();
        assert!(!cone_intersects(&frustum, apex, Vec3::X, range, radius));
        assert!(cone_intersects(&frustum, apex, Vec3::NEG_X, range, radius));
    }
}
