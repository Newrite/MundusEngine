use bevy::{input::mouse::AccumulatedMouseMotion, prelude::*};
use bevy_egui::input::EguiWantsInput;
use mundus_world::{Portal, PortalEndpoint, Pose};

use crate::{Pilot, SceneIndex, pose, route::Route, stream::Stream, transform};

pub const PREFETCH_DISTANCE: f32 = 7.0;
pub const MAIN_NEAR: f32 = 0.08;
pub const HOLD_DISTANCE: f32 = 0.015;

fn distance_to_frame(eye: Vec3, frame: Transform, half_size: [f32; 2]) -> f32 {
    let local = frame.rotation.inverse() * (eye - frame.translation);
    let offset = (local.truncate().abs() - Vec2::from_array(half_size)).max(Vec2::ZERO);
    offset.extend(local.z).length()
}

// Keep near portals warm for backward or sideways movement. Beyond arm's reach,
// cull using the projected rectangle, including off-axis and partially visible openings.
fn in_view(portal: &Portal, endpoint: &PortalEndpoint, eye: Transform, aspect: f32) -> bool {
    let frame = transform(endpoint.pose);
    let local_eye = frame.rotation.inverse() * (eye.translation - frame.translation);
    if local_eye.z < -0.0001 {
        return false;
    }
    let mut corners = [Vec3::ZERO; 4];
    for (index, (x, y)) in [(-1., -1.), (-1., 1.), (1., -1.), (1., 1.)]
        .into_iter()
        .enumerate()
    {
        let p = frame.transform_point(Vec3::new(
            x * portal.frame_half_size[0],
            y * portal.frame_half_size[1],
            0.,
        ));
        corners[index] = eye.rotation.inverse() * (p - eye.translation);
    }
    let ty = (PerspectiveProjection::default().fov * 0.5).tan();
    let tx = ty * aspect;
    ![
        Vec3::NEG_Z,
        Vec3::new(1., 0., -tx),
        Vec3::new(-1., 0., -tx),
        Vec3::new(0., 1., -ty),
        Vec3::new(0., -1., -ty),
    ]
    .iter()
    .any(|plane| corners.iter().all(|p| plane.dot(*p) < -0.0001))
}

pub struct Candidate<'a> {
    pub portal: &'a Portal,
    pub source: &'a PortalEndpoint,
    pub target: &'a PortalEndpoint,
    pub visible: bool,
    pub demand: bool,
}

pub fn candidate<'a>(index: &'a SceneIndex, pilot: &Pilot, aspect: f32) -> Option<Candidate<'a>> {
    let eye = transform(pilot.pose);
    index
        .portals(&pilot.space)
        .filter_map(|portal| {
            let (source, target) = portal.endpoints(&pilot.space)?;
            let distance = distance_to_frame(
                eye.translation,
                transform(source.pose),
                portal.frame_half_size,
            );
            let visible = in_view(portal, source, eye, aspect);
            let demand = pilot.open && distance <= PREFETCH_DISTANCE && (visible || distance < 2.0);
            Some((
                demand,
                distance,
                Candidate {
                    portal,
                    source,
                    target,
                    visible,
                    demand,
                },
            ))
        })
        .min_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)))
        .map(|(_, _, c)| c)
}

pub fn aspect(window: &Window) -> f32 {
    window.physical_width().max(1) as f32 / window.physical_height().max(1) as f32
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mundus_world::WorldIndex;

    use super::*;

    #[test]
    fn scene_index_keeps_incident_portals_in_world_order() {
        let mut world = WorldIndex::from_bytes(include_bytes!(
            "../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let first = world.portals[0].clone();
        let mut second = first.clone();
        second.id = "second".into();
        std::mem::swap(&mut second.a, &mut second.b);
        for number in 0..1024 {
            let mut unrelated = first.clone();
            unrelated.id = format!("unrelated-{number}");
            for endpoint in [&mut unrelated.a, &mut unrelated.b] {
                let mut space = world.space(&endpoint.space).unwrap().clone();
                space.id = format!("{}-{number}", space.id);
                space.scene = format!("world/portal-lab/spaces/{}.json", space.id);
                endpoint.space.clone_from(&space.id);
                world.spaces.push(space);
            }
            world.portals.push(unrelated);
        }
        world.portals.push(second);
        let index = SceneIndex::new(Arc::new(world));
        let pilot = Pilot {
            space: first.a.space.clone(),
            pose: first.a.pose,
            open: true,
            crossings: 0,
            blocked: 0,
        };

        for space in [&first.a.space, &first.b.space] {
            assert_eq!(
                index
                    .portals(space)
                    .map(|portal| portal.id.as_str())
                    .collect::<Vec<_>>(),
                [first.id.as_str(), "second"]
            );
        }
        assert_eq!(candidate(&index, &pilot, 1.).unwrap().portal.id, first.id);
        assert_eq!(
            index.space("courtyard-1023").unwrap().scene,
            "world/portal-lab/spaces/courtyard-1023.json"
        );
        assert!(index.space("missing").is_none());
        assert!(index.portals("missing").next().is_none());
    }

    #[test]
    fn prefetch_measures_distance_to_the_transformed_opening() {
        let frame = Transform::from_xyz(0., 2., -10.).with_rotation(Quat::from_rotation_y(1.));
        let size = [40., 5.];
        for (point, expected) in [(Vec3::new(39., 4., 0.1), 0.1), (Vec3::new(43., 9., 0.), 5.)] {
            assert!(
                (distance_to_frame(frame.transform_point(point), frame, size) - expected).abs()
                    < 1e-4
            );
        }
    }
}

#[derive(Resource, Default)]
pub struct Motion(pub Option<Transform>);

#[expect(
    clippy::too_many_arguments,
    reason = "Input and motion are separate ECS resources"
)]
pub fn fly(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    buttons: Res<ButtonInput<MouseButton>>,
    mouse: Res<AccumulatedMouseMotion>,
    gui: Option<Res<EguiWantsInput>>,
    route: Option<Res<Route>>,
    mut pilot: ResMut<Pilot>,
    mut motion: ResMut<Motion>,
) {
    if route.is_some() {
        return;
    }
    let mut eye = transform(pilot.pose);
    if let Some(pending) = motion.0 {
        eye.rotation = pending.rotation;
    }
    if buttons.pressed(MouseButton::Right)
        && !gui
            .as_ref()
            .is_some_and(|gui| gui.wants_any_pointer_input())
    {
        let (yaw, pitch, roll) = eye.rotation.to_euler(EulerRot::YXZ);
        eye.rotation = Quat::from_euler(
            EulerRot::YXZ,
            yaw - mouse.delta.x * 0.003,
            (pitch - mouse.delta.y * 0.003).clamp(-1.55, 1.55),
            roll,
        );
    }
    if !gui
        .as_ref()
        .is_some_and(|gui| gui.wants_any_keyboard_input())
    {
        let axis = |positive, negative| {
            (i8::from(keys.pressed(positive)) - i8::from(keys.pressed(negative))) as f32
        };
        let local = Vec3::new(
            axis(KeyCode::KeyD, KeyCode::KeyA),
            axis(KeyCode::KeyE, KeyCode::KeyQ),
            axis(KeyCode::KeyS, KeyCode::KeyW),
        );
        let speed = if keys.pressed(KeyCode::ShiftLeft) {
            9.
        } else {
            3.
        };
        eye.translation +=
            eye.rotation * local.normalize_or_zero() * (time.delta_secs().min(0.1) * speed);
        if keys.just_pressed(KeyCode::KeyO) {
            pilot.open = !pilot.open;
        }
    }
    motion.0 = Some(eye);
}

pub fn advance(
    index: Res<SceneIndex>,
    mut stream: ResMut<Stream>,
    mut terrain: ResMut<crate::terrain::TerrainStream>,
    mut pilot: ResMut<Pilot>,
    mut motion: ResMut<Motion>,
) {
    let Some(mut eye) = motion.0.take() else {
        return;
    };
    let turn = Pose {
        rotation: eye.rotation.to_array(),
        ..pilot.pose
    };
    if turn.rotation != pilot.pose.rotation
        && !stream.placements_cover_motion_pose(&pilot.space, turn)
    {
        stream.request_placement_step((&pilot.space, turn), None);
        motion.0 = Some(eye);
        return;
    }
    pilot.pose.rotation = turn.rotation;
    if !stream.motion_ready(&pilot.space) {
        return;
    }
    let previous = pilot.pose.translation;
    eye.translation = terrain.limit_step(&pilot.space, previous.into(), eye.translation);
    let proposed = pose(eye);
    let first = index
        .portals(&pilot.space)
        .filter_map(|portal| {
            let (hit, inside_opening) = match portal.crossing(&pilot.space, previous, proposed) {
                Some(hit) => (hit, true),
                None => (
                    portal.frame_crossing(&pilot.space, previous, proposed)?,
                    false,
                ),
            };
            let distance =
                Vec3::from_array(hit.intersection).distance_squared(Vec3::from_array(previous));
            Some((distance, portal, hit, inside_opening))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0));
    if let Some((_, portal, hit, inside_opening)) = first {
        let intersection = Vec3::from_array(hit.intersection);
        let mut destination = hit.pose;
        let mut at_frame = proposed;
        at_frame.translation = hit.intersection;
        if let Some(mapped_frame) = portal.map_pose(&pilot.space, at_frame) {
            destination.translation = terrain
                .limit_step(
                    hit.destination_space,
                    mapped_frame.translation.into(),
                    destination.translation.into(),
                )
                .to_array();
        }
        let exit_demand = (inside_opening && pilot.open).then_some((
            hit.destination_space,
            Vec3::from_array(destination.translation),
        ));
        stream.request_placement_step(
            (&pilot.space, at_frame),
            (inside_opening && pilot.open).then_some((hit.destination_space, destination)),
        );
        terrain.request_steps((&pilot.space, intersection), exit_demand, None);
        if !stream.covered_pose(&terrain, &pilot.space, at_frame) {
            return;
        }
        if inside_opening
            && pilot.open
            && stream.ready(hit.destination_space)
            && stream.covered_pose(&terrain, hit.destination_space, destination)
        {
            info!(
                "cross {} -> {} via {}",
                pilot.space, hit.destination_space, portal.id
            );
            pilot.space = hit.destination_space.to_owned();
            pilot.pose = destination;
            pilot.crossings += 1;
        } else if let Some((endpoint, _)) = portal.endpoints(&pilot.space) {
            let inward = Quat::from_array(endpoint.pose.rotation) * Vec3::Z;
            let held = intersection + HOLD_DISTANCE * inward;
            if stream.covered_pose(
                &terrain,
                &pilot.space,
                Pose {
                    translation: held.to_array(),
                    ..proposed
                },
            ) {
                pilot.pose = Pose {
                    translation: held.to_array(),
                    ..proposed
                };
            }
            pilot.blocked += 1;
        }
    } else {
        let delta = eye.translation.xz() - Vec3::from_array(previous).xz();
        stream.request_placement_step((&pilot.space, proposed), None);
        terrain.request_steps((&pilot.space, eye.translation), None, Some(delta));
        if stream.covered_motion_pose(&terrain, &pilot.space, proposed) {
            pilot.pose = proposed;
        }
    }
}
