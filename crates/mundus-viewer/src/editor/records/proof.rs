//! Scripted acceptance for the ordinary editor controller and renderer.
use std::{
    collections::VecDeque,
    error::Error,
    fs,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit, ecs::system::SystemParam, prelude::*,
    render::view::screenshot::ScreenshotCaptured,
};
use mundus_records::RecordKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Action, Editor, Workspace, packed_placement_material, selected_material};
use crate::{SceneIndex, spawn_capture::material_witness, stream::Stream, texture::TextureStream};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    space: String,
    placement: String,
    material: RecordKey,
    edits: Vec<Change>,
    observe_bases: Vec<String>,
    #[serde(default)]
    reopen: bool,
    #[serde(default)]
    absent: Vec<Absent>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Absent {
    key: RecordKey,
    pointer: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    key: RecordKey,
    field: String,
    before: Value,
    value: Value,
}

enum Step {
    Placement,
    Select(RecordKey),
    Check(Change, bool),
    Absent(Absent),
    Apply(Change),
    Undo,
    Redo,
    Save,
    Saved,
    Capture(&'static str),
}

#[derive(Serialize)]
struct RecordObservation {
    key: RecordKey,
    field: String,
    value: Value,
    provider: String,
    source: String,
}

#[derive(Serialize)]
struct SurfaceObservation {
    base: String,
    color: [f32; 3],
    texture: Option<String>,
    record: Option<RecordKey>,
}

#[derive(Serialize)]
struct FrameObservation {
    caption: &'static str,
    generation: u64,
    native: Vec<SurfaceObservation>,
    elapsed_ms: f64,
    renderer_bindings: Value,
}

#[derive(Resource)]
struct Proof {
    dir: PathBuf,
    recipe: Recipe,
    started: Instant,
    steps: VecDeque<Step>,
    screenshot: Option<Result<(), String>>,
    pending_frame: bool,
    rows: Vec<RecordObservation>,
    frames: Vec<FrameObservation>,
    failure: Option<String>,
}

pub(crate) fn install(app: &mut App, dir: PathBuf) -> Result<(), Box<dyn Error>> {
    if !app.world().contains_resource::<Workspace>() {
        return Err("records-editor-proof requires an active Records workspace".into());
    }
    if dir.join("proof.json").exists() {
        return Err("records-editor-proof requires a new output directory".into());
    }
    let recipe: Recipe = serde_json::from_slice(&fs::read(dir.join("recipe.json"))?)?;
    if recipe.edits.is_empty() || recipe.observe_bases.is_empty() {
        return Err("records editor recipe needs edits and native bases".into());
    }
    let mut steps = VecDeque::from([Step::Placement]);
    for absent in &recipe.absent {
        steps.push_back(Step::Select(absent.key.clone()));
        steps.push_back(Step::Absent(absent.clone()));
    }
    if recipe.reopen {
        checks(&mut steps, &recipe.edits, true);
        steps.push_back(Step::Capture("reopened"));
    } else {
        checks(&mut steps, &recipe.edits, false);
        steps.push_back(Step::Capture("baseline"));
        for change in &recipe.edits {
            steps.push_back(Step::Select(change.key.clone()));
            steps.push_back(Step::Apply(change.clone()));
        }
        checks(&mut steps, &recipe.edits, true);
        steps.push_back(Step::Capture("preview"));
        for _ in &recipe.edits {
            steps.push_back(Step::Undo);
        }
        checks(&mut steps, &recipe.edits, false);
        steps.push_back(Step::Capture("undo"));
        for _ in &recipe.edits {
            steps.push_back(Step::Redo);
        }
        checks(&mut steps, &recipe.edits, true);
        steps.extend([Step::Capture("redo"), Step::Save, Step::Saved]);
    }
    app.insert_resource(Proof {
        dir,
        recipe,
        started: Instant::now(),
        steps,
        screenshot: None,
        pending_frame: false,
        rows: Vec::new(),
        frames: Vec::new(),
        failure: None,
    })
    .add_systems(Update, run.after(crate::stream::stream_spaces));
    Ok(())
}

fn checks(steps: &mut VecDeque<Step>, edits: &[Change], edited: bool) {
    for change in edits {
        steps.push_back(Step::Select(change.key.clone()));
        steps.push_back(Step::Check(change.clone(), edited));
    }
}

#[derive(SystemParam)]
struct Renderer<'w, 's> {
    stream: Res<'w, Stream>,
    textures: Res<'w, TextureStream>,
    witness: material_witness::Sources<'w, 's>,
}
fn run(
    mut commands: Commands,
    mut proof: ResMut<Proof>,
    mut workspace: ResMut<Workspace>,
    mut editor: Option<ResMut<Editor>>,
    index: Res<SceneIndex>,
    renderer: Renderer,
    mut exit: MessageWriter<AppExit>,
) {
    if proof.started.elapsed() > Duration::from_secs(90) {
        proof.failure = Some(format!(
            "records editor proof timed out · {}",
            workspace.status
        ));
    }
    if proof.failure.is_some() || proof.steps.is_empty() {
        let receipt = serde_json::json!({
            "error": proof.failure,
            "records": proof.rows,
            "frames": proof.frames,
            "status": workspace.status,
        });
        let result = super::super::publish_record(&proof.dir.join("proof.json"), |writer| {
            serde_json::to_writer_pretty(&mut *writer, &receipt)?;
            writeln!(writer)?;
            Ok(())
        });
        match result {
            Ok(()) if proof.failure.is_none() => exit.write(AppExit::Success),
            Ok(()) => exit.write(AppExit::error()),
            Err(error) => {
                error!(%error, "records editor proof could not publish receipt");
                exit.write(AppExit::error())
            }
        };
        return;
    }
    if workspace.transaction.is_some()
        || !renderer.stream.motion_ready(&proof.recipe.space)
        || !renderer
            .stream
            .startup_color_pages_published(&proof.recipe.space)
    {
        return;
    }
    let Some(step) = proof.steps.pop_front() else {
        return;
    };
    match do_step(
        &step,
        &mut proof,
        &mut workspace,
        editor.as_deref_mut(),
        &index,
        &renderer,
        &mut commands,
    ) {
        Ok(true) => {}
        Ok(false) => proof.steps.push_front(step),
        Err(error) => proof.failure = Some(error),
    }
}

fn do_step(
    step: &Step,
    proof: &mut Proof,
    workspace: &mut Workspace,
    editor: Option<&mut Editor>,
    index: &SceneIndex,
    renderer: &Renderer,
    commands: &mut Commands,
) -> Result<bool, String> {
    match step {
        Step::Placement => {
            let material = if let Some(editor) = editor {
                let Some(scene) = editor.world.scene(&proof.recipe.space) else {
                    return Ok(false);
                };
                let ordinal = scene
                    .placements
                    .iter()
                    .position(|placement| placement.id == proof.recipe.placement)
                    .ok_or("proof placement is missing")?;
                editor.select_placement(&proof.recipe.space, ordinal);
                selected_material(editor, &proof.recipe.space, index)
            } else {
                let Some(material) = packed_placement_material(
                    &renderer.stream,
                    &proof.recipe.space,
                    &proof.recipe.placement,
                    index,
                ) else {
                    return Ok(false);
                };
                material
            };
            if material != Some(&proof.recipe.material) {
                return Err("selected placement did not lead to the expected material".into());
            }
        }
        Step::Select(key) => workspace.select(key.clone()),
        Step::Check(change, edited) => {
            let Some(detail) = opened(workspace, &change.key)? else {
                return Ok(false);
            };
            let value = detail.draft_value()?;
            let actual = field(&value, &change.field)
                .ok_or_else(|| format!("{} missing field {}", change.key, change.field))?;
            let expected = if *edited {
                &change.value
            } else {
                &change.before
            };
            if !matches_value(actual, expected) {
                return Err(format!(
                    "{} {} expected {expected}, got {actual}",
                    change.key, change.field
                ));
            }
            let winner = detail.source().ok_or("proof record has no provenance")?;
            proof.rows.push(RecordObservation {
                key: change.key.clone(),
                field: change.field.clone(),
                value: actual.clone(),
                provider: winner.provider.to_string(),
                source: winner.source.to_string(),
            });
        }
        Step::Absent(absent) => {
            let Some(detail) = opened(workspace, &absent.key)? else {
                return Ok(false);
            };
            if field(&detail.draft_value()?, &absent.pointer).is_some() {
                return Err(format!(
                    "{} unexpectedly has {}",
                    absent.key, absent.pointer
                ));
            }
        }
        Step::Apply(change) => {
            let Some(detail) = opened(workspace, &change.key)? else {
                return Ok(false);
            };
            let mut value = detail.draft_value()?;
            let field = if change.field.starts_with('/') {
                value.pointer_mut(&change.field)
            } else {
                value.get_mut(&change.field)
            }
            .ok_or_else(|| format!("{} missing field {}", change.key, change.field))?;
            *field = change.value.clone();
            let mut operation = detail.draft_operation()?;
            operation.value = Some(value);
            workspace.preview_operation(index, operation)?;
        }
        Step::Undo => workspace.prepare(index, Action::Undo)?,
        Step::Redo => workspace.prepare(index, Action::Redo)?,
        Step::Save => workspace.save()?,
        Step::Saved if workspace.dirty => {
            return Err(format!(
                "records editor failed to save · {}",
                workspace.status
            ));
        }
        Step::Saved => {}
        Step::Capture(name) => {
            return capture(proof, commands, index, renderer, workspace.generation, name);
        }
    }
    Ok(true)
}

fn field<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.starts_with('/') {
        value.pointer(path)
    } else {
        value.get(path)
    }
}

fn matches_value(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) if a.is_f64() && b.is_f64() => {
            a.as_f64().map(|value| value as f32) == b.as_f64().map(|value| value as f32)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| matches_value(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(name, a)| b.get(name).is_some_and(|b| matches_value(a, b)))
        }
        _ => actual == expected,
    }
}

fn opened<'a>(
    workspace: &'a Workspace,
    key: &RecordKey,
) -> Result<Option<&'a super::RecordDetail>, String> {
    let selection = workspace
        .selection
        .as_ref()
        .filter(|selection| &selection.key == key)
        .ok_or_else(|| format!("wrong active selection for {key}"))?;
    if selection.pending.is_some() {
        return Ok(None);
    }
    selection
        .detail
        .as_ref()
        .map(Some)
        .ok_or_else(|| format!("could not open {key} · {}", workspace.status))
}

fn capture(
    proof: &mut Proof,
    commands: &mut Commands,
    index: &SceneIndex,
    renderer: &Renderer,
    generation: u64,
    caption: &'static str,
) -> Result<bool, String> {
    if proof.pending_frame {
        let Some(result) = proof.screenshot.take() else {
            return Ok(false);
        };
        result?;
        proof.pending_frame = false;
        return Ok(true);
    }
    let Renderer {
        stream,
        textures,
        witness,
    } = renderer;
    let mut targets = Vec::new();
    let mut expected = Vec::new();
    let mut native = Vec::new();
    for id in &proof.recipe.observe_bases {
        let slot = *index
            .2
            .bases
            .get(id)
            .ok_or_else(|| format!("unknown proof base {id}"))?;
        let base = &index.0.render_bases()[slot];
        for (part, draw_base) in index.0.draw_parts(slot).iter().enumerate() {
            let surface = draw_base.material_at(0);
            let target = match &base.geometry {
                mundus_world::BaseGeometry::Primitive { .. } => {
                    material_witness::Target::PrimitiveBase(id.clone())
                }
                _ => {
                    let Some(draw) = stream.mesh_placement_for_base(&proof.recipe.space, id) else {
                        return Ok(false);
                    };
                    let placement = draw.record.id.clone();
                    match index.0.draw_slot_name(slot, part) {
                        Some(name) => material_witness::Target::PlacementSlot {
                            placement,
                            slot: name.to_owned(),
                        },
                        None => material_witness::Target::Placement(placement),
                    }
                }
            };
            targets.push(target);
            expected.push(surface);
            native.push(SurfaceObservation {
                base: id.clone(),
                color: surface.color,
                texture: surface.base_color_texture.map(str::to_owned),
                record: index.0.catalog().material_key(slot, 0).cloned(),
            });
        }
    }
    let Some(bindings) =
        material_witness::bindings(&targets, &proof.recipe.space, stream, textures, witness)
    else {
        return Ok(false);
    };
    if bindings
        .iter()
        .zip(expected)
        .any(|(binding, surface)| !binding.matches_surface(surface))
    {
        return Ok(false);
    }
    let renderer_bindings = serde_json::to_value(bindings).map_err(|error| error.to_string())?;
    proof.frames.push(FrameObservation {
        caption,
        generation,
        native,
        renderer_bindings,
        elapsed_ms: proof.started.elapsed().as_secs_f64() * 1_000.,
    });
    let path = proof.dir.join(format!("{caption}.png"));
    proof.pending_frame = true;
    crate::main_view::screenshot(commands).observe(
        move |event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
            let result = (|| -> Result<(), Box<dyn Error>> {
                let rgb = event.image.clone().try_into_dynamic()?.into_rgb8();
                if !crate::route::contains_pixel_variation(rgb.as_raw()) {
                    return Err("main view capture is uniform".into());
                }
                rgb.save(&path)?;
                Ok(())
            })();
            proof.screenshot = Some(result.map_err(|error| error.to_string()));
        },
    );
    Ok(false)
}
