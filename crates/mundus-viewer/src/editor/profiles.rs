//! Installed Editor profile selection before world preparation.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    ffi::OsString,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use bevy::{
    app::ScheduleRunnerPlugin,
    prelude::*,
    tasks::{AsyncComputeTaskPool, Task, futures_lite::future},
    window::ExitCondition,
    winit::WinitPlugin,
};
use bevy_egui::{
    EguiContexts, EguiGlobalSettings, EguiPlugin, EguiPrimaryContextPass, PrimaryEguiContext, egui,
};
use mundus_cook::records::installation::{
    DEFAULT_PROFILE, GameRoot, InstalledPackage, InstalledProfile, Profile, ProfileDraft,
    REQUIRED_PACKAGES,
};
use mundus_records::{PackageId, order_packages};
use serde::{Deserialize, Serialize};

use crate::main_view::MainViewOutput;

mod proof;

pub(crate) const SELECTOR_PROCESS: &str = "--internal-editor-profile-selector";
const SELECTION_MESSAGE: &str = "MUNDUS_EDITOR_PROFILE ";
const SIZE: UVec2 = UVec2::new(1080, 720);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Selection {
    pub name: String,
    pub profile: Profile,
    pub disk_len: u64,
    pub disk_digest: [u8; 32],
}

impl Selection {
    pub fn from_opened(opened: InstalledProfile, disk: &ProfileDraft) -> Self {
        let receipt = disk.receipt();
        Self {
            name: opened.name,
            profile: opened.profile,
            disk_len: receipt.len,
            disk_digest: receipt.digest,
        }
    }

    pub fn check_disk(&self, disk: &ProfileDraft) -> io::Result<()> {
        let receipt = disk.receipt();
        if self.disk_len != receipt.len || self.disk_digest != receipt.digest {
            return Err(io::Error::other(
                "The selected profile changed on disk. Reopen it from the profile browser.",
            ));
        }
        Ok(())
    }
}

pub(crate) fn choose(
    root: &GameRoot,
    proof: Option<&Path>,
) -> Result<Option<Selection>, Box<dyn Error>> {
    // Winit allows only one event loop per process. Let the selector own its event loop
    // and return the chosen profile on a pipe. The world host never needs a draft file.
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(SELECTOR_PROCESS)
        .arg(root.path())
        .stderr(Stdio::inherit());
    if let Some(path) = proof {
        command.arg(root.checked_path(path)?);
    }
    let output = command.output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(format!(
            "Editor profile selector exited with {}. {}",
            output.status,
            stdout.trim_end()
        )
        .into());
    }
    let response = stdout
        .lines()
        .find_map(|line| line.strip_prefix(SELECTION_MESSAGE))
        .ok_or("Editor profile selector closed without returning a selection")?;
    Ok(serde_json::from_str(response)?)
}

pub(crate) fn run_selector_process(
    mut args: impl Iterator<Item = OsString>,
) -> Result<AppExit, Box<dyn Error>> {
    let path = PathBuf::from(args.next().ok_or("profile selector requires GameRoot")?);
    let root = GameRoot::resolve(Some(&path))?;
    let proof = args.next().map(PathBuf::from);
    if args.next().is_some() {
        return Err("unexpected profile selector argument".into());
    }
    let plan = proof
        .map(|path| proof::Plan::read(&root, &path))
        .transpose()?;
    let headless = plan.is_some();
    let result = Outcome::default();
    let mut app = App::new();
    let plugins = DefaultPlugins.set(WindowPlugin {
        primary_window: (!headless).then(|| Window {
            title: "Mundus · Editor profiles".into(),
            resolution: (SIZE.x, SIZE.y).into(),
            ..default()
        }),
        exit_condition: if headless {
            ExitCondition::DontExit
        } else {
            ExitCondition::OnAllClosed
        },
        ..default()
    });
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    if headless {
        app.add_plugins(plugins.disable::<WinitPlugin>())
            .add_plugins(ScheduleRunnerPlugin::run_loop(Duration::from_millis(16)));
    } else {
        app.add_plugins(plugins);
    }
    app.add_plugins(EguiPlugin::default())
        .insert_resource(Selector::new(root)?)
        .insert_resource(result.clone())
        .add_systems(Update, poll_selection)
        .add_systems(EguiPrimaryContextPass, draw);
    app.world_mut()
        .resource_mut::<EguiGlobalSettings>()
        .auto_create_primary_context = false;
    if let Some(plan) = plan {
        proof::install(&mut app, plan);
    }
    if headless {
        app.finish();
    }
    let output = MainViewOutput::new(app.world_mut(), headless, SIZE)?;
    app.world_mut()
        .spawn((Camera2d, output.target(), PrimaryEguiContext));
    app.insert_resource(output);
    if headless {
        app.cleanup();
    }
    let exit = app.run();
    if exit == AppExit::Success {
        let selection = result
            .0
            .lock()
            .map_err(|_| "profile selector result could not be read")?
            .take();
        let mut stdout = io::stdout().lock();
        write!(stdout, "{SELECTION_MESSAGE}")?;
        serde_json::to_writer(&mut stdout, &selection)?;
        writeln!(stdout)?;
    }
    Ok(exit)
}

#[derive(Resource, Clone, Default)]
struct Outcome(Arc<Mutex<Option<Selection>>>);

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Select { name: String },
    Enable { folder: PathBuf },
    Disable { folder: PathBuf },
    MoveUp { folder: PathBuf },
    MoveDown { folder: PathBuf },
    Cancel,
    Reload,
    Open,
    Save,
    KeepEditing,
    SaveAndContinue,
    DiscardAndContinue,
}

enum ProfileTransition {
    Select(String),
    Reload,
}

struct Draft {
    source: ProfileDraft,
    packages: Vec<PathBuf>,
    order: Result<Vec<PackageId>, String>,
}

impl Draft {
    fn new(source: ProfileDraft) -> Self {
        Self {
            packages: source.installed().profile.packages.clone(),
            source,
            order: Ok(Vec::new()),
        }
    }

    fn changed(&self) -> bool {
        self.packages != self.source.installed().profile.packages
    }

    fn resolve(&mut self, catalogue: &BTreeMap<PathBuf, Result<InstalledPackage, String>>) {
        self.order = (|| {
            let inputs = self
                .packages
                .iter()
                .map(|path| match catalogue.get(path) {
                    Some(Ok(package)) => Ok(package.order()),
                    Some(Err(error)) => Err(format!("{}: {error}", path.display())),
                    None => Err(format!("{} is unavailable", path.display())),
                })
                .collect::<Result<Vec<_>, _>>()?;
            order_packages(&inputs)
                .map(|order| {
                    order
                        .into_iter()
                        .map(|index| inputs[index].id.clone())
                        .collect()
                })
                .map_err(|error| error.to_string())
        })();
    }

    fn move_by(&mut self, folder: &Path, amount: isize) {
        if let Some(current) = self.packages.iter().position(|path| path == folder)
            && let Some(next) = current.checked_add_signed(amount)
            && next < self.packages.len()
        {
            self.packages.swap(current, next);
        }
    }
}

enum Accepted {
    Opened(Selection),
    Saved(ProfileDraft),
}

#[derive(Resource)]
struct Selector {
    root: GameRoot,
    names: Vec<String>,
    catalogue: BTreeMap<PathBuf, Result<InstalledPackage, String>>,
    draft: Option<Draft>,
    pending: Option<ProfileTransition>,
    task: Option<Task<io::Result<Accepted>>>,
    error: Option<String>,
    saved: Option<String>,
}

impl Selector {
    fn new(root: GameRoot) -> io::Result<Self> {
        let mut selector = Self {
            names: root.profile_names()?,
            catalogue: Self::catalogue(&root)?,
            root,
            draft: None,
            pending: None,
            task: None,
            error: None,
            saved: None,
        };
        let initial = selector
            .names
            .iter()
            .find(|name| *name == DEFAULT_PROFILE)
            .or_else(|| selector.names.first())
            .cloned();
        if let Some(name) = initial {
            selector.apply(Action::Select { name });
        }
        Ok(selector)
    }

    fn catalogue(
        root: &GameRoot,
    ) -> io::Result<BTreeMap<PathBuf, Result<InstalledPackage, String>>> {
        Ok(root
            .installed_package_folders()?
            .into_iter()
            .map(|path| {
                let metadata =
                    InstalledPackage::read(root, &path).map_err(|error| error.to_string());
                (path, metadata)
            })
            .collect())
    }

    fn select(&mut self, name: &str) -> io::Result<()> {
        let mut draft = Draft::new(ProfileDraft::open(&self.root, name)?);
        for path in &draft.packages {
            if !self.catalogue.contains_key(path) {
                let metadata =
                    InstalledPackage::read(&self.root, path).map_err(|error| error.to_string());
                self.catalogue.insert(path.clone(), metadata);
            }
        }
        draft.resolve(&self.catalogue);
        self.draft = Some(draft);
        Ok(())
    }

    fn apply(&mut self, action: Action) {
        if self.task.is_some() {
            return;
        }
        self.error = self.handle(action).err().map(|error| error.to_string());
    }

    fn handle(&mut self, action: Action) -> io::Result<()> {
        self.saved = None;
        match action {
            Action::KeepEditing => {
                self.pending = None;
                return Ok(());
            }
            Action::SaveAndContinue => {
                return if self.pending.is_some() {
                    self.publish_or_open(true)
                } else {
                    Ok(())
                };
            }
            Action::DiscardAndContinue => {
                if let Some(transition) = self.pending.take() {
                    return self.transition(transition);
                }
                return Ok(());
            }
            _ if self.pending.is_some() => return Ok(()),
            Action::Select { name } => {
                if self
                    .draft
                    .as_ref()
                    .is_some_and(|draft| draft.source.installed().name == name)
                {
                    return Ok(());
                }
                return self.request_transition(ProfileTransition::Select(name));
            }
            Action::Reload => return self.request_transition(ProfileTransition::Reload),
            Action::Open => return self.publish_or_open(false),
            Action::Save => return self.publish_or_open(true),
            _ => {}
        }
        let draft = self
            .draft
            .as_mut()
            .ok_or_else(|| io::Error::other("Choose a profile first"))?;
        match action {
            Action::Enable { folder } => {
                if !draft.packages.contains(&folder) && self.catalogue.contains_key(&folder) {
                    draft.packages.push(folder);
                }
            }
            Action::Disable { folder } => {
                if !required(&folder) {
                    draft.packages.retain(|path| *path != folder);
                }
            }
            Action::MoveUp { folder } => draft.move_by(&folder, -1),
            Action::MoveDown { folder } => draft.move_by(&folder, 1),
            Action::Cancel => draft
                .packages
                .clone_from(&draft.source.installed().profile.packages),
            _ => unreachable!("profile action handled above"),
        }
        draft.resolve(&self.catalogue);
        Ok(())
    }

    fn request_transition(&mut self, transition: ProfileTransition) -> io::Result<()> {
        if self.draft.as_ref().is_some_and(Draft::changed) {
            self.pending = Some(transition);
            Ok(())
        } else {
            self.transition(transition)
        }
    }

    fn transition(&mut self, transition: ProfileTransition) -> io::Result<()> {
        match transition {
            ProfileTransition::Select(name) => self.select(&name),
            ProfileTransition::Reload => {
                self.names = self.root.profile_names()?;
                self.catalogue = Self::catalogue(&self.root)?;
                if let Some(name) = self
                    .draft
                    .as_ref()
                    .map(|draft| draft.source.installed().name.clone())
                    .or_else(|| self.names.first().cloned())
                {
                    self.select(&name)?;
                }
                Ok(())
            }
        }
    }

    fn publish_or_open(&mut self, save: bool) -> io::Result<()> {
        let draft = self
            .draft
            .as_ref()
            .ok_or_else(|| io::Error::other("Choose a profile first"))?;
        draft
            .order
            .as_ref()
            .map_err(|error| io::Error::other(error.clone()))?;
        if save && !draft.changed() {
            return Ok(());
        }
        let source = draft.source.clone();
        let packages = draft.packages.clone();
        self.task = Some(AsyncComputeTaskPool::get().spawn(async move {
            let validate = crate::records_host::validate_installed_selection;
            if save {
                source.save(packages, validate).map(Accepted::Saved)
            } else {
                source.check_current()?;
                let profile = source.select(packages)?;
                validate(&profile)?;
                source.check_current()?;
                Ok(Accepted::Opened(Selection::from_opened(profile, &source)))
            }
        }));
        Ok(())
    }
}

fn required(path: &Path) -> bool {
    REQUIRED_PACKAGES
        .iter()
        .any(|folder| Path::new(folder) == path)
}

fn poll_selection(
    mut selector: ResMut<Selector>,
    outcome: Res<Outcome>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(result) = selector
        .task
        .as_mut()
        .and_then(|task| future::block_on(future::poll_once(task)))
    else {
        return;
    };
    selector.task = None;
    match result {
        Ok(Accepted::Opened(opened)) => {
            if let Ok(mut selection) = outcome.0.lock() {
                *selection = Some(opened);
                exit.write(AppExit::Success);
            } else {
                exit.write(AppExit::error());
            }
        }
        Ok(Accepted::Saved(source)) => {
            selector.saved = Some(source.installed().name.clone());
            if let Some(draft) = &mut selector.draft {
                draft.source = source;
            }
            if let Some(transition) = selector.pending.take() {
                selector.error = selector
                    .transition(transition)
                    .err()
                    .map(|error| error.to_string());
            }
        }
        Err(error) => selector.error = Some(error.to_string()),
    }
}

fn draw(
    mut contexts: EguiContexts,
    mut selector: ResMut<Selector>,
    mut widgets: Option<ResMut<proof::Widgets>>,
) -> bevy::prelude::Result {
    let context = contexts.ctx_mut()?;
    super::workbench::use_dark_theme(context);
    if let Some(widgets) = &mut widgets {
        widgets.clear();
    }
    let mut viewport = egui::Ui::new(
        context.clone(),
        egui::Id::new("editor-profiles"),
        egui::UiBuilder::new()
            .layer_id(egui::LayerId::background())
            .max_rect(context.viewport_rect()),
    );
    let mut action = None;
    let busy = selector.task.is_some();
    let blocked = busy || selector.pending.is_some();
    let draft = selector.draft.as_ref();
    egui::Panel::top("profile-picker").show(&mut viewport, |ui| {
        ui.add_space(8.);
        ui.heading("Open an Editor session");
        ui.add_space(4.);
        ui.add_enabled_ui(!blocked, |ui| {
            ui.horizontal(|ui| {
                ui.label("Profile");
                let name = draft.map_or("Choose a profile", |draft| {
                    draft.source.installed().name.as_str()
                });
                let profiles = egui::ComboBox::from_id_salt("installed-profile")
                    .selected_text(name)
                    .show_ui(ui, |ui| {
                        for candidate in &selector.names {
                            let profile = ui.selectable_label(candidate == name, candidate);
                            if let Some(widgets) = &mut widgets {
                                widgets.note(candidate, &profile, ui.clip_rect());
                            }
                            if profile.clicked() {
                                action = Some(Action::Select {
                                    name: candidate.clone(),
                                });
                            }
                        }
                    });
                if let Some(widgets) = &mut widgets {
                    widgets.note("profiles", &profiles.response, ui.clip_rect());
                }
                let reload = ui.button("Reload from disk");
                if let Some(widgets) = &mut widgets {
                    widgets.note("reload", &reload, ui.clip_rect());
                }
                if reload.clicked() {
                    action = Some(Action::Reload);
                }
                if let Some(draft) = draft {
                    ui.label(format!("World {}", draft.source.installed().profile.world));
                }
            });
        });
        ui.add_space(8.);
    });
    egui::Panel::bottom("profile-actions").show(&mut viewport, |ui| {
        ui.add_space(8.);
        let changed = draft.is_some_and(Draft::changed);
        let valid = draft.is_some_and(|draft| draft.order.is_ok());
        if let Some(error) = selector
            .error
            .as_ref()
            .or_else(|| draft.and_then(|draft| draft.order.as_ref().err()))
        {
            ui.colored_label(ui.visuals().error_fg_color, error);
            ui.add_space(4.);
        }
        ui.horizontal_wrapped(|ui| {
            let open = ui.add_enabled(
                !blocked && valid,
                egui::Button::new("Open session").fill(ui.visuals().selection.bg_fill),
            );
            if let Some(widgets) = &mut widgets {
                widgets.note("open_session", &open, ui.clip_rect());
            }
            if open.clicked() {
                action = Some(Action::Open);
            }
            ui.label("Use this order for this Editor session.");
        });
        if changed {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                let save =
                    ui.add_enabled(!blocked && valid, egui::Button::new("Save Game profile"));
                if let Some(widgets) = &mut widgets {
                    widgets.note("save_game_profile", &save, ui.clip_rect());
                }
                if save.clicked() {
                    action = Some(Action::Save);
                }
                if ui
                    .add_enabled(!blocked, egui::Button::new("Discard package order changes"))
                    .clicked()
                {
                    action = Some(Action::Cancel);
                }
                ui.label("Save this order for future Game launches.");
            });
        }
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Validating selected packages…");
            });
        } else if let Some(name) = &selector.saved {
            ui.label(format!("Game profile saved · {name}"));
        } else if draft.is_none() {
            ui.label("Choose a profile to open a session.");
        }
        ui.add_space(8.);
    });
    egui::CentralPanel::default().show(&mut viewport, |ui| {
        let Some(draft) = draft else {
            ui.label("Choose an installed profile to view its packages.");
            return;
        };
        ui.columns(2, |columns| {
            columns[0].heading("Requested order");
            columns[0].label("Later packages have higher priority.");
            columns[0].add_space(6.);
            egui::ScrollArea::vertical()
                .id_salt("requested-order")
                .show(&mut columns[0], |ui| {
                    ui.add_enabled_ui(!blocked, |ui| {
                        for (index, folder) in draft.packages.iter().enumerate() {
                            package_row(
                                ui,
                                folder,
                                &selector,
                                Some((index, draft.packages.len())),
                                &mut action,
                            );
                        }
                        ui.add_space(12.);
                        ui.heading("Disabled packages");
                        let enabled: BTreeSet<_> = draft.packages.iter().collect();
                        for folder in selector
                            .catalogue
                            .keys()
                            .filter(|folder| !enabled.contains(folder))
                        {
                            package_row(ui, folder, &selector, None, &mut action);
                        }
                    });
                });
            columns[1].heading("Effective order");
            columns[1].label("Dependencies and package constraints determine the final order.");
            columns[1].add_space(6.);
            egui::ScrollArea::vertical()
                .id_salt("effective-order")
                .show(&mut columns[1], |ui| {
                    if let Ok(order) = &draft.order {
                        for (index, id) in order.iter().enumerate() {
                            ui.label(format!("{}. {id}", index + 1));
                        }
                    }
                });
        });
    });
    if let Some(transition) = &selector.pending {
        let current = draft.expect("dirty draft").source.installed().name.as_str();
        let message = match transition {
            ProfileTransition::Select(name) => {
                format!("Save or discard changes to {current} before switching to {name}.")
            }
            ProfileTransition::Reload => {
                format!("Save or discard changes to {current} before reloading from disk.")
            }
        };
        let modal = egui::Modal::new(egui::Id::new("unsaved profile order")).show(context, |ui| {
            ui.heading("Unsaved package order");
            ui.label(message);
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let choice = ui.button("Keep editing");
                    if let Some(widgets) = &mut widgets {
                        widgets.note("keep", &choice, ui.clip_rect());
                    }
                    if choice.clicked() {
                        action = Some(Action::KeepEditing);
                    }
                    let choice = ui.button("Save profile and continue");
                    if let Some(widgets) = &mut widgets {
                        widgets.note("save_and_continue", &choice, ui.clip_rect());
                    }
                    if choice.clicked() {
                        action = Some(Action::SaveAndContinue);
                    }
                    let choice = ui.button("Discard and continue");
                    if let Some(widgets) = &mut widgets {
                        widgets.note("discard_and_continue", &choice, ui.clip_rect());
                    }
                    if choice.clicked() {
                        action = Some(Action::DiscardAndContinue);
                    }
                });
            });
            if busy {
                ui.spinner();
            }
            if let Some(error) = &selector.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
        if !busy && modal.should_close() {
            action = Some(Action::KeepEditing);
        }
    }
    if let Some(action) = action {
        selector.apply(action);
    }
    Ok(())
}

fn package_row(
    ui: &mut egui::Ui,
    folder: &Path,
    selector: &Selector,
    position: Option<(usize, usize)>,
    action: &mut Option<Action>,
) {
    ui.push_id(folder, |ui| {
        let metadata = selector.catalogue.get(folder);
        ui.horizontal(|ui| {
            let mut enabled = position.is_some();
            if ui
                .add_enabled(
                    !required(folder),
                    egui::Checkbox::without_text(&mut enabled),
                )
                .changed()
            {
                let folder = folder.to_path_buf();
                *action = Some(if enabled {
                    Action::Enable { folder }
                } else {
                    Action::Disable { folder }
                });
            }
            ui.strong(
                folder
                    .file_name()
                    .unwrap_or(folder.as_os_str())
                    .to_string_lossy(),
            );
            if required(folder) {
                ui.weak("Required");
            }
            if let Some((index, count)) = position {
                if ui.add_enabled(index > 0, egui::Button::new("Up")).clicked() {
                    *action = Some(Action::MoveUp {
                        folder: folder.to_path_buf(),
                    });
                }
                if ui
                    .add_enabled(index + 1 < count, egui::Button::new("Down"))
                    .clicked()
                {
                    *action = Some(Action::MoveDown {
                        folder: folder.to_path_buf(),
                    });
                }
            }
        });
        match metadata {
            Some(Ok(package)) => {
                ui.weak(format!(
                    "{} · release {}{}",
                    package.id,
                    package.release,
                    if package.assets_only {
                        " · Assets only"
                    } else {
                        ""
                    }
                ));
                if !package.requires.is_empty() {
                    let requires = package
                        .requires
                        .iter()
                        .map(|(id, release)| format!("{id} ({release})"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    ui.label(format!("Requires {requires}"));
                }
                if !package.before.is_empty() {
                    ui.label(format!(
                        "Before {}",
                        package
                            .before
                            .iter()
                            .map(PackageId::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if !package.after.is_empty() {
                    ui.label(format!(
                        "After {}",
                        package
                            .after
                            .iter()
                            .map(PackageId::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
            Some(Err(error)) => {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            None => {
                ui.colored_label(ui.visuals().error_fg_color, "Package unavailable");
            }
        }
        ui.separator();
    });
}
