//! Headless fixtures drive the selector's action handler and capture its rendered UI.

use std::{
    collections::{BTreeMap, VecDeque},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bevy::{prelude::*, render::view::screenshot::ScreenshotCaptured};
use bevy_egui::{EguiInput, PrimaryEguiContext, egui};
use serde::Deserialize;

use super::{Action, Outcome, Selector, poll_selection};
use mundus_cook::records::installation::{GameRoot, read_json};

#[derive(Deserialize)]
#[serde(untagged)]
enum Step {
    Action(Action),
    Capture {
        capture: PathBuf,
    },
    Click {
        click: String,
    },
    ExpectDraft {
        expect_draft: String,
        changed: bool,
        pending: bool,
    },
    ExpectError {
        expect_error: String,
    },
    WaitForFile {
        wait_for_file: PathBuf,
    },
    Finish {
        finish: bool,
    },
}

#[derive(Resource)]
pub(super) struct Plan {
    steps: VecDeque<Step>,
    deadline: Instant,
    frames: u32,
    capturing: bool,
    waiting: bool,
    click: Option<(egui::Pos2, bool)>,
}

#[derive(Resource, Default)]
pub(super) struct Widgets(BTreeMap<String, egui::Rect>);

impl Widgets {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn note(&mut self, name: &str, response: &egui::Response, clip: egui::Rect) {
        let visible = response.rect.intersect(clip);
        if response.enabled() && visible.is_positive() {
            self.0.insert(name.into(), visible);
        }
    }
}

impl Plan {
    pub(super) fn read(root: &GameRoot, path: &Path) -> io::Result<Self> {
        let path = root.checked_path(path)?;
        let mut steps: VecDeque<Step> = read_json(&path)?;
        for step in &mut steps {
            if let Step::Capture { capture: path }
            | Step::WaitForFile {
                wait_for_file: path,
            } = step
            {
                *path = root.checked_path(path)?;
            }
        }
        Ok(Self {
            steps,
            deadline: Instant::now() + Duration::from_secs(120),
            frames: 0,
            capturing: false,
            waiting: false,
            click: None,
        })
    }
}

pub(super) fn install(app: &mut App, plan: Plan) {
    app.insert_resource(plan)
        .init_resource::<Widgets>()
        .add_systems(Update, drive.after(poll_selection));
}

fn drive(
    mut commands: Commands,
    mut plan: ResMut<Plan>,
    mut selector: ResMut<Selector>,
    outcome: Res<Outcome>,
    widgets: Res<Widgets>,
    mut input: Query<&mut EguiInput, With<PrimaryEguiContext>>,
    mut exit: MessageWriter<AppExit>,
) {
    if Instant::now() > plan.deadline {
        fail(&mut exit, "timed out");
        return;
    }
    if outcome.0.lock().is_ok_and(|result| result.is_some()) {
        if !plan.steps.is_empty() {
            fail(&mut exit, "session opened before the end of the plan");
        }
        return;
    }
    if selector.task.is_some() || plan.capturing {
        return;
    }
    // Leave enough frames for the preceding action and egui's layout to reach the camera.
    if plan.frames < 3 {
        plan.frames += 1;
        return;
    }
    plan.frames = 0;
    let Some(step) = plan.steps.pop_front() else {
        fail(&mut exit, "plan must end with Open or Finish");
        return;
    };
    if let Some(error) = &selector.error
        && !matches!(step, Step::ExpectError { .. })
    {
        fail(&mut exit, error);
        return;
    }
    match step {
        Step::Action(action) => {
            eprintln!("EDITOR_PROFILE_PROOF {action:?}");
            selector.apply(action);
            if let Some(draft) = &selector.draft {
                let paths: Vec<_> = draft
                    .packages
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                match &draft.order {
                    Ok(order) => {
                        eprintln!("EDITOR_PROFILE_PROOF requested={paths:?} effective={order:?}")
                    }
                    Err(error) => {
                        eprintln!("EDITOR_PROFILE_PROOF requested={paths:?} invalid={error}")
                    }
                }
            }
        }
        Step::Click { click } => {
            let Ok(mut input) = input.single_mut() else {
                fail(&mut exit, "expected one profile input context");
                return;
            };
            let events = &mut input.0.events;
            if let Some((pos, pressed)) = plan.click {
                events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: !pressed,
                    modifiers: egui::Modifiers::NONE,
                });
                plan.click = (!pressed).then_some((pos, true));
                if pressed {
                    eprintln!("EDITOR_PROFILE_PROOF clicked={click}");
                    return;
                }
            } else if let Some(rect) = widgets.0.get(&click) {
                let pos = rect.center();
                events.push(egui::Event::PointerMoved(pos));
                plan.click = Some((pos, false));
            }
            plan.steps.push_front(Step::Click { click });
        }
        Step::ExpectDraft {
            expect_draft,
            changed,
            pending,
        } => {
            let actual = selector.draft.as_ref().map(|draft| {
                (
                    draft.source.installed().name.as_str(),
                    draft.changed(),
                    selector.pending.is_some(),
                )
            });
            if actual != Some((expect_draft.as_str(), changed, pending)) {
                fail(
                    &mut exit,
                    &format!(
                        "expected draft {expect_draft} changed={changed} pending={pending}; got {actual:?}"
                    ),
                );
            } else {
                eprintln!(
                    "EDITOR_PROFILE_PROOF draft={expect_draft} changed={changed} pending={pending}"
                );
            }
        }
        Step::Capture { capture } => {
            plan.capturing = true;
            crate::main_view::screenshot(&mut commands).observe(
                move |mut captured: On<ScreenshotCaptured>,
                      mut plan: ResMut<Plan>,
                      mut exit: MessageWriter<AppExit>| {
                    let result = std::mem::take(&mut captured.image)
                        .try_into_dynamic()
                        .map_err(|error| error.to_string())
                        .and_then(|image| image.save(&capture).map_err(|error| error.to_string()));
                    match result {
                        Ok(()) => eprintln!("EDITOR_PROFILE_PROOF capture={}", capture.display()),
                        Err(error) => fail(&mut exit, &error.to_string()),
                    }
                    plan.capturing = false;
                },
            );
        }
        Step::ExpectError { expect_error } => match selector.error.take() {
            Some(error) if error.contains(&expect_error) => {
                eprintln!("EDITOR_PROFILE_PROOF expected_error={error}");
            }
            actual => fail(
                &mut exit,
                &format!("expected {expect_error:?}, got {actual:?}"),
            ),
        },
        Step::WaitForFile { wait_for_file } => {
            if wait_for_file.is_file() {
                plan.waiting = false;
            } else {
                if !plan.waiting {
                    eprintln!(
                        "EDITOR_PROFILE_PROOF waiting_for={}",
                        wait_for_file.display()
                    );
                    plan.waiting = true;
                }
                plan.steps.push_front(Step::WaitForFile { wait_for_file });
            }
        }
        Step::Finish { finish: true } if plan.steps.is_empty() => {
            exit.write(AppExit::Success);
        }
        Step::Finish { .. } => fail(&mut exit, "Finish must be true and the final step"),
    }
}

fn fail(exit: &mut MessageWriter<AppExit>, error: &str) {
    eprintln!("EDITOR_PROFILE_PROOF failed: {error}");
    exit.write(AppExit::error());
}
