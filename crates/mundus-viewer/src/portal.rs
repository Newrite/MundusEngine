use std::cmp::Ordering;

use bevy::{input::mouse::AccumulatedMouseMotion, prelude::*};
use bevy_egui::input::EguiWantsInput;
use mundus_world::{Portal, PortalEndpoint, Pose};

use crate::{
    Pilot, SceneIndex, main_view::MainViewport, pose, route::Route, stream::Stream, transform,
};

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

pub(super) fn compare_portal_order(
    index: &SceneIndex,
    first: &Portal,
    second: &Portal,
) -> Ordering {
    index
        .0
        .portal_priority(&first.id)
        .cmp(&index.0.portal_priority(&second.id))
        .then_with(|| {
            index
                .0
                .portal_key(&first.id)
                .cmp(&index.0.portal_key(&second.id))
        })
}

pub fn candidate<'a>(
    index: &'a SceneIndex,
    pilot: &Pilot,
    aspect: f32,
    crossing: Option<&str>,
) -> Option<Candidate<'a>> {
    let eye = transform(pilot.pose);
    let installed_graph = index.0.graph().is_some();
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
                crossing == Some(portal.id.as_str()) && demand,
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
        .min_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.2.demand.cmp(&a.2.demand))
                .then_with(|| {
                    if installed_graph {
                        b.2.visible.cmp(&a.2.visible)
                    } else {
                        Ordering::Equal
                    }
                })
                .then_with(|| compare_portal_order(index, a.2.portal, b.2.portal))
                .then_with(|| a.1.total_cmp(&b.1))
        })
        .map(|(_, _, c)| c)
}

pub fn aspect(size: UVec2) -> f32 {
    size.x.max(1) as f32 / size.y.max(1) as f32
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mundus_records::{SpaceKey, WorldKey};
    use mundus_world::{
        GraphPortal, GraphSpace, NativeWorld, SpatialGraphBindings, SpatialGraphInputs, WorldIndex,
    };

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
        let index = SceneIndex::new(crate::test_content::portal_world(Arc::new(world)));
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
        assert_eq!(
            candidate(&index, &pilot, 1., None).unwrap().portal.id,
            first.id
        );
        assert_eq!(
            candidate(&index, &pilot, 1., Some("second"))
                .unwrap()
                .portal
                .id,
            "second"
        );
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

    #[test]
    fn installed_portal_selection_uses_priority_key_and_pending_crossing() {
        let source = Arc::new(
            WorldIndex::from_bytes(include_bytes!(
                "../../../data/portal-lab/world/portal-lab/index.json"
            ))
            .unwrap(),
        );
        let world: WorldKey = "test.base:0x1".parse().unwrap();
        let courtyard: SpaceKey = "test.base:0x2".parse().unwrap();
        let observatory: SpaceKey = "test.base:0x3".parse().unwrap();
        let provider = world.origin().clone();
        let mut projected = (*source).clone();
        let template = projected.portals.pop().unwrap();
        let portals = [("first", 1, 4), ("larger-key", 0, 6), ("smaller-key", 0, 5)]
            .into_iter()
            .map(|(id, priority, key)| {
                let mut portal = template.clone();
                id.clone_into(&mut portal.id);
                projected.portals.push(portal);
                GraphPortal {
                    key: format!("test.base:0x{key}").parse().unwrap(),
                    id: id.into(),
                    label: id.into(),
                    provider: provider.clone(),
                    ends: [courtyard.clone(), observatory.clone()],
                    priority,
                }
            })
            .collect();
        let spaces = [
            (courtyard, template.a.space.clone()),
            (observatory, template.b.space.clone()),
        ]
        .map(|(key, room)| GraphSpace {
            key,
            label: room.clone(),
            room,
            provider: provider.clone(),
            environment: "test.base:0x7".parse().unwrap(),
            environment_provider: provider.clone(),
        });
        let catalog = crate::test_content::portal_world(Arc::clone(&source))
            .catalog()
            .clone();
        let header = Arc::new(projected);
        let graph = SpatialGraphBindings::new(SpatialGraphInputs {
            space_owners: spaces
                .iter()
                .map(|space| (space.key.clone(), world.clone()))
                .collect(),
            world,
            provider,
            source_key: mundus_world::WORLD_INDEX_KEY.into(),
            source_mount: 0,
            source_header: Arc::clone(&source),
            header: Arc::clone(&header),
            spaces: spaces.into(),
            portals,
            sun: Default::default(),
            scenes: Default::default(),
        })
        .unwrap();
        let index = SceneIndex::new(Arc::new(
            NativeWorld::new_with_graph(header, source, catalog, Arc::new(graph)).unwrap(),
        ));
        let pilot = Pilot {
            space: template.a.space.clone(),
            pose: template.a.pose,
            open: true,
            crossings: 0,
            blocked: 0,
        };
        assert_eq!(
            candidate(&index, &pilot, 1., None).unwrap().portal.id,
            "smaller-key"
        );
        assert_eq!(
            candidate(&index, &pilot, 1., Some("first"))
                .unwrap()
                .portal
                .id,
            "first"
        );
    }
}

#[derive(Resource, Default)]
pub struct Motion(pub Option<Transform>);

/// A terrain-pressure route can require a GPU-confirmed destination core.
#[derive(Resource)]
pub(crate) struct FlightTerrainCoverageControl;

#[derive(Default)]
pub(crate) struct ViewportFocus {
    keyboard: Option<bool>,
    looking: bool,
}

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
    placement_editor: Option<Res<crate::editor::records::Workspace>>,
    viewport: MainViewport,
    mut focus: Local<ViewportFocus>,
    mut pilot: ResMut<Pilot>,
    mut motion: ResMut<Motion>,
) {
    if route.is_some()
        || placement_editor
            .as_ref()
            .is_some_and(|editor| editor.placement_pointer_captured())
    {
        return;
    }
    let pointer_free = !gui
        .as_ref()
        .is_some_and(|gui| gui.wants_any_pointer_input());
    let (looking, keyboard) = if let Some(window) = viewport.editor_window() {
        let inside = window.focused
            && pointer_free
            && window.physical_cursor_position().is_some_and(|point| {
                viewport.editor_rect().is_some_and(|rect| {
                    point.cmpge(rect.min.as_vec2()).all() && point.cmplt(rect.max.as_vec2()).all()
                })
            });
        if buttons.get_just_pressed().next().is_some() {
            focus.keyboard = Some(inside);
        }
        if !inside || !buttons.pressed(MouseButton::Right) {
            focus.looking = false;
        } else if buttons.just_pressed(MouseButton::Right) {
            focus.looking = true;
        }
        (
            focus.looking,
            window.focused && focus.keyboard.unwrap_or(true),
        )
    } else {
        (buttons.pressed(MouseButton::Right) && pointer_free, true)
    };
    let mut eye = transform(pilot.pose);
    if looking {
        let (yaw, pitch, roll) = eye.rotation.to_euler(EulerRot::YXZ);
        eye.rotation = Quat::from_euler(
            EulerRot::YXZ,
            yaw - mouse.delta.x * 0.003,
            (pitch - mouse.delta.y * 0.003).clamp(-1.55, 1.55),
            roll,
        );
    }
    if keyboard
        && !gui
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
    coverage_control: Option<Res<FlightTerrainCoverageControl>>,
) {
    let Some(mut eye) = motion.0.take() else {
        stream.crossing_portal = None;
        return;
    };
    pilot.pose.rotation = eye.rotation.to_array();
    let previous = pilot.pose.translation;
    if eye.translation == Vec3::from_array(previous) {
        stream.crossing_portal = None;
        terrain.request_steps((&pilot.space, eye.translation), None, None);
        return;
    }
    if coverage_control.is_some() {
        eye.translation = terrain.limit_step(&pilot.space, previous.into(), eye.translation);
    }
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
        .min_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| compare_portal_order(&index, a.1, b.1))
        });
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
        if inside_opening
            && pilot.open
            && stream.ready(hit.destination_space)
            && stream.covered_pose(&terrain, hit.destination_space, destination)
        {
            info!(
                portal_key = ?index.0.portal_key(&portal.id).map(ToString::to_string),
                "cross {} -> {} via {}", pilot.space, hit.destination_space, portal.id,
            );
            stream.crossing_portal = None;
            pilot.space = hit.destination_space.to_owned();
            pilot.pose = destination;
            pilot.crossings += 1;
        } else if let Some((endpoint, _)) = portal.endpoints(&pilot.space) {
            // A real move into this aperture outranks passive prefetch. Keep
            // the room, mapped eye and rendered cut on the same destination.
            if inside_opening && pilot.open {
                if stream.crossing_portal.as_deref() != Some(portal.id.as_str()) {
                    stream.crossing_portal = Some(portal.id.clone());
                }
            } else {
                stream.crossing_portal = None;
            }
            let inward = Quat::from_array(endpoint.pose.rotation) * Vec3::Z;
            let held = intersection + HOLD_DISTANCE * inward;
            pilot.pose = Pose {
                translation: held.to_array(),
                ..proposed
            };
            pilot.blocked += 1;
        }
    } else {
        stream.crossing_portal = None;
        let delta = eye.translation.xz() - Vec3::from_array(previous).xz();
        terrain.request_steps((&pilot.space, eye.translation), None, Some(delta));
        if coverage_control.is_none()
            || terrain
                .flight_coverage(&pilot.space, eye.translation)
                .is_some_and(|(required, confirmed)| required != 0 && required == confirmed)
        {
            pilot.pose = proposed;
        }
    }
}
