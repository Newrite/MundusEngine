//! Drives a fixture world through the ordinary local light and shadow systems.

mod submission;

use crate::{
    Pilot, SceneIndex,
    render::{
        MainEye,
        viewport_depth::{self, DepthResult, ViewportDepth},
    },
    stream::{PlacementIdentity, Stream, local_lights::PublishLocalShadowCoverage},
};
use bevy::{
    app::AppExit,
    camera::{
        CameraUpdateSystems,
        primitives::Aabb,
        visibility::{NoAutoAabb, VisibilitySystems},
    },
    diagnostic::FrameCount,
    ecs::system::SystemParam,
    math::Affine3A,
    pbr::StaticMeshInstances,
    prelude::*,
    transform::TransformSystems,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    error::Error,
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(90);
const STATIONARY_STAGES: [&str; 2] = ["point-stationary", "spot-stationary"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    version: u32,
    space: String,
    point: String,
    spot: String,
    blockers: [String; 2],
    #[serde(default)]
    grouped_blockers: Option<[[[f32; 3]; 2]; 2]>,
    #[serde(default)]
    retained_control: Option<[[f32; 3]; 2]>,
    #[serde(default)]
    compact_witness: Option<CompactWitness>,
    #[serde(default)]
    generated_witness: Option<GeneratedWitness>,
    caster_size: [f32; 3],
    steps: Vec<Step>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactWitness {
    source: DrawTier,
    shadows: [DrawTier; 2],
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawTier {
    tier: usize,
    elements: u32,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct GeneratedWitness {
    source_elements: u32,
    blocker_half_extents: [f32; 3],
    error_texels: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    name: String,
    pair: [[f32; 3]; 2],
    motion_ms: u32,
    #[serde(default)]
    mixed_seed_build: Option<MixedBuild>,
    point: LightPose,
    spot: LightPose,
    caster: [f32; 3],
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LocalKind {
    Point,
    Spot,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct MixedBuild {
    kind: LocalKind,
    face: u32,
}
impl MixedBuild {
    fn matches(self, kind: &str, face: u32) -> bool {
        self.face == face
            && matches!(
                (self.kind, kind),
                (LocalKind::Point, "point") | (LocalKind::Spot, "spot")
            )
    }
    fn valid(self) -> bool {
        match self.kind {
            LocalKind::Point => self.face < 6,
            LocalKind::Spot => self.face == 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LightPose {
    translation: [f32; 3],
    rotation: [f32; 4],
    range_meters: f32,
}

impl LightPose {
    fn read(pose: &Transform, range_meters: f32) -> Self {
        Self {
            translation: pose.translation.to_array(),
            rotation: pose.rotation.to_array(),
            range_meters,
        }
    }

    fn valid(self) -> bool {
        let rotation = Quat::from_array(self.rotation);
        Vec3::from_array(self.translation).is_finite()
            && rotation.is_finite()
            && (rotation.length_squared() - 1.).abs() < 1e-4
            && self.range_meters.is_finite()
            && self.range_meters > 0.
    }

    fn near(self, expected: Self) -> bool {
        Vec3::from_array(self.translation)
            .abs_diff_eq(Vec3::from_array(expected.translation), 0.001)
            && Quat::from_array(self.rotation)
                .dot(Quat::from_array(expected.rotation))
                .abs()
                > 0.99999
            && (self.range_meters - expected.range_meters).abs() < 0.001
    }

    fn interpolate(self, goal: Self, t: f32) -> (Transform, f32) {
        let translation = Vec3::from_array(self.translation)
            .lerp_monotonic(Vec3::from_array(goal.translation), t);
        let rotation = if self.rotation == goal.rotation || t == 0. {
            Quat::from_array(self.rotation)
        } else if t == 1. {
            Quat::from_array(goal.rotation)
        } else {
            Quat::from_array(self.rotation).slerp(Quat::from_array(goal.rotation), t)
        };
        let range = self.range_meters + (goal.range_meters - self.range_meters) * t;
        (
            Transform::from_translation(translation).with_rotation(rotation),
            range,
        )
    }
}

impl Fixture {
    fn decode(bytes: &[u8]) -> Result<Self, Box<dyn Error>> {
        let fixture: Self = serde_json::from_slice(bytes)?;
        let mut names = BTreeSet::new();
        let needs_grouped_draws = fixture.compact_witness.is_some()
            || fixture.generated_witness.is_some()
            || fixture.retained_control.is_some();
        if fixture.version != 1
            || fixture.point == fixture.spot
            || fixture.blockers[0] == fixture.blockers[1]
            || fixture.grouped_blockers.is_some_and(|groups| {
                groups[0].iter().all(|pose| groups[1].contains(pose))
                    || groups.iter().any(|poses| {
                        poses[0] == poses[1]
                            || poses.iter().any(|p| !Vec3::from_array(*p).is_finite())
                    })
            })
            || fixture.retained_control.is_some_and(|poses| {
                poses[0] == poses[1] || poses.iter().any(|p| !Vec3::from_array(*p).is_finite())
            })
            || (needs_grouped_draws
                && (fixture.grouped_blockers.is_none()
                    || STATIONARY_STAGES
                        .iter()
                        .any(|name| !fixture.steps.iter().any(|step| step.name == *name))))
            || fixture.compact_witness.is_some_and(|witness| {
                [witness.source, witness.shadows[0], witness.shadows[1]]
                    .iter()
                    .any(|draw| draw.elements == 0 || draw.elements % 3 != 0)
                    || witness.shadows.iter().any(|draw| {
                        draw.tier == witness.source.tier || draw.elements == witness.source.elements
                    })
            })
            || fixture.generated_witness.is_some_and(|witness| {
                fixture.compact_witness.is_some()
                    || witness.source_elements < 6
                    || witness.source_elements % 3 != 0
                    || !witness.error_texels.is_finite()
                    || witness.error_texels <= 0.
                    || witness
                        .blocker_half_extents
                        .iter()
                        .any(|v| !v.is_finite() || *v < 0.)
            })
            || !fixture
                .caster_size
                .iter()
                .all(|&v| v.is_finite() && v > 0. && v <= 2.)
            || fixture.steps.is_empty()
            || fixture.steps.len() > 32
            || fixture.steps.iter().any(|step| {
                !names.insert(step.name.as_str())
                    || step.name.is_empty()
                    || step.motion_ms > 5000
                    || step.mixed_seed_build.is_some_and(|request| {
                        !request.valid()
                            || fixture.grouped_blockers.is_none()
                            || STATIONARY_STAGES.contains(&step.name.as_str())
                    })
                    || !step.point.valid()
                    || !step.spot.valid()
                    || !Vec3::from_array(step.caster).is_finite()
                    || step.pair[0] == step.pair[1]
                    || step.pair.iter().any(|p| !Vec3::from_array(*p).is_finite())
            })
        {
            return Err("invalid local shadow motion fixture".into());
        }
        Ok(fixture)
    }
}

pub(crate) fn install(
    app: &mut App,
    directory: PathBuf,
    source: &Path,
) -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::decode(&fs::read(source)?)?;
    if app.world().resource::<SceneIndex>().0.spawn.space != fixture.space {
        return Err("local shadow fixture requires the declared spawn room".into());
    }
    fs::create_dir(&directory)?;
    let mode = if app.world().contains_resource::<crate::editor::Editor>() {
        "editor"
    } else {
        "game"
    };
    if !app.world().contains_resource::<ViewportDepth>() {
        viewport_depth::install(app);
    }
    let inbox = submission::Inbox::default();
    submission::install(app, inbox.clone());
    app.insert_resource(Route {
        fixture,
        directory,
        mode,
        started: Instant::now(),
        segment: None,
        index: 0,
        settled: 0,
        actors: None,
        pending: None,
        last_rejected_submission: None,
        evidence: Vec::new(),
        inbox,
    })
    .add_systems(Update, drive.after(crate::stream::stream_spaces))
    .add_systems(
        PostUpdate,
        read_receivers
            .after(CameraUpdateSystems)
            .after(TransformSystems::Propagate)
            .after(VisibilitySystems::CalculateBounds)
            .after(PublishLocalShadowCoverage),
    );
    Ok(())
}

#[derive(Resource)]
pub(crate) struct Route {
    fixture: Fixture,
    directory: PathBuf,
    mode: &'static str,
    started: Instant,
    segment: Option<Instant>,
    index: usize,
    settled: u8,
    actors: Option<submission::Owners>,
    pending: Option<Pending>,
    last_rejected_submission: Option<submission::Submission>,
    evidence: Vec<Observed>,
    inbox: submission::Inbox,
}

struct Pending {
    id: u64,
    request_frame: u32,
    receiver: Option<DepthResult>,
    state: Applied,
}

#[derive(Serialize)]
struct Applied {
    point: LightPose,
    spot: LightPose,
    caster: [f32; 3],
    outside_eye: [bool; 3],
}

#[derive(Serialize)]
struct Observed {
    stage: String,
    request_frame: u32,
    camera: u64,
    receiver_points: [[f32; 3]; 2],
    receiver_depth: f32,
    receiver_world: [f32; 3],
    state: Applied,
    submission: submission::Submission,
}

impl Route {
    fn observation(&self) -> Option<(u64, submission::Owners)> {
        let pending = self.pending.as_ref()?;
        pending
            .receiver
            .is_none()
            .then_some((pending.id, self.actors?))
    }

    fn finish(&self, exit: &mut MessageWriter<AppExit>, reason: Option<&str>) {
        let receipt = serde_json::json!({
            "mode": self.mode, "space": self.fixture.space, "error": reason,
            "completed_stages": self.evidence, "expected_stages": self.fixture.steps.len(),
            "last_rejected_submission": self.last_rejected_submission,
        });
        let result =
            File::create(self.directory.join("local-shadow-motion.json")).and_then(|file| {
                serde_json::to_writer_pretty(file, &receipt).map_err(std::io::Error::other)
            });
        if let Err(ref err) = result {
            error!(%err, "writing local shadow motion receipt");
        }
        if let Some(reason) = reason {
            error!(
                reason,
                step = self.index,
                "local shadow motion witness failed"
            );
        }
        exit.write(if reason.is_none() && result.is_ok() {
            AppExit::Success
        } else {
            AppExit::error()
        });
    }
}

#[derive(Component)]
struct DynamicCaster;

type PointFilter = (With<PointLight>, Without<SpotLight>, Without<DynamicCaster>);
type SpotFilter = (With<SpotLight>, Without<PointLight>, Without<DynamicCaster>);

#[derive(SystemParam)]
struct Scene<'w, 's> {
    stream: Res<'w, Stream>,
    pilot: Res<'w, Pilot>,
    meshes: ResMut<'w, Assets<Mesh>>,
    materials: ResMut<'w, Assets<StandardMaterial>>,
    placements: Query<'w, 's, (Entity, &'static PlacementIdentity)>,
    batches: Query<
        'w,
        's,
        (
            Entity,
            &'static StaticMeshInstances,
            &'static ChildOf,
            &'static GlobalTransform,
        ),
        (With<Mesh3d>, With<NoAutoAabb>),
    >,
    parents: Query<'w, 's, &'static ChildOf>,
    points: Query<
        'w,
        's,
        (
            Entity,
            &'static Name,
            &'static ChildOf,
            &'static mut Transform,
            &'static mut PointLight,
        ),
        PointFilter,
    >,
    spots: Query<
        'w,
        's,
        (
            Entity,
            &'static Name,
            &'static ChildOf,
            &'static mut Transform,
            &'static mut SpotLight,
        ),
        SpotFilter,
    >,
    caster: Query<
        'w,
        's,
        &'static mut Transform,
        (With<DynamicCaster>, Without<PointLight>, Without<SpotLight>),
    >,
}

fn authored_group(transforms: &[Affine3A], poses: [[f32; 3]; 2]) -> bool {
    transforms.len() == poses.len()
        && poses.iter().all(|translation| {
            transforms.contains(&Affine3A::from_translation(Vec3::from_array(*translation)))
        })
}

fn drive(mut commands: Commands, mut route: ResMut<Route>, mut scene: Scene) {
    if route.pending.is_some() || route.index == route.fixture.steps.len() {
        return;
    }
    let now = Instant::now();
    let step = &route.fixture.steps[route.index];
    let Some(owners) = route.actors else {
        if scene.pilot.space != route.fixture.space || !scene.stream.ready(&route.fixture.space) {
            return;
        }
        let Some((room, ..)) = scene.stream.reflection_room(&route.fixture.space) else {
            return;
        };
        let actor = |name: &Name, parent: &ChildOf, id: &str| {
            name.as_str() == id && parent.parent() == room
        };
        let Some((point, _, _, point_pose, point_light)) = scene
            .points
            .iter()
            .find(|(_, name, parent, ..)| actor(name, parent, &route.fixture.point))
        else {
            return;
        };
        let Some((spot, _, _, spot_pose, spot_light)) = scene
            .spots
            .iter()
            .find(|(_, name, parent, ..)| actor(name, parent, &route.fixture.spot))
        else {
            return;
        };
        if !point_light.shadow_maps_enabled
            || !spot_light.shadow_maps_enabled
            || !LightPose::read(point_pose, point_light.range).near(step.point)
            || !LightPose::read(spot_pose, spot_light.range).near(step.spot)
        {
            return;
        }
        let placement = |id: &str| {
            scene.placements.iter().find_map(|(entity, identity)| {
                (identity.space.as_ref() == route.fixture.space && identity.record.id == id)
                    .then_some(entity)
            })
        };
        let grouped = |poses| {
            let mut matches =
                scene
                    .batches
                    .iter()
                    .filter_map(|(entity, instances, parent, transform)| {
                        let parent = parent.parent();
                        let belongs = parent == room
                            || scene
                                .parents
                                .get(parent)
                                .is_ok_and(|owner| owner.parent() == room);
                        (belongs
                            && transform.affine() == Affine3A::IDENTITY
                            && authored_group(instances.transforms(), poses))
                        .then_some(entity)
                    });
            matches.next().filter(|_| matches.next().is_none())
        };
        let blockers = route.fixture.grouped_blockers.map_or_else(
            || route.fixture.blockers.each_ref().map(|id| placement(id)),
            |groups| groups.map(grouped),
        );
        let [Some(a), Some(b)] = blockers else {
            return;
        };
        let control = if let Some(poses) = route.fixture.retained_control {
            let Some(group) = grouped(poses) else {
                return;
            };
            Some(group)
        } else {
            None
        };
        let caster = commands
            .spawn((
                DynamicCaster,
                ChildOf(room),
                scene.stream.layers(&route.fixture.space),
                Transform::from_translation(Vec3::from_array(step.caster)),
                Mesh3d(scene.meshes.add(Cuboid::from_size(Vec3::from_array(
                    route.fixture.caster_size,
                )))),
                MeshMaterial3d(scene.materials.add(StandardMaterial {
                    base_color: Color::BLACK,
                    ..default()
                })),
            ))
            .id();
        route.actors = Some(submission::Owners {
            lights: [point, spot],
            casters: [a, b, caster],
            control,
            grouped: route.fixture.grouped_blockers.is_some(),
            compact: route.fixture.compact_witness,
            generated: route.fixture.generated_witness.is_some(),
        });
        route.segment = Some(now);
        return;
    };
    let start = route.segment.unwrap_or(now);
    let t = if step.motion_ms == 0 {
        1.
    } else {
        (start.elapsed().as_secs_f32() * 1000. / step.motion_ms as f32).min(1.)
    };
    let from = &route.fixture.steps[route.index.saturating_sub(1)];
    let (point, point_range) = from.point.interpolate(step.point, t);
    let (spot, spot_range) = from.spot.interpolate(step.spot, t);
    let caster = Vec3::from_array(from.caster).lerp_monotonic(Vec3::from_array(step.caster), t);
    if let Ok((_, _, _, mut pose, mut light)) = scene.points.get_mut(owners.lights[0]) {
        pose.set_if_neq(point);
        if light.range != point_range {
            light.range = point_range;
        }
    }
    if let Ok((_, _, _, mut pose, mut light)) = scene.spots.get_mut(owners.lights[1]) {
        pose.set_if_neq(spot);
        if light.range != spot_range {
            light.range = spot_range;
        }
    }
    if let Ok(mut pose) = scene.caster.get_mut(owners.casters[2])
        && pose.translation != caster
    {
        pose.translation = caster;
    }
    route.segment = Some(start);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mover_only_motion_leaves_the_light_projection_bit_exact() {
        let pose = LightPose {
            translation: [-6., 4.6, 1.3],
            rotation: Quat::from_rotation_y(0.37).to_array(),
            range_meters: 18.,
        };
        for tick in 0..=60 {
            let (transform, range) = pose.interpolate(pose, tick as f32 / 60.);
            assert_eq!(transform.translation.to_array(), pose.translation);
            assert_eq!(transform.rotation.to_array(), pose.rotation);
            assert_eq!(range, pose.range_meters);
        }
    }

    #[test]
    fn local_shadow_motion_observers_have_disjoint_actor_queries() {
        let mut schedule = Schedule::default();
        schedule.add_systems((drive, read_receivers));
        schedule.initialize(&mut World::new()).unwrap();
    }

    #[test]
    fn local_shadow_motion_matches_two_exact_authored_group_members() {
        let a = Vec3::new(3., 1., -4.);
        let b = a + Vec3::Y;
        let positions = [a.to_array(), b.to_array()];
        let a = Affine3A::from_translation(a);
        let b = Affine3A::from_translation(b);
        assert!(authored_group(&[b, a], positions));
        assert!(!authored_group(&[a, a], positions));
        assert!(!authored_group(&[a, b, a], positions));
    }

    #[test]
    fn local_shadow_motion_rejects_unbounded_or_ambiguous_fixtures() {
        let pose =
            serde_json::json!({"translation":[0,0,0],"rotation":[0,0,0,1],"range_meters":12});
        let step = serde_json::json!({"name":"stationary","pair":[[0,0,-4],[0,1,-4]],"motion_ms":0,
            "point":pose,"spot":pose,"caster":[0,0,0]});
        let mut fixture = serde_json::json!({"version":1,"space":"fixture","point":"point","spot":"spot",
            "blockers":["a","b"],"caster_size":[1,1,1],"steps":[step]});
        let parse =
            |fixture: &serde_json::Value| Fixture::decode(&serde_json::to_vec(fixture).unwrap());
        assert!(parse(&fixture).is_ok());
        fixture["steps"] = serde_json::json!([step, step]);
        assert!(parse(&fixture).is_err());
        fixture["steps"] = serde_json::json!([step]);
        fixture["steps"][0]["point"]["range_meters"] = serde_json::json!(0);
        assert!(parse(&fixture).is_err());
    }
}

fn read_receivers(
    mut route: ResMut<Route>,
    mut depth: ResMut<ViewportDepth>,
    frame: Res<FrameCount>,
    eye: Single<(Entity, &Camera, &Projection, &GlobalTransform), With<MainEye>>,
    lights: Query<(&Transform, Option<&PointLight>, Option<&SpotLight>)>,
    casters: Query<(&GlobalTransform, &Aabb)>,
    mut exit: MessageWriter<AppExit>,
) {
    if route.index == route.fixture.steps.len() {
        route.finish(&mut exit, None);
        return;
    }
    if route.started.elapsed() > TIMEOUT {
        route.finish(
            &mut exit,
            Some("timed out waiting for current light, receiver and GPU submission"),
        );
        return;
    }
    let Some(owners) = route.actors else { return };
    let (camera, view, projection, global) = *eye;
    if let Some(mut pending) = route.pending.take() {
        if pending.receiver.is_none()
            && let Some(receiver) = depth.take_result()
        {
            if pending.id != receiver.id {
                route.finish(&mut exit, Some("receiver completed another request"));
                return;
            }
            if receiver.submitted_render_frame.is_none()
                || receiver.world.is_none()
                || receiver.depth.is_none()
            {
                route.settled = 0;
                return;
            }
            pending.receiver = Some(receiver);
        }
        let submitted = pending.receiver.and_then(|receiver| {
            let mut inbox = route.inbox.lock().unwrap();
            let position = inbox.iter().position(|sample| {
                sample.request == pending.id
                    && Some(sample.frame) == receiver.submitted_render_frame
            })?;
            let valid = inbox.remove(position)?;
            inbox.retain(|sample| sample.request > pending.id);
            Some((receiver, valid))
        });
        let Some((receiver, submission)) = submitted else {
            route.pending = Some(pending);
            return;
        };
        let step = &route.fixture.steps[route.index];
        let world = receiver.world.unwrap();
        if world.distance(Vec3::from_array(step.pair[0])) > 0.12 {
            route.finish(
                &mut exit,
                Some("opaque depth did not reconstruct the declared receiver"),
            );
            return;
        }
        let compact_ready = STATIONARY_STAGES
            .iter()
            .position(|&name| name == step.name)
            .is_none_or(|slot| {
                route
                    .fixture
                    .compact_witness
                    .is_none_or(|witness| submission.has_compact_draw(slot, witness))
                    && route.fixture.generated_witness.is_none_or(|witness| {
                        submission.has_generated_draws(slot, witness.source_elements)
                    })
            });
        if !submission.complete() || !compact_ready {
            debug!(stage = %step.name, frame = submission.frame, queue = submission.queue_status,
                timestamps = submission.timestamp_status, prepared = submission.prepared.len(),
                submitted = submission.submitted.len(), compact_ready, "waiting for complete local shadow submission");
            route.last_rejected_submission = Some(submission);
            route.settled = 0;
            return;
        }
        let observed = Observed {
            stage: step.name.clone(),
            request_frame: pending.request_frame,
            camera: camera.to_bits(),
            receiver_points: step.pair,
            receiver_depth: receiver.depth.unwrap(),
            receiver_world: world.to_array(),
            state: pending.state,
            submission,
        };
        info!(stage = %observed.stage, id = pending.id, frame = observed.submission.frame, "local shadow motion sample");
        route.evidence.push(observed);
        route.last_rejected_submission = None;
        route.index += 1;
        route.settled = 0;
        route.segment = None;
        return;
    }
    let Ok((point_pose, Some(point), _)) = lights.get(owners.lights[0]) else {
        return;
    };
    let Ok((spot_pose, _, Some(spot))) = lights.get(owners.lights[1]) else {
        return;
    };
    let Ok(parts) = casters.get_many(owners.casters) else {
        return;
    };
    let step = &route.fixture.steps[route.index];
    let point_pose = LightPose::read(point_pose, point.range);
    let spot_pose = LightPose::read(spot_pose, spot.range);
    let caster = parts[2].0.translation();
    if !view.is_active
        || !point.shadow_maps_enabled
        || !spot.shadow_maps_enabled
        || route
            .segment
            .is_none_or(|start| start.elapsed() < Duration::from_millis(u64::from(step.motion_ms)))
        || !point_pose.near(step.point)
        || !spot_pose.near(step.spot)
        || !caster.abs_diff_eq(Vec3::from_array(step.caster), 0.001)
    {
        route.settled = 0;
        return;
    }
    if route.settled < 2 {
        route.settled += 1;
        return;
    }
    let frustum = projection.compute_frustum(global);
    let outside_eye =
        parts.map(|(pose, aabb)| !frustum.intersects_obb(aabb, &pose.affine(), true, true));
    if !outside_eye.into_iter().all(|value| value) {
        route.finish(&mut exit, Some("a caster entered the direct receiver view"));
        return;
    }
    let id = match depth.submit_world_pair(camera, view, global, step.pair) {
        Ok(id) => id,
        Err(reason) => {
            route.finish(&mut exit, Some(reason));
            return;
        }
    };
    route.pending = Some(Pending {
        id,
        request_frame: frame.0,
        receiver: None,
        state: Applied {
            point: point_pose,
            spot: spot_pose,
            caster: caster.to_array(),
            outside_eye,
        },
    });
}
