//! One explicit installed authoring target for an open world.
use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

use bevy::{
    app::AppExit,
    prelude::*,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_egui::{EguiContext, EguiContexts, egui};
use mundus_cook::records::installation::{GameRoot, InstalledPackage, ProfileDraft};
use mundus_records::{PackageId, RecordKey, TerrainLayerKey};
use mundus_world::Pose;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{profiles::Selection, records::Workspace, terrain::PackageTerrainEditor};
use crate::{Pilot, SceneIndex, stream::Stream};

pub(crate) mod proof;

pub(crate) const CONTINUE_PROCESS: &str = "--internal-editor-continue";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Continuation {
    pub draft: Selection,
    pub folder: Option<PathBuf>,
    pub key: Option<RecordKey>,
    pub space: String,
    pub pose: Pose,
    pub edit: Option<PendingEdit>,
    pub proof_step: usize,
    pub records: super::records::Carry,
    pub open_portals: bool,
    pub placement_refresh: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) enum PendingEdit {
    Record {
        key: RecordKey,
        original: Value,
        value: Value,
    },
    Template {
        schema: String,
    },
    Import {
        source: String,
    },
    Brush {
        space: String,
        center: [f32; 2],
        radius: f32,
        edit: BrushEdit,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) enum BrushEdit {
    Height(f32),
    Smooth(f32),
    Paint(TerrainLayerKey),
}

#[derive(Clone, Resource, Default)]
pub(crate) struct Next(Arc<Mutex<Option<Continuation>>>);

impl Next {
    pub fn take(&self) -> io::Result<Option<Continuation>> {
        self.0
            .lock()
            .map(|mut next| next.take())
            .map_err(|error| io::Error::other(error.to_string()))
    }

    pub fn launch(
        continuation: Continuation,
        args: &[std::ffi::OsString],
        headless: bool,
    ) -> Result<AppExit, Box<dyn std::error::Error>> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg(CONTINUE_PROCESS)
            .args(args)
            .stdin(Stdio::piped())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or("could not open Editor continuation pipe")?;
        serde_json::to_writer(stdin, &continuation)?;
        if headless && !child.wait()?.success() {
            return Ok(AppExit::error());
        }
        Ok(AppExit::Success)
    }
}

#[derive(Clone)]
enum Destination {
    Existing(PathBuf),
    Create { folder: PathBuf, id: PackageId },
    ReadOnly,
    Reload(PathBuf),
}

#[derive(Default)]
struct Picker {
    folder: String,
    id: String,
    error: Option<String>,
    confirm: Option<Destination>,
    edit: Option<PendingEdit>,
}

enum Saving {
    Applied(Destination),
    Published(Destination),
}

#[derive(Resource)]
pub(crate) struct Mode {
    disk: ProfileDraft,
    draft: Selection,
    folder: Option<PathBuf>,
    id: Option<PackageId>,
    order: Vec<PackageId>,
    records_revision: u64,
    catalogue: Vec<(PathBuf, Result<InstalledPackage, String>)>,
    picker: Option<Picker>,
    saving: Option<Saving>,
    preparing: Option<Task<Result<Continuation, String>>>,
    switching: bool,
    resume: Option<PendingEdit>,
    proof_step: usize,
    pub(super) status: Option<String>,
}

impl Mode {
    pub fn new(
        disk: ProfileDraft,
        draft: Selection,
        active: Option<(PathBuf, PackageId)>,
        order: Vec<PackageId>,
        continuation: Option<&Continuation>,
    ) -> Self {
        let (folder, id) = active.unzip();
        Self {
            disk,
            draft,
            folder,
            id,
            order,
            records_revision: 0,
            catalogue: Vec::new(),
            picker: None,
            saving: None,
            preparing: None,
            switching: false,
            resume: continuation.and_then(|resume| resume.edit.clone()),
            proof_step: continuation.map_or(0, |continuation| continuation.proof_step),
            status: None,
        }
    }

    fn root(&self) -> &GameRoot {
        &self.disk.installed().root
    }

    pub(super) fn show_profile_status(&self, ui: &mut egui::Ui) {
        let name = &self.draft.name;
        if self.draft.profile.packages != self.disk.installed().profile.packages {
            ui.label(format!(
                "{name} · Editor session uses an unsaved package order"
            ));
        }
        ui.label(format!(
            "Game profile · {name} · Save profile in the profile browser"
        ));
    }

    fn in_game(&self, folder: &Path) -> bool {
        self.disk
            .installed()
            .profile
            .packages
            .iter()
            .any(|enabled| enabled == folder)
    }

    pub(super) fn open_picker(&mut self, edit: Option<PendingEdit>) -> Result<(), String> {
        if self.preparing.is_some() || self.saving.is_some() || self.switching {
            return Err("An active mod change is in progress.".into());
        }
        self.catalogue = self
            .root()
            .installed_package_folders()
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter(|folder| folder.starts_with("Data/Mods"))
            .map(|folder| {
                let package =
                    InstalledPackage::read(self.root(), &folder).map_err(|error| error.to_string());
                (folder, package)
            })
            .collect();
        self.picker = Some(Picker { edit, ..default() });
        Ok(())
    }

    pub(super) fn request(&mut self, edit: PendingEdit) -> Result<(), String> {
        self.open_picker(Some(edit))
    }

    fn cancel(&mut self) {
        self.picker = None;
        self.status = None;
    }

    fn choose(
        &mut self,
        destination: Destination,
        workspace: &Workspace,
        terrain: Option<&PackageTerrainEditor>,
        pilot: &Pilot,
    ) -> Result<(), String> {
        if workspace.busy() || terrain.is_some_and(PackageTerrainEditor::busy) {
            return Err("Wait for the current edit or save to finish.".into());
        }
        if matches!(&destination, Destination::Existing(path) if Some(path) == self.folder.as_ref())
            || matches!(&destination, Destination::ReadOnly if self.folder.is_none())
        {
            self.cancel();
            return Ok(());
        }
        let picker = self
            .picker
            .as_mut()
            .ok_or("Open the active mod picker first.")?;
        if (picker.edit.is_none() && workspace.active_dirty())
            || terrain.is_some_and(PackageTerrainEditor::dirty)
        {
            picker.confirm = Some(destination);
        } else {
            let reload = matches!(destination, Destination::Reload(_));
            self.prepare(destination, workspace, pilot, reload, false)?;
        }
        Ok(())
    }

    fn prepare(
        &mut self,
        destination: Destination,
        workspace: &Workspace,
        pilot: &Pilot,
        discard_records: bool,
        placement_refresh: bool,
    ) -> Result<(), String> {
        self.disk
            .check_current()
            .map_err(|error| error.to_string())?;
        let disk = self.disk.clone();
        let selection = self.draft.clone();
        let key = workspace.selected_key();
        let edit = self.picker.as_ref().and_then(|picker| picker.edit.clone());
        let proof_step = self.proof_step;
        let mut records = workspace.carry(discard_records)?;
        let profile_view = if placement_refresh {
            None
        } else {
            records
                .placement
                .as_mut()
                .and_then(|placement| placement.close_view())
        };
        let (space, pose, open_portals) =
            profile_view.unwrap_or_else(|| (pilot.space.clone(), pilot.pose, pilot.open));
        if let Destination::Reload(folder) = &destination
            && placement_refresh
            && workspace.placement_rebase()
        {
            let directory = self
                .root()
                .package_dir(folder)
                .map_err(|error| error.to_string())?;
            records.checkpoint.allow_manifest_change(&directory);
        }
        self.status = Some("Opening active mod…".into());
        self.preparing = Some(IoTaskPool::get().spawn(async move {
            let open = || -> io::Result<Continuation> {
                let root = &disk.installed().root;
                let folder = match destination {
                    Destination::Create { folder, id } => {
                        root.create_author_mod(&folder, id)?;
                        Some(folder)
                    }
                    Destination::Existing(folder) | Destination::Reload(folder) => Some(folder),
                    Destination::ReadOnly => None,
                };
                let mut candidate = selection.profile.clone();
                for extra in &records.folders {
                    if !candidate.packages.contains(extra) {
                        candidate.packages.push(extra.clone());
                    }
                }
                if let Some(folder) = &folder
                    && !candidate.packages.contains(folder)
                {
                    candidate.packages.push(folder.clone());
                }
                let candidate = root.select_profile(selection.name.clone(), candidate)?;
                crate::records_host::validate_installed_continuation(
                    &candidate,
                    Some(&records.checkpoint),
                )?;
                disk.check_current()?;
                Ok(Continuation {
                    draft: selection,
                    folder,
                    key,
                    space,
                    pose,
                    edit,
                    proof_step,
                    records,
                    open_portals,
                    placement_refresh,
                })
            };
            open().map_err(|error| error.to_string())
        }));
        self.picker = None;
        Ok(())
    }

    fn save_and_switch(
        &mut self,
        workspace: &mut Workspace,
        index: &SceneIndex,
    ) -> Result<(), String> {
        let destination = self
            .picker
            .as_mut()
            .and_then(|picker| picker.confirm.take())
            .ok_or("No pending mod change.")?;
        if let Err(error) = workspace.apply_field_draft(index) {
            self.picker.as_mut().expect("pending mod picker").confirm = Some(destination);
            return Err(error);
        }
        self.saving = Some(Saving::Applied(destination));
        Ok(())
    }

    fn report(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            if let Some(picker) = &mut self.picker {
                picker.error = Some(error);
            } else {
                self.status = Some(error);
            }
        }
    }

    pub(super) fn has_records_picker(&self) -> bool {
        self.picker.as_ref().is_some_and(|picker| {
            matches!(
                picker.edit,
                Some(
                    PendingEdit::Record { .. }
                        | PendingEdit::Template { .. }
                        | PendingEdit::Import { .. }
                )
            )
        })
    }

    pub(super) fn blocks_viewport(&self) -> bool {
        self.picker.is_some()
    }

    pub(super) fn editing(&self) -> bool {
        self.preparing.is_some() || self.saving.is_some() || self.switching
    }
}

pub(crate) fn poll(
    mut mode: ResMut<Mode>,
    next: Res<Next>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
    mut workspace: ResMut<Workspace>,
    mut terrain: Option<ResMut<PackageTerrainEditor>>,
    mut stream: ResMut<Stream>,
    mut exit: MessageWriter<AppExit>,
) {
    if mode.records_revision != workspace.revision() {
        let visible = workspace.visible();
        let snapshot = visible.snapshot();
        mode.order = snapshot
            .load_order()
            .iter()
            .filter_map(|&id| snapshot.package(id).cloned())
            .collect();
        mode.records_revision = workspace.revision();
    }
    if let Some(edit) = mode.resume.take() {
        match edit {
            PendingEdit::Brush {
                space,
                center,
                radius,
                edit,
            } => {
                if let Some(terrain) = terrain.as_deref_mut() {
                    let result = terrain.apply_intent(&space, center, radius, edit, &mut stream);
                    terrain.report(result);
                } else {
                    mode.status = Some("The active mod cannot edit terrain in this world.".into());
                }
            }
            edit => {
                let result = workspace.apply_pending(edit, &index);
                workspace.report(result);
            }
        }
    }
    if !workspace.busy()
        && !terrain.as_ref().is_some_and(|terrain| terrain.busy())
        && let Some(saving) = mode.saving.take()
    {
        let result = match saving {
            Saving::Applied(destination) => (|| {
                if workspace.active_field_draft() {
                    return Err(format!(
                        "Apply the edited field before switching. {}",
                        workspace.status()
                    ));
                }
                if workspace.active_dirty() {
                    workspace.save()?;
                }
                if let Some(terrain) = terrain.as_deref_mut()
                    && terrain.dirty()
                {
                    terrain.save()?;
                }
                mode.saving = Some(Saving::Published(destination));
                Ok(())
            })(),
            Saving::Published(destination) => {
                if workspace.active_dirty()
                    || terrain.as_ref().is_some_and(|terrain| terrain.dirty())
                {
                    Err("A save failed. Resolve the error in Records or Terrain before switching, or discard the pending edits.".into())
                } else {
                    mode.prepare(destination, &workspace, &pilot, false, false)
                }
            }
        };
        mode.report(result);
    }
    if !mode.editing() && !workspace.busy() && workspace.placement_refresh_pending() {
        if terrain.as_ref().is_some_and(|terrain| terrain.dirty()) {
            mode.status = Some("Placement is ready to reopen. Save the pending Terrain changes to keep them across reopening.".into());
        } else if !terrain.as_ref().is_some_and(|terrain| terrain.busy())
            && let Some(folder) = mode.folder.clone()
        {
            workspace.take_placement_refresh();
            let result = mode.prepare(Destination::Reload(folder), &workspace, &pilot, false, true);
            mode.report(result);
        }
    }
    if let Some(result) = mode
        .preparing
        .as_mut()
        .and_then(|task| block_on(poll_once(task)))
    {
        mode.preparing = None;
        match result {
            Ok(continuation) => {
                if let Ok(mut next) = next.0.lock() {
                    *next = Some(continuation);
                    mode.switching = true;
                    exit.write(AppExit::Success);
                } else {
                    mode.status = Some("Could not resume the Editor with this mod.".into());
                }
            }
            Err(error) => mode.status = Some(error),
        }
    }
}

enum Action {
    Open,
    Cancel,
    Choose(Destination),
    Create,
    Save,
    Discard,
    Keep,
}

pub(crate) fn panel(
    mut contexts: EguiContexts,
    mut mode: ResMut<Mode>,
    mut workspace: ResMut<Workspace>,
    terrain: Option<Res<PackageTerrainEditor>>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
    viewport: super::workbench::UiViewport,
    mut layout: ResMut<super::workbench::Layout>,
    mut tab: ResMut<super::workbench::Tab>,
    mut widgets: Option<ResMut<proof::Widgets>>,
    mut records_window: ResMut<super::workbench::records_window::RecordsWindow>,
    #[cfg(feature = "render-debug")] mut render_debug: Option<
        ResMut<crate::render::diagnostics::Diagnostics>,
    >,
    #[cfg(feature = "render-debug")] mut view_menu: Local<crate::render::diagnostics::ui::ViewMenu>,
    #[cfg(feature = "render-debug")] stream: Res<crate::stream::Stream>,
    #[cfg(feature = "render-debug")] mut images: ResMut<Assets<Image>>,
) -> Result {
    use super::workbench::{self, Tab, records_window::RecordsWindowCommand};

    let context = &contexts.ctx_mut()?.clone();
    workbench::use_dark_theme(context);
    let mut action = None;
    if let Some(widgets) = &mut widgets {
        widgets.clear();
    }
    workbench::header(context, &viewport, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (page, label, widget) in [
                (Tab::World, "World", proof::Widget::World),
                (Tab::Records, "Records", proof::Widget::RecordsTab),
                (Tab::Changes, "Changes", proof::Widget::Changes),
                (Tab::Terrain, "Terrain", proof::Widget::Terrain),
            ] {
                let response = ui.selectable_label(*tab == page, label);
                if let Some(widgets) = &mut widgets {
                    widgets.note(widget, &response, ui.clip_rect());
                }
                if response.clicked() {
                    if page == Tab::Records && records_window.detached() {
                        records_window.request(RecordsWindowCommand::Focus);
                    } else {
                        *tab = page;
                    }
                }
            }
            ui.separator();
            layout.menu(ui);
            #[cfg(feature = "render-debug")]
            if tab.shows_world_view()
                && let Some(diagnostics) = &mut render_debug
            {
                view_menu.menu(ui, diagnostics, |name, response, clip| {
                    if let Some(widgets) = &mut widgets {
                        widgets.note_named("render_view", name, response, clip);
                    }
                });
            }
            if tab.shows_world_view() {
                ui.label("Controls").on_hover_text(
                    "Left click: select · F: frame\nMiddle drag or Alt + left drag: orbit\nRight drag: look · Shift + middle/right drag: pan\nWheel: move toward or away from cursor\nWASD: fly · Q/E: down/up · Shift: fast",
                );
            }
            if ui
                .add_enabled(!mode.editing(), egui::Button::new("Choose active mod…"))
                .clicked()
            {
                action = Some(Action::Open);
            }
        });
        let show_package_status = ui.available_width() >= 720.;
        ui.horizontal(|ui| {
            ui.strong(format!("In scene · {}", pilot.space));
            ui.separator();
            ui.label(format!("Profile · {}", mode.draft.name));
            if let Some(id) = &mode.id {
                ui.strong(format!("Active mod · {id}"));
            } else {
                ui.strong("No active mod");
            }
            if show_package_status
                && ui.available_width() > 0.
                && let (Some(folder), Some(id)) = (&mode.folder, &mode.id)
            {
                let game = if mode.in_game(folder) {
                    "Enabled in Game"
                } else {
                    "Disabled in Game"
                };
                let status = mode
                    .order
                    .iter()
                    .position(|package| package == id)
                    .map_or_else(
                        || game.to_owned(),
                        |position| format!("Mod {} of {} · {game}", position + 1, mode.order.len()),
                    );
                ui.separator();
                ui.add(egui::Label::new(&status).truncate())
                    .on_hover_text(status);
            }
            if mode.picker.is_none()
                && let Some(status) = &mode.status
            {
                ui.add(egui::Label::new(status).truncate())
                    .on_hover_text(status);
            }
        });
    });
    #[cfg(feature = "render-debug")]
    if let Some(diagnostics) = &mut render_debug {
        let camera = tab.shows_world_view().then(|| viewport.camera()).flatten();
        view_menu.draw(
            context,
            &mut contexts,
            camera,
            diagnostics,
            &mut images,
            &stream,
            &pilot.space,
            workspace.geometry_placement(&pilot.space),
        );
    }
    if !records_window.detached() || !mode.has_records_picker() {
        action = mode
            .draw_picker(context, &workspace, terrain.as_deref())
            .or(action);
    }
    if let Some(action) = action {
        let result = mode.dispatch(action, &mut workspace, terrain.as_deref(), &pilot, &index);
        mode.report(result);
    }
    Ok(())
}

pub(crate) fn detached_picker(
    mut context: Single<&mut EguiContext, With<super::workbench::records_window::RecordsContext>>,
    mut mode: ResMut<Mode>,
    mut workspace: ResMut<Workspace>,
    terrain: Option<Res<PackageTerrainEditor>>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
) {
    if mode.has_records_picker()
        && let Some(action) = mode.draw_picker(context.get_mut(), &workspace, terrain.as_deref())
    {
        let result = mode.dispatch(action, &mut workspace, terrain.as_deref(), &pilot, &index);
        mode.report(result);
    }
}

impl Mode {
    fn draw_picker(
        &mut self,
        context: &egui::Context,
        workspace: &Workspace,
        terrain: Option<&PackageTerrainEditor>,
    ) -> Option<Action> {
        let mut action = None;
        let enabled = !self.editing();
        let Mode {
            folder,
            disk,
            draft,
            catalogue,
            picker,
            ..
        } = self;
        let folder = folder.as_ref();
        if let Some(picker) = picker {
            egui::Window::new("Active mod")
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(context, |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    if picker.confirm.is_some() {
                        ui.label("The current target has unsaved edits.");
                        if workspace.has_target() && ui.button("Save changes and switch").clicked() {
                            action = Some(Action::Save);
                        }
                        if terrain.as_ref().is_none_or(|terrain| !terrain.dirty())
                            && !matches!(picker.confirm, Some(Destination::Reload(_)))
                            && ui.button("Keep Records drafts and switch").clicked()
                        {
                            action = Some(Action::Keep);
                        }
                        if ui.button("Discard active changes and switch").clicked() {
                            action = Some(Action::Discard);
                        }
                    } else {
                        if picker.edit.is_some() {
                            ui.label("Choose a mod to continue editing.");
                        }
                        egui::ScrollArea::vertical().max_height(240.).show(ui, |ui| {
                            for (path, package) in catalogue {
                                ui.horizontal(|ui| {
                                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                                    match package {
                                        Ok(package) => {
                                            if ui.button(name).clicked() {
                                                action = Some(Action::Choose(Destination::Existing(path.clone())));
                                            }
                                            if folder == Some(path) {
                                                ui.strong("Active");
                                            }
                                            ui.label(format!("{} · release {}", package.id, package.release));
                                            ui.label(if disk.installed().profile.packages.contains(path) { "Enabled in Game" } else { "Disabled in Game" });
                                            ui.label(if draft.profile.packages.contains(path) { "In Editor draft" } else { "Appended while active" });
                                        }
                                        Err(error) => { ui.label(format!("{name} · {error}")); }
                                    }
                                });
                            }
                        });
                        ui.separator();
                        ui.heading("New mod");
                        ui.label("Appended to the Editor draft while active. Enable it with Save profile in the profile browser.");
                        ui.horizontal(|ui| {
                            ui.label("Folder under Data/Mods");
                            ui.text_edit_singleline(&mut picker.folder);
                        });
                        ui.horizontal(|ui| {
                            ui.label("PackageId");
                            ui.text_edit_singleline(&mut picker.id);
                        });
                        if ui.button("Create and activate").clicked() {
                            action = Some(Action::Create);
                        }
                        if let Some(folder) = folder {
                            ui.separator();
                            if draft.profile.packages != disk.installed().profile.packages {
                                ui.label("Reloading the active mod keeps this session's package order.");
                            }
                            if ui.button("Reload active mod from disk").clicked() {
                                action = Some(Action::Choose(Destination::Reload(folder.clone())));
                            }
                            if picker.edit.is_none() && ui.button("Switch to read only").clicked() {
                                action = Some(Action::Choose(Destination::ReadOnly));
                            }
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        action = Some(Action::Cancel);
                    }
                    if let Some(error) = &picker.error {
                        ui.label(error);
                    }
                });
            });
        }
        action
    }

    fn dispatch(
        &mut self,
        action: Action,
        workspace: &mut Workspace,
        terrain: Option<&PackageTerrainEditor>,
        pilot: &Pilot,
        index: &SceneIndex,
    ) -> Result<(), String> {
        match action {
            Action::Open => self.open_picker(None),
            Action::Cancel => {
                self.cancel();
                Ok(())
            }
            Action::Choose(destination) => self.choose(destination, workspace, terrain, pilot),
            Action::Create => {
                let picker = self.picker.as_ref().ok_or("Open the mod picker first.")?;
                let folder = Path::new(picker.folder.trim());
                if !matches!(
                    (folder.components().next(), folder.components().count()),
                    (Some(std::path::Component::Normal(_)), 1)
                ) {
                    return Err("The mod folder must be a single name.".into());
                }
                let folder = Path::new("Data/Mods").join(folder);
                let id = picker
                    .id
                    .trim()
                    .parse::<PackageId>()
                    .map_err(|error| error.to_string())?;
                self.choose(
                    Destination::Create { folder, id },
                    workspace,
                    terrain,
                    pilot,
                )
            }
            Action::Save => self.save_and_switch(workspace, index),
            switching @ (Action::Discard | Action::Keep) => {
                let destination = self
                    .picker
                    .as_mut()
                    .and_then(|picker| picker.confirm.take())
                    .ok_or("No pending mod change.")?;
                self.prepare(
                    destination,
                    workspace,
                    pilot,
                    matches!(switching, Action::Discard),
                    false,
                )
            }
        }
    }
}
