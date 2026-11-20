use std::{
    collections::VecDeque,
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bevy::{
    input::{
        ButtonState, InputSystems,
        keyboard::{Key, KeyboardInput},
        mouse::{MouseButtonInput, MouseScrollUnit, MouseWheel},
        touch::TouchPhase,
    },
    prelude::*,
    render::view::screenshot::{Screenshot, ScreenshotCaptured},
    window::{CursorMoved, InternalWindowState, PrimaryWindow, WindowEvent},
};
use bevy_egui::{EguiFullOutput, EguiInputSet, EguiPostUpdateSet, PrimaryEguiContext, egui};

use crate::{Pilot, render::MainEye, stream::Stream};

const WEST: Vec2 = Vec2::new(619., 682.);
const MISS: Vec2 = Vec2::new(1120., 280.);
const POSE: Vec3 = Vec3::new(0., 1.7, 8.);
const DEADLINE: Duration = Duration::from_secs(35);

pub(super) fn install(app: &mut App, layer: &Path) -> std::io::Result<()> {
    let Some(root) = std::env::var_os("MUNDUS_VIEWPORT_PICK_PROOF") else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let layer = layer.join(mundus_world::USER_LAYER_KEY);
    let screenshot = root.join("viewport-picked-and-saved.png");
    if !root.is_absolute() || !root.is_dir() || layer.exists() || screenshot.exists() {
        return Err(std::io::Error::other(
            "proof needs a fresh named run and user layer",
        ));
    }
    app.insert_resource(Proof {
        stage: Stage::Ready,
        next: VecDeque::new(),
        settle_frames: 0,
        frame: 0,
        scrolled: false,
        cursor: None,
        native_window_state: None,
        started: Instant::now(),
        layer,
        screenshot,
    })
    .add_systems(
        PreUpdate,
        feed.before(InputSystems).before(EguiInputSet::InitReading),
    )
    .add_systems(
        PostUpdate,
        (
            observe
                .after(EguiPostUpdateSet::EndPass)
                .before(EguiPostUpdateSet::ProcessOutput),
            restore_window_cursor.after(crate::editor::viewport_pick::pick),
        ),
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Ready,
    Plain,
    Pick,
    Panel,
    Miss,
    Drag,
    Apply,
    ScrollToSave,
    Save,
    Capture,
    Failed,
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Move(Vec2),
    Alt(ButtonState),
    Left(ButtonState),
    ScrollDown,
}

#[derive(Resource)]
struct Proof {
    stage: Stage,
    next: VecDeque<Action>,
    settle_frames: u8,
    frame: u64,
    scrolled: bool,
    cursor: Option<Vec2>,
    native_window_state: Option<InternalWindowState>,
    started: Instant,
    layer: PathBuf,
    screenshot: PathBuf,
}

impl Proof {
    fn queue(&mut self, stage: Stage, actions: impl IntoIterator<Item = Action>) {
        self.stage = stage;
        self.next.extend(actions);
        // The viewport picker runs after egui consumes this frame's output.
        self.settle_frames = 2;
    }

    fn click(&mut self, stage: Stage, point: Vec2, alt: bool) {
        let mut actions = vec![Action::Move(point)];
        if alt {
            actions.push(Action::Alt(ButtonState::Pressed));
        }
        actions.extend([
            Action::Left(ButtonState::Pressed),
            Action::Left(ButtonState::Released),
        ]);
        if alt {
            actions.push(Action::Alt(ButtonState::Released));
        }
        self.queue(stage, actions);
    }

    fn fail(&mut self, message: &str, exit: &mut MessageWriter<AppExit>) {
        eprintln!(
            "VIEWPORT_PROOF_FAILED stage={:?} frame={} {message}",
            self.stage, self.frame
        );
        self.stage = Stage::Failed;
        self.next.clear();
        exit.write(AppExit::error());
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy keeps typed and ordered message resources separate"
)]
fn feed(
    mut proof: ResMut<Proof>,
    mut windows: Query<(Entity, &mut Window), With<PrimaryWindow>>,
    mut ordered: ParamSet<(MessageReader<WindowEvent>, MessageWriter<WindowEvent>)>,
    mut keys: MessageWriter<KeyboardInput>,
    mut moves: MessageWriter<CursorMoved>,
    mut buttons: MessageWriter<MouseButtonInput>,
    mut wheel: MessageWriter<MouseWheel>,
    mut exit: MessageWriter<AppExit>,
) {
    proof.frame += 1;
    if proof.stage == Stage::Failed {
        return;
    }
    if proof.started.elapsed() >= DEADLINE {
        proof.fail("native proof deadline", &mut exit);
        return;
    }
    let Ok((entity, mut window)) = windows.single_mut() else {
        if proof.stage != Stage::Ready {
            proof.fail("lost unique primary window", &mut exit);
        }
        return;
    };
    let unexpected = ordered
        .p0()
        .read()
        .find(|event| match event {
            WindowEvent::KeyboardInput(e) => e.window == entity,
            WindowEvent::MouseButtonInput(e) => e.window == entity,
            WindowEvent::CursorMoved(e) => e.window == entity,
            WindowEvent::CursorLeft(e) => e.window == entity,
            WindowEvent::MouseWheel(e) => e.window == entity,
            WindowEvent::WindowFocused(e) => e.window == entity && !e.focused,
            WindowEvent::WindowResized(e) => e.window == entity,
            WindowEvent::WindowCloseRequested(e) => e.window == entity,
            WindowEvent::KeyboardFocusLost(_) => true,
            _ => false,
        })
        .cloned();
    ordered.p0().clear();
    if proof.stage == Stage::Ready {
        return;
    }
    if let Some(event) = unexpected {
        proof.fail(
            &format!("unexpected real window event {event:?}"),
            &mut exit,
        );
        return;
    }
    if !valid_window(&window) {
        proof.fail("lost primary window focus/geometry", &mut exit);
        return;
    }
    let action = proof.next.pop_front();
    let previous = proof.cursor;
    if let Some(Action::Move(position)) = action {
        proof.cursor = Some(position);
    }
    if let Some(position) = proof.cursor {
        // The picker also reads Window::cursor_position. Present the same process-local
        // input there for this update and restore the exact native state before Winit's Last.
        proof.native_window_state = Some(window.internal.clone());
        window
            .bypass_change_detection()
            .set_cursor_position(Some(position));
    }
    let Some(action) = action else {
        return;
    };
    println!(
        "VIEWPORT_PROOF_INPUT stage={:?} frame={} window={entity} {action:?}",
        proof.stage, proof.frame
    );
    let event = match action {
        Action::Move(position) => {
            let delta = previous.map(|old| position - old);
            let message = CursorMoved {
                window: entity,
                position,
                delta,
            };
            moves.write(message.clone());
            WindowEvent::CursorMoved(message)
        }
        Action::Alt(state) => {
            let message = KeyboardInput {
                window: entity,
                key_code: KeyCode::AltLeft,
                logical_key: Key::Alt,
                state,
                text: None,
                repeat: false,
            };
            keys.write(message.clone());
            WindowEvent::KeyboardInput(message)
        }
        Action::Left(state) => {
            let message = MouseButtonInput {
                window: entity,
                button: MouseButton::Left,
                state,
            };
            buttons.write(message);
            WindowEvent::MouseButtonInput(message)
        }
        Action::ScrollDown => {
            let message = MouseWheel {
                window: entity,
                unit: MouseScrollUnit::Pixel,
                x: 0.,
                y: -360.,
                phase: TouchPhase::Moved,
            };
            wheel.write(message);
            WindowEvent::MouseWheel(message)
        }
    };
    ordered.p1().write(event);
    // Only this observer skips its own injected message. The editor and egui each read it.
    ordered.p0().clear();
}

fn restore_window_cursor(
    mut proof: ResMut<Proof>,
    mut windows: Query<&mut Window, With<PrimaryWindow>>,
) {
    if let Some(native) = proof.native_window_state.take() {
        // Restoring before the Last schedule also prevents cursor warping if another
        // system marked Window changed while the synthetic state was visible.
        let mut window = windows
            .single_mut()
            .expect("the proof primary window still exists");
        window.bypass_change_detection().internal = native;
    }
}

fn valid_window(window: &Window) -> bool {
    window.focused
        && window.physical_width() == 2240
        && window.physical_height() == 1000
        && window.scale_factor() == 1.
}

type Label<'a> = (&'a str, Vec2);

fn visible_labels(output: &egui::FullOutput) -> Vec<Label<'_>> {
    output
        .shapes
        .iter()
        .filter_map(|shape| {
            let egui::Shape::Text(text) = &shape.shape else {
                return None;
            };
            let point = text.visual_bounding_rect().center();
            shape
                .clip_rect
                .contains(point)
                .then_some((text.galley.text(), Vec2::new(point.x, point.y)))
        })
        .collect()
}

fn exact(labels: &[Label<'_>], label: &str) -> Option<Vec2> {
    labels
        .iter()
        .find_map(|&(text, point)| (text == label).then_some(point))
}

fn selected(labels: &[Label<'_>]) -> bool {
    ["sculpture-west", "Base sculpture", "Marker Inspectable"]
        .iter()
        .all(|label| exact(labels, label).is_some())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy exposes proof observations as distinct resources"
)]
fn observe(
    mut proof: ResMut<Proof>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    windows: Query<&Window, With<PrimaryWindow>>,
    camera: Query<
        (&Camera, &GlobalTransform, &EguiFullOutput),
        (With<MainEye>, With<PrimaryEguiContext>),
    >,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    if !proof.next.is_empty() || matches!(proof.stage, Stage::Failed | Stage::Capture) {
        return;
    }
    if proof.settle_frames > 0 {
        proof.settle_frames -= 1;
        return;
    }
    let (Ok(window), Ok((camera, pose, output))) = (windows.single(), camera.single()) else {
        return;
    };
    let Some(output) = &output.0 else {
        return;
    };
    if !valid_window(window)
        || output.pixels_per_point != 1.
        || camera.logical_viewport_size() != Some(Vec2::new(2240., 1000.))
        || pose.translation().distance(POSE) > 0.001
        || pose.rotation().angle_between(Quat::IDENTITY) > 0.001
        || pilot.space != "courtyard"
        || pilot.crossings != 0
    {
        if proof.stage != Stage::Ready {
            proof.fail("main camera or egui layout changed", &mut exit);
        }
        return;
    }
    let labels = visible_labels(output);
    let stage = proof.stage;
    let watch = [
        "Select object",
        "sculpture-west",
        "Base sculpture",
        "Marker Inspectable",
    ];
    let observed: Vec<_> = labels
        .iter()
        .copied()
        .filter(|(label, _)| {
            watch.contains(label) || label.starts_with("X ") || label.starts_with("Saved ")
        })
        .collect();
    match stage {
        Stage::Ready => {
            if stream.ready("courtyard") && exact(&labels, "Select object").is_some() {
                println!(
                    "VIEWPORT_PROOF_OBSERVE stage=Ready frame={} {observed:?}",
                    proof.frame
                );
                proof.click(Stage::Plain, WEST, false);
            }
        }
        Stage::Plain if exact(&labels, "Select object").is_some() && !selected(&labels) => {
            println!(
                "VIEWPORT_PROOF_OBSERVE stage=Plain frame={} {observed:?}",
                proof.frame
            );
            proof.click(Stage::Pick, WEST, true);
        }
        Stage::Pick if selected(&labels) => {
            // Neutral label over west-side world geometry, verified independently by the ray slate.
            let target = ["courtyard", "World editor"]
                .iter()
                .find_map(|label| exact(&labels, label));
            let Some(target) = target.filter(|p| p.x < 280. && p.y < 200.) else {
                proof.fail("no neutral west-side panel control", &mut exit);
                return;
            };
            println!(
                "VIEWPORT_PROOF_OBSERVE stage=Pick frame={} panel_target={target:?} {observed:?}",
                proof.frame
            );
            proof.click(Stage::Panel, target, true);
        }
        Stage::Panel if selected(&labels) => {
            println!(
                "VIEWPORT_PROOF_OBSERVE stage=Panel frame={} {observed:?}",
                proof.frame
            );
            proof.click(Stage::Miss, MISS, true);
        }
        Stage::Miss if selected(&labels) => {
            println!(
                "VIEWPORT_PROOF_OBSERVE stage=Miss frame={} {observed:?}",
                proof.frame
            );
            let Some(start) = labels
                .iter()
                .find_map(|&(text, point)| text.starts_with("X ").then_some(point))
            else {
                proof.fail("placement X DragValue is missing", &mut exit);
                return;
            };
            proof.queue(
                Stage::Drag,
                [
                    Action::Move(start),
                    Action::Left(ButtonState::Pressed),
                    Action::Move(start + Vec2::new(10., 0.)),
                    Action::Left(ButtonState::Released),
                ],
            );
        }
        Stage::Drag if selected(&labels) => {
            println!(
                "VIEWPORT_PROOF_OBSERVE stage=Drag frame={} {observed:?}",
                proof.frame
            );
            let Some(point) = exact(&labels, "Apply position") else {
                proof.fail("Apply position is missing", &mut exit);
                return;
            };
            proof.click(Stage::Apply, point, false);
        }
        Stage::Apply | Stage::ScrollToSave => {
            if let Some(point) = exact(&labels, "Save edits") {
                println!(
                    "VIEWPORT_PROOF_OBSERVE stage={stage:?} frame={} save_target={point:?} {observed:?}",
                    proof.frame
                );
                proof.click(Stage::Save, point, false);
            } else if !proof.scrolled {
                let Some(point) = exact(&labels, "courtyard") else {
                    proof.fail("cannot locate neutral scroll target", &mut exit);
                    return;
                };
                proof.scrolled = true;
                proof.queue(
                    Stage::ScrollToSave,
                    [Action::Move(point), Action::ScrollDown],
                );
                proof.settle_frames = 24;
            } else {
                proof.fail("Save edits stayed clipped", &mut exit);
            }
        }
        Stage::Save => {
            let message = format!("Saved {}", mundus_world::USER_LAYER_KEY);
            if proof.layer.is_file() {
                let visible = exact(&labels, &message).is_some();
                let painted = output.shapes.iter().any(|shape| {
                    matches!(
                        &shape.shape, egui::Shape::Text(text) if text.galley.text() == message
                    )
                });
                println!(
                    "VIEWPORT_PROOF_OBSERVE stage=Save frame={} published_layer={} status_visible={visible} status_painted={painted} {observed:?}",
                    proof.frame,
                    proof.layer.display(),
                );
                let path = proof.screenshot.clone();
                proof.stage = Stage::Capture;
                commands.spawn(Screenshot::primary_window()).observe(
                    move |mut captured: On<ScreenshotCaptured>,
                          mut exit: MessageWriter<AppExit>| {
                        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                            let image = std::mem::take(&mut captured.image).try_into_dynamic()?;
                            let mut output = BufWriter::new(File::create_new(&path)?);
                            image.write_to(&mut output, image::ImageFormat::Png)?;
                            use std::io::Write;
                            output.flush()?;
                            Ok(())
                        })();
                        match result {
                            Ok(()) => {
                                println!("VIEWPORT_PROOF_SAVED {}", path.display());
                                exit.write(AppExit::Success);
                            }
                            Err(err) => {
                                eprintln!("VIEWPORT_PROOF_FAILED readback {err}");
                                exit.write(AppExit::error());
                            }
                        }
                    },
                );
            }
        }
        _ => {
            eprintln!("VIEWPORT_PROOF_LABELS {labels:?}");
            proof.fail(
                "visible editor observation did not match the current control",
                &mut exit,
            );
        }
    }
}
