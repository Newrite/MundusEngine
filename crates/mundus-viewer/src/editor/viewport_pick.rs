mod scripted;

pub(crate) use scripted::{ScriptedPicks, parse_pixel};

use bevy::{
    camera::RenderTarget,
    ecs::query::QueryData,
    input::ButtonState,
    math::DVec2,
    prelude::*,
    window::{AppLifecycle, PrimaryWindow, WindowEvent, WindowRef},
};
use bevy_egui::{EguiContext, EguiZoomFactor, PrimaryEguiContext, egui};

use crate::{
    Pilot, SceneIndex,
    forest_view::runtime::{ForestRuntime, PlacementCutSnapshot},
    portal,
    render::{MainEye, viewport_depth::ViewportDepth},
    stream::{PlacementPickContext, Stream},
};

use super::{
    Editor,
    workbench::{CameraInput, PickGesture},
};

const CLICK_TRAVEL: f32 = 4.;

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
    portal_open: bool,
    portal_revision: u64,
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

impl From<&egui::Context> for GuiPointer {
    fn from(gui: &egui::Context) -> Self {
        Self {
            popup_open: gui.any_popup_open(),
            // Hover depends on each event's position. This snapshot only tracks active capture.
            captured: gui.egui_is_using_pointer(),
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
    installed_press: Option<Press<C>>,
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
            installed_press: None,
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

    fn installed(
        &mut self,
        gestures: &[PickGesture],
        view: Option<View<C>>,
        space: &str,
    ) -> (Option<Vec2>, bool) {
        let mut click = None;
        for gesture in gestures {
            match *gesture {
                PickGesture::Begin(position) => {
                    self.installed_press = view.map(|view| Press {
                        position,
                        space: space.to_owned(),
                        view,
                    });
                    click = None;
                }
                PickGesture::Cancel => {
                    self.installed_press = None;
                    click = None;
                }
                PickGesture::Release => {
                    click = self
                        .installed_press
                        .take()
                        .filter(|press| Some(press.view) == view && press.space == space)
                        .map(|press| press.position);
                }
            }
        }
        (click, !gestures.is_empty() || view.is_none())
    }

    fn cancel_input(&mut self) {
        self.alt = [false; 2];
        self.right = false;
        self.press = None;
    }
}

#[derive(QueryData)]
pub(crate) struct PickCamera {
    entity: Entity,
    camera: &'static Camera,
    transform: &'static GlobalTransform,
    projection: &'static Projection,
    target: &'static RenderTarget,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy declares the viewer's input, camera, and editor state separately"
)]
pub(crate) fn pick(
    mut events: MessageReader<WindowEvent>,
    primary: Query<(Entity, &Window), With<PrimaryWindow>>,
    main: Query<PickCamera, With<MainEye>>,
    mut ui: Query<(&mut EguiContext, &EguiZoomFactor), With<PrimaryEguiContext>>,
    tab: Option<Res<super::workbench::Tab>>,
    mut input: Option<ResMut<CameraInput>>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
    stream: Res<Stream>,
    forest: Option<Res<ForestRuntime>>,
    mut editor: Option<ResMut<Editor>>,
    mut records: Option<ResMut<super::records::Workspace>>,
    mut scripted: Option<ResMut<ScriptedPicks>>,
    mut clicks: Local<ViewportClicks<PlacementPickContext>>,
    mut depth: ResMut<ViewportDepth>,
) {
    if tab.as_deref().is_some_and(|tab| !tab.shows_world_view()) {
        if let Some(pending) = clicks.pending.take() {
            cancel_pending(&mut depth, pending);
        }
        *clicks = ViewportClicks::default();
        events.clear();
        if let Some(picks) = &mut scripted
            && let Some(request) = picks.next()
        {
            print_scripted_result(
                request.id,
                None,
                request.pixel,
                &pilot.space,
                None,
                "outside_viewport",
                None,
                None,
            );
            picks.fail(format!(
                "viewport pick {} is outside the physical viewport input while the viewport is covered",
                request.id
            ));
        }
        return;
    }
    let window = primary.single().ok();
    if window.is_none() && scripted.is_none() {
        if let Some(pending) = clicks.pending.take() {
            cancel_pending(&mut depth, pending);
        }
        *clicks = ViewportClicks::default();
        events.clear();
        return;
    };

    let view = main.single().ok().and_then(|eye| {
        let main_target = match (window, eye.target) {
            (Some(_), RenderTarget::Window(WindowRef::Primary)) => true,
            (Some((window, _)), RenderTarget::Window(WindowRef::Entity(target))) => {
                *target == window
            }
            (None, RenderTarget::Image(_)) => scripted.is_some(),
            _ => false,
        };
        if !main_target || !eye.camera.is_active {
            return None;
        }
        let Projection::Perspective(projection) = eye.projection else {
            return None;
        };
        let viewport = eye.camera.logical_viewport_rect()?;
        let physical = eye.camera.physical_viewport_rect()?;
        let target_size = eye.camera.physical_target_size()?;
        let scale_factor = eye.camera.target_scaling_factor()?;
        if physical.max.cmpgt(target_size).any()
            || physical.size().min_element() == 0
            || window.is_some_and(|(_, window)| scale_factor != window.scale_factor())
        {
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
                portal_open: pilot.open,
                portal_revision: editor.as_ref().map_or(0, |editor| editor.portal_revision),
            },
            physical,
            target_size,
        })
    });
    let script_request = scripted.as_deref().and_then(ScriptedPicks::next);
    let mut click = None;
    let superseded = if let Some(input) = &mut input {
        events.clear();
        let (position, superseded) =
            clicks.installed(&input.pick, view.map(|view| view.view), &pilot.space);
        input.pick.clear();
        click = position;
        superseded
    } else if let Some((window_entity, window)) = window {
        let mut ui = ui.single_mut().ok();
        let ui = ui.as_mut().map(|(context, zoom)| {
            (
                &*context.bypass_change_detection().get_mut(),
                zoom.zoom_factor,
            )
        });
        clicks.frame(
            Frame {
                window: window_entity,
                focused: window.focused,
                cursor: window.cursor_position(),
                view: view.map(|view| view.view),
                space: &pilot.space,
                gui: ui.map_or_else(GuiPointer::default, |(context, _)| context.into()),
            },
            events.read(),
            |position| {
                ui.is_some_and(|(context, zoom)| {
                    super::workbench::over_overlay(context, zoom, position)
                })
            },
            |position, _| click = Some(position),
        )
    } else {
        events.clear();
        script_request.is_none()
    };

    let aperture = view
        .filter(|_| click.is_some() || script_request.is_some() || clicks.pending.is_some())
        .and_then(|view| {
            let size = view.physical.size().as_vec2();
            portal::candidate(
                &index,
                &pilot,
                size.x / size.y,
                stream.crossing_portal.as_deref(),
            )
            .filter(|candidate| candidate.visible)
        });
    let visible_portal = aperture
        .as_ref()
        .map(|candidate| candidate.portal.id.as_str());

    if (superseded
        || clicks.pending.as_ref().is_some_and(|pending| {
            !pending.matches_view(view, &pilot.space)
                || !pending.matches_forest(forest.as_deref())
                || pending.portal.as_deref() != visible_portal
        }))
        && let Some(pending) = clicks.pending.take()
    {
        cancel_pending(&mut depth, pending);
    }

    if clicks.pending.is_none()
        && let Some(view) = view
    {
        let pixel = if let Some(request) = script_request {
            if request.pixel.cmpge(view.physical.min).all()
                && request.pixel.cmplt(view.physical.max).all()
            {
                Some((request.pixel, Some(request.id)))
            } else {
                if let Some(picks) = &mut scripted {
                    let pixel = request.pixel;
                    print_scripted_result(
                        request.id,
                        None,
                        pixel,
                        &pilot.space,
                        None,
                        "outside_viewport",
                        None,
                        None,
                    );
                    picks.fail(format!(
                        "viewport pick {} at {},{} is outside the physical viewport {:?}",
                        request.id, pixel.x, pixel.y, view.physical
                    ));
                }
                None
            }
        } else {
            click
                .and_then(|position| {
                    viewport_sample(view.physical, view.view.scale_factor, position)
                })
                .map(|pixel| (pixel, None))
        };
        if let Some((pixel, command_id)) = pixel {
            let started = std::time::Instant::now();
            let request_id = depth.submit_placement(view.view.camera, pixel);
            debug!(
                request_id, space = %pilot.space, pose = ?pilot.pose, ?tab,
                streaming = ?stream.placement_inspection_counters(),
                pixel_x = pixel.x, pixel_y = pixel.y,
                input = pick_input(command_id, input.is_some()), ?command_id, "viewport depth submitted"
            );
            clicks.pending = Some(DepthPick {
                request_id,
                installed: input.is_some(),
                pixel,
                command_id,
                selection_revision: records
                    .as_deref()
                    .and_then(super::records::Workspace::placement_selection_revision),
                space: pilot.space.clone(),
                view,
                started,
                portal: visible_portal.map(str::to_owned),
                forest: forest.as_ref().map(|forest| {
                    forest.placement_cut_snapshot(view.view.scene.root, view.view.camera)
                }),
            });
        }
    }

    if let Some(result) = depth.take_placement_result()
        && let Some(pending) = take_matching_pick(&mut clicks.pending, result.id)
    {
        let placement = result.placement_tag.and_then(|tag| {
            let point = result.world?;
            if let Some(aperture) = aperture.as_ref()
                && aperture_covers_surface(
                    crate::transform(aperture.source.pose),
                    aperture.portal.frame_half_size,
                    pending.view.view.transform.translation(),
                    point,
                )
            {
                return None;
            }
            let scene = pending.view.view.scene;
            if let Some(editor) = &mut editor {
                let ordinal = stream.editor_pick_ordinal(&pending.space, scene, tag)?;
                return editor
                    .select_placement(&pending.space, ordinal)
                    .map(|id| (id.to_owned(), None));
            }
            if !pending.matches_selection(
                records
                    .as_deref()
                    .and_then(super::records::Workspace::placement_selection_revision),
            ) {
                return None;
            }
            let id = stream.editor_pick_id(&pending.space, scene, tag)?;
            let identity = stream.keyed_placement_identity(&pending.space, id);
            records.as_mut()?.select_placement(
                &pending.space,
                id,
                identity,
                stream.outline_pick_page(&pending.space, tag),
            );
            Some((id.to_owned(), identity))
        });
        let outcome = match (result.depth, placement.as_ref()) {
            (None, _) => "unavailable",
            (_, Some(_)) => "accepted",
            _ => "no_placement",
        };
        let identity = placement.as_ref().and_then(|(_, identity)| *identity);
        debug!(
            request_id = result.id, space = %pending.space, pose = ?pilot.pose, ?tab,
            streaming = ?stream.placement_inspection_counters(), sampled_depth = ?result.depth,
            render_frame = ?result.submitted_render_frame, placement_tag = ?result.placement_tag,
            placement = ?placement.as_ref().map(|(id, _)| id),
            placement_key = ?identity.map(|(key, _)| key.to_string()),
            placement_provider = ?identity.map(|(_, provider)| provider.as_str()),
            elapsed_us = pending.started.elapsed().as_micros() as u64,
            pixel_x = pending.pixel.x, pixel_y = pending.pixel.y,
            input = pick_input(pending.command_id, input.is_some()), command_id = ?pending.command_id,
            outcome,
            "viewport depth resolved"
        );
        if let (Some(command_id), Some(picks)) = (pending.command_id, &mut scripted) {
            let pixel = pending.pixel;
            print_scripted_result(
                command_id,
                Some(result.id),
                pixel,
                &pending.space,
                Some(result),
                outcome,
                placement.as_ref().map(|(id, _)| id.as_str()),
                identity.map(|(key, provider)| (key.to_string(), provider.as_str())),
            );
            if result.depth.is_some() {
                picks.finish();
            } else {
                picks.fail(format!(
                    "viewport pick {command_id} at {},{} could not read the GPU prepass",
                    pixel.x, pixel.y
                ));
            }
        }
    }
}

fn pick_input(command_id: Option<usize>, installed: bool) -> &'static str {
    if command_id.is_some() {
        "programmatic_pixel"
    } else {
        if installed {
            "viewport_click"
        } else {
            "physical_alt_click"
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The receipt describes a complete pixel request"
)]
fn print_scripted_result(
    command_id: usize,
    request_id: Option<u64>,
    pixel: UVec2,
    space: &str,
    result: Option<crate::render::viewport_depth::DepthResult>,
    outcome: &str,
    placement: Option<&str>,
    identity: Option<(String, &str)>,
) {
    println!(
        "VIEWPORT_PICK_RECEIPT {}",
        serde_json::json!({
            "input": pick_input(Some(command_id), false),
            "command_id": command_id,
            "request_id": request_id,
            "pixel": pixel.to_array(),
            "space": space,
            "render_frame": result.and_then(|r| r.submitted_render_frame),
            "sampled_depth": result.and_then(|r| r.depth),
            "prepass_depth": result.and_then(|r| r.placement_prepass_depth),
            "gpu_tag": result.and_then(|r| r.raw_placement_tag),
            "placement_tag": result.and_then(|r| r.placement_tag),
            "outcome": outcome,
            "placement": placement,
            "placement_key": identity.as_ref().map(|(key, _)| key),
            "placement_provider": identity.as_ref().map(|(_, provider)| provider),
        }),
    );
}

#[derive(Clone, Copy, PartialEq)]
struct DepthView<C> {
    view: View<C>,
    physical: URect,
    target_size: UVec2,
}

struct DepthPick<C> {
    request_id: u64,
    installed: bool,
    pixel: UVec2,
    command_id: Option<usize>,
    selection_revision: Option<u64>,
    space: String,
    view: DepthView<C>,
    started: std::time::Instant,
    portal: Option<String>,
    forest: Option<PlacementCutSnapshot>,
}

impl<C: Copy + PartialEq> DepthPick<C> {
    fn matches_selection(&self, revision: Option<u64>) -> bool {
        self.selection_revision == revision
    }

    fn matches_view(&self, view: Option<DepthView<C>>, space: &str) -> bool {
        view == Some(self.view) && space == self.space
    }
}

impl DepthPick<PlacementPickContext> {
    // Check each update while the readback is pending. A cut can change and
    // return to its original coverage before the GPU callback is delivered.
    fn matches_forest(&self, forest: Option<&ForestRuntime>) -> bool {
        match (&self.forest, forest) {
            (Some(snapshot), Some(forest)) => forest.placement_cut_snapshot_is_current(
                self.view.view.scene.root,
                self.view.view.camera,
                snapshot,
            ),
            (None, None) => true,
            _ => false,
        }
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
    depth.clear_placement();
    debug!(
        request_id = pending.request_id,
        pixel_x = pending.pixel.x, pixel_y = pending.pixel.y,
        input = pick_input(pending.command_id, pending.installed), command_id = ?pending.command_id,
        outcome = "stale",
        "viewport depth cancelled"
    );
}

// Main-pass portal composition has no placement ID. Equal depth can mean a
// coplanar source face, or a clamped aperture inside the camera's near plane.
fn aperture_covers_surface(frame: Transform, half: [f32; 2], eye: Vec3, point: Vec3) -> bool {
    let local = |p: Vec3| frame.rotation.inverse() * (p - frame.translation);
    let eye = local(eye);
    let surface = local(point);
    if eye.z < 0. || surface.z >= eye.z {
        return false;
    }
    // Account for f32 world unprojection and conversion back to the portal frame.
    let tolerance = 4.
        * f32::EPSILON
        * frame
            .translation
            .abs()
            .max(point.abs())
            .max_element()
            .max(1.);
    if surface.z > tolerance {
        return false;
    }
    let at = eye.lerp(surface, eye.z / (eye.z - surface.z));
    at.truncate().abs().cmple(Vec2::from_array(half)).all()
}

pub(super) fn viewport_sample(
    viewport: URect,
    scale_factor: f32,
    logical_position: Vec2,
) -> Option<UVec2> {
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
    Some(physical.as_uvec2())
}

#[cfg(test)]
mod scripted_tests {
    use super::*;

    #[test]
    fn scripted_pixels_parse_as_two_unsigned_physical_coordinates() {
        assert_eq!(parse_pixel("0,4294967295"), Ok(UVec2::new(0, u32::MAX)));
        for invalid in ["", "0", "0,1,2", "-1,0", "0,1.5", "4294967296,0"] {
            assert!(parse_pixel(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn scripted_queue_stays_closed_until_capture_is_ready_and_keeps_repeated_pixels() {
        let pixel = UVec2::new(9, 17);
        let mut picks = ScriptedPicks::new(vec![pixel, pixel]);
        assert!(picks.next().is_none());
        assert_eq!(picks.allow(), Ok(false));
        assert_eq!(
            picks.next().map(|request| (request.id, request.pixel)),
            Some((1, pixel))
        );
        picks.pause();
        assert!(picks.next().is_none());
        assert_eq!(picks.allow(), Ok(false));
        assert_eq!(
            picks.next().map(|request| (request.id, request.pixel)),
            Some((1, pixel))
        );
        picks.finish();
        assert_eq!(
            picks.next().map(|request| (request.id, request.pixel)),
            Some((2, pixel))
        );
        picks.finish();
        assert_eq!(picks.allow(), Ok(true));
        assert!(picks.next().is_none());
    }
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

    #[test]
    fn portal_ties_belong_to_the_aperture_only_inside_its_front_face() {
        let frame = Transform::from_xyz(10., 2., 4.).with_rotation(Quat::from_rotation_y(1.));
        let covers = |eye: Vec3, point: Vec3| {
            aperture_covers_surface(
                frame,
                [1., 2.],
                frame.transform_point(eye),
                frame.transform_point(point),
            )
        };
        assert!(covers(Vec3::Z, Vec3::ZERO));
        assert!(covers(Vec3::Z * 0.01, Vec3::NEG_Z * 0.04));
        assert!(!covers(Vec3::Z, Vec3::Z * 0.1));
        assert!(!covers(Vec3::Z, Vec3::X * 1.1));
        assert!(!covers(Vec3::NEG_Z, Vec3::ZERO));
    }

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
                portal_open: true,
                portal_revision: 0,
            },
            physical: camera.physical_viewport_rect().unwrap(),
            target_size: camera.physical_target_size().unwrap(),
        };
        (camera, view)
    }

    #[test]
    fn offset_viewport_samples_the_center_of_the_absolute_physical_pixel() {
        let (_, view) = test_view();
        let scale = view.view.scale_factor;
        assert_eq!(
            viewport_sample(view.physical, scale, Vec2::new(62., 43.) / scale),
            Some(UVec2::new(62, 43))
        );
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
        assert_eq!(integer, UVec2::new(117, 31));

        let logical = (DVec2::new(116.9, 31.) / f64::from(scale)).as_vec2();
        let fractional = viewport_sample(view.physical, scale, logical).unwrap();
        assert_eq!(fractional, UVec2::new(116, 31));
    }

    #[test]
    fn pending_depth_requires_the_latest_id_and_unchanged_view() {
        let (_, view) = test_view();
        let current = DepthPick {
            request_id: 8,
            installed: false,
            pixel: UVec2::ZERO,
            command_id: None,
            selection_revision: Some(31),
            space: SPACE.into(),
            view,
            started: std::time::Instant::now(),
            portal: None,
            forest: None,
        };
        assert!(current.matches_selection(Some(31)));
        assert!(!current.matches_selection(Some(32)));
        assert!(!current.matches_selection(None));
        assert!(current.matches_view(Some(view), SPACE));
        assert!(!current.matches_view(Some(view), "observatory"));
        assert!(!current.matches_view(None, SPACE));
        assert!(!current.matches_view(
            Some(DepthView {
                view: View {
                    portal_open: false,
                    ..view.view
                },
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
        assert_eq!(take_matching_pick(&mut pending, 8).unwrap().request_id, 8);
        assert!(take_matching_pick(&mut pending, 8).is_none());
    }

    #[test]
    fn installed_click_rejects_a_changed_camera_or_canceled_gesture() {
        let (_, view) = test_view();
        let press = PickGesture::Begin(view.view.viewport.center());
        let release = PickGesture::Release;
        let mut clicks = ViewportClicks::default();
        assert_eq!(
            clicks.installed(&[press], Some(view.view), SPACE),
            (None, true)
        );

        let changed = View {
            crossings: view.view.crossings + 1,
            ..view.view
        };
        assert_eq!(
            clicks.installed(&[release], Some(changed), SPACE),
            (None, true)
        );
        assert_eq!(
            clicks.installed(
                &[press, PickGesture::Cancel, release],
                Some(view.view),
                SPACE
            ),
            (None, true),
        );
        assert_eq!(
            clicks.installed(&[press, release], Some(view.view), SPACE),
            (Some(view.view.viewport.center()), true),
        );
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
