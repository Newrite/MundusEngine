use bevy::{
    input::{ButtonState, mouse::MouseScrollUnit},
    prelude::*,
    window::{AppLifecycle, WindowEvent},
};
use bevy_egui::EguiContexts;

use crate::{
    Pilot,
    editor::{records::PlacementGesture, terrain::ViewportBrush, viewport_pick::viewport_sample},
    main_view::MainViewport,
    portal::FlightControls,
};

/// Input claimed by the primary Editor viewport in its latest egui pass.
#[derive(Resource, Default)]
pub(crate) struct CameraInput {
    pub(super) drag: Option<(NavigationDrag, Vec2)>,
    pub(super) controls: FlightControls,
    pub(super) frame: bool,
    pub(super) wheel: Option<(UVec2, f32)>,
    pub(super) brush: Vec<BrushGesture>,
    pub(super) reset_depth: bool,
    pub(crate) pick: Vec<PickGesture>,
    pub(crate) motion: Option<Transform>,
    pub(crate) toggle_portals: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PickGesture {
    Begin(Vec2),
    Release,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum BrushGesture {
    Press(UVec2),
    Move(UVec2),
    Release(UVec2),
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum NavigationDrag {
    Look,
    Orbit,
    Pan,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Owner {
    Ui,
    Select,
    AltSelect,
    Placement,
    Brush,
    Camera(NavigationDrag),
}

struct Capture {
    button: MouseButton,
    owner: Owner,
    start: Vec2,
    motion: Vec2,
    dragged: bool,
}

/// Travel is in logical window pixels so a HiDPI click tolerates the same hand motion.
const CLICK_TRAVEL: f32 = 4.;

#[derive(Default)]
pub(crate) struct Gestures {
    window: Option<Entity>,
    focused: bool,
    cursor: Option<Vec2>,
    popup: bool,
    capture: Option<Capture>,
    modifiers: ButtonInput<KeyCode>,
    keys: ButtonInput<KeyCode>,
}

struct Frame {
    window: Entity,
    focused: bool,
    cursor: Option<Vec2>,
    visible: bool,
    popup: bool,
    pointer_owned: bool,
    keyboard_owned: bool,
    brush: bool,
}

pub(crate) fn camera_input(
    viewport: MainViewport,
    mut events: MessageReader<WindowEvent>,
    mut contexts: EguiContexts,
    mut placement: PlacementGesture,
    mode: Res<crate::editor::mod_target::Mode>,
    brush: Res<ViewportBrush>,
    pilot: Res<Pilot>,
    tab: Res<super::Tab>,
    mut state: Local<Gestures>,
    mut input: ResMut<CameraInput>,
) -> Result {
    let (Some((entity, window)), Some(rect)) = (viewport.editor_window(), viewport.editor_rect())
    else {
        events.clear();
        *input = CameraInput::default();
        return Ok(());
    };
    let context = contexts.ctx_mut()?;
    let scale = window.scale_factor();
    let zoom = context.pixels_per_point() / scale;
    *input = state.frame(
        Frame {
            window: entity,
            focused: window.focused,
            cursor: window.cursor_position(),
            visible: tab.shows_world_view(),
            popup: context.any_popup_open() || mode.blocks_viewport(),
            pointer_owned: context.egui_is_using_pointer(),
            keyboard_owned: context.egui_wants_keyboard_input(),
            brush: *tab == super::Tab::Terrain && brush.intent(&pilot.space).is_some(),
        },
        events.read(),
        |logical| {
            (!super::over_overlay(context, zoom, logical))
                .then(|| viewport_sample(rect, scale, logical))
                .flatten()
        },
        |event| placement.apply(event, scale, context.pixels_per_point()),
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(in crate::editor) enum PlacementEvent {
    Press(Vec2),
    Move(Vec2),
    Release(Vec2),
    Cancel,
}

impl Gestures {
    fn frame<'a>(
        &mut self,
        frame: Frame,
        events: impl Iterator<Item = &'a WindowEvent>,
        pixel_at: impl Fn(Vec2) -> Option<UVec2>,
        mut placement: impl FnMut(PlacementEvent) -> bool,
    ) -> CameraInput {
        let mut output = CameraInput::default();
        if self.window != Some(frame.window) {
            self.cancel(&mut output, &mut placement);
            *self = Self {
                window: Some(frame.window),
                focused: frame.focused,
                cursor: frame.cursor,
                ..default()
            };
        }
        // A click that closes a popup still belongs to that popup during this pass.
        let blocked = self.popup || frame.popup || !frame.visible;
        self.popup = frame.popup;
        let inside = |point| (!blocked).then(|| pixel_at(point)).flatten();
        if blocked || !frame.focused {
            self.cancel(&mut output, &mut placement);
        }
        self.keys.clear();
        self.modifiers.clear();
        let keyboard_available = !blocked && !frame.keyboard_owned && !frame.pointer_owned;
        if !keyboard_available {
            self.keys.reset_all();
        }

        for event in events {
            match event {
                WindowEvent::WindowFocused(event)
                    if event.window == frame.window || event.focused =>
                {
                    self.focused = event.focused && event.window == frame.window;
                    if !self.focused {
                        self.cancel(&mut output, &mut placement);
                    }
                }
                WindowEvent::KeyboardFocusLost(_)
                | WindowEvent::AppLifecycle(AppLifecycle::WillSuspend | AppLifecycle::Suspended) => {
                    self.focused = false;
                    self.cancel(&mut output, &mut placement);
                }
                WindowEvent::WindowScaleFactorChanged(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.cancel(&mut output, &mut placement);
                }
                WindowEvent::WindowResized(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.cancel(&mut output, &mut placement);
                }
                WindowEvent::KeyboardInput(event) if event.window == frame.window => {
                    if event.state.is_pressed() && !event.repeat {
                        if event.key_code == KeyCode::Escape {
                            self.cancel(&mut output, &mut placement);
                        } else if self.focused {
                            self.modifiers.press(event.key_code);
                            if keyboard_available
                                && !self.command_modifier()
                                && self.flight_allowed()
                                && self.cursor.and_then(&inside).is_some()
                            {
                                self.keys.press(event.key_code);
                            }
                        }
                    } else if !event.state.is_pressed() {
                        self.modifiers.release(event.key_code);
                        self.keys.release(event.key_code);
                    }
                }
                WindowEvent::CursorMoved(event) if event.window == frame.window => {
                    self.cursor = Some(event.position);
                    if let Some(pixel) = inside(event.position) {
                        let Some(capture) = self.capture.as_mut() else {
                            continue;
                        };
                        if capture.owner == Owner::Brush {
                            output.brush.push(BrushGesture::Move(pixel));
                        }
                        if !capture.dragged
                            && capture.start.distance_squared(event.position) > CLICK_TRAVEL.powi(2)
                        {
                            capture.dragged = true;
                            if capture.owner == Owner::Select {
                                output.pick.push(PickGesture::Cancel);
                            }
                            output.flush_drag(capture);
                        }
                        if capture.dragged && capture.owner == Owner::Placement {
                            placement(PlacementEvent::Move(event.position));
                        }
                    } else {
                        self.cancel_pointer(&mut output, &mut placement);
                    }
                }
                WindowEvent::CursorLeft(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.cancel_pointer(&mut output, &mut placement);
                }
                WindowEvent::MouseButtonInput(event) if event.window == frame.window => {
                    match event.state {
                        ButtonState::Pressed => self.press(
                            event.button,
                            frame.pointer_owned || !self.focused,
                            &inside,
                            frame.brush,
                            &mut placement,
                            &mut output,
                        ),
                        ButtonState::Released => {
                            self.release(event.button, &inside, &mut placement, &mut output);
                        }
                    }
                }
                WindowEvent::MouseMotion(event) if self.focused && !blocked => {
                    if let Some(capture) = self.capture.as_mut()
                        && matches!(capture.owner, Owner::Camera(_) | Owner::AltSelect)
                    {
                        // Raw motion drives camera rotation after the logical cursor has
                        // crossed the threshold. Raw device counts vary with sensitivity.
                        capture.motion += event.delta;
                        if capture.dragged {
                            output.flush_drag(capture);
                        }
                    }
                }
                WindowEvent::MouseWheel(event) if event.window == frame.window => {
                    if self.focused
                        && !frame.pointer_owned
                        && self.capture.is_none()
                        && let Some(pixel) = self.cursor.and_then(&inside)
                    {
                        let amount = match event.unit {
                            MouseScrollUnit::Line => event.y,
                            MouseScrollUnit::Pixel => event.y / 40.,
                        };
                        if amount.is_finite() && amount != 0. {
                            output.pick.push(PickGesture::Cancel);
                            let amount = amount + output.wheel.map_or(0., |(_, sum)| sum);
                            output.wheel = Some((pixel, amount));
                        }
                    }
                }
                _ => {}
            }
        }

        self.focused = frame.focused;
        self.cursor = frame.cursor;
        if !self.focused || !keyboard_available || self.command_modifier() {
            self.keys.reset_all();
        }
        if self.cursor.and_then(&inside).is_none() || !self.flight_allowed() {
            self.keys.reset_all();
        }
        output.controls = FlightControls::from_keys(&self.keys);
        output.controls.fast = self
            .modifiers
            .any_pressed([KeyCode::ShiftLeft, KeyCode::ShiftRight]);
        output.frame = self.keys.just_pressed(KeyCode::KeyF);
        output
    }

    fn flight_allowed(&self) -> bool {
        self.capture
            .as_ref()
            .is_none_or(|capture| matches!(capture.owner, Owner::Camera(_)))
    }

    fn command_modifier(&self) -> bool {
        self.modifiers.any_pressed([
            KeyCode::ControlLeft,
            KeyCode::ControlRight,
            KeyCode::SuperLeft,
            KeyCode::SuperRight,
            KeyCode::AltLeft,
            KeyCode::AltRight,
        ])
    }

    fn press(
        &mut self,
        button: MouseButton,
        blocked: bool,
        inside: &impl Fn(Vec2) -> Option<UVec2>,
        brush: bool,
        placement: &mut impl FnMut(PlacementEvent) -> bool,
        output: &mut CameraInput,
    ) {
        if self.capture.is_some()
            || !matches!(
                button,
                MouseButton::Left | MouseButton::Middle | MouseButton::Right
            )
        {
            return;
        }
        output.pick.push(PickGesture::Cancel);
        output.reset_depth = true;
        output.wheel = None;
        let start = self.cursor.unwrap_or(Vec2::ZERO);
        let alt = self
            .modifiers
            .any_pressed([KeyCode::AltLeft, KeyCode::AltRight]);
        let shift = self
            .modifiers
            .any_pressed([KeyCode::ShiftLeft, KeyCode::ShiftRight]);
        let pixel = self.cursor.and_then(inside);
        let owner = if let Some(pixel) = pixel.filter(|_| !blocked) {
            match button {
                MouseButton::Middle | MouseButton::Right if shift => {
                    Owner::Camera(NavigationDrag::Pan)
                }
                MouseButton::Middle => Owner::Camera(NavigationDrag::Orbit),
                MouseButton::Right => Owner::Camera(NavigationDrag::Look),
                MouseButton::Left if alt => Owner::AltSelect,
                MouseButton::Left if brush => {
                    output.brush.push(BrushGesture::Press(pixel));
                    Owner::Brush
                }
                MouseButton::Left if placement(PlacementEvent::Press(start)) => Owner::Placement,
                MouseButton::Left => Owner::Select,
                _ => unreachable!("checked viewport buttons"),
            }
        } else {
            Owner::Ui
        };
        if !matches!(owner, Owner::Camera(_)) {
            self.keys.reset_all();
        }
        if matches!(owner, Owner::Select | Owner::AltSelect) {
            output.pick.push(PickGesture::Begin(start));
        }
        self.capture = Some(Capture {
            button,
            owner,
            start,
            motion: Vec2::ZERO,
            dragged: false,
        });
    }

    fn release(
        &mut self,
        button: MouseButton,
        inside: &impl Fn(Vec2) -> Option<UVec2>,
        placement: &mut impl FnMut(PlacementEvent) -> bool,
        output: &mut CameraInput,
    ) {
        let Some(capture) = self.capture.take_if(|capture| capture.button == button) else {
            return;
        };
        let point = self.cursor.zip(self.cursor.and_then(inside));
        match (capture.owner, point) {
            (Owner::Placement, Some((point, _))) if capture.dragged => {
                placement(PlacementEvent::Release(point));
            }
            (Owner::Placement, _) => {
                placement(PlacementEvent::Cancel);
            }
            (Owner::Select | Owner::AltSelect, Some(_)) if !capture.dragged => {
                output.pick.push(PickGesture::Release);
            }
            (Owner::Select | Owner::AltSelect, _) => output.pick.push(PickGesture::Cancel),
            (Owner::Brush, Some((_, pixel))) => output.brush.push(BrushGesture::Release(pixel)),
            (Owner::Brush, None) => output.brush.push(BrushGesture::Cancel),
            _ => {}
        }
    }

    fn cancel_pointer(
        &mut self,
        output: &mut CameraInput,
        placement: &mut impl FnMut(PlacementEvent) -> bool,
    ) {
        self.keys.reset_all();
        if let Some(capture) = self.capture.as_mut()
            && capture.owner != Owner::Ui
        {
            match capture.owner {
                Owner::Placement => {
                    placement(PlacementEvent::Cancel);
                }
                Owner::Brush => output.brush.push(BrushGesture::Cancel),
                _ => {}
            }
            capture.owner = Owner::Ui;
            output.pick.push(PickGesture::Cancel);
            output.reset_depth = true;
            output.drag = None;
        }
    }

    fn cancel(
        &mut self,
        output: &mut CameraInput,
        placement: &mut impl FnMut(PlacementEvent) -> bool,
    ) {
        self.cancel_pointer(output, placement);
        self.capture = None;
        self.modifiers.reset_all();
        output.pick.push(PickGesture::Cancel);
        output.reset_depth = true;
        output.drag = None;
        output.wheel = None;
    }
}

impl CameraInput {
    fn flush_drag(&mut self, capture: &mut Capture) {
        let mode = match capture.owner {
            Owner::Camera(mode) => mode,
            Owner::AltSelect => {
                self.pick.push(PickGesture::Cancel);
                capture.owner = Owner::Camera(NavigationDrag::Orbit);
                NavigationDrag::Orbit
            }
            _ => return,
        };
        let motion = std::mem::take(&mut capture.motion);
        if motion == Vec2::ZERO {
            return;
        }
        let motion = self
            .drag
            .filter(|(previous, _)| *previous == mode)
            .map_or(motion, |(_, delta)| delta + motion);
        self.drag = Some((mode, motion));
    }
}

#[cfg(test)]
mod tests;
