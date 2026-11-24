use bevy::{
    camera::RenderTarget,
    ecs::query::QueryData,
    input::ButtonState,
    math::DVec2,
    prelude::*,
    window::{AppLifecycle, PrimaryWindow, WindowEvent, WindowRef},
};
use bevy_egui::{EguiContext, EguiZoomFactor, egui, input::EguiWantsInput};

use crate::{
    Pilot,
    render::{MainEye, viewport_depth::ViewportDepth},
    stream::{PlacementPickContext, Stream},
};

use super::Editor;

const CLICK_TRAVEL: f32 = 4.;
const DEPTH_TOLERANCE_ULPS: u32 = 8;

#[derive(Clone, Copy, PartialEq)]
struct View<C> {
    scene: C,
    camera: Entity,
    transform: GlobalTransform,
    clip_from_view: Mat4,
    viewport: Rect,
    near: f32,
    far: f32,
    scale_factor: f32,
    crossings: u32,
}

struct Press<C> {
    position: Vec2,
    space: String,
    view: View<C>,
}

enum ClickIntent<C> {
    Keep,
    Cancel,
    Pick(Press<C>),
}

struct Frame<'a, C> {
    window: Entity,
    focused: bool,
    cursor: Option<Vec2>,
    view: Option<View<C>>,
    space: &'a str,
    gui: GuiPointer,
}

#[derive(Clone, Copy, Default)]
struct GuiPointer {
    popup_open: bool,
    captured: bool,
}

impl From<&EguiWantsInput> for GuiPointer {
    fn from(gui: &EguiWantsInput) -> Self {
        Self {
            popup_open: gui.is_popup_open(),
            // Hover depends on each event's position. This snapshot only tracks active capture.
            captured: gui.is_using_pointer(),
        }
    }
}

pub(crate) struct ViewportClicks<C> {
    window: Option<Entity>,
    focused: bool,
    cursor: Option<Vec2>,
    alt: [bool; 2],
    right: bool,
    popup_open: bool,
    press: Option<Press<C>>,
    pending: Option<DepthPick<C>>,
}

impl<C> Default for ViewportClicks<C> {
    fn default() -> Self {
        Self {
            window: None,
            focused: false,
            cursor: None,
            alt: [false; 2],
            right: false,
            popup_open: false,
            press: None,
            pending: None,
        }
    }
}

impl<C: Copy + PartialEq> ViewportClicks<C> {
    fn frame<'a>(
        &mut self,
        frame: Frame<'_, C>,
        events: impl Iterator<Item = &'a WindowEvent>,
        ui_at: impl Fn(Vec2) -> bool,
        mut pick: impl FnMut(Vec2, C),
    ) -> bool {
        let window_changed = self.window != Some(frame.window);
        if window_changed {
            *self = Self {
                window: Some(frame.window),
                focused: frame.focused,
                pending: self.pending.take(),
                ..Self::default()
            };
        }

        // An outside click may already have closed a popup in this egui pass.
        let popup_owned = self.popup_open || frame.gui.popup_open;
        self.popup_open = frame.gui.popup_open;
        let view = frame
            .view
            .filter(|_| frame.focused && !popup_owned && !frame.gui.captured);
        let mut intent = if window_changed || view.is_none() || self.right {
            ClickIntent::Cancel
        } else {
            ClickIntent::Keep
        };
        let eligible = |position: Vec2| {
            view.filter(|view| {
                position.cmpge(view.viewport.min).all()
                    && position.cmplt(view.viewport.max).all()
                    && !ui_at(position)
            })
        };

        if self.press.as_ref().is_some_and(|press| {
            press.space != frame.space || eligible(press.position) != Some(press.view)
        }) {
            self.press = None;
        }

        // Read the combined window stream to preserve order within an update. A drag that
        // returns to its start can have the same final cursor position as an ordinary click.
        for event in events {
            match event {
                WindowEvent::CursorMoved(moved) if moved.window == frame.window => {
                    self.cursor = Some(moved.position);
                    if self.press.as_ref().is_some_and(|press| {
                        press.position.distance_squared(moved.position) > CLICK_TRAVEL.powi(2)
                            || eligible(moved.position).is_none()
                    }) {
                        self.press = None;
                    }
                }
                WindowEvent::CursorLeft(left) if left.window == frame.window => {
                    self.cursor = None;
                    self.press = None;
                }
                WindowEvent::WindowFocused(event) if event.window == frame.window => {
                    self.focused = event.focused;
                    if !event.focused {
                        self.cancel_input();
                        intent = ClickIntent::Cancel;
                    }
                }
                WindowEvent::KeyboardFocusLost(_)
                | WindowEvent::AppLifecycle(AppLifecycle::WillSuspend | AppLifecycle::Suspended) => {
                    self.focused = false;
                    self.cancel_input();
                    intent = ClickIntent::Cancel;
                }
                WindowEvent::WindowResized(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.press = None;
                    intent = ClickIntent::Cancel;
                }
                WindowEvent::WindowScaleFactorChanged(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.press = None;
                    intent = ClickIntent::Cancel;
                }
                WindowEvent::KeyboardInput(input) if input.window == frame.window => {
                    let alt = match input.key_code {
                        KeyCode::AltLeft => &mut self.alt[0],
                        KeyCode::AltRight => &mut self.alt[1],
                        _ => continue,
                    };
                    *alt = input.state.is_pressed();
                    if !self.alt.contains(&true) {
                        self.press = None;
                    }
                }
                WindowEvent::MouseButtonInput(input) if input.window == frame.window => {
                    match (input.button, input.state) {
                        (MouseButton::Right, state) => {
                            self.right = state.is_pressed();
                            if self.right {
                                self.press = None;
                                intent = ClickIntent::Cancel;
                            }
                        }
                        (MouseButton::Left, ButtonState::Pressed) => {
                            self.press = None;
                            intent = ClickIntent::Cancel;
                            if let Some(position) = self.cursor
                                && self.focused
                                && self.alt.contains(&true)
                                && !self.right
                                && let Some(view) = eligible(position)
                            {
                                self.press = Some(Press {
                                    position,
                                    space: frame.space.to_owned(),
                                    view,
                                });
                            }
                        }
                        (MouseButton::Left, ButtonState::Released) => {
                            if let Some(press) = self.press.take()
                                && self.cursor.and_then(eligible).is_some()
                            {
                                intent = ClickIntent::Pick(press);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        self.focused = frame.focused;
        self.cursor = frame.cursor;
        if !self.focused {
            self.cancel_input();
        }
        if let ClickIntent::Pick(press) = &intent {
            pick(press.position, press.view.scene);
        }
        !matches!(intent, ClickIntent::Keep)
    }

    fn cancel_input(&mut self) {
        self.alt = [false; 2];
        self.right = false;
        self.press = None;
    }
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct PickCamera {
    entity: Entity,
    camera: &'static Camera,
    transform: &'static GlobalTransform,
    projection: &'static Projection,
    target: &'static RenderTarget,
    gui: &'static mut EguiContext,
    zoom: &'static EguiZoomFactor,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy declares the viewer's input, camera, and editor state separately"
)]
pub(crate) fn pick(
    mut events: MessageReader<WindowEvent>,
    primary: Query<(Entity, &Window), With<PrimaryWindow>>,
    mut main: Query<PickCamera, With<MainEye>>,
    gui: Res<EguiWantsInput>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    mut editor: ResMut<Editor>,
    mut clicks: Local<ViewportClicks<PlacementPickContext>>,
    mut depth: ResMut<ViewportDepth>,
) {
    let Ok((window_entity, window)) = primary.single() else {
        if let Some(pending) = clicks.pending.take() {
            cancel_pending(&mut depth, pending);
        }
        *clicks = ViewportClicks::default();
        events.clear();
        return;
    };

    let mut main = main.single_mut().ok();
    let view = main.as_ref().and_then(|eye| {
        let on_primary = match eye.target {
            RenderTarget::Window(WindowRef::Primary) => true,
            RenderTarget::Window(WindowRef::Entity(target)) => *target == window_entity,
            _ => false,
        };
        if !on_primary || !eye.camera.is_active {
            return None;
        }
        let Projection::Perspective(projection) = eye.projection else {
            return None;
        };
        let viewport = eye.camera.logical_viewport_rect()?;
        let physical = eye.camera.physical_viewport_rect()?;
        let target_size = eye.camera.physical_target_size()?;
        let scale_factor = eye.camera.target_scaling_factor()?;
        if physical.max.cmpgt(target_size).any() || scale_factor != window.scale_factor() {
            return None;
        }
        Some(DepthView {
            view: View {
                scene: stream.placement_pick_context(&pilot.space, eye.entity)?,
                camera: eye.entity,
                transform: *eye.transform,
                clip_from_view: eye.camera.clip_from_view(),
                viewport,
                near: projection.near,
                far: projection.far,
                scale_factor,
                crossings: pilot.crossings,
            },
            physical,
            target_size,
            portal_open: pilot.open,
        })
    });
    let main = main.as_mut().map(|eye| {
        let context: &egui::Context = eye.gui.bypass_change_detection().get_mut();
        (eye.camera, eye.transform, context, eye.zoom.zoom_factor)
    });
    let mut click = None;
    let superseded = clicks.frame(
        Frame {
            window: window_entity,
            focused: window.focused,
            cursor: window.cursor_position(),
            view: view.map(|view| view.view),
            space: &pilot.space,
            gui: GuiPointer::from(gui.as_ref()),
        },
        events.read(),
        |position| {
            main.is_some_and(|(_, _, context, zoom)| {
                let position = position / zoom;
                context
                    .layer_id_at(egui::pos2(position.x, position.y))
                    .is_some_and(|layer| layer.order != egui::Order::Background)
            })
        },
        |position, _| click = Some(position),
    );

    if (superseded
        || clicks
            .pending
            .as_ref()
            .is_some_and(|pending| !pending.matches_view(view, &pilot.space)))
        && let Some(pending) = clicks.pending.take()
    {
        cancel_pending(&mut depth, pending);
    }

    if let Some(position) = click
        && let Some(view) = view
        && let Some((camera, transform, _, _)) = main
        && let Some(sample) = viewport_sample(view.physical, view.view.scale_factor, position)
        && let Ok(ray) = camera.viewport_to_world(transform, sample.logical_center)
        && let Some(max_distance) = far_plane_distance(
            view.view.near,
            view.view.far,
            ray.direction,
            transform.forward(),
        )
        && let Some(hit) =
            stream.pick_placement_hit(&pilot.space, view.view.scene, ray, max_distance)
        && let Some(entry_depth) = projected_entry_depth(&view.view, ray, hit.distance)
    {
        let request_id = depth.submit(view.view.camera, sample.pixel);
        debug!(
            request_id,
            space = %pilot.space,
            ordinal = hit.ordinal,
            pixel_x = sample.pixel.x,
            pixel_y = sample.pixel.y,
            entry_distance = hit.distance,
            entry_depth,
            "viewport depth submitted"
        );
        clicks.pending = Some(DepthPick {
            request_id,
            space: pilot.space.clone(),
            view,
            ordinal: hit.ordinal,
            draw_page: hit.draw_page,
            entry_depth,
        });
    }

    if let Some(result) = depth.take_result() {
        if let Some(pending) = take_matching_pick(&mut clicks.pending, result.id) {
            let outcome = depth_outcome(pending.entry_depth, result.depth);
            debug!(
                request_id = result.id,
                sampled_depth = ?result.depth,
                outcome = outcome.label(),
                "viewport depth resolved"
            );
            if outcome == DepthOutcome::Accepted
                && stream.placement_pick_is_current(
                    &pending.space,
                    pending.view.view.scene,
                    pending.ordinal,
                    pending.draw_page,
                )
            {
                editor.select_placement(&pending.space, pending.ordinal);
            }
        } else {
            debug!(
                request_id = result.id,
                outcome = "stale",
                "viewport depth resolved"
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct DepthView<C> {
    view: View<C>,
    physical: URect,
    target_size: UVec2,
    portal_open: bool,
}

struct DepthPick<C> {
    request_id: u64,
    space: String,
    view: DepthView<C>,
    ordinal: usize,
    draw_page: Option<Entity>,
    entry_depth: f32,
}

impl<C: Copy + PartialEq> DepthPick<C> {
    fn matches_view(&self, view: Option<DepthView<C>>, space: &str) -> bool {
        view == Some(self.view) && space == self.space
    }
}

fn take_matching_pick<C>(pending: &mut Option<DepthPick<C>>, id: u64) -> Option<DepthPick<C>> {
    if pending.as_ref()?.request_id == id {
        pending.take()
    } else {
        None
    }
}

fn cancel_pending<C>(depth: &mut ViewportDepth, pending: DepthPick<C>) {
    depth.clear();
    debug!(
        request_id = pending.request_id,
        outcome = "stale",
        "viewport depth cancelled"
    );
}

struct ViewportSample {
    pixel: UVec2,
    logical_center: Vec2,
}

fn viewport_sample(
    viewport: URect,
    scale_factor: f32,
    logical_position: Vec2,
) -> Option<ViewportSample> {
    if !scale_factor.is_finite() || scale_factor <= 0. || !logical_position.is_finite() {
        return None;
    }
    let scale = f64::from(scale_factor);
    let scaled = logical_position.as_dvec2() * scale;
    let nearest = scaled.round();
    // Winit narrows physical/scale to f32 for CursorMoved. Recover an integer
    // pixel if converting it back yields that exact logical value.
    let exact = (nearest / scale).as_vec2().cmpeq(logical_position);
    let physical = DVec2::select(exact, nearest, scaled.floor());
    if !physical.cmpge(viewport.min.as_dvec2()).all()
        || !physical.cmplt(viewport.max.as_dvec2()).all()
    {
        return None;
    }
    Some(ViewportSample {
        pixel: physical.as_uvec2(),
        logical_center: ((physical + 0.5) / scale).as_vec2(),
    })
}

fn projected_entry_depth<C>(view: &View<C>, ray: Ray3d, distance: f64) -> Option<f32> {
    // The Bevy ray starts on the near plane. Its f32 world origin can round to
    // either side of that plane, but a zero BVH entry is exactly at depth one.
    if distance == 0. {
        return Some(1.);
    }
    let camera = view.transform.affine();
    let camera_from_world = camera.matrix3.as_dmat3().inverse();
    // Keep the BVH's f64 entry and subtract the camera translation before adding it.
    // A round trip through a world-space f32 point can move the entry to another depth.
    let offset = ray.origin.as_dvec3() - camera.translation.as_dvec3();
    let relative_hit = offset + ray.direction.as_dvec3() * distance;
    let clip = view.clip_from_view.as_dmat4() * (camera_from_world * relative_hit).extend(1.);
    let depth = clip.z / clip.w;
    (clip.w > 0. && depth.is_finite() && depth > 0.).then_some(depth.min(1.) as f32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DepthOutcome {
    Accepted,
    Occluded,
    Invalid,
}

impl DepthOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Occluded => "occluded",
            Self::Invalid => "invalid",
        }
    }
}

fn depth_outcome(entry: f32, sample: Option<f32>) -> DepthOutcome {
    let Some(sample) = sample.filter(|sample| (0.0..=1.0).contains(sample)) else {
        return DepthOutcome::Invalid;
    };
    // The MainEye depth clear is zero. Greater reversed-Z depth is nearer.
    if sample <= depth_with_tolerance(entry) {
        DepthOutcome::Accepted
    } else {
        DepthOutcome::Occluded
    }
}

fn depth_with_tolerance(depth: f32) -> f32 {
    f32::from_bits(depth.to_bits() + DEPTH_TOLERANCE_ULPS)
}

fn far_plane_distance(near: f32, far: f32, direction: Dir3, forward: Dir3) -> Option<f32> {
    // Bevy starts the ray on the near plane. Off-axis rays travel farther to the far plane.
    let depth = far - near;
    let cosine = direction.dot(*forward);
    if depth <= 0. || cosine <= 0. {
        return None;
    }
    let distance = depth / cosine;
    (distance.is_finite() && distance > 0.).then_some(distance)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod depth_tests {
    use super::*;
    use bevy::{
        camera::{CameraProjection, ComputedCameraValues, RenderTargetInfo, Viewport},
        input::mouse::MouseButtonInput,
        window::{CursorMoved, WindowFocused},
    };

    const SPACE: &str = "courtyard";

    fn test_view() -> (Camera, DepthView<u32>) {
        let projection = PerspectiveProjection {
            aspect_ratio: 100. / 70.,
            ..default()
        };
        let camera = Camera {
            viewport: Some(Viewport {
                physical_position: UVec2::new(60, 30),
                physical_size: UVec2::new(100, 70),
                ..default()
            }),
            computed: ComputedCameraValues {
                clip_from_view: projection.get_clip_from_view(),
                target_info: Some(RenderTargetInfo {
                    physical_size: UVec2::new(200, 120),
                    scale_factor: 1.5,
                }),
                ..default()
            },
            ..default()
        };
        let view = DepthView {
            view: View {
                scene: 1,
                camera: Entity::from_raw_u32(2).unwrap(),
                transform: GlobalTransform::IDENTITY,
                clip_from_view: camera.clip_from_view(),
                viewport: camera.logical_viewport_rect().unwrap(),
                near: projection.near,
                far: projection.far,
                scale_factor: camera.target_scaling_factor().unwrap(),
                crossings: 0,
            },
            physical: camera.physical_viewport_rect().unwrap(),
            target_size: camera.physical_target_size().unwrap(),
            portal_open: true,
        };
        (camera, view)
    }

    #[test]
    fn offset_viewport_samples_the_center_of_the_absolute_physical_pixel() {
        let (camera, view) = test_view();
        let scale = view.view.scale_factor;
        let sample = viewport_sample(view.physical, scale, Vec2::new(62., 43.) / scale).unwrap();
        assert_eq!(sample.pixel, UVec2::new(62, 43));
        assert_eq!(sample.logical_center, Vec2::new(62.5, 43.5) / scale);
        let ray = camera
            .viewport_to_world(&view.view.transform, sample.logical_center)
            .unwrap();
        let world_point = ray.origin + *ray.direction * 5.;
        let ndc = camera
            .world_to_ndc(&view.view.transform, world_point)
            .unwrap();
        let at = view.physical.min.as_vec2()
            + Vec2::new(ndc.x + 1., 1. - ndc.y) * 0.5 * view.physical.size().as_vec2();
        assert!(at.distance(Vec2::new(62.5, 43.5)) < 0.0001, "{at:?}");
        assert!(viewport_sample(view.physical, scale, Vec2::new(59.9, 43.) / scale).is_none());
        assert!(viewport_sample(view.physical, scale, Vec2::new(160., 43.) / scale).is_none());
        assert!(viewport_sample(view.physical, scale, Vec2::NAN).is_none());
    }

    #[test]
    fn fractional_dpi_recovers_integer_cursor_pixels_and_floors_subpixels() {
        let (_, view) = test_view();
        let scale = 1.75;
        // Match Winit's DVec2 physical position to f32 logical cursor event conversion.
        let logical = (DVec2::new(117., 31.) / f64::from(scale)).as_vec2();
        let integer = viewport_sample(view.physical, scale, logical).unwrap();
        assert_eq!(integer.pixel, UVec2::new(117, 31));
        assert_eq!(integer.logical_center, Vec2::new(117.5, 31.5) / scale);

        let logical = (DVec2::new(116.9, 31.) / f64::from(scale)).as_vec2();
        let fractional = viewport_sample(view.physical, scale, logical).unwrap();
        assert_eq!(fractional.pixel, UVec2::new(116, 31));
        assert_eq!(fractional.logical_center, Vec2::new(116.5, 31.5) / scale);
    }

    #[test]
    fn reversed_depth_accepts_clear_and_farther_samples_and_rejects_opaque_foreground() {
        let (camera, view) = test_view();
        let ray = camera
            .viewport_to_world(&view.view.transform, view.view.viewport.center())
            .unwrap();
        let entry = projected_entry_depth(&view.view, ray, 4.).unwrap();
        let foreground = projected_entry_depth(&view.view, ray, 2.).unwrap();
        let background = projected_entry_depth(&view.view, ray, 8.).unwrap();
        assert!(foreground > entry && entry > background && background > 0.);
        assert_eq!(
            depth_outcome(entry, Some(foreground)),
            DepthOutcome::Occluded
        );
        for sample in [0., background, entry, depth_with_tolerance(entry)] {
            assert_eq!(depth_outcome(entry, Some(sample)), DepthOutcome::Accepted);
        }
        for invalid in [None, Some(f32::NAN), Some(-0.1), Some(1.1)] {
            assert_eq!(depth_outcome(entry, invalid), DepthOutcome::Invalid);
        }
    }

    #[test]
    fn translated_camera_preserves_near_plane_intersections() {
        let (mut camera, mut view) = test_view();
        let projection = PerspectiveProjection {
            near: crate::portal::MAIN_NEAR,
            aspect_ratio: 100. / 70.,
            ..default()
        };
        camera.computed.clip_from_view = projection.get_clip_from_view();
        view.view.clip_from_view = camera.clip_from_view();
        view.view.near = projection.near;
        view.view.transform = GlobalTransform::from_translation(Vec3::Z * 500.);
        let ray = camera
            .viewport_to_world(&view.view.transform, view.view.viewport.center())
            .unwrap();

        assert_eq!(projected_entry_depth(&view.view, ray, 0.), Some(1.));
        assert_eq!(projected_entry_depth(&view.view, ray, 0.000_001), Some(1.));
        let farther = projected_entry_depth(&view.view, ray, 0.002).unwrap();
        assert!(farther < 1.);
        assert_eq!(depth_outcome(1., Some(1.)), DepthOutcome::Accepted);
    }

    #[test]
    fn pending_depth_requires_the_latest_id_and_unchanged_view() {
        let (_, view) = test_view();
        let current = DepthPick {
            request_id: 8,
            space: SPACE.into(),
            view,
            ordinal: 4,
            draw_page: None,
            entry_depth: 0.1,
        };
        assert!(current.matches_view(Some(view), SPACE));
        assert!(!current.matches_view(Some(view), "observatory"));
        assert!(!current.matches_view(None, SPACE));
        assert!(!current.matches_view(
            Some(DepthView {
                portal_open: false,
                ..view
            }),
            SPACE
        ));
        assert!(!current.matches_view(
            Some(DepthView {
                view: View {
                    scene: 2,
                    ..view.view
                },
                ..view
            }),
            SPACE
        ));
        assert!(!current.matches_view(
            Some(DepthView {
                view: View {
                    transform: GlobalTransform::from_translation(Vec3::X),
                    ..view.view
                },
                ..view
            }),
            SPACE
        ));
        let mut pending = Some(current);
        assert!(take_matching_pick(&mut pending, 7).is_none());
        assert_eq!(take_matching_pick(&mut pending, 8).unwrap().ordinal, 4);
        assert!(take_matching_pick(&mut pending, 8).is_none());
    }

    #[test]
    fn passive_cursor_motion_preserves_pending_depth_but_new_input_cancels_it() {
        let (_, view) = test_view();
        let window = Entity::from_raw_u32(1).unwrap();
        let frame = |gui| Frame {
            window,
            focused: true,
            cursor: Some(view.view.viewport.center()),
            view: Some(view.view),
            space: SPACE,
            gui,
        };
        let mut clicks = ViewportClicks::default();
        let ignored = |_, _| unreachable!("these events cannot complete a click");
        let outside_after_release = WindowEvent::CursorMoved(CursorMoved {
            window,
            position: Vec2::splat(10.),
            delta: None,
        });
        let right = WindowEvent::MouseButtonInput(MouseButtonInput {
            window,
            button: MouseButton::Right,
            state: ButtonState::Pressed,
        });
        assert!(clicks.frame(frame(GuiPointer::default()), [].iter(), |_| false, ignored));
        assert!(!clicks.frame(
            frame(GuiPointer::default()),
            [&outside_after_release].into_iter(),
            |_| true,
            ignored,
        ));
        assert!(clicks.frame(
            frame(GuiPointer {
                popup_open: true,
                captured: false
            }),
            [].iter(),
            |_| false,
            ignored,
        ));
        assert!(clicks.frame(frame(GuiPointer::default()), [].iter(), |_| false, ignored));
        assert!(!clicks.frame(frame(GuiPointer::default()), [].iter(), |_| false, ignored));
        let unfocused = WindowEvent::WindowFocused(WindowFocused {
            window,
            focused: false,
        });
        for event in [&unfocused, &right] {
            assert!(clicks.frame(
                frame(GuiPointer::default()),
                [event].into_iter(),
                |_| false,
                ignored,
            ));
        }
    }
}
