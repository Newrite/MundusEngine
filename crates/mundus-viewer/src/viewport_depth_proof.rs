use std::{
    collections::VecDeque,
    fs::{File, read_to_string},
    io::BufWriter,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bevy::{
    camera::visibility::RenderLayers,
    input::{
        ButtonState, InputSystems,
        keyboard::{Key, KeyboardInput},
        mouse::{MouseButtonInput, MouseScrollUnit, MouseWheel},
        touch::TouchPhase,
    },
    light::NotShadowCaster,
    prelude::*,
    render::view::screenshot::{Screenshot, ScreenshotCaptured},
    window::{CursorMoved, InternalWindowState, PrimaryWindow, WindowEvent},
};
use bevy_egui::{EguiFullOutput, EguiInputSet, EguiPostUpdateSet, PrimaryEguiContext, egui};

use crate::{Pilot, render::MainEye, stream::Stream};

const WEST: Vec2 = Vec2::new(619., 682.);
const EAST: Vec2 = Vec2::new(1526., 655.);
const BLOCKER_FRONT: Vec3 = Vec3::new(-0.75, 1.43, 6.20);
const BLOCKER_BEHIND: Vec3 = Vec3::new(-2.61, 0.75, 1.70);
const IDLE_FRAMES: u8 = 48;
const POSE: Vec3 = Vec3::new(0., 1.7, 8.);
const DEADLINE: Duration = Duration::from_secs(50);

pub(super) fn install(app: &mut App, layer: &Path) -> std::io::Result<()> {
    let Some(root) = std::env::var_os("MUNDUS_VIEWPORT_DEPTH_PROOF") else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let layer = layer.join(mundus_world::USER_LAYER_KEY);
    let screenshot = root.join("05-picked-and-saved.png");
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
        root,
        capture_result: None,
    })
    .add_systems(Startup, spawn_blocker)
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
    IdleBefore,
    NeutralWest,
    CaptureNeutral,
    EastSentinel,
    WarmFront,
    CaptureFront,
    BlockedWest,
    CaptureBlocked,
    WarmBehind,
    BehindWest,
    CaptureBehind,
    IdleAfter,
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
    root: PathBuf,
    capture_result: Option<Result<(), String>>,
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

    fn idle(&mut self, stage: Stage) {
        self.stage = stage;
        self.settle_frames = IDLE_FRAMES;
        eprintln!(
            "VIEWPORT_DEPTH_PROOF_IDLE stage={stage:?} edge=begin frame={}",
            self.frame
        );
    }

    fn capture(
        &mut self,
        commands: &mut Commands,
        stage: Stage,
        name: &'static str,
        blocker: Option<bool>,
    ) {
        self.stage = stage;
        self.capture_result = None;
        let path = self.root.join(name);
        commands.spawn(Screenshot::primary_window()).observe(
            move |mut captured: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                    let image = std::mem::take(&mut captured.image).try_into_dynamic()?.to_rgb8();
                    if image.dimensions() != (2240, 1000) {
                        return Err("unexpected native framebuffer size".into());
                    }
                    let mut magenta = 0u32;
                    for y in 680..=684 {
                        for x in 617..=621 {
                            let rgb = image.get_pixel(x,y).0;
                            magenta += u32::from(rgb[0] >= 240 && rgb[1] <= 16 && rgb[2] >= 240);
                        }
                    }
                    let center = image.get_pixel(619,682).0;
                    let mut output = BufWriter::new(File::create_new(&path)?);
                    image.write_to(&mut output, image::ImageFormat::Png)?;
                    use std::io::Write;
                    output.flush()?;
                    println!("VIEWPORT_DEPTH_PROOF_CAPTURE name={name} frame={} magenta={magenta}/25 center={center:?}", proof.frame);
                    if blocker.is_some_and(|blocked| if blocked { magenta != 25 } else { magenta != 0 }) {
                        return Err(format!("wrong native blocker pixels in {name}: {magenta}/25").into());
                    }
                    Ok(())
                })();
                proof.capture_result = Some(result.map_err(|err|err.to_string()));
            },
        );
    }

    fn capture_complete(&mut self, exit: &mut MessageWriter<AppExit>) -> bool {
        match self.capture_result.take() {
            Some(Ok(())) => true,
            Some(Err(err)) => {
                self.fail(&err, exit);
                false
            }
            None => false,
        }
    }

    fn resolution(&self, expected_number: usize) -> Option<String> {
        if !self.frame.is_multiple_of(4) {
            return None;
        }
        // Poll logged decisions so a delayed result cannot be superseded by another click.
        let log = read_to_string(self.root.join("interactive.stderr.log")).ok()?;
        log.lines()
            .filter(|line| line.contains("viewport depth resolved"))
            .nth(expected_number - 1)
            .map(str::to_owned)
    }

    fn fail(&mut self, message: &str, exit: &mut MessageWriter<AppExit>) {
        eprintln!(
            "VIEWPORT_DEPTH_PROOF_FAILED stage={:?} frame={} {message}",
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
        "VIEWPORT_DEPTH_PROOF_INPUT stage={:?} frame={} window={entity} {action:?}",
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

#[derive(Component)]
struct ProofBlocker;

fn spawn_blocker(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    commands.spawn((
        ProofBlocker,
        Name::new("proof-only depth occluder"),
        Mesh3d(meshes.add(Cuboid::new(0.42, 0.42, 0.30))),
        MeshMaterial3d(materials.add(StandardMaterial {
            base_color: Color::srgb(1., 0., 1.),
            alpha_mode: AlphaMode::Opaque,
            unlit: true,
            ..default()
        })),
        Transform::from_translation(BLOCKER_FRONT),
        Visibility::Hidden,
        RenderLayers::layer(0),
        NotShadowCaster,
    ));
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

fn selected_west(labels: &[Label<'_>]) -> bool {
    ["sculpture-west", "Base sculpture", "Marker Inspectable"]
        .iter()
        .all(|label| exact(labels, label).is_some())
}

fn selected_east(labels: &[Label<'_>]) -> bool {
    exact(labels, "sculpture-east").is_some()
        && exact(labels, "Base sculpture").is_some()
        && exact(labels, "sculpture-west").is_none()
        && exact(labels, "Marker Inspectable").is_none()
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
    mut blocker: Query<(&mut Transform, &mut Visibility), With<ProofBlocker>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    if !proof.next.is_empty() || proof.stage == Stage::Failed {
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
        "sculpture-east",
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
                    "VIEWPORT_DEPTH_PROOF_OBSERVE stage=Ready frame={} {observed:?}",
                    proof.frame
                );
                proof.idle(Stage::IdleBefore);
            }
        }
        Stage::IdleBefore => {
            eprintln!(
                "VIEWPORT_DEPTH_PROOF_IDLE stage=IdleBefore edge=end frame={}",
                proof.frame
            );
            proof.click(Stage::NeutralWest, WEST, true);
        }
        Stage::NeutralWest => {
            let Some(result) = proof.resolution(1) else {
                return;
            };
            if !result.contains("accepted") || !selected_west(&labels) {
                proof.fail("neutral west must be acknowledged and selected", &mut exit);
                return;
            }
            println!(
                "VIEWPORT_DEPTH_PROOF_OBSERVE stage=NeutralWest frame={} {observed:?}",
                proof.frame
            );
            proof.capture(
                &mut commands,
                Stage::CaptureNeutral,
                "01-neutral-west.png",
                Some(false),
            );
        }
        Stage::CaptureNeutral => {
            if proof.capture_complete(&mut exit) {
                proof.click(Stage::EastSentinel, EAST, true);
            }
        }
        Stage::EastSentinel => {
            let Some(result) = proof.resolution(2) else {
                return;
            };
            if !result.contains("accepted") || !selected_east(&labels) {
                proof.fail("east sentinel must be acknowledged and selected", &mut exit);
                return;
            }
            let Ok((_, mut visibility)) = blocker.single_mut() else {
                proof.fail("missing proof-only front blocker", &mut exit);
                return;
            };
            *visibility = Visibility::Visible;
            println!("VIEWPORT_DEPTH_PROOF_BLOCKER stage=Front center={BLOCKER_FRONT:?}");
            println!(
                "VIEWPORT_DEPTH_PROOF_OBSERVE stage=EastSentinel frame={} {observed:?}",
                proof.frame
            );
            proof.stage = Stage::WarmFront;
            proof.settle_frames = 32;
        }
        Stage::WarmFront => {
            proof.capture(
                &mut commands,
                Stage::CaptureFront,
                "02-front-ready.png",
                Some(true),
            );
        }
        Stage::CaptureFront => {
            if proof.capture_complete(&mut exit) {
                proof.click(Stage::BlockedWest, WEST, true);
            }
        }
        Stage::BlockedWest => {
            let Some(result) = proof.resolution(3) else {
                return;
            };
            if !result.contains("occluded") || !selected_east(&labels) {
                proof.fail(
                    "front blocker must reject west and preserve east",
                    &mut exit,
                );
                return;
            }
            println!(
                "VIEWPORT_DEPTH_PROOF_OBSERVE stage=BlockedWest frame={} {observed:?}",
                proof.frame
            );
            proof.capture(
                &mut commands,
                Stage::CaptureBlocked,
                "03-front-west-rejected.png",
                Some(true),
            );
        }
        Stage::CaptureBlocked => {
            if proof.capture_complete(&mut exit) {
                let Ok((mut transform, _)) = blocker.single_mut() else {
                    proof.fail("missing proof-only rear blocker", &mut exit);
                    return;
                };
                transform.translation = BLOCKER_BEHIND;
                println!(
                    "VIEWPORT_DEPTH_PROOF_BLOCKER stage=Behind center={:?}",
                    transform.translation
                );
                proof.stage = Stage::WarmBehind;
                proof.settle_frames = 20;
            }
        }
        Stage::WarmBehind => {
            proof.click(Stage::BehindWest, WEST, true);
        }
        Stage::BehindWest => {
            let Some(result) = proof.resolution(4) else {
                return;
            };
            if !result.contains("accepted") || !selected_west(&labels) {
                proof.fail("rear blocker must allow the west selection", &mut exit);
                return;
            }
            println!(
                "VIEWPORT_DEPTH_PROOF_OBSERVE stage=BehindWest frame={} {observed:?}",
                proof.frame
            );
            proof.capture(
                &mut commands,
                Stage::CaptureBehind,
                "04-behind-west-accepted.png",
                Some(false),
            );
        }
        Stage::CaptureBehind => {
            if proof.capture_complete(&mut exit) {
                let Ok((_, mut visibility)) = blocker.single_mut() else {
                    proof.fail("missing proof-only blocker after replay", &mut exit);
                    return;
                };
                *visibility = Visibility::Hidden;
                println!("VIEWPORT_DEPTH_PROOF_BLOCKER stage=Hidden");
                proof.idle(Stage::IdleAfter);
            }
        }
        Stage::IdleAfter if selected_west(&labels) => {
            eprintln!(
                "VIEWPORT_DEPTH_PROOF_IDLE stage=IdleAfter edge=end frame={}",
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
        Stage::Drag if selected_west(&labels) => {
            println!(
                "VIEWPORT_DEPTH_PROOF_OBSERVE stage=Drag frame={} {observed:?}",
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
                    "VIEWPORT_DEPTH_PROOF_OBSERVE stage={stage:?} frame={} save_target={point:?} {observed:?}",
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
                    "VIEWPORT_DEPTH_PROOF_OBSERVE stage=Save frame={} published_layer={} status_visible={visible} status_painted={painted} {observed:?}",
                    proof.frame,
                    proof.layer.display(),
                );
                proof.capture(
                    &mut commands,
                    Stage::Capture,
                    "05-picked-and-saved.png",
                    None,
                );
            }
        }
        Stage::Capture => {
            if let Some(capture_result) = proof.capture_result.take() {
                if let Err(err) = capture_result {
                    eprintln!("VIEWPORT_DEPTH_PROOF_OPTIONAL_FINAL_PNG {err}");
                }
                exit.write(AppExit::Success);
            }
        }
        _ => {
            eprintln!("VIEWPORT_DEPTH_PROOF_LABELS {labels:?}");
            proof.fail(
                "visible editor observation did not match the current control",
                &mut exit,
            );
        }
    }
}
