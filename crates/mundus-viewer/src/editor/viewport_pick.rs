use bevy::{
    camera::RenderTarget,
    ecs::query::QueryData,
    input::ButtonState,
    prelude::*,
    window::{AppLifecycle, PrimaryWindow, WindowEvent, WindowRef},
};
use bevy_egui::{EguiContext, EguiZoomFactor, egui, input::EguiWantsInput};

use crate::{
    Pilot,
    render::MainEye,
    stream::{PlacementPickContext, Stream},
};

use super::Editor;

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
}

struct Press<C> {
    position: Vec2,
    space: String,
    view: View<C>,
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
    ) {
        if self.window != Some(frame.window) {
            *self = Self {
                window: Some(frame.window),
                focused: frame.focused,
                ..Self::default()
            };
        }

        // An outside click may already have closed a popup in this egui pass.
        let popup_owned = self.popup_open || frame.gui.popup_open;
        self.popup_open = frame.gui.popup_open;
        let view = frame
            .view
            .filter(|_| frame.focused && !popup_owned && !frame.gui.captured);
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
                    }
                }
                WindowEvent::KeyboardFocusLost(_)
                | WindowEvent::AppLifecycle(AppLifecycle::WillSuspend | AppLifecycle::Suspended) => {
                    self.focused = false;
                    self.cancel_input();
                }
                WindowEvent::WindowResized(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.press = None;
                }
                WindowEvent::WindowScaleFactorChanged(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.press = None;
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
                            }
                        }
                        (MouseButton::Left, ButtonState::Pressed) => {
                            self.press = None;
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
                                pick(press.position, press.view.scene);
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
) {
    let Ok((window_entity, window)) = primary.single() else {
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
        Some(View {
            scene: stream.placement_pick_context(&pilot.space, eye.entity)?,
            camera: eye.entity,
            transform: *eye.transform,
            clip_from_view: eye.camera.clip_from_view(),
            viewport,
            near: projection.near,
            far: projection.far,
            scale_factor: window.scale_factor(),
            crossings: pilot.crossings,
        })
    });
    let main = main.as_mut().map(|eye| {
        let context: &egui::Context = eye.gui.bypass_change_detection().get_mut();
        (eye.camera, eye.transform, context, eye.zoom.zoom_factor)
    });
    clicks.frame(
        Frame {
            window: window_entity,
            focused: window.focused,
            cursor: window.cursor_position(),
            view,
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
        |position, scene| {
            let Some((camera, transform, _, _)) = main else {
                return;
            };
            let Some(view) = view else {
                return;
            };
            let Ok(ray) = camera.viewport_to_world(transform, position) else {
                return;
            };
            let Some(max_distance) =
                far_plane_distance(view.near, view.far, ray.direction, transform.forward())
            else {
                return;
            };
            if let Some(ordinal) = stream.pick_placement(&pilot.space, scene, ray, max_distance) {
                editor.select_placement(&pilot.space, ordinal);
            }
        },
    );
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
