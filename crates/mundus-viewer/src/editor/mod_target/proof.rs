//! Headless route through the same command handlers as the active mod UI.

#[cfg(feature = "render-debug")]
mod view_route;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    camera::RenderTarget,
    ecs::system::SystemParam,
    prelude::*,
    render::{
        render_resource::Extent3d,
        view::screenshot::{Screenshot, ScreenshotCaptured},
    },
};
use bevy_egui::{EguiContext, EguiInput, PrimaryEguiContext, egui};
use mundus_records::{Lookup, PackageId, PlacementKey, RecordKey, SchemaId, TerrainLayerKey};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Action, BrushEdit, Destination, Mode, PackageTerrainEditor, Pilot, SceneIndex, Stream,
    Workspace,
};
use crate::{
    editor::{
        records::{
            CellEdit, CopyDestination, EditCommand, FieldPath, HostGrant, PlacementPointer,
            UiAction,
        },
        terrain::dispatch_brush,
        viewport_pick::ScriptedPicks,
        workbench::{
            Tab,
            records_window::{RecordsContext, RecordsWindow},
        },
    },
    main_view::MainViewOutput,
    records_host::SessionRecords,
    render::MainEye,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    OpenPicker,
    Cancel,
    SearchPlacement {
        query: String,
    },
    ListedPlacement {
        key: PlacementKey,
        listed: bool,
    },
    ObservePlacement {
        key: PlacementKey,
        expected: Value,
    },
    PlacementEdit {
        command: PlacementCommand,
    },
    PlacementPointer {
        event: GestureEvent,
        #[serde(default)]
        delta: [f32; 2],
    },
    ResizeWorkbench {
        size: [u32; 2],
        zoom: f32,
    },
    #[cfg(feature = "render-debug")]
    QueueUnrelatedRenderShader,
    #[cfg(feature = "render-debug")]
    OmitMainEyeGrass,
    #[cfg(feature = "render-debug")]
    SetMainPassSize { size: [u32; 2] },
    #[cfg(feature = "render-debug")]
    MaterialProofQuad {
        eye_position: [f32; 3],
        size: [f32; 2],
        linear_rgba: [f32; 4],
        #[serde(default)]
        unlit: bool,
        #[serde(default)]
        blended: bool,
    },
    #[cfg(feature = "render-debug")]
    WorkbenchHover {
        position: [f32; 2],
    },
    #[cfg(feature = "render-debug")]
    WorkbenchClick {
        position: [f32; 2],
    },
    #[cfg(feature = "render-debug")]
    WorkbenchKey {
        key: String,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
    },
    #[cfg(feature = "render-debug")]
    MeasureWorkbenchView {
        name: String,
        frames: u32,
        yaw_pixels: f32,
        #[serde(default)]
        capture_every: Option<u32>,
    },
    #[cfg(feature = "render-debug")]
    FinishWorkbenchMeasurements,
    #[cfg(feature = "render-debug")]
    CaptureWorkbenchFrame { name: String, modes: String, pixels: Vec<[u32; 2]> },
    ObserveWorkbench {
        name: String,
    },
    WorkbenchPick {
        pixel: [u32; 2],
        #[serde(default)]
        outside: bool,
    },
    ObservePlacementPreview {
        name: String,
        expected: Value,
    },
    PlacementStatus {
        contains: String,
    },
    ObserveNavigation {
        name: String,
        room: String,
    },
    PlacementCounters {
        phase: String,
    },
    Select {
        key: RecordKey,
    },
    OpenRecord {
        query: String,
    },
    Compare {
        key: RecordKey,
    },
    ViewVersion {
        provider: PackageId,
    },
    Versions {
        key: RecordKey,
        viewed: PackageId,
        columns: Vec<Value>,
    },
    SetField {
        key: RecordKey,
        field: String,
        value: Value,
    },
    Cell {
        key: RecordKey,
        package: PackageId,
        field: String,
        component: Option<SchemaId>,
    },
    CellValue {
        value: Option<Value>,
    },
    ApplyCell,
    Copy {
        package: PackageId,
        folder: Option<String>,
        first_source: Option<PackageId>,
    },
    ClickWidget {
        widget: Widget,
    },
    ClickRecordWidget {
        group: String,
        id: String,
    },
    RecordText {
        text: String,
        #[serde(default)]
        replace: bool,
    },
    RecordScroll {
        group: String,
        id: String,
        delta: [f32; 2],
    },
    ObserveRecords {
        name: String,
    },
    ObserveRecordsWindow {
        name: String,
        detached: bool,
    },
    CaptureRecordsWindow {
        name: String,
    },
    RecordsWindowFocus {
        detached: bool,
    },
    RecordsWindowShortcut {
        #[serde(default)]
        redo: bool,
    },
    RecordsWindowGesture {
        detached: bool,
    },
    CloseRecordsWindow,
    ChooseSave {
        packages: BTreeSet<PackageId>,
    },
    SaveOutcome {
        package: PackageId,
        error: Option<String>,
    },
    Undo,
    Redo,
    Keep,
    RememberWorld,
    ReusedWorld,
    ApplyDraft,
    Inspector {
        key: RecordKey,
        provider: PackageId,
        fields: Value,
        draft: bool,
    },
    EffectiveWeapon {
        key: RecordKey,
        provider: PackageId,
        damage: u16,
        mass_grams: u32,
    },
    Apply {
        key: RecordKey,
        field: String,
        value: Value,
    },
    Existing {
        folder: PathBuf,
    },
    Create {
        folder: String,
        id: String,
    },
    Reload {
        folder: PathBuf,
    },
    Discard,
    SaveAndSwitch,
    SaveMod,
    SaveTerrain,
    Status {
        contains: String,
    },
    Observe {
        key: RecordKey,
        provider: PackageId,
        fields: Value,
    },
    Target {
        id: Option<PackageId>,
        enabled: bool,
        order: Option<Vec<PackageId>>,
    },
    Height {
        space: String,
        at: [i64; 2],
        radius: f32,
        delta: f32,
    },
    Paint {
        space: String,
        at: [i64; 2],
        radius: f32,
        layer: TerrainLayerKey,
    },
    Sample {
        space: String,
        at: [i64; 2],
        height: f32,
        paint: TerrainLayerKey,
    },
    Pause {
        name: String,
    },
    Capture {
        #[serde(default)]
        name: Option<String>,
    },
}

#[derive(Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PlacementCommand {
    Open { source: PackageId },
    Profile,
    ApplyPose { pose: mundus_world::Pose },
    Remove,
    Drop,
    Undo,
    Redo,
    Save,
    Reload,
}

impl From<PlacementCommand> for EditCommand {
    fn from(command: PlacementCommand) -> Self {
        match command {
            PlacementCommand::Open { source } => Self::Open(source),
            PlacementCommand::Profile => Self::Profile,
            PlacementCommand::ApplyPose { pose } => Self::ApplyPose(pose),
            PlacementCommand::Remove => Self::Remove,
            PlacementCommand::Drop => Self::Drop,
            PlacementCommand::Undo => Self::Undo,
            PlacementCommand::Redo => Self::Redo,
            PlacementCommand::Save => Self::Save,
            PlacementCommand::Reload => Self::Reload,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GestureEvent {
    Press,
    Move,
    Release,
    Cancel,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub(in crate::editor) enum Widget {
    Save,
    SaveSelected,
    CopyField,
    CopyOverride,
    CopyNew,
    CreatePatch,
    BrowsePlacements,
    AffectedPlacements,
    FirstPlacement,
    ComparePlacement,
    WinningPlacementBase,
    RecordSearch,
    RecordPackageFilter,
    RecordAllPackages,
    RecordActiveOnly,
    RecordHistory,
    RecordSuggestedColumns,
    RecordAllColumns,
    RecordDifferences,
    RecordApplyCell,
    RecordVersionActions,
    RecordFields,
    World,
    RecordsTab,
    DetachRecords,
    AttachRecords,
    Changes,
    Terrain,
    OpenPlacement,
    ReturnProfile,
    UndoPlacement,
    RedoPlacement,
}

#[derive(Resource, Default)]
pub(crate) struct Widgets {
    fixed: BTreeMap<Widget, egui::Rect>,
    named: BTreeMap<(String, String), egui::Rect>,
}

#[derive(Resource, Default)]
pub(crate) struct DetachedWidgets(pub(in crate::editor) Widgets);

impl Widgets {
    pub(in crate::editor) fn clear(&mut self) {
        self.fixed.clear();
        self.named.clear();
    }

    pub(in crate::editor) fn note(
        &mut self,
        widget: Widget,
        response: &egui::Response,
        clip: egui::Rect,
    ) {
        let visible = response.rect.intersect(clip);
        if response.enabled() && visible.is_positive() {
            self.fixed.insert(widget, visible);
        }
    }

    pub(in crate::editor) fn note_named(
        &mut self,
        group: &str,
        id: &str,
        response: &egui::Response,
        clip: egui::Rect,
    ) {
        let visible = response.rect.intersect(clip);
        if response.enabled() && visible.is_positive() {
            self.named
                .insert((group.to_owned(), id.to_owned()), visible);
        }
    }

    fn record_rects(&self) -> Vec<Value> {
        self.named.iter().map(|((group, id), rect)| {
            json!({"group": group, "id": id, "rect": [[rect.left(), rect.top()], [rect.right(), rect.bottom()]]})
        }).collect()
    }
}

struct Click {
    position: egui::Pos2,
    pressed: bool,
}

fn click_widget(proof: &mut Proof, rect: Option<egui::Rect>, mut input: Mut<EguiInput>) -> bool {
    let events = &mut input.0.events;
    if let Some(click) = &mut proof.click {
        events.push(egui::Event::PointerButton {
            pos: click.position,
            button: egui::PointerButton::Primary,
            pressed: !click.pressed,
            modifiers: egui::Modifiers::NONE,
        });
        if click.pressed {
            proof.click = None;
            return true;
        }
        click.pressed = true;
    } else if let Some(rect) = rect {
        let position = rect.center();
        events.push(egui::Event::PointerMoved(position));
        proof.click = Some(Click {
            position,
            pressed: false,
        });
    }
    false
}

type ResidentDraw = (Entity, AssetId<Mesh>, AssetId<StandardMaterial>);
type ResidentGroup = (Entity, Option<AssetId<Mesh>>, u32);

struct RenderWitness {
    world: Arc<mundus_world::NativeWorld>,
    resources: Option<Arc<mundus_cook::resources::PreparedResources>>,
    draws: Vec<ResidentDraw>,
    groups: Vec<ResidentGroup>,
}

impl RenderWitness {
    fn observe(
        workspace: &Workspace,
        index: &SceneIndex,
        stream: &Stream,
        space: &str,
    ) -> Result<Self, String> {
        let draws = ["sculpture-west", "obelisk"]
            .into_iter()
            .map(|name| {
                let draw = stream
                    .mesh_placement(space, name)
                    .ok_or_else(|| format!("{name} has no resident proof draw"))?;
                Ok((draw.entity, draw.mesh, draw.material))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            world: index.0.clone(),
            resources: workspace.prepared_resources().cloned(),
            draws,
            groups: stream.startup_static_groups(space).collect(),
        })
    }
}

#[cfg(feature = "render-debug")]
#[derive(Component)]
struct ProofMainPassSize(UVec2);

#[cfg(feature = "render-debug")]
fn extract_main_pass_size(
    mut commands: Commands,
    eyes: bevy::render::Extract<
        Query<(&bevy::render::sync_world::RenderEntity, &ProofMainPassSize), With<MainEye>>,
    >,
) {
    for (eye, size) in &eyes {
        commands.entity(eye.id()).insert(bevy::camera::MainPassResolutionOverride(size.0));
    }
}

#[derive(Resource)]
pub(crate) struct Proof {
    dir: PathBuf,
    steps: Vec<Step>,
    started: Instant,
    captured: Option<Result<(), String>>,
    requested: bool,
    baseline: Option<RenderWitness>,
    click: Option<Click>,
    #[cfg(feature = "render-debug")]
    view_motion: Option<view_route::Motion>,
    #[cfg(feature = "render-debug")]
    motion_capture_pending: usize,
    #[cfg(feature = "render-debug")]
    motion_capture_error: Option<String>,
    #[cfg(feature = "render-debug")]
    witness_planes: Option<PathBuf>,
    gesture_anchor: Option<Vec2>,
    pointer_pending: bool,
    pick_pending: bool,
    finish_with_spawn_capture: bool,
    pub(crate) complete: bool,
}

pub(crate) fn install(
    app: &mut App,
    dir: PathBuf,
    finish_with_spawn_capture: bool,
) -> Result<(), Box<dyn Error>> {
    let steps: Vec<Step> = serde_json::from_slice(&fs::read(dir.join("steps.json"))?)?;
    if steps.is_empty() || !app.world().contains_resource::<Mode>() {
        return Err("The active mod proof needs an installed Editor and at least one step".into());
    }
    #[cfg(feature = "render-debug")]
    if steps.iter().any(|step| matches!(step, Step::QueueUnrelatedRenderShader)) {
        crate::render::diagnostics::install_unrelated_shader_probe(app);
    }
    #[cfg(feature = "render-debug")]
    {
        if steps.iter().any(|step| matches!(step, Step::MeasureWorkbenchView { .. })) {
            view_route::install(app)?;
        }
        if steps.iter().any(|step| matches!(step, Step::SetMainPassSize { .. })) {
            app.sub_app_mut(bevy::render::RenderApp)
                .add_systems(bevy::render::ExtractSchedule, extract_main_pass_size);
        }
        if steps.iter().skip(1).any(|step| matches!(step, Step::OmitMainEyeGrass)) {
            return Err("omit_main_eye_grass must be the first proof step".into());
        }
        if matches!(steps.first(), Some(Step::OmitMainEyeGrass)) {
            app.add_observer(|eye: On<Add<MainEye>>, mut commands: Commands| {
                commands.entity(eye.entity).insert(bevy_grass::NoGrass);
            });
            app.world_mut().resource_mut::<Mode>().proof_step = 1;
        }
    }
    app.insert_resource(Proof {
        dir,
        steps,
        started: Instant::now(),
        captured: None,
        requested: false,
        baseline: None,
        click: None,
        #[cfg(feature = "render-debug")]
        view_motion: None,
        #[cfg(feature = "render-debug")]
        motion_capture_pending: 0,
        #[cfg(feature = "render-debug")]
        motion_capture_error: None,
        #[cfg(feature = "render-debug")]
        witness_planes: None,
        gesture_anchor: None,
        pointer_pending: false,
        pick_pending: false,
        finish_with_spawn_capture,
        complete: false,
    })
    .init_resource::<Widgets>()
    .init_resource::<DetachedWidgets>()
    .add_systems(
        Update,
        run.after(super::poll).after(crate::render::update_views),
    );
    Ok(())
}

fn append(dir: &Path, event: Value) -> Result<(), String> {
    println!("MOD_RECEIPT {event}");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("observations.jsonl"))
        .map_err(|error| error.to_string())?;
    writeln!(file, "{event}").map_err(|error| error.to_string())
}

#[derive(SystemParam)]
struct WorkbenchProof<'w, 's> {
    widgets: Res<'w, Widgets>,
    tab: ResMut<'w, Tab>,
    input: Query<
        'w,
        's,
        (
            &'static mut EguiInput,
            &'static mut EguiContext,
            &'static Camera,
        ),
        (With<PrimaryEguiContext>, Without<RecordsContext>),
    >,
    eye: Query<'w, 's, (Entity, &'static Camera), With<MainEye>>,
    records_window: Res<'w, RecordsWindow>,
    records_input: Query<
        'w,
        's,
        (
            &'static mut EguiInput,
            &'static RenderTarget,
            &'static Camera,
        ),
        (With<RecordsContext>, Without<PrimaryEguiContext>),
    >,
    detached_widgets: Res<'w, DetachedWidgets>,
    windows: Query<'w, 's, (Entity, &'static Window, Has<bevy::window::PrimaryWindow>)>,
    world_cameras: Query<'w, 's, Entity, With<Camera3d>>,
    main_output: Res<'w, MainViewOutput>,
    keys: Res<'w, ButtonInput<KeyCode>>,
    picks: Option<ResMut<'w, ScriptedPicks>>,
    #[cfg(feature = "render-debug")]
    view_witness: Option<ResMut<'w, view_route::Witness>>,
    #[cfg(feature = "render-debug")]
    diagnostics: Option<ResMut<'w, crate::render::diagnostics::Diagnostics>>,
    #[cfg(feature = "render-debug")]
    streaming_phase: Option<Res<'w, crate::frame_budget::StreamingPhase>>,
    #[cfg(feature = "render-debug")]
    frame: Res<'w, bevy::diagnostic::FrameCount>,
}

fn run(
    mut commands: Commands,
    mut proof: ResMut<Proof>,
    mut workspace: ResMut<Workspace>,
    mut mode: ResMut<Mode>,
    mut terrain: Option<ResMut<PackageTerrainEditor>>,
    mut stream: ResMut<Stream>,
    index: Res<SceneIndex>,
    records: Res<SessionRecords>,
    mut pilot: ResMut<Pilot>,
    pointer: Option<ResMut<PlacementPointer>>,
    budget: Option<Res<HostGrant>>,
    mut workbench: WorkbenchProof,
    mut exit: MessageWriter<AppExit>,
    outline: Option<Res<crate::render::selection_outline::SelectionOutline>>,
) {
    if proof.complete {
        return;
    }
    if proof.started.elapsed() > Duration::from_secs(120) {
        let _ = append(
            &proof.dir,
            json!({"error":"Active mod proof timed out", "step":mode.proof_step, "status":workspace.status()}),
        );
        exit.write(AppExit::error());
        return;
    }
    if workspace.busy()
        || mode.editing()
        || terrain.as_ref().is_some_and(|editor| editor.busy())
        || !stream.motion_ready(&pilot.space)
        || !stream.startup_color_pages_published(&pilot.space)
    {
        return;
    }
    let step = mode.proof_step;
    if step == proof.steps.len() {
        let _ = append(&proof.dir, json!({"complete":true, "steps":step}));
        proof.complete = true;
        if !proof.finish_with_spawn_capture {
            exit.write(AppExit::Success);
        }
        return;
    }
    if matches!(proof.steps[step], Step::Capture { .. })
        && (workspace.outline_lookup_pending()
            || outline.is_some_and(|outline| !outline.ready_for_capture()))
    {
        return;
    }
    if let Some(result) = placement_step(
        &mut proof,
        step,
        &mut workspace,
        &mut pilot,
        &index,
        pointer,
        budget,
        workbench.input.single_mut().ok().map(|(input, ..)| input),
    ) {
        match result {
            Ok(true) => mode.proof_step += 1,
            Ok(false) => {}
            Err(error) => {
                let _ = append(&proof.dir, json!({"error":error,"step":step}));
                exit.write(AppExit::error());
            }
        }
        return;
    }
    #[cfg(feature = "render-debug")]
    if matches!(proof.steps[step], Step::QueueUnrelatedRenderShader) {
        mode.proof_step += 1;
        return;
    }
    #[cfg(feature = "render-debug")]
    if let Step::WorkbenchHover { position } = proof.steps[step] {
        if let Ok((mut input, ..)) = workbench.input.single_mut() {
            input.0.events.push(egui::Event::PointerMoved(position.into()));
            mode.proof_step += 1;
        }
        return;
    }
    #[cfg(feature = "render-debug")]
    if let Step::WorkbenchClick { position } = proof.steps[step] {
        let rect = egui::Rect::from_center_size(position.into(), egui::Vec2::splat(1.));
        if let Ok((input, ..)) = workbench.input.single_mut()
            && click_widget(&mut proof, Some(rect), input)
        {
            mode.proof_step += 1;
        }
        return;
    }
    #[cfg(feature = "render-debug")]
    if let Step::WorkbenchKey {
        ref key,
        shift,
        ctrl,
        alt,
    } = proof.steps[step]
    {
        let Some(key) = egui::Key::from_name(key) else {
            let _ = append(
                &proof.dir,
                json!({"error":format!("unknown workbench key {key}"),"step":step}),
            );
            exit.write(AppExit::error());
            return;
        };
        if let Ok((mut input, ..)) = workbench.input.single_mut() {
            let modifiers = egui::Modifiers {
                shift,
                ctrl,
                alt,
                command: ctrl,
                ..Default::default()
            };
            for pressed in [true, false] {
                input.0.events.push(egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat: false,
                    modifiers,
                });
            }
            mode.proof_step += 1;
        }
        return;
    }
    if let Step::ClickWidget { widget } = proof.steps[step] {
        let result = workbench
            .click(proof.as_mut(), widget)
            .and_then(|completed| {
                if completed {
                    append(&proof.dir, json!({"clicked_widget":format!("{widget:?}")}))?;
                    mode.proof_step += 1;
                }
                Ok(())
            });
        if let Err(error) = result {
            let _ = append(&proof.dir, json!({"error":error,"step":step}));
            exit.write(AppExit::error());
        }
        return;
    }
    if matches!(
        proof.steps[step],
        Step::ClickRecordWidget { .. }
            | Step::RecordText { .. }
            | Step::RecordScroll { .. }
            | Step::ObserveRecords { .. }
    ) {
        let result = records_input(&mut proof, step, &workspace, &mut workbench);
        match result {
            Ok(true) => mode.proof_step += 1,
            Ok(false) => {}
            Err(error) => {
                let _ = append(&proof.dir, json!({"error":error,"step":step}));
                exit.write(AppExit::error());
            }
        }
        return;
    }
    if let Some(result) = workbench.records_window_step(&mut proof, step, &mut commands, &pilot) {
        match result {
            Ok(true) => mode.proof_step += 1,
            Ok(false) => {}
            Err(error) => {
                let _ = append(&proof.dir, json!({"error":error,"step":step}));
                exit.write(AppExit::error());
            }
        }
        return;
    }
    if let Some(result) = workbench.step(&mut proof, step, &mut commands, &pilot, &index, &stream) {
        match result {
            Ok(true) => mode.proof_step += 1,
            Ok(false) => {}
            Err(error) => {
                let _ = append(&proof.dir, json!({"error":error,"step":step}));
                exit.write(AppExit::error());
            }
        }
        return;
    }
    match proof.steps[step] {
        Step::Select { .. } | Step::OpenRecord { .. } | Step::Compare { .. } => {
            *workbench.tab = Tab::Records;
        }
        Step::SearchPlacement { .. } => *workbench.tab = Tab::World,
        _ => {}
    }
    mode.proof_step += 1;
    let mut captured = proof.captured.take();
    let mut requested = proof.requested;
    let mut baseline = proof.baseline.take();
    let result = execute(
        &proof.steps[step],
        &proof.dir,
        &mut workspace,
        &mut mode,
        terrain.as_deref_mut(),
        &mut stream,
        &pilot,
        &index,
        &records,
        &mut commands,
        &mut captured,
        &mut requested,
        &mut baseline,
    );
    proof.captured = captured;
    proof.requested = requested;
    proof.baseline = baseline;
    match result {
        Ok(true) => {}
        Ok(false) => mode.proof_step -= 1,
        Err(error) => {
            let _ = append(&proof.dir, json!({"error":error, "step":step}));
            exit.write(AppExit::error());
        }
    }
}

impl WorkbenchProof<'_, '_> {
    fn click(&mut self, proof: &mut Proof, widget: Widget) -> Result<bool, String> {
        let detached = self.records_window.detached()
            && matches!(
                widget,
                Widget::AttachRecords
                    | Widget::RecordSearch
                    | Widget::RecordPackageFilter
                    | Widget::RecordAllPackages
                    | Widget::RecordActiveOnly
                    | Widget::RecordHistory
                    | Widget::RecordSuggestedColumns
                    | Widget::RecordAllColumns
                    | Widget::RecordDifferences
                    | Widget::RecordApplyCell
                    | Widget::RecordVersionActions
                    | Widget::RecordFields
                    | Widget::CopyField
                    | Widget::CopyOverride
                    | Widget::CopyNew
                    | Widget::CreatePatch
                    | Widget::Save
            );
        if detached {
            let Ok((input, ..)) = self.records_input.single_mut() else {
                return Ok(false);
            };
            Ok(click_widget(
                proof,
                self.detached_widgets.0.fixed.get(&widget).copied(),
                input,
            ))
        } else {
            let (input, ..) = self.input.single_mut().map_err(|error| error.to_string())?;
            Ok(click_widget(
                proof,
                self.widgets.fixed.get(&widget).copied(),
                input,
            ))
        }
    }

    fn records_window_step(
        &mut self,
        proof: &mut Proof,
        step: usize,
        commands: &mut Commands,
        pilot: &Pilot,
    ) -> Option<Result<bool, String>> {
        let action = &proof.steps[step];
        if !matches!(
            action,
            Step::ObserveRecordsWindow { .. }
                | Step::CaptureRecordsWindow { .. }
                | Step::RecordsWindowFocus { .. }
                | Step::RecordsWindowShortcut { .. }
                | Step::RecordsWindowGesture { .. }
                | Step::CloseRecordsWindow
        ) {
            return None;
        }
        Some((|| {
            let headless = matches!(self.main_output.as_ref(), MainViewOutput::Image { .. });
            let window = self.records_window.window();
            match action {
                Step::ObserveRecordsWindow { name, detached } => {
                    if window.is_some() != *detached {
                        return Ok(false);
                    }
                    let (eye_entity, eye) = self.eye.single().map_err(|error| error.to_string())?;
                    let secondary = self.records_input.single().ok().map(|(_, target, camera)| {
                        json!({
                            "target": format!("{target:?}"),
                            "size": camera.physical_target_size().map(|size| size.to_array()),
                            "scale": camera.target_scaling_factor(),
                        })
                    });
                    if *detached
                        && secondary
                            .as_ref()
                            .is_none_or(|value| value["size"].is_null())
                    {
                        return Ok(false);
                    }
                    append(
                        &proof.dir,
                        json!({
                            "records_window": name,
                            "window": window.map(Entity::to_bits),
                            "secondary": secondary,
                            "world_cameras": self.world_cameras.iter().map(Entity::to_bits).collect::<Vec<_>>(),
                            "world_eye": eye_entity.to_bits(),
                            "viewport": eye.physical_viewport_rect().map(|view| [view.min.to_array(), view.max.to_array()]),
                            "pose": pilot.pose,
                            "tab": format!("{:?}", *self.tab),
                        "global_w_pressed": self.keys.pressed(KeyCode::KeyW),
                            "focus": self.windows.iter().map(|(id, window, primary)| json!({
                                "id": id.to_bits(), "primary": primary, "focused": window.focused,
                            })).collect::<Vec<_>>(),
                        }),
                    )?;
                }
                Step::CaptureRecordsWindow { name } => {
                    if let Some(result) = proof.captured.take() {
                        result?;
                        proof.requested = false;
                    } else {
                        if !proof.requested {
                            let Ok((_, target, _)) = self.records_input.single() else {
                                return Ok(false);
                            };
                            let path = capture_path(&proof.dir, name)?;
                            proof.requested = true;
                            commands.spawn(Screenshot(target.clone())).observe(
                                move |event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                                    proof.captured = Some(write_capture(&event.image, &path));
                                },
                            );
                        }
                        return Ok(false);
                    }
                }
                Step::RecordsWindowFocus { detached } => {
                    if !headless {
                        return Err("Synthetic window focus requires --headless".into());
                    }
                    let secondary = window.ok_or("Records window is docked")?;
                    let focus = *detached;
                    commands.queue(move |world: &mut World| {
                        let primary = world
                            .query_filtered::<Entity, With<bevy::window::PrimaryWindow>>()
                            .iter(world)
                            .next()
                            .unwrap_or_else(|| {
                                world
                                    .spawn((Window::default(), bevy::window::PrimaryWindow))
                                    .id()
                            });
                        for (window, focused) in [(primary, !focus), (secondary, focus)] {
                            if let Some(mut data) = world.get_mut::<Window>(window) {
                                data.focused = focused;
                            }
                            let change = bevy::window::WindowFocused { window, focused };
                            world.write_message(change.clone());
                            world.write_message(bevy::window::WindowEvent::from(change));
                        }
                    });
                }
                Step::RecordsWindowShortcut { redo } => {
                    let mut input = if window.is_some() {
                        let (input, ..) = self
                            .records_input
                            .single_mut()
                            .map_err(|error| error.to_string())?;
                        input
                    } else {
                        let (input, ..) =
                            self.input.single_mut().map_err(|error| error.to_string())?;
                        input
                    };
                    if headless {
                        input.focused = window
                            .and_then(|id| self.windows.get(id).ok())
                            .is_none_or(|(_, window, _)| window.focused);
                    }
                    for pressed in [true, false] {
                        input.events.push(egui::Event::Key {
                            key: egui::Key::Z,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers: egui::Modifiers {
                                ctrl: true,
                                command: true,
                                shift: *redo,
                                ..default()
                            },
                        });
                    }
                }
                Step::RecordsWindowGesture { detached } => {
                    use bevy::{
                        input::{
                            ButtonState,
                            keyboard::{Key, KeyboardInput},
                            mouse::{MouseButtonInput, MouseMotion},
                        },
                        window::{CursorMoved, WindowEvent},
                    };
                    if !headless {
                        return Err("Synthetic window gestures require --headless".into());
                    }
                    let (target, ..) = self
                        .windows
                        .iter()
                        .find(|(_, _, primary)| *primary != *detached)
                        .ok_or("Missing synthetic input window")?;
                    let key = KeyboardInput {
                        key_code: KeyCode::KeyW,
                        logical_key: Key::Character("w".into()),
                        state: ButtonState::Pressed,
                        text: Some("w".into()),
                        repeat: false,
                        window: target,
                    };
                    let pos = Vec2::new(700., 300.);
                    let press_key = *detached;
                    commands.queue(move |world: &mut World| {
                        if let Some(mut window) = world.get_mut::<Window>(target) {
                            window.set_cursor_position(Some(pos));
                        }
                        if press_key {
                            // Keep W held through the focus transfer. This also reaches
                            // Bevy's normal global keyboard resource.
                            world.write_message(key.clone());
                            world.write_message(WindowEvent::from(key));
                        }
                        for event in [
                            CursorMoved {
                                window: target,
                                position: pos,
                                delta: None,
                            }
                            .into(),
                            MouseButtonInput {
                                window: target,
                                button: MouseButton::Right,
                                state: ButtonState::Pressed,
                            }
                            .into(),
                            MouseMotion {
                                delta: Vec2::new(18., 0.),
                            }
                            .into(),
                            MouseButtonInput {
                                window: target,
                                button: MouseButton::Right,
                                state: ButtonState::Released,
                            }
                            .into(),
                        ] {
                            world.write_message::<WindowEvent>(event);
                        }
                    });
                }
                Step::CloseRecordsWindow => {
                    if !headless {
                        return Err("Synthetic window close requires --headless".into());
                    }
                    let window = window.ok_or("Records window is docked")?;
                    commands.write_message(bevy::window::WindowCloseRequested { window });
                }
                _ => unreachable!(),
            }
            Ok(true)
        })())
    }

    fn step(
        &mut self,
        proof: &mut Proof,
        index: usize,
        commands: &mut Commands,
        pilot: &Pilot,
        scene: &SceneIndex,
        stream: &Stream,
    ) -> Option<Result<bool, String>> {
        let step = &proof.steps[index];
        #[cfg(feature = "render-debug")]
        if let Step::CaptureWorkbenchFrame { name, modes, pixels } = step {
            return Some((|| {
                if !matches!(self.main_output.as_ref(), MainViewOutput::Image { .. }) {
                    return Err("Workbench frame witnesses require --headless".into());
                }
                let diagnostics = self.diagnostics.as_deref_mut().ok_or("Missing workbench diagnostics")?;
                if !proof.requested {
                    let path = capture_path(&proof.dir, name)?;
                    let planes = proof.dir.join(format!("{name}-planes"));
                    let request = diagnostics.start_workbench_witness(planes, modes, pixels.iter().copied().map(UVec2::from_array).collect())?;
                    proof.requested = true;
                    append(&proof.dir, json!({"workbench_frame_requested": name, "app_frame": self.frame.0, "diagnostic_request": request}))?;
                    crate::main_view::screenshot(commands).observe(
                        move |event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                            proof.captured = Some(write_capture(&event.image, &path));
                        },
                    );
                    return Ok(false);
                }
                if let Some(result) = diagnostics.workbench_witness() {
                    proof.witness_planes = Some(result?);
                }
                if proof.captured.is_none() || proof.witness_planes.is_none() {
                    return Ok(false);
                }
                proof.captured.take().expect("observed workbench screenshot")?;
                let planes = proof.witness_planes.take().expect("observed diagnostic planes");
                append(&proof.dir, json!({"workbench_frame": name, "planes": planes}))?;
                proof.requested = false;
                Ok(true)
            })());
        }
        #[cfg(feature = "render-debug")]
        if let Step::MeasureWorkbenchView { name, frames, yaw_pixels, capture_every } = step {
            return Some((|| {
                if !matches!(self.main_output.as_ref(), MainViewOutput::Image { .. }) {
                    return Err("Workbench measurements require --headless".into());
                }
                if self.streaming_phase.as_deref().is_some_and(|phase| phase.is_initial_loading()) {
                    return Ok(false);
                }
                let Ok((_, eye)) = self.eye.single() else { return Ok(false); };
                let Some(viewport) = eye.physical_viewport_rect() else { return Ok(false); };
                let witness = self.view_witness.as_deref_mut().ok_or("Missing workbench measurement witness")?;
                let name = name.clone();
                let frames = *frames;
                let yaw_pixels = *yaw_pixels;
                let data = || json!({"scene": pilot.space, "pose": pilot.pose,
                    "viewport": [viewport.min.to_array(), viewport.max.to_array()],
                    "streaming": stream.placement_inspection_counters()});
                if proof.view_motion.is_none() {
                    if let Some(every) = capture_every {
                        if *every == 0 || *every >= frames || frames.saturating_sub(1) / *every > 32 || yaw_pixels == 0. {
                            return Err("Motion capture requires a moving phase with one to 32 Image samples".into());
                        }
                        capture_path(&proof.dir, &name)?;
                    }
                    append(&proof.dir, json!({"view_phase_begin": name, "frame": self.frame.0, "world": data()}))?;
                    let window = commands.spawn((Window { focused: true, ..default() }, bevy::window::PrimaryWindow)).id();
                    proof.view_motion = Some(view_route::Motion::new(window, frames, yaw_pixels)?);
                    witness.begin(name);
                    return Ok(false);
                }
                if let Some(error) = proof.motion_capture_error.take() {
                    return Err(error);
                }
                let motion = proof.view_motion.as_mut().expect("view motion started");
                if let Some(sample) = capture_every.and_then(|every| motion.capture_step(every)) {
                    let path = capture_path(&proof.dir, &format!("{name}-{sample:04}"))?;
                    let record = json!({
                        "view_motion_capture": name, "sample": sample, "image": path,
                        "app_frame": self.frame.0, "scene": pilot.space, "pose": pilot.pose,
                    });
                    proof.motion_capture_pending += 1;
                    crate::main_view::screenshot(commands).observe(
                        move |event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                            if let Err(error) = write_capture(&event.image, &path)
                                .and_then(|()| append(&proof.dir, record.clone()))
                            {
                                proof.motion_capture_error = Some(error);
                            }
                            proof.motion_capture_pending -= 1;
                        },
                    );
                }
                witness.update(self.frame.0, pilot);
                if !motion.step(commands, viewport) || proof.motion_capture_pending != 0 {
                    return Ok(false);
                }
                commands.entity(motion.window).despawn();
                proof.view_motion = None;
                witness.end();
                append(&proof.dir, json!({"view_phase_end": name, "frame": self.frame.0, "world": data()}))?;
                return Ok(true);
            })());
        }
        #[cfg(feature = "render-debug")]
        if matches!(step, Step::FinishWorkbenchMeasurements) {
            return Some(self.view_witness.as_ref().ok_or_else(|| "Missing workbench measurement witness".to_owned())
                .and_then(|witness| witness.finish(&proof.dir)));
        }

        #[cfg(feature = "render-debug")]
        if let Step::SetMainPassSize { size } = step {
            return Some((|| {
                if !self.windows.is_empty() {
                    return Err("The scaled main-pass proof requires --headless".into());
                }
                let (entity, eye) = self.eye.single().map_err(|err| err.to_string())?;
                let viewport = eye.physical_viewport_size().ok_or("MainEye viewport is unavailable")?;
                let size = UVec2::from_array(*size);
                if size.min_element() == 0 || !size.cmple(viewport).all() || size == viewport {
                    return Err("Expected a nonempty main pass smaller than the physical viewport".into());
                }
                commands.entity(entity).insert(ProofMainPassSize(size));
                append(&proof.dir, json!({
                    "main_pass_size": size.to_array(),
                    "physical_viewport_size": viewport.to_array(),
                }))?;
                Ok(true)
            })());
        }
        #[cfg(feature = "render-debug")]
        if let Step::MaterialProofQuad { eye_position, size, linear_rgba, unlit, blended } = step {
            return Some((|| {
                if !self.windows.is_empty() {
                    return Err("The material proof requires --headless".into());
                }
                let (eye, _) = self.eye.single().map_err(|err| err.to_string())?;
                let local = Vec3::from_array(*eye_position);
                let size = Vec2::from_array(*size);
                let [r, g, b, a] = *linear_rgba;
                if !local.is_finite() || local.z >= 0. || !size.is_finite()
                    || size.min_element() <= 0. || !linear_rgba.iter().all(|v| (0. ..=1.).contains(v))
                {
                    return Err("Expected positive size, linear RGBA fractions and a point in front of MainEye".into());
                }
                let unlit = *unlit;
                let blended = *blended;
                commands.queue(move |world: &mut World| {
                    let Some(camera) = world.get::<GlobalTransform>(eye).copied() else {
                        return;
                    };
                    let mesh = world.resource_mut::<Assets<Mesh>>().add(Rectangle::from_size(size));
                    let opaque_render_method = if world
                        .get::<bevy::core_pipeline::prepass::DeferredPrepass>(eye)
                        .is_some()
                    {
                        bevy::material::OpaqueRendererMethod::Deferred
                    } else {
                        bevy::material::OpaqueRendererMethod::Forward
                    };
                    let material = world.resource_mut::<Assets<StandardMaterial>>().add(
                        StandardMaterial {
                            base_color: Color::linear_rgba(r, g, b, a),
                            unlit,
                            alpha_mode: if blended { AlphaMode::Blend } else { AlphaMode::Opaque },
                            opaque_render_method,
                            ..default()
                        },
                    );
                    let pose = camera.compute_transform().mul_transform(Transform::from_translation(local));
                    world.spawn((Mesh3d(mesh), MeshMaterial3d(material), pose));
                });
                Ok(true)
            })());
        }
        if !matches!(
            step,
            Step::ResizeWorkbench { .. }
                | Step::ObserveWorkbench { .. }
                | Step::WorkbenchPick { .. }
        ) {
            return None;
        }
        Some((|| {
            if !self.windows.is_empty() {
                return Err("The workbench GPU proof requires --headless".into());
            }
            match step {
                Step::ResizeWorkbench { size, zoom } => {
                    let size = UVec2::from_array(*size);
                    if size.min_element() == 0 || !zoom.is_finite() || !(1.0..=2.0).contains(zoom) {
                        return Err(
                            "Expected a nonempty workbench size and zoom from 1 to 2".into()
                        );
                    }
                    let (_, mut context, _) =
                        self.input.single_mut().map_err(|err| err.to_string())?;
                    context.get_mut().set_zoom_factor(*zoom);
                    commands.queue(move |world: &mut World| {
                        let target = {
                            let mut output = world.resource_mut::<MainViewOutput>();
                            let MainViewOutput::Image {
                                target,
                                size: current,
                            } = &mut *output
                            else {
                                return;
                            };
                            *current = size;
                            target.clone()
                        };
                        {
                            let mut images = world.resource_mut::<Assets<Image>>();
                            let Some(mut image) = images.get_mut(&target) else {
                                return;
                            };
                            image.resize(Extent3d {
                                width: size.x,
                                height: size.y,
                                depth_or_array_layers: 1,
                            });
                        }
                        // CameraUpdateSystems runs before AssetEventSystems. Announce this
                        // synthetic resize before the render app can extract the new image.
                        world.write_message(AssetEvent::<Image>::Modified { id: target.id() });
                    });
                }
                Step::ObserveWorkbench { name } => {
                    let (entity, eye) = self.eye.single().map_err(|err| err.to_string())?;
                    let (_, mut context, ui) =
                        self.input.single_mut().map_err(|err| err.to_string())?;
                    let (Some(view), Some(ui_view)) =
                        (eye.physical_viewport_rect(), ui.physical_viewport_rect())
                    else {
                        return Ok(false);
                    };
                    append(
                        &proof.dir,
                        json!({
                            "workbench": name, "tab": format!("{:?}", *self.tab),
                            "room": pilot.space, "camera": pilot.pose, "eye": entity.to_bits(),
                            "viewport": [view.min.to_array(), view.max.to_array()],
                            "gui_viewport": [ui_view.min.to_array(), ui_view.max.to_array()],
                            "pixels_per_point": context.get_mut().pixels_per_point(),
                            "scene": format!("{:p}", Arc::as_ptr(&scene.0)),
                            "static_groups": format!("{:?}", stream.startup_static_groups(&pilot.space).collect::<Vec<_>>()),
                            "streaming": stream.placement_inspection_counters(),
                        }),
                    )?;
                }
                Step::WorkbenchPick { pixel, outside } => {
                    if !proof.pick_pending {
                        if self.picks.is_some() {
                            return Err(
                                "A capture pixel request already owns the viewport picker".into()
                            );
                        }
                        let mut picks = ScriptedPicks::new(vec![UVec2::from_array(*pixel)]);
                        picks.allow().map_err(str::to_owned)?;
                        commands.insert_resource(picks);
                        proof.pick_pending = true;
                        return Ok(false);
                    }
                    let picks = self
                        .picks
                        .as_deref_mut()
                        .ok_or("Missing workbench pick queue")?;
                    match picks.allow() {
                        Ok(false) => return Ok(false),
                        Ok(true) if *outside => return Err("Expected UI boundary rejection".into()),
                        Err(error)
                            if !outside || !error.contains("outside the physical viewport") =>
                        {
                            return Err(error.into());
                        }
                        _ => {}
                    }
                    commands.remove_resource::<ScriptedPicks>();
                    proof.pick_pending = false;
                    append(
                        &proof.dir,
                        json!({"workbench_pick": pixel, "outside": outside}),
                    )?;
                }
                _ => unreachable!(),
            }
            Ok(true)
        })())
    }
}

fn placement_step(
    proof: &mut Proof,
    step: usize,
    workspace: &mut Workspace,
    pilot: &mut Pilot,
    index: &SceneIndex,
    pointer: Option<ResMut<PlacementPointer>>,
    budget: Option<Res<HostGrant>>,
    input: Option<Mut<EguiInput>>,
) -> Option<Result<bool, String>> {
    let step = &proof.steps[step];
    let is_placement = matches!(
        step,
        Step::PlacementEdit { .. }
            | Step::PlacementPointer { .. }
            | Step::ObservePlacementPreview { .. }
            | Step::PlacementStatus { .. }
            | Step::ObserveNavigation { .. }
    );
    let run = || -> Result<bool, String> {
        match step {
            Step::PlacementEdit { command } => {
                workspace.placement_edit(
                    command.clone().into(),
                    pilot,
                    index,
                    budget.ok_or("Missing placement host grant")?.0,
                )?;
            }
            Step::ObservePlacementPreview { name, expected } => {
                let pointer = pointer.ok_or("Missing placement viewport")?;
                let Some(observation) = pointer
                    .observation
                    .as_ref()
                    .filter(|value| value["ready"] == true)
                else {
                    return Ok(false);
                };
                if !contains(observation, expected) {
                    return Err(format!("Expected {expected}; got {observation}"));
                }
                append(
                    &proof.dir,
                    json!({"preview": name, "value": observation, "camera": pilot.pose}),
                )?;
            }
            Step::PlacementPointer { event, delta } => {
                let mut pointer = pointer.ok_or("Missing placement viewport")?;
                if proof.pointer_pending {
                    let Some(accepted) = pointer.accepted.take() else {
                        return Ok(false);
                    };
                    if !accepted {
                        return Err("The viewport ignored a scripted pointer sample".into());
                    }
                    proof.pointer_pending = false;
                    pointer.awaiting = false;
                    append(
                        &proof.dir,
                        json!({"pointer_delta": delta, "accepted": accepted, "observation": pointer.observation}),
                    )?;
                    return Ok(true);
                }
                if matches!(event, GestureEvent::Press) {
                    proof.gesture_anchor = pointer.physical_handle;
                }
                let Some(anchor) = proof.gesture_anchor else {
                    return Ok(false);
                };
                let point = (anchor + Vec2::from_array(*delta)) / pointer.scale;
                let position = egui::pos2(point.x, point.y);
                let mut input = input.ok_or("Missing egui viewport input")?;
                let events = &mut input.0.events;
                match event {
                    GestureEvent::Press | GestureEvent::Release => {
                        let pressed = matches!(event, GestureEvent::Press);
                        if pressed {
                            events.push(egui::Event::PointerMoved(position));
                        }
                        events.push(egui::Event::PointerButton {
                            pos: position,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                    GestureEvent::Move => events.push(egui::Event::PointerMoved(position)),
                    GestureEvent::Cancel => events.push(egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }),
                }
                pointer.accepted = None;
                pointer.awaiting = true;
                proof.pointer_pending = true;
                return Ok(false);
            }
            Step::PlacementStatus { contains } => {
                let status = workspace.placement_status().unwrap_or_default();
                if !status.contains(contains) {
                    return Err(format!(
                        "Expected placement status containing {contains}; got {status}"
                    ));
                }
                append(&proof.dir, json!({"placement_status": status}))?;
            }
            Step::ObserveNavigation { name, room } => {
                if &pilot.space != room {
                    return Err(format!("Expected camera in {room}; got {}", pilot.space));
                }
                append(
                    &proof.dir,
                    json!({"navigation": name, "room": room, "pose": pilot.pose, "open": pilot.open}),
                )?;
            }
            _ => unreachable!(),
        }
        Ok(true)
    };
    is_placement.then(run)
}

#[allow(clippy::too_many_arguments)]
fn records_input(
    proof: &mut Proof,
    step: usize,
    workspace: &Workspace,
    workbench: &mut WorkbenchProof,
) -> Result<bool, String> {
    let action = &proof.steps[step];
    let main = match action {
        Step::ClickRecordWidget { group, .. } | Step::RecordScroll { group, .. } => {
            matches!(group.as_str(), "save_package" | "package_outcome" | "render_view")
        }
        Step::ObserveRecords { .. } => *workbench.tab == Tab::Changes,
        _ => false,
    };
    let detached = !main && workbench.records_window.detached();
    let (mut input, widgets) = if detached {
        let Ok((input, ..)) = workbench.records_input.single_mut() else {
            return Ok(false);
        };
        (input, &workbench.detached_widgets.0)
    } else {
        let (input, ..) = workbench
            .input
            .single_mut()
            .map_err(|error| error.to_string())?;
        (input, workbench.widgets.as_ref())
    };
    match action {
        Step::ClickRecordWidget { group, id } => {
            let group = group.clone();
            let id = id.clone();
            let rect = widgets.named.get(&(group.clone(), id.clone())).copied();
            if !click_widget(proof, rect, input) {
                return Ok(false);
            }
            append(&proof.dir, json!({"record_click": [group, id]}))?;
        }
        Step::RecordText { text, replace } => {
            let modifiers = egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            };
            if *replace {
                for pressed in [true, false] {
                    input.0.events.push(egui::Event::Key {
                        key: egui::Key::A,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers,
                    });
                }
            }
            if text.is_empty() {
                input.0.events.push(egui::Event::Key {
                    key: egui::Key::Backspace,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            } else {
                input.0.events.push(egui::Event::Text(text.clone()));
            }
        }
        Step::RecordScroll { group, id, delta } => {
            let Some(rect) = widgets.named.get(&(group.clone(), id.clone())) else {
                return Ok(false);
            };
            input
                .0
                .events
                .push(egui::Event::PointerMoved(rect.center()));
            input.0.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                phase: egui::TouchPhase::Move,
                delta: egui::vec2(delta[0], delta[1]),
                modifiers: egui::Modifiers::NONE,
            });
        }
        Step::ObserveRecords { name } => {
            append(
                &proof.dir,
                json!({
                    "records": name,
                    "value": workspace.records_observation(),
                    "widgets": widgets.record_rects(),
                }),
            )?;
        }
        _ => unreachable!("checked Records proof step"),
    }
    Ok(true)
}

fn execute(
    step: &Step,
    dir: &Path,
    workspace: &mut Workspace,
    mode: &mut Mode,
    mut terrain: Option<&mut PackageTerrainEditor>,
    stream: &mut Stream,
    pilot: &Pilot,
    index: &SceneIndex,
    records: &SessionRecords,
    commands: &mut Commands,
    captured: &mut Option<Result<(), String>>,
    requested: &mut bool,
    baseline: &mut Option<RenderWitness>,
) -> Result<bool, String> {
    let operation = match step {
        Step::OpenPicker => Some(Action::Open),
        Step::Cancel => Some(Action::Cancel),
        Step::Existing { folder } => Some(Action::Choose(Destination::Existing(folder.clone()))),
        Step::Reload { folder } => Some(Action::Choose(Destination::Reload(folder.clone()))),
        Step::Discard => Some(Action::Discard),
        Step::Keep => Some(Action::Keep),
        Step::SaveAndSwitch => Some(Action::Save),
        Step::Create { folder, id } => {
            let picker = mode.picker.as_mut().ok_or("The picker is closed")?;
            picker.folder.clone_from(folder);
            picker.id.clone_from(id);
            Some(Action::Create)
        }
        _ => None,
    };
    if let Some(operation) = operation {
        mode.dispatch(operation, workspace, terrain.as_deref(), pilot, index)?;
        return Ok(true);
    }
    match step {
        Step::SearchPlacement { query } => workspace.search_placement(query.clone()),
        Step::ListedPlacement { key, listed } => {
            if workspace.listed_placement(key) != *listed {
                return Err(format!("Expected placement {key} listed={listed}"));
            }
            append(dir, json!({"listed_placement":key,"listed":listed}))?;
        }
        Step::ObservePlacement { key, expected } => {
            let Some(found) = workspace.placement_observation(key) else {
                return Ok(false);
            };
            if !contains(&found, expected) {
                return Err(format!("Expected {expected}; got {found}"));
            }
            append(
                dir,
                json!({"placement":found,"streaming":stream.placement_inspection_counters()}),
            )?;
        }
        Step::PlacementCounters { phase } => {
            append(
                dir,
                json!({"phase":phase,"streaming":stream.placement_inspection_counters()}),
            )?;
        }
        Step::Select { key } => {
            workspace.dispatch(UiAction::Select(key.clone()), index, Some(mode))?
        }
        Step::OpenRecord { query } => {
            workspace.dispatch(UiAction::OpenRecord(query.clone()), index, Some(mode))?;
        }
        Step::Compare { key } => {
            if !workspace.selection_ready(key)? {
                return Ok(false);
            }
            workspace.dispatch(UiAction::Compare, index, Some(mode))?;
        }
        Step::ViewVersion { provider } => {
            workspace.dispatch(UiAction::ViewVersion(provider.clone()), index, Some(mode))?;
        }
        Step::Versions {
            key,
            viewed,
            columns,
        } => {
            if !workspace.selection_ready(key)? {
                return Ok(false);
            }
            let found = workspace
                .observed_versions(key)?
                .ok_or("Comparison is loading")?;
            if workspace.comparison_view(key) != Some(viewed)
                || found.as_array().is_none_or(|found| {
                    found.len() != columns.len()
                        || columns
                            .iter()
                            .zip(found)
                            .any(|(expected, found)| !contains(found, expected))
                })
            {
                return Err(format!(
                    "Expected {viewed} {columns:?}; got {:?} {found}",
                    workspace.comparison_view(key)
                ));
            }
            append(
                dir,
                json!({"comparison": key, "viewed": viewed, "columns": found}),
            )?;
        }
        Step::Cell {
            key,
            package,
            field,
            component,
        } => {
            if !workspace.selection_ready(key)? {
                return Ok(false);
            }
            workspace.dispatch(
                UiAction::SelectCell(CellEdit {
                    key: key.clone(),
                    package: package.clone(),
                    field: FieldPath {
                        field: field.clone(),
                        component: component.clone(),
                    },
                }),
                index,
                Some(mode),
            )?;
        }
        Step::CellValue { value } => workspace
            .cell_input()
            .ok_or("No writable cell selected")?
            .set(value.as_ref())?,
        Step::ApplyCell => {
            let key = workspace.selected_key().ok_or("Select a record first")?;
            if !workspace.selection_ready(&key)? {
                return Ok(false);
            }
            workspace.dispatch(UiAction::ApplyCell, index, Some(mode))?;
        }
        Step::Copy {
            package,
            folder,
            first_source,
        } => {
            let destination = if let Some(folder) = folder {
                CopyDestination::New {
                    package: package.clone(),
                    folder: folder.clone(),
                }
            } else {
                CopyDestination::Existing {
                    package: package.clone(),
                    first_source: first_source.clone(),
                }
            };
            workspace.dispatch(UiAction::Copy(destination), index, Some(mode))?;
        }
        Step::ChooseSave { packages } => workspace.choose_save_packages(packages.clone())?,
        Step::SaveOutcome { package, error } => {
            let actual = workspace
                .save_outcome(package)
                .ok_or("No save result for selected package")?;
            match (actual, error) {
                (Ok(()), None) => append(dir, json!({"saved":package}))?,
                (Err(actual), Some(expected)) if actual.contains(expected) => {
                    append(dir, json!({"failed":package,"reason":actual}))?
                }
                _ => return Err(format!("Expected {package} {error:?}; got {actual:?}")),
            }
        }
        Step::Undo => workspace.dispatch(UiAction::Undo, index, Some(mode))?,
        Step::Redo => workspace.dispatch(UiAction::Redo, index, Some(mode))?,
        Step::RememberWorld => {
            *baseline = Some(RenderWitness::observe(
                workspace,
                index,
                stream,
                &pilot.space,
            )?)
        }
        Step::ReusedWorld => {
            let observed = RenderWitness::observe(workspace, index, stream, &pilot.space)?;
            let baseline = baseline.as_ref().ok_or("No initial render witness")?;
            if !match (&baseline.resources, &observed.resources) {
                (Some(baseline), Some(current)) => Arc::ptr_eq(baseline, current),
                (None, None) => true,
                _ => false,
            } {
                return Err("Records operation replaced the prepared resources".into());
            }
            if !Arc::ptr_eq(&baseline.world, &observed.world)
                || baseline.draws != observed.draws
                || baseline.groups != observed.groups
            {
                return Err(
                    "The Records edit changed admitted world resources or static draws".into(),
                );
            }
            append(
                dir,
                json!({"reused_world":true, "space":pilot.space,
                "draws":format!("{:?}", observed.draws), "static_groups":observed.groups.len(),
                "color_pages_published":stream.startup_color_pages_published(&pilot.space)}),
            )?;
        }
        Step::SetField { key, field, value } => {
            return workspace.set_field_draft(key, field, value);
        }
        Step::ApplyDraft => workspace.apply_selected(index, Some(mode))?,
        Step::Apply { key, field, value } => {
            if !workspace.set_field_draft(key, field, value)? {
                return Ok(false);
            }
            workspace.apply_selected(index, Some(mode))?;
        }
        Step::Inspector {
            key,
            provider,
            fields,
            draft,
        } => {
            let Some((found, source)) = workspace.observed_inspector(key)? else {
                return Ok(false);
            };
            let has_draft = workspace.has_field_draft();
            if source != provider || *draft != has_draft || !contains(&found, fields) {
                return Err(format!(
                    "Expected inspector {provider} {fields} draft {draft}; got {source} {found} draft {has_draft}"
                ));
            }
            append(
                dir,
                json!({"inspector": key, "provider": source, "fields": found, "unapplied_draft": has_draft}),
            )?;
        }
        Step::EffectiveWeapon {
            key,
            provider,
            damage,
            mass_grams,
        } => {
            let records = records.current();
            let snapshot = records.snapshot();
            let Lookup::Found(winner) = snapshot.outcome(key) else {
                return Err(format!("{key} has no effective Put"));
            };
            let actual_provider = snapshot
                .package(winner.provider)
                .ok_or("Effective provider missing")?;
            let mundus_game::WeaponLookup::Found(weapon, _) =
                mundus_game::read_weapon(&records, key)?
            else {
                return Err(format!("{key} has no effective weapon"));
            };
            if (actual_provider, weapon.damage, weapon.mass_grams)
                != (provider, *damage, *mass_grams)
            {
                return Err(format!(
                    "Expected {provider} weapon {damage}/{mass_grams}; got {actual_provider} {}/{}",
                    weapon.damage, weapon.mass_grams
                ));
            }
            append(
                dir,
                json!({"effective_weapon": key, "provider": actual_provider,
                "damage": weapon.damage, "mass_grams": weapon.mass_grams, "visual_base": weapon.visual_base}),
            )?;
        }
        Step::SaveMod => workspace.save()?,
        Step::SaveTerrain => terrain.as_deref_mut().ok_or("No terrain editor")?.save()?,
        Step::Status { contains } => {
            let candidates = [
                Some(workspace.status()),
                mode.status.as_deref(),
                mode.picker
                    .as_ref()
                    .and_then(|picker| picker.error.as_deref()),
                terrain
                    .as_deref()
                    .and_then(|editor| editor.save_finished())
                    .and_then(|result| result.as_ref().err())
                    .map(String::as_str),
            ];
            let status = candidates
                .into_iter()
                .flatten()
                .find(|status| status.contains(contains))
                .ok_or_else(|| format!("Expected status {contains:?}; got {candidates:?}"))?;
            append(dir, json!({"status":status}))?;
        }
        Step::Observe {
            key,
            provider,
            fields,
        } => {
            let Some((found, source_provider, source)) = workspace.observed_record(key)? else {
                return Ok(false);
            };
            if source_provider != provider.as_str() || !contains(&found, fields) {
                return Err(format!(
                    "{key} expected {provider} {fields}; got {source_provider} {found}"
                ));
            }
            append(
                dir,
                json!({"record":key, "fields":found, "provider":source_provider, "source":source}),
            )?;
        }
        Step::Target { id, enabled, order } => {
            let game = mode.folder.as_ref().is_some_and(|path| mode.in_game(path));
            if mode.id != *id
                || game != *enabled
                || order.as_ref().is_some_and(|order| &mode.order != order)
            {
                return Err(format!(
                    "Unexpected target or order {:?} {game} {:?}",
                    mode.id, mode.order
                ));
            }
            append(
                dir,
                json!({"target":id,"enabled_in_game":game,"effective_order":mode.order,"profile":mode.draft.name,"selected":workspace.selected_key()}),
            )?;
        }
        Step::Height {
            space,
            at,
            radius,
            delta: _,
        }
        | Step::Paint {
            space,
            at,
            radius,
            layer: _,
        } => {
            let edit = match step {
                Step::Height { delta, .. } => BrushEdit::Height(*delta),
                Step::Paint { layer, .. } => BrushEdit::Paint(layer.clone()),
                _ => unreachable!(),
            };
            let room = stream
                .package_terrain(space)
                .ok_or("Space has no terrain")?;
            let center = std::array::from_fn(|axis| {
                room.grid.origin[axis] + at[axis] as f32 * room.grid.spacing
            });
            dispatch_brush(terrain, mode, stream, space, center, *radius, edit)?;
        }
        Step::Sample {
            space,
            at,
            height,
            paint,
        } => {
            let room = stream
                .package_terrain(space)
                .ok_or("Space has no terrain")?;
            let grid = terrain
                .as_deref()
                .and_then(|editor| editor.terrain(space))
                .ok_or("No active terrain")?;
            let [x, z] = std::array::from_fn(|axis| (at[axis] - room.cell_origin[axis]) as u32);
            let sample = grid.sample([x, z]).ok_or("Terrain sample outside grid")?;
            let layer = room
                .palette
                .get(&sample.material)
                .ok_or("Unknown sample layer")?;
            if (sample.height - height).abs() > 0.0001 || layer != paint {
                return Err(format!(
                    "Terrain {at:?} expected {height} {paint}; got {} {layer}",
                    sample.height
                ));
            }
            append(
                dir,
                json!({"terrain":room.key,"at":at,"height":sample.height,"paint":layer}),
            )?;
        }
        Step::Pause { name } => {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|value| value.is_ascii_alphanumeric() || value == b'-')
            {
                return Err("Pause name must be alphanumeric.".into());
            }
            fs::write(dir.join(format!("{name}.ready")), b"ready")
                .map_err(|error| error.to_string())?;
            return Ok(dir.join(format!("{name}.resume")).exists());
        }
        Step::Capture { name } => {
            if let Some(result) = captured.take() {
                result?;
                *requested = false;
            } else {
                if !*requested {
                    *requested = true;
                    let name = name.as_deref().unwrap_or("active-mod");
                    let path = capture_path(dir, name)?;
                    crate::main_view::screenshot(commands).observe(
                        move |event: On<ScreenshotCaptured>, mut proof: ResMut<Proof>| {
                            proof.captured = Some(write_capture(&event.image, &path));
                        },
                    );
                }
                return Ok(false);
            }
        }
        _ => unreachable!(),
    }
    Ok(true)
}

fn capture_path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || value == b'-')
    {
        return Err("Capture name must be alphanumeric.".into());
    }
    Ok(dir.join(format!("{name}.png")))
}

fn write_capture(image: &Image, path: &Path) -> Result<(), String> {
    let rgb = image
        .clone()
        .try_into_dynamic()
        .map_err(|error| error.to_string())?
        .into_rgb8();
    if !crate::route::contains_pixel_variation(rgb.as_raw()) {
        return Err("Active mod capture is uniform".into());
    }
    rgb.save(path).map_err(|error| error.to_string())
}

fn contains(found: &Value, expected: &Value) -> bool {
    match expected {
        Value::Object(expected) => expected
            .iter()
            .all(|(name, value)| found.get(name).is_some_and(|found| contains(found, value))),
        _ => found == expected,
    }
}
