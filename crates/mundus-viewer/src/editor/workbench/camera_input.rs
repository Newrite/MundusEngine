use bevy::{
    input::ButtonState,
    prelude::*,
    window::{AppLifecycle, WindowEvent},
};
use bevy_egui::{EguiContext, EguiZoomFactor, PrimaryEguiContext, input::EguiWantsInput};

use crate::{
    editor::{records::Workspace, viewport_pick::viewport_sample},
    main_view::MainViewport,
};

/// The input owned by the installed world viewport this update.
#[derive(Resource, Default)]
pub(crate) struct CameraInput {
    pub(crate) look_delta: Vec2,
    pub(crate) keyboard: bool,
}

pub(crate) fn camera_input(
    viewport: MainViewport,
    mut events: MessageReader<WindowEvent>,
    mut ui: Query<(&mut EguiContext, &EguiZoomFactor), With<PrimaryEguiContext>>,
    gui: Res<EguiWantsInput>,
    workspace: Res<Workspace>,
    tab: Option<Res<super::Tab>>,
    mut state: Local<LookGesture>,
    mut input: ResMut<CameraInput>,
) {
    if tab.as_deref().is_some_and(|tab| !tab.shows_world_view()) {
        events.clear();
        *state = LookGesture::default();
        *input = CameraInput::default();
        return;
    }
    let (Some((entity, window)), Some(rect)) = (viewport.editor_window(), viewport.editor_rect())
    else {
        events.clear();
        *state = LookGesture::default();
        *input = CameraInput::default();
        return;
    };
    let mut ui = ui.single_mut().ok();
    let ui = ui.as_mut().map(|(context, zoom)| {
        (
            &*context.bypass_change_detection().get_mut(),
            zoom.zoom_factor,
        )
    });
    let input_owned =
        gui.is_using_pointer() || gui.is_popup_open() || workspace.placement_pointer_captured();
    *input = state.frame(
        Frame {
            window: entity,
            focused: window.focused,
            cursor: window.cursor_position(),
            input_owned,
        },
        events.read(),
        |logical| {
            viewport_sample(rect, window.scale_factor(), logical).is_some()
                && !ui.is_some_and(|(context, zoom)| super::over_overlay(context, zoom, logical))
        },
    );
}

pub(crate) struct LookGesture {
    window: Option<Entity>,
    focused: bool,
    cursor: Option<Vec2>,
    keyboard: bool,
    looking: bool,
}

impl Default for LookGesture {
    fn default() -> Self {
        Self {
            window: None,
            focused: false,
            cursor: None,
            keyboard: true,
            looking: false,
        }
    }
}

struct Frame {
    window: Entity,
    focused: bool,
    cursor: Option<Vec2>,
    input_owned: bool,
}

impl LookGesture {
    fn frame<'a>(
        &mut self,
        frame: Frame,
        events: impl Iterator<Item = &'a WindowEvent>,
        inside: impl Fn(Vec2) -> bool,
    ) -> CameraInput {
        if self.window != Some(frame.window) {
            *self = Self {
                window: Some(frame.window),
                focused: frame.focused,
                ..Self::default()
            };
        }
        let mut look_delta = Vec2::ZERO;
        let eligible = |cursor: Option<Vec2>| !frame.input_owned && cursor.is_some_and(&inside);
        if !eligible(self.cursor) {
            self.looking = false;
        }
        // Bevy's combined window stream contains the raw device motion in the
        // same order as cursor and button events. The final window position is
        // only a starting point for the next update.
        for event in events {
            match event {
                WindowEvent::CursorMoved(event) if event.window == frame.window => {
                    self.cursor = Some(event.position);
                    if !eligible(self.cursor) {
                        self.looking = false;
                    }
                }
                WindowEvent::CursorLeft(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.looking = false;
                }
                WindowEvent::WindowFocused(event) if event.window == frame.window => {
                    self.focused = event.focused;
                    if !event.focused {
                        self.looking = false;
                        look_delta = Vec2::ZERO;
                    }
                }
                WindowEvent::KeyboardFocusLost(_)
                | WindowEvent::AppLifecycle(AppLifecycle::WillSuspend | AppLifecycle::Suspended) => {
                    self.focused = false;
                    self.looking = false;
                    look_delta = Vec2::ZERO;
                }
                WindowEvent::WindowScaleFactorChanged(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.looking = false;
                    look_delta = Vec2::ZERO;
                }
                WindowEvent::WindowResized(event) if event.window == frame.window => {
                    self.cursor = None;
                    self.looking = false;
                    look_delta = Vec2::ZERO;
                }
                WindowEvent::MouseButtonInput(event) if event.window == frame.window => {
                    if event.state == ButtonState::Pressed {
                        self.keyboard = self.focused && eligible(self.cursor);
                        if event.button == MouseButton::Right {
                            self.looking = self.keyboard;
                        }
                    } else if event.button == MouseButton::Right {
                        self.looking = false;
                    }
                }
                WindowEvent::MouseMotion(event) if self.looking => look_delta += event.delta,
                _ => {}
            }
        }
        self.focused = frame.focused;
        self.cursor = frame.cursor;
        if !frame.focused {
            self.looking = false;
            look_delta = Vec2::ZERO;
        }
        CameraInput {
            look_delta,
            keyboard: self.focused && self.keyboard,
        }
    }
}

#[cfg(test)]
mod tests {
    use bevy::{
        input::mouse::{MouseButtonInput, MouseMotion},
        window::{CursorMoved, WindowFocused},
    };

    use super::*;
    use crate::{Pilot, portal};
    use bevy::{ecs::system::RunSystemOnce, input::mouse::AccumulatedMouseMotion};
    use mundus_world::Pose;

    const PANEL: Vec2 = Vec2::new(1150., 160.);
    const WORLD: Vec2 = Vec2::new(800., 160.);

    fn frame(window: Entity, cursor: Vec2) -> Frame {
        Frame {
            window,
            focused: true,
            cursor: Some(cursor),
            input_owned: false,
        }
    }

    fn inside(point: Vec2) -> bool {
        point.x < 1050. && point.y >= 70.
    }

    fn cursor(window: Entity, position: Vec2) -> WindowEvent {
        CursorMoved {
            window,
            position,
            delta: None,
        }
        .into()
    }

    fn press(window: Entity) -> WindowEvent {
        MouseButtonInput {
            window,
            button: MouseButton::Right,
            state: ButtonState::Pressed,
        }
        .into()
    }

    fn raw(delta: Vec2) -> WindowEvent {
        MouseMotion { delta }.into()
    }

    fn fly_rotation(input: CameraInput) -> Quat {
        let mut world = World::new();
        world.insert_resource(input);
        world.insert_resource(Pilot {
            space: "courtyard".into(),
            pose: Pose::IDENTITY,
            open: true,
            crossings: 0,
            blocked: 0,
        });
        world.init_resource::<Time>();
        world.init_resource::<ButtonInput<KeyCode>>();
        world.init_resource::<ButtonInput<MouseButton>>();
        world.init_resource::<AccumulatedMouseMotion>();
        world.init_resource::<portal::Motion>();
        world.run_system_once(portal::fly).unwrap();
        world.resource::<portal::Motion>().0.unwrap().rotation
    }

    #[test]
    fn right_press_owns_only_motion_after_it_at_the_actual_press_position() {
        let window = Entity::PLACEHOLDER;
        let mut gesture = LookGesture::default();
        gesture.frame(frame(window, PANEL), [].iter(), inside);
        let before = raw(Vec2::splat(200.));
        let after = raw(Vec2::new(15., 0.));
        let ui_press = [
            before.clone(),
            press(window),
            cursor(window, WORLD),
            after.clone(),
        ];
        let result = gesture.frame(frame(window, WORLD), ui_press.iter(), inside);
        assert_eq!(result.look_delta, Vec2::ZERO);
        assert!(!result.keyboard);
        assert_eq!(fly_rotation(result), Quat::IDENTITY);
        assert_eq!(
            gesture
                .frame(frame(window, WORLD), [after.clone()].iter(), inside)
                .look_delta,
            Vec2::ZERO
        );

        let mut gesture = LookGesture::default();
        gesture.frame(frame(window, PANEL), [].iter(), inside);
        let world_press = [before, cursor(window, WORLD), press(window), after];
        let result = gesture.frame(frame(window, WORLD), world_press.iter(), inside);
        assert_eq!(result.look_delta, Vec2::new(15., 0.));
        assert!(result.keyboard);
        let expected = Quat::from_rotation_y(-0.045);
        assert!(fly_rotation(result).abs_diff_eq(expected, 1e-6));
    }

    #[test]
    fn capture_drops_on_an_overlay_boundary_and_focus_loss() {
        let window = Entity::PLACEHOLDER;
        let mut gesture = LookGesture::default();
        let drag = raw(Vec2::ONE);
        let start = [cursor(window, WORLD), press(window), drag.clone()];
        assert_eq!(
            gesture
                .frame(frame(window, WORLD), start.iter(), inside)
                .look_delta,
            Vec2::ONE
        );
        let cross = [cursor(window, PANEL), cursor(window, WORLD), drag.clone()];
        assert_eq!(
            gesture
                .frame(frame(window, WORLD), cross.iter(), inside)
                .look_delta,
            Vec2::ZERO
        );
        let mut overlay = frame(window, WORLD);
        overlay.input_owned = true;
        assert_eq!(
            gesture.frame(overlay, start.iter(), inside).look_delta,
            Vec2::ZERO
        );
        let reset = [
            press(window),
            drag,
            WindowFocused {
                window,
                focused: false,
            }
            .into(),
        ];
        let mut lost = frame(window, WORLD);
        lost.focused = false;
        let result = gesture.frame(lost, reset.iter(), inside);
        assert_eq!(result.look_delta, Vec2::ZERO);
        assert!(!result.keyboard);
    }
}
