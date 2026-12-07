mod terrain_stroke;

use bevy::{ecs::system::SystemParam, prelude::*};
use mundus_world::Pose;

use crate::{
    Pilot, SceneIndex,
    editor::{
        mod_target::Mode,
        records::Workspace,
        terrain::{BrushIntent, PackageTerrainEditor, ViewportBrush},
    },
    render::{
        MainEye,
        viewport_depth::{
            TERRAIN_STROKE_BATCH as BATCH, TerrainStrokeDepth, TerrainStrokeReadbackError,
            ViewportDepth,
        },
    },
    stream::Stream,
    transform,
};

use super::{
    Tab,
    camera_input::{BrushGesture, CameraInput, NavigationDrag},
};

const TURN_RATE: f32 = 0.003;
const WHEEL_RATE: f32 = 0.2;

#[derive(Clone, Copy, PartialEq)]
struct View {
    camera: Entity,
    rect: URect,
    clip_from_view: Mat4,
    eye: Pose,
    crossings: u32,
    portal_open: bool,
}

struct Pending {
    id: u64,
    view: View,
    pixel: UVec2,
    ticks: f32,
}

struct DollyAnchor {
    pixel: UVec2,
    point: Vec3,
    view: View,
}

#[derive(Default)]
pub(crate) struct Navigation {
    room: String,
    crossings: u32,
    pivot: Option<Vec3>,
    pending: Option<Pending>,
    anchor: Option<DollyAnchor>,
    expected_eye: Option<Transform>,
    strokes: terrain_stroke::Strokes,
}

#[derive(SystemParam)]
pub(crate) struct Scene<'w, 's> {
    index: Res<'w, SceneIndex>,
    stream: ResMut<'w, Stream>,
    workspace: Res<'w, Workspace>,
    camera: Query<'w, 's, (Entity, &'static Camera, &'static Projection), With<MainEye>>,
    brush: ResMut<'w, ViewportBrush>,
    terrain: Option<ResMut<'w, PackageTerrainEditor>>,
    mode: Res<'w, Mode>,
    tab: Res<'w, Tab>,
}

pub(crate) fn navigate(
    mut input: ResMut<CameraInput>,
    pilot: Res<Pilot>,
    time: Res<Time>,
    mut depth: ResMut<ViewportDepth>,
    mut stroke_depth: ResMut<TerrainStrokeDepth>,
    mut nav: Local<Navigation>,
    mut scene: Scene,
) {
    input.motion = None;
    input.toggle_portals = std::mem::take(&mut input.controls.toggle_portals);
    let frame = std::mem::take(&mut input.frame);
    let drag = input.drag.take();
    let wheel = input.wheel.take();
    let brush = std::mem::take(&mut input.brush);
    let Ok((entity, camera, Projection::Perspective(projection))) = scene.camera.single() else {
        nav.clear_depth(&mut depth);
        return;
    };
    let Some(rect) = camera.physical_viewport_rect() else {
        nav.clear_depth(&mut depth);
        return;
    };
    let view = View {
        camera: entity,
        rect,
        clip_from_view: camera.clip_from_view(),
        eye: pilot.pose,
        crossings: pilot.crossings,
        portal_open: pilot.open,
    };
    let mut eye = transform(pilot.pose);
    let room_size = scene.index.space(&pilot.space).map_or(16., |space| {
        Vec3::from_array(space.bounds.max).distance(Vec3::from_array(space.bounds.min))
    });
    let local_distance = (room_size * 0.15).clamp(2., 12.);
    let local_pivot = eye.translation + *eye.forward() * local_distance;
    let room_changed = nav.room != pilot.space || nav.crossings != pilot.crossings;
    if room_changed
        || nav.expected_eye.is_some_and(|expected| {
            expected.translation.distance_squared(eye.translation) > 0.1
                || !expected.rotation.abs_diff_eq(eye.rotation, 1e-4)
        })
    {
        nav.room.clone_from(&pilot.space);
        nav.crossings = pilot.crossings;
        nav.pivot = None;
        nav.clear_depth(&mut depth);
    }
    let mut pivot = nav.pivot.unwrap_or(local_pivot);
    let moving = input.controls.local != Vec3::ZERO;
    if std::mem::take(&mut input.reset_depth)
        || drag.is_some()
        || frame
        || moving
        || input.toggle_portals
    {
        nav.clear_depth(&mut depth);
    }

    if frame {
        if let Some(bounds) =
            scene
                .workspace
                .selection_bounds(&pilot.space, &scene.index, &scene.stream)
        {
            (eye, pivot) = frame_selection(eye, bounds, projection);
        } else {
            pivot = local_pivot;
        }
    }

    if let Some((drag, delta)) = drag {
        (eye, pivot) = drag_view(eye, pivot, drag, delta, projection.fov, rect.height());
    }

    if moving {
        let displacement = flight_step(
            eye,
            input.controls.local,
            input.controls.fast,
            room_size,
            time.delta_secs(),
        );
        eye.translation += displacement;
        pivot += displacement;
    }

    if !moving
        && drag.is_none()
        && !frame
        && !input.toggle_portals
        && let Some((ticks, point)) = nav.depth_action(&mut depth, view, wheel, camera, pivot)
    {
        (eye.translation, pivot) = dolly(eye.translation, pivot, point, ticks);
        if let Some(anchor) = &mut nav.anchor {
            anchor.view.eye = crate::pose(eye);
        }
    }

    if let Some(editor) = scene.terrain.as_deref_mut() {
        let eligible_view = *scene.tab == Tab::Terrain
            && !scene.mode.blocks_viewport()
            && eye.translation == Vec3::from_array(view.eye.translation)
            && eye
                .rotation
                .abs_diff_eq(Quat::from_array(view.eye.rotation), 1e-6);
        let had_stroke = nav.strokes.has_work();
        if eligible_view {
            nav.strokes.input(
                &mut stroke_depth,
                view,
                scene.brush.intent(&pilot.space),
                brush,
            );
        } else {
            nav.strokes.cancel_active(&mut stroke_depth);
        }
        let has_stroke = nav.strokes.has_work();
        let aperture = nav
            .strokes
            .has_work()
            .then(|| {
                crate::portal::candidate(
                    &scene.index,
                    &pilot,
                    rect.width() as f32 / rect.height() as f32,
                    scene.stream.crossing_portal.as_deref(),
                )
                .filter(|candidate| candidate.visible)
            })
            .flatten();
        let in_aperture = |eye, point| {
            aperture.as_ref().is_some_and(|candidate| {
                crate::editor::viewport_pick::aperture_covers_surface(
                    transform(candidate.source.pose),
                    candidate.portal.frame_half_size,
                    eye,
                    point,
                )
            })
        };
        if let Some(result) = nav.strokes.poll(
            &mut stroke_depth,
            eligible_view.then_some(view),
            in_aperture,
        ) {
            let result = result.map_err(str::to_owned).and_then(|stroke| {
                editor.apply_stroke(
                    &stroke.intent.room,
                    &stroke.points,
                    stroke.intent.radius,
                    stroke.intent.edit,
                    &mut scene.stream,
                )
            });
            match &result {
                Ok(changed) => debug!(%changed, "terrain viewport stroke finished"),
                Err(error) => debug!(%error, "terrain viewport stroke rejected"),
            }
            editor.report_stroke(result);
        }
        scene
            .brush
            .set_gesture_state(nav.strokes.has_work(), nav.strokes.applying());
        // The panel ran before native gesture dispatch. A release in the same
        // input pass still owns the edit until its depth batches settle.
        editor.apply_controls(had_stroke || has_stroke, &mut scene.stream);
    }

    nav.pivot = Some(pivot);
    nav.expected_eye = Some(eye);
    input.motion = Some(eye);
    if eye.translation != Vec3::from_array(view.eye.translation)
        || !eye
            .rotation
            .abs_diff_eq(Quat::from_array(view.eye.rotation), 1e-6)
    {
        debug!(space = %pilot.space, previous = ?view.eye, proposed = ?crate::pose(eye), "editor viewport camera motion");
    }
}

impl Navigation {
    fn clear_depth(&mut self, depth: &mut ViewportDepth) {
        if self.pending.take().is_some() {
            depth.clear_navigation();
        }
        self.anchor = None;
    }

    fn depth_action(
        &mut self,
        depth: &mut ViewportDepth,
        view: View,
        action: Option<(UVec2, f32)>,
        camera: &Camera,
        pivot: Vec3,
    ) -> Option<(f32, Vec3)> {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.view != view)
        {
            self.clear_depth(depth);
        }
        if let Some((pixel, ticks)) = action
            && pixel.cmpge(view.rect.min).all()
            && pixel.cmplt(view.rect.max).all()
        {
            if let Some(anchor) = &self.anchor
                && pixel == anchor.pixel
                && view == anchor.view
            {
                return Some((ticks, anchor.point));
            }
            if let Some(pending) = &mut self.pending
                && pixel == pending.pixel
            {
                pending.ticks += ticks;
            } else {
                self.anchor = None;
                self.pending = Some(Pending {
                    id: depth.submit_navigation(view.camera, pixel),
                    view,
                    pixel,
                    ticks,
                });
            }
        }
        let result = depth.take_navigation_result()?;
        let pending = self.pending.take_if(|pending| pending.id == result.id)?;
        let eye = transform(view.eye);
        let world = result.world.filter(|point| {
            let along = (*point - eye.translation).dot(*eye.forward());
            along >= 0.35 && along.is_finite()
        });
        let point = world.or_else(|| fallback_point(camera, eye, pending.pixel, pivot))?;
        debug!(pixel = ?pending.pixel, ?point, sampled = world.is_some(), "editor cursor dolly anchor");
        self.anchor = Some(DollyAnchor {
            pixel: pending.pixel,
            point,
            view,
        });
        Some((pending.ticks, point))
    }
}

fn fallback_point(camera: &Camera, eye: Transform, pixel: UVec2, pivot: Vec3) -> Option<Vec3> {
    let logical = (pixel.as_vec2() + Vec2::splat(0.5)) / camera.target_scaling_factor()?;
    let ray = camera
        .viewport_to_world(&GlobalTransform::from(eye), logical)
        .ok()?;
    let forward = *eye.forward();
    let along = ray.direction.dot(forward);
    let distance = (pivot - eye.translation).dot(forward).clamp(1., 100.);
    (along > 0.).then(|| eye.translation + *ray.direction * (distance / along))
}

fn drag_view(
    mut eye: Transform,
    mut pivot: Vec3,
    mode: NavigationDrag,
    delta: Vec2,
    fov: f32,
    height: u32,
) -> (Transform, Vec3) {
    let offset = pivot - eye.translation;
    let forward_depth = offset.dot(*eye.forward()).max(0.35);
    match mode {
        NavigationDrag::Pan => {
            let world_per_pixel = 2. * forward_depth * (fov * 0.5).tan() / height.max(1) as f32;
            let shift = (*eye.up() * delta.y - *eye.right() * delta.x) * world_per_pixel;
            eye.translation += shift;
            pivot += shift;
        }
        NavigationDrag::Look | NavigationDrag::Orbit => {
            let old = eye.rotation;
            let (yaw, pitch, roll) = old.to_euler(EulerRot::YXZ);
            eye.rotation = Quat::from_euler(
                EulerRot::YXZ,
                yaw - delta.x * TURN_RATE,
                (pitch - delta.y * TURN_RATE).clamp(-1.55, 1.55),
                roll,
            );
            let turn = eye.rotation * old.inverse();
            if mode == NavigationDrag::Orbit {
                eye.translation = pivot - turn * offset;
            } else {
                pivot = eye.translation + turn * offset;
            }
        }
    }
    (eye, pivot)
}

fn frame_selection(
    mut eye: Transform,
    [min, max]: [Vec3; 2],
    projection: &PerspectiveProjection,
) -> (Transform, Vec3) {
    let pivot = min + (max - min) * 0.5;
    let extent = (max - min) * 0.5;
    let tan_y = (projection.fov * 0.5).tan() * 0.80;
    let tan_x = tan_y * projection.aspect_ratio;
    let mut distance = projection.near * 2.;
    // Every corner must fit both frustum axes and clear the near plane.
    for x in [-extent.x, extent.x] {
        for y in [-extent.y, extent.y] {
            for z in [-extent.z, extent.z] {
                let corner = eye.rotation.inverse() * Vec3::new(x, y, z);
                let front = (corner.x.abs() / tan_x)
                    .max(corner.y.abs() / tan_y)
                    .max(projection.near * 2.);
                distance = distance.max(front + corner.z);
            }
        }
    }
    eye.translation = pivot - *eye.forward() * distance;
    (eye, pivot)
}

fn flight_step(eye: Transform, local: Vec3, fast: bool, room_size: f32, delta_secs: f32) -> Vec3 {
    let displacement = eye.rotation * Vec3::new(local.x, 0., local.z) + Vec3::Y * local.y;
    let speed = if fast {
        // Interiors retain a fine movement step. Large streamed spaces get
        // faster traversal without changing projection or streaming settings.
        (room_size / 40.).clamp(18., 72.)
    } else {
        4.5
    };
    displacement.clamp_length_max(1.) * (delta_secs.min(0.1) * speed)
}

fn dolly(eye: Vec3, pivot: Vec3, aim: Vec3, ticks: f32) -> (Vec3, Vec3) {
    let offset = eye - aim;
    let distance = offset.length();
    let factor = (-ticks.clamp(-6., 6.) * WHEEL_RATE).exp();
    if distance == 0. {
        return (eye, pivot);
    }
    let scale = (distance * factor).clamp(0.35, 100_000.) / distance;
    (aim + offset * scale, aim + (pivot - aim) * scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orbit_keeps_the_pivot_and_radius_look_keeps_the_eye_and_pan_moves_both() {
        let eye = Transform::from_xyz(0., 2., 10.);
        let pivot = Vec3::new(0., 2., 3.);
        let delta = Vec2::new(82., -9.);
        let (orbit, orbit_pivot) = drag_view(eye, pivot, NavigationDrag::Orbit, delta, 1., 600);
        assert_eq!(orbit_pivot, pivot);
        assert_ne!(orbit.translation, eye.translation);
        assert!(
            orbit
                .forward()
                .abs_diff_eq((pivot - orbit.translation).normalize(), 1e-5)
        );
        assert!((orbit.translation.distance(pivot) - eye.translation.distance(pivot)).abs() < 1e-5);
        let (look, _) = drag_view(eye, pivot, NavigationDrag::Look, delta, 1., 600);
        assert_eq!(look.translation, eye.translation);
        assert_eq!(look.rotation, orbit.rotation);
        let (pan, pan_pivot) = drag_view(eye, pivot, NavigationDrag::Pan, delta, 1., 600);
        assert_eq!(pan.rotation, eye.rotation);
        assert_ne!(pan.translation, eye.translation);
        assert!((pan_pivot - pan.translation).abs_diff_eq(pivot - eye.translation, 1e-5));
    }

    #[test]
    fn framing_uses_all_off_origin_corners_at_narrow_aspect_ratio() {
        let [lo, hi] = [Vec3::new(134., 1., -40.), Vec3::new(142., 15., -39.)];
        let projection = PerspectiveProjection {
            aspect_ratio: 0.55,
            ..default()
        };
        let eye = Transform::IDENTITY.with_rotation(Quat::from_euler(EulerRot::YXZ, 0.6, 0.42, 0.));
        let (framed, pivot) = frame_selection(eye, [lo, hi], &projection);
        assert_eq!(pivot, (lo + hi) * 0.5);
        let tan = (projection.fov * 0.5).tan();
        for x in [lo.x, hi.x] {
            for y in [lo.y, hi.y] {
                for z in [lo.z, hi.z] {
                    let corner =
                        framed.rotation.inverse() * (Vec3::new(x, y, z) - framed.translation);
                    assert!(corner.z < -projection.near);
                    assert!(corner.x.abs() < -corner.z * tan * projection.aspect_ratio);
                    assert!(corner.y.abs() < -corner.z * tan);
                }
            }
        }
    }

    #[test]
    fn flight_lift_uses_world_y_and_sprint_scales_for_large_spaces() {
        let eye = Transform::IDENTITY.with_rotation(Quat::from_rotation_x(1.));
        assert!(flight_step(eye, Vec3::Y, false, 40., 0.1).abs_diff_eq(Vec3::Y * 0.45, 1e-6));
        assert!(flight_step(eye, Vec3::NEG_Z, false, 40., 0.1).y > 0.);
        let small = flight_step(eye, Vec3::NEG_Z, true, 40., 0.1);
        let large = flight_step(eye, Vec3::NEG_Z, true, 5000., 0.1);
        assert!((large.length() - 4. * small.length()).abs() < 1e-5);
    }

    #[test]
    fn orbit_after_center_dolly_keeps_framed_pivot_at_the_shorter_radius() {
        let (mut eye, pivot) = frame_selection(
            Transform::IDENTITY,
            [Vec3::new(0., -1., -8.), Vec3::new(2., 1., -6.)],
            &PerspectiveProjection::default(),
        );
        let original_distance = eye.translation.distance(pivot);
        let (closer, unchanged_pivot) = dolly(eye.translation, pivot, pivot, 1.);
        assert!(unchanged_pivot.abs_diff_eq(pivot, 1e-6));
        assert!(closer.distance(pivot) < original_distance);
        eye.translation = closer;
        let (orbit, orbit_pivot) = drag_view(
            eye,
            unchanged_pivot,
            NavigationDrag::Orbit,
            Vec2::new(80., 5.),
            1.,
            600,
        );
        assert_eq!(orbit_pivot, pivot);
        assert!((orbit.translation.distance(pivot) - closer.distance(pivot)).abs() < 1e-5);
        assert!(
            orbit
                .forward()
                .abs_diff_eq((pivot - orbit.translation).normalize(), 1e-5)
        );
    }

    #[test]
    fn wheel_moves_on_the_cursor_ray_in_both_directions() {
        let eye = Vec3::new(1., 0., 4.);
        let aim = Vec3::new(15., 3., -6.);
        let pivot = Vec3::new(0., 1., -8.);
        let (closer, moved_pivot) = dolly(eye, pivot, aim, 1.);
        assert!(closer.distance(aim) < eye.distance(aim));
        assert!(
            (closer - eye)
                .normalize()
                .abs_diff_eq((aim - eye).normalize(), 1e-5)
        );
        let scale = closer.distance(aim) / eye.distance(aim);
        assert!(moved_pivot.abs_diff_eq(aim + (pivot - aim) * scale, 1e-5));
        let (restored, restored_pivot) = dolly(closer, moved_pivot, aim, -1.);
        assert!(restored.abs_diff_eq(eye, 1e-5));
        assert!(restored_pivot.abs_diff_eq(pivot, 1e-5));
    }
}
