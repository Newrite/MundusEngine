use super::*;
use bevy::{
    input::{
        ButtonState,
        keyboard::{Key, KeyboardInput},
        mouse::MouseButtonInput,
    },
    window::{CursorLeft, CursorMoved, WindowFocused},
};

const CENTER: Vec2 = Vec2::new(100., 100.);

struct Gesture {
    clicks: ViewportClicks<u32>,
    window: Entity,
    view: View<u32>,
    view_ready: bool,
    space: &'static str,
    gui: GuiPointer,
}

impl Gesture {
    fn new() -> Self {
        let window = Entity::from_raw_u32(1).unwrap();
        Self {
            clicks: ViewportClicks::default(),
            window,
            view: View {
                scene: 1,
                camera: Entity::from_raw_u32(2).unwrap(),
                transform: GlobalTransform::IDENTITY,
                clip_from_view: Mat4::IDENTITY,
                viewport: Rect::from_corners(Vec2::splat(50.), Vec2::splat(500.)),
                near: 0.1,
                far: 100.,
                scale_factor: 1.,
                crossings: 0,
            },
            view_ready: true,
            space: "courtyard",
            gui: GuiPointer::default(),
        }
    }

    fn frame(&mut self, events: &[WindowEvent]) -> Vec<(Vec2, u32)> {
        let mut picks = Vec::new();
        let cursor = events
            .iter()
            .rev()
            .find_map(|event| match event {
                WindowEvent::CursorMoved(event) => Some(event.position),
                _ => None,
            })
            .or(self.clicks.cursor);
        self.clicks.frame(
            Frame {
                window: self.window,
                focused: true,
                cursor,
                view: self.view_ready.then_some(self.view),
                space: self.space,
                gui: self.gui,
            },
            events.iter(),
            |pos| pos.x >= 200. && pos.x <= 250.,
            |position, scene| picks.push((position, scene)),
        );
        picks
    }

    #[track_caller]
    fn expect_no_pick(&mut self, events: &[WindowEvent]) {
        let picks = self.frame(events);
        assert!(picks.is_empty(), "unexpected picks: {picks:?}");
    }

    fn alt(&self, state: ButtonState) -> WindowEvent {
        WindowEvent::KeyboardInput(KeyboardInput {
            window: self.window,
            key_code: KeyCode::AltLeft,
            logical_key: Key::Alt,
            state,
            text: None,
            repeat: false,
        })
    }

    fn button(&self, button: MouseButton, state: ButtonState) -> WindowEvent {
        WindowEvent::MouseButtonInput(MouseButtonInput {
            window: self.window,
            button,
            state,
        })
    }

    fn down(&self) -> WindowEvent {
        self.button(MouseButton::Left, ButtonState::Pressed)
    }

    fn up(&self) -> WindowEvent {
        self.button(MouseButton::Left, ButtonState::Released)
    }

    fn moved(&self, pos: Vec2) -> WindowEvent {
        WindowEvent::CursorMoved(CursorMoved {
            window: self.window,
            position: pos,
            delta: None,
        })
    }

    fn press(&mut self) {
        self.expect_no_pick(&[
            self.alt(ButtonState::Pressed),
            self.moved(CENTER),
            self.down(),
        ]);
    }
}

#[test]
fn alt_click_uses_press_position_and_accepts_same_frame_events() {
    let mut gesture = Gesture::new();
    assert_eq!(
        gesture.frame(&[
            gesture.moved(CENTER),
            gesture.alt(ButtonState::Pressed),
            gesture.down(),
            gesture.moved(CENTER + Vec2::X),
            gesture.up(),
            gesture.alt(ButtonState::Released),
        ]),
        [(CENTER, 1)]
    );
    gesture.expect_no_pick(&[gesture.down(), gesture.up()]);
    gesture.press();
    assert_eq!(gesture.frame(&[gesture.up()]), [(CENTER, 1)]);
}

#[test]
fn viewport_click_completes_before_later_panel_hover_in_the_same_batch() {
    let panel_cursor = Vec2::new(210., 100.);
    let mut context = EguiContext::default();
    let ctx = context.get_mut();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500., 500.));
    for _ in 0..3 {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(egui::pos2(
                    panel_cursor.x,
                    panel_cursor.y,
                ))],
                ..Default::default()
            },
            |ui| {
                egui::Area::new(egui::Id::new("panel"))
                    .fixed_pos(egui::pos2(200., 90.))
                    .show(ui.ctx(), |ui| {
                        ui.allocate_space(egui::vec2(50., 30.));
                    });
            },
        );
        output.textures_delta.clear();
    }

    let mut app = App::new();
    app.init_resource::<EguiWantsInput>()
        .add_systems(Update, bevy_egui::input::write_egui_wants_input_system);
    app.world_mut().spawn(context);
    app.update();
    let gui = app.world().resource::<EguiWantsInput>();
    assert!(gui.is_pointer_over_area());

    let mut gesture = Gesture::new();
    gesture.gui = GuiPointer::from(gui);
    assert_eq!(
        gesture.frame(&[
            gesture.moved(CENTER),
            gesture.alt(ButtonState::Pressed),
            gesture.down(),
            gesture.up(),
            gesture.moved(panel_cursor),
        ]),
        [(CENTER, 1)]
    );
}

#[test]
fn dragging_away_and_back_or_releasing_alt_cancels_the_click() {
    let mut gesture = Gesture::new();
    gesture.press();
    gesture.expect_no_pick(&[
        gesture.moved(CENTER + Vec2::X * 12.),
        gesture.moved(CENTER),
        gesture.up(),
    ]);
    gesture.press();
    gesture.expect_no_pick(&[
        gesture.alt(ButtonState::Released),
        gesture.alt(ButtonState::Pressed),
        gesture.up(),
    ]);
}

#[test]
fn pointer_ownership_includes_popup_dismissal_panel_capture_and_viewport_bounds() {
    let mut gesture = Gesture::new();
    gesture.gui.popup_open = true;
    gesture.expect_no_pick(&[]);
    gesture.gui.popup_open = false;
    gesture.expect_no_pick(&[
        gesture.alt(ButtonState::Pressed),
        gesture.moved(CENTER),
        gesture.down(),
        gesture.up(),
    ]);
    assert_eq!(
        gesture.frame(&[gesture.down(), gesture.up()]),
        [(CENTER, 1)]
    );

    gesture.expect_no_pick(&[
        gesture.moved(Vec2::new(200., 100.)),
        gesture.down(),
        gesture.moved(Vec2::new(199., 100.)),
        gesture.up(),
    ]);
    gesture.expect_no_pick(&[
        gesture.moved(Vec2::new(49., 100.)),
        gesture.down(),
        gesture.moved(Vec2::new(50., 100.)),
        gesture.up(),
    ]);
    gesture.press();
    gesture.gui.captured = true;
    gesture.expect_no_pick(&[gesture.up()]);
}

#[test]
fn right_look_cursor_exit_and_focus_loss_cancel_the_click() {
    let mut gesture = Gesture::new();
    gesture.press();
    gesture.expect_no_pick(&[
        gesture.button(MouseButton::Right, ButtonState::Pressed),
        gesture.button(MouseButton::Right, ButtonState::Released),
        gesture.up(),
    ]);

    gesture.press();
    gesture.expect_no_pick(&[
        WindowEvent::CursorLeft(CursorLeft {
            window: gesture.window,
        }),
        gesture.moved(CENTER),
        gesture.up(),
    ]);

    gesture.press();
    gesture.expect_no_pick(&[
        WindowEvent::WindowFocused(WindowFocused {
            window: gesture.window,
            focused: false,
        }),
        WindowEvent::WindowFocused(WindowFocused {
            window: gesture.window,
            focused: true,
        }),
        gesture.up(),
    ]);
    gesture.expect_no_pick(&[gesture.down(), gesture.up()]);
}

#[test]
fn changed_scene_space_camera_or_viewport_cancels_the_click() {
    let mut gesture = Gesture::new();
    gesture.press();
    gesture.view.scene = 2;
    gesture.expect_no_pick(&[gesture.up()]);
    gesture.press();
    gesture.view_ready = false;
    gesture.expect_no_pick(&[]);
    gesture.view_ready = true;
    gesture.expect_no_pick(&[gesture.up()]);
    gesture.press();
    gesture.space = "observatory";
    gesture.expect_no_pick(&[gesture.up()]);
    gesture.press();
    gesture.view.transform = GlobalTransform::from_translation(Vec3::X);
    gesture.expect_no_pick(&[gesture.up()]);
    gesture.press();
    gesture.view.viewport.max = Vec2::splat(450.);
    gesture.expect_no_pick(&[gesture.up()]);
    gesture.press();
    assert_eq!(gesture.frame(&[gesture.up()]), [(CENTER, 2)]);
}

#[test]
fn far_plane_distance_accounts_for_near_plane_and_oblique_rays() {
    assert_eq!(
        far_plane_distance(1., 11., Dir3::NEG_Z, Dir3::NEG_Z),
        Some(10.)
    );
    let angled = Dir3::new(Vec3::new(3., 0., -4.)).unwrap();
    assert_eq!(far_plane_distance(1., 11., angled, Dir3::NEG_Z), Some(12.5));
    assert_eq!(far_plane_distance(1., 11., Dir3::X, Dir3::NEG_Z), None);
    assert_eq!(far_plane_distance(1., 11., Dir3::Z, Dir3::NEG_Z), None);
}
