use super::*;
use bevy::{
    input::{
        keyboard::{Key, KeyboardInput},
        mouse::{MouseButtonInput, MouseMotion},
    },
    window::{CursorMoved, WindowFocused},
};

const WORLD: Vec2 = Vec2::new(720., 160.);
const PANEL: Vec2 = Vec2::new(1150., 160.);

struct Fixture {
    state: Gestures,
    frame: Frame,
    placement: Vec<PlacementEvent>,
    hit_handle: bool,
}

impl Fixture {
    fn new() -> Self {
        let mut world = World::new();
        let mut fixture = Self {
            state: Gestures::default(),
            frame: Frame {
                window: world.spawn_empty().id(),
                focused: true,
                cursor: Some(WORLD),
                visible: true,
                popup: false,
                pointer_owned: false,
                keyboard_owned: false,
                brush: false,
            },
            placement: Vec::new(),
            hit_handle: false,
        };
        fixture.send([]);
        fixture
    }

    fn send<const N: usize>(&mut self, events: [WindowEvent; N]) -> CameraInput {
        if let Some(position) = events.iter().rev().find_map(|event| match event {
            WindowEvent::CursorMoved(event) => Some(event.position),
            _ => None,
        }) {
            self.frame.cursor = Some(position);
        }
        let output = self.state.frame(
            Frame { ..self.frame },
            events.iter(),
            |point| (point.x < 1050. && point.y >= 70.).then_some(point.as_uvec2()),
            |event| {
                self.placement.push(event);
                self.hit_handle
            },
        );
        output
    }

    fn cursor(&self, position: Vec2) -> WindowEvent {
        CursorMoved {
            window: self.frame.window,
            position,
            delta: None,
        }
        .into()
    }

    fn button(&self, button: MouseButton, state: ButtonState) -> WindowEvent {
        MouseButtonInput {
            window: self.frame.window,
            button,
            state,
        }
        .into()
    }

    fn press(&self, button: MouseButton) -> WindowEvent {
        self.button(button, ButtonState::Pressed)
    }

    fn release(&self, button: MouseButton) -> WindowEvent {
        self.button(button, ButtonState::Released)
    }

    fn key(&self, key_code: KeyCode, state: ButtonState, repeat: bool) -> WindowEvent {
        KeyboardInput {
            window: self.frame.window,
            key_code,
            logical_key: Key::Character("x".into()),
            state,
            text: None,
            repeat,
        }
        .into()
    }

    fn down(&self, key_code: KeyCode) -> WindowEvent {
        self.key(key_code, ButtonState::Pressed, false)
    }
}

fn raw(delta: Vec2) -> WindowEvent {
    MouseMotion { delta }.into()
}

#[test]
fn left_and_alt_short_click_select_but_alt_drag_orbits() {
    let mut fixture = Fixture::new();
    let left = MouseButton::Left;
    let click = fixture.send([
        fixture.press(left),
        raw(Vec2::new(8., 0.)),
        fixture.cursor(WORLD + Vec2::new(3., 0.)),
        fixture.release(left),
    ]);
    assert_eq!(
        click.pick,
        [
            PickGesture::Cancel,
            PickGesture::Begin(WORLD),
            PickGesture::Release
        ]
    );
    assert!(click.drag.is_none());

    let alt = fixture.down(KeyCode::AltLeft);
    let compat = fixture.send([
        fixture.cursor(WORLD),
        alt,
        fixture.press(left),
        raw(Vec2::new(8., 0.)),
        fixture.cursor(WORLD + Vec2::new(3., 0.)),
        fixture.release(left),
    ]);
    assert_eq!(compat.pick, click.pick);
    assert!(compat.drag.is_none());

    let delta = Vec2::new(20., 4.);
    let orbit = fixture.send([
        fixture.cursor(WORLD),
        fixture.press(left),
        raw(delta),
        fixture.cursor(WORLD + delta),
        fixture.release(left),
    ]);
    assert_eq!(
        orbit.pick,
        [
            PickGesture::Cancel,
            PickGesture::Begin(WORLD),
            PickGesture::Cancel
        ]
    );
    assert_eq!(orbit.drag, Some((NavigationDrag::Orbit, delta)));

    let release_alt = fixture.key(KeyCode::AltLeft, ButtonState::Released, false);
    let dragged_back = fixture.send([
        release_alt,
        fixture.press(left),
        fixture.cursor(WORLD + Vec2::new(20., 0.)),
        fixture.cursor(WORLD),
        fixture.release(left),
    ]);
    assert!(!dragged_back.pick.contains(&PickGesture::Release));
    assert!(dragged_back.drag.is_none());
}

#[test]
fn camera_uses_press_order_and_ignores_chorded_buttons() {
    let mut fixture = Fixture::new();
    let right = MouseButton::Right;
    let middle = MouseButton::Middle;
    let delta = Vec2::new(20., 4.);
    let ui = fixture.send([
        fixture.cursor(PANEL),
        fixture.press(right),
        fixture.cursor(WORLD),
        raw(delta),
        fixture.press(middle),
        raw(delta),
        fixture.release(right),
        fixture.release(middle),
    ]);
    assert!(ui.drag.is_none());

    let look = fixture.send([
        raw(Vec2::splat(900.)),
        fixture.press(right),
        raw(delta),
        fixture.cursor(WORLD + delta),
        fixture.press(middle),
        fixture.release(right),
        fixture.release(middle),
    ]);
    assert_eq!(look.drag, Some((NavigationDrag::Look, delta)));
    let orbit = fixture.send([
        fixture.cursor(WORLD),
        fixture.press(middle),
        raw(delta),
        fixture.cursor(WORLD + delta),
        fixture.release(middle),
    ]);
    assert_eq!(orbit.drag, Some((NavigationDrag::Orbit, delta)));
    let chord = fixture.send([
        fixture.cursor(WORLD),
        fixture.press(right),
        raw(delta),
        fixture.cursor(WORLD + delta),
        fixture.down(KeyCode::KeyW),
    ]);
    assert_eq!(chord.drag, Some((NavigationDrag::Look, delta)));
    assert_eq!(chord.controls.local, Vec3::NEG_Z);
    fixture.send([fixture.release(right)]);

    let pan = fixture.send([
        fixture.cursor(WORLD),
        fixture.down(KeyCode::ShiftRight),
        fixture.press(middle),
        raw(delta),
        fixture.cursor(WORLD + delta),
        fixture.release(middle),
    ]);
    assert_eq!(pan.drag, Some((NavigationDrag::Pan, delta)));
    assert!(pan.controls.fast);
}

#[test]
fn handle_and_armed_brush_own_their_entire_gesture() {
    let mut fixture = Fixture::new();
    let left = MouseButton::Left;
    fixture.hit_handle = true;
    let end = WORLD + Vec2::X * 30.;
    let placement = fixture.send([
        fixture.press(left),
        fixture.cursor(end),
        fixture.press(MouseButton::Right),
        raw(Vec2::splat(30.)),
        fixture.release(left),
        fixture.release(MouseButton::Right),
    ]);
    assert!(matches!(
        fixture.placement.as_slice(),
        [
            PlacementEvent::Press(_),
            PlacementEvent::Move(_),
            PlacementEvent::Release(_)
        ]
    ));
    assert_eq!(placement.pick, [PickGesture::Cancel]);
    assert!(placement.drag.is_none());

    fixture.placement.clear();
    fixture.frame.brush = true;
    let brush = fixture.send([
        fixture.press(left),
        fixture.cursor(WORLD),
        fixture.release(left),
    ]);
    let pixel = WORLD.as_uvec2();
    assert_eq!(
        brush.brush,
        [
            BrushGesture::Press(end.as_uvec2()),
            BrushGesture::Move(pixel),
            BrushGesture::Release(pixel)
        ]
    );
    assert_eq!(brush.pick, [PickGesture::Cancel]);
    assert!(fixture.placement.is_empty());
}

#[test]
fn outside_escape_and_focus_loss_cancel_the_placement_without_release() {
    let mut fixture = Fixture::new();
    fixture.hit_handle = true;
    let left = MouseButton::Left;
    let escape = fixture.down(KeyCode::Escape);
    let lost = WindowEvent::from(WindowFocused {
        window: fixture.frame.window,
        focused: false,
    });
    for cancel in [fixture.cursor(PANEL), escape, lost] {
        fixture.send([fixture.cursor(WORLD), fixture.press(left), cancel]);
        fixture.send([fixture.cursor(WORLD), fixture.release(left)]);
        assert!(matches!(
            fixture.placement.as_slice(),
            [PlacementEvent::Press(_), PlacementEvent::Cancel]
        ));
        fixture.placement.clear();
    }
}

#[test]
fn keyboard_follows_hover_and_drops_keys_through_text_popup_and_focus_transfer() {
    let mut fixture = Fixture::new();
    let w = KeyCode::KeyW;
    let release = fixture.key(w, ButtonState::Released, false);
    let repeat = fixture.key(w, ButtonState::Pressed, true);

    assert_eq!(fixture.send([fixture.down(w)]).controls.local, Vec3::NEG_Z);
    fixture.frame.keyboard_owned = true;
    assert_eq!(fixture.send([]).controls.local, Vec3::ZERO);
    fixture.frame.keyboard_owned = false;
    assert_eq!(fixture.send([repeat.clone()]).controls.local, Vec3::ZERO);
    fixture.send([release.clone()]);

    assert_eq!(fixture.send([fixture.down(w)]).controls.local, Vec3::NEG_Z);
    fixture.frame.popup = true;
    assert_eq!(fixture.send([]).controls.local, Vec3::ZERO);
    fixture.frame.popup = false;
    assert_eq!(fixture.send([fixture.down(w)]).controls.local, Vec3::ZERO);
    fixture.send([release.clone()]);

    assert_eq!(fixture.send([fixture.down(w)]).controls.local, Vec3::NEG_Z);
    let detached = Entity::from_raw_u32(56).unwrap();
    let focus = |window, focused| WindowEvent::from(WindowFocused { window, focused });
    fixture.frame.focused = false;
    assert_eq!(
        fixture.send([focus(detached, true)]).controls.local,
        Vec3::ZERO
    );
    fixture.frame.focused = true;
    assert_eq!(
        fixture
            .send([focus(fixture.frame.window, true), repeat])
            .controls
            .local,
        Vec3::ZERO
    );

    assert_eq!(
        fixture
            .send([fixture.cursor(PANEL), fixture.down(w)])
            .controls
            .local,
        Vec3::ZERO
    );
    assert_eq!(
        fixture.send([fixture.cursor(WORLD)]).controls.local,
        Vec3::ZERO
    );
    assert_eq!(
        fixture.send([release, fixture.down(w)]).controls.local,
        Vec3::NEG_Z
    );
}
