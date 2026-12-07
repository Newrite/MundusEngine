use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    time::{Duration, Instant},
};

use bevy::{app::AppExit, prelude::*, window::PrimaryWindow};
use bevy_egui::{EguiZoomFactor, PrimaryEguiContext, egui};
use mundus_cook::records::installation::{GameRoot, write_json};
use serde::{Deserialize, Serialize};

use super::Tab;
use crate::main_view::{MainViewOutput, output_size};

const LAYOUT_PATH: &str = "Editor/Layout.json";
const MAX_LAYOUT_BYTES: u64 = 8 * 1024;
const MAX_PANEL_WIDTH: f32 = 8192.;
const SAVE_DELAY: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DockSide {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Panel {
    pub(super) side: DockSide,
    pub(super) visible: bool,
    pub(super) width: Option<f32>,
}

impl Panel {
    fn new(side: DockSide) -> Self {
        Self {
            side,
            visible: true,
            width: None,
        }
    }

    fn dock(self) -> Option<(DockSide, Option<f32>)> {
        self.visible.then_some((self.side, self.width))
    }
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    version: u32,
    world_inspector: Panel,
    terrain_tools: Panel,
    records_tree: Panel,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: 1,
            world_inspector: Panel::new(DockSide::Right),
            terrain_tools: Panel::new(DockSide::Right),
            records_tree: Panel::new(DockSide::Left),
        }
    }
}

impl Preferences {
    fn open(path: &Path) -> io::Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_LAYOUT_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_LAYOUT_BYTES {
            return Err(io::Error::other("Editor layout file is too large"));
        }
        let preferences: Self = serde_json::from_slice(&bytes)?;
        if preferences.version != Self::default().version {
            return Err(io::Error::other("unsupported Editor layout version"));
        }
        if [
            preferences.world_inspector,
            preferences.terrain_tools,
            preferences.records_tree,
        ]
        .iter()
        .filter_map(|panel| panel.width)
        .any(|width| !(1. ..=MAX_PANEL_WIDTH).contains(&width))
        {
            return Err(io::Error::other("invalid Editor panel width"));
        }
        Ok(preferences)
    }

    fn panel(&mut self, tab: Tab) -> Option<&mut Panel> {
        match tab {
            Tab::World => Some(&mut self.world_inspector),
            Tab::Terrain => Some(&mut self.terrain_tools),
            Tab::Records => Some(&mut self.records_tree),
            Tab::Changes => None,
        }
    }
}

#[derive(Resource, Default)]
pub(crate) struct Layout {
    root: Option<GameRoot>,
    preferences: Preferences,
    changed_at: Option<Instant>,
    error: Option<String>,
}

impl Layout {
    pub(super) fn panel(&self, tab: Tab) -> Option<Panel> {
        match tab {
            Tab::World => Some(self.preferences.world_inspector),
            Tab::Terrain => Some(self.preferences.terrain_tools),
            Tab::Records => Some(self.preferences.records_tree),
            Tab::Changes => None,
        }
    }

    pub(super) fn edit_panel(&mut self, tab: Tab, edit: impl FnOnce(&mut Panel)) {
        if let Some(panel) = self.preferences.panel(tab) {
            let before = *panel;
            edit(panel);
            if before != *panel {
                self.changed_at = Some(Instant::now());
            }
        }
    }

    pub(in crate::editor) fn menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("Layout", |ui| {
            for (tab, label) in [
                (Tab::World, "World inspector"),
                (Tab::Terrain, "Terrain tools"),
                (Tab::Records, "Records tree"),
            ] {
                self.edit_panel(tab, |panel| {
                    ui.checkbox(&mut panel.visible, label);
                });
            }
            ui.separator();
            if ui.button("Restore defaults").clicked() {
                self.preferences = Preferences::default();
                self.changed_at = Some(Instant::now());
                ui.close();
            }
            if let Some(error) = &self.error {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "Layout settings could not be loaded or saved",
                )
                .on_hover_text(error);
            }
        });
    }

    fn restore(root: Option<GameRoot>) -> Self {
        let mut layout = Self { root, ..default() };
        if let Some(root) = &layout.root {
            match root
                .checked_path(Path::new(LAYOUT_PATH))
                .and_then(|path| Preferences::open(&path))
            {
                Ok(preferences) => layout.preferences = preferences,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!("Could not load {LAYOUT_PATH}: {error}");
                    layout.error = Some(error.to_string());
                }
            }
        }
        layout
    }

    fn save(&mut self) {
        let Some(root) = &self.root else {
            return;
        };
        match root
            .checked_path(Path::new(LAYOUT_PATH))
            .and_then(|path| write_json(&path, &self.preferences))
        {
            Ok(()) => self.error = None,
            Err(error) => {
                warn!("Could not save {LAYOUT_PATH}: {error}");
                self.error = Some(error.to_string());
            }
        }
    }
}

// One applied viewport per frame. Egui can change the requested layout after
// CameraUpdateSystems, so those edits enter the next frame before rendering.
#[derive(Resource, Default)]
pub(crate) struct EditorViewport {
    pub(crate) rect: Option<URect>,
    pub(super) side: Option<DockSide>,
    scene_tab: Tab,
}

pub(crate) fn install(app: &mut App, root: Option<GameRoot>) {
    app.insert_resource(Layout::restore(root))
        .init_resource::<EditorViewport>()
        .add_systems(PreStartup, apply)
        .add_systems(PreUpdate, apply)
        .add_systems(Last, save);
}

fn apply(
    mut viewport: ResMut<EditorViewport>,
    tab: Res<Tab>,
    layout: Res<Layout>,
    output: Option<Res<MainViewOutput>>,
    window: Query<&Window, With<PrimaryWindow>>,
    zoom: Query<&EguiZoomFactor, With<PrimaryEguiContext>>,
) {
    if tab.shows_world_view() {
        viewport.scene_tab = *tab;
    }
    let window = window.single().ok();
    let dock = layout.panel(viewport.scene_tab).and_then(Panel::dock);
    let scale = window.map_or(1., Window::scale_factor);
    let zoom = zoom.single().map_or(1., |zoom| zoom.zoom_factor);
    viewport.rect = output_size(output.as_deref(), window)
        .filter(|size| size.min_element() > 0)
        .map(|size| scene_rect(size, scale * zoom, dock));
    viewport.side = dock.map(|(side, _)| side);
}

fn save(mut layout: ResMut<Layout>, mut exit: MessageReader<AppExit>) {
    let exiting = exit.read().next().is_some();
    if layout
        .changed_at
        .is_some_and(|changed| exiting || changed.elapsed() >= SAVE_DELAY)
    {
        layout.changed_at = None;
        layout.save();
    }
}

pub(crate) fn scene_rect(
    output: UVec2,
    pixels_per_point: f32,
    dock: Option<(DockSide, Option<f32>)>,
) -> URect {
    let width = output.x as f32 / pixels_per_point;
    let height = output.y as f32;
    let toolbar_points = if width < 600. { 96. } else { 70. };
    let top = (toolbar_points * pixels_per_point)
        .min(height * 0.38)
        .round() as u32;
    let panel_width = |requested: Option<f32>| {
        let width = inspector_width(width, requested);
        ((width * pixels_per_point).round() as u32).min(output.x.saturating_sub(1))
    };
    let (left, right) = match dock {
        Some((DockSide::Left, width)) => (panel_width(width), output.x),
        Some((DockSide::Right, width)) => (0, output.x - panel_width(width)),
        None => (0, output.x),
    };
    URect::from_corners(UVec2::new(left, top), UVec2::new(right, output.y))
}

pub(super) fn inspector_width(available: f32, requested: Option<f32>) -> f32 {
    let default = (available * 0.30).clamp(280., 390.);
    bound_width(available, requested.unwrap_or(default), 190., 0.65)
}

pub(super) fn records_tree_width(available: f32, requested: Option<f32>) -> f32 {
    let default = (available * 0.26).clamp(205., 365.);
    bound_width(available, requested.unwrap_or(default), 152., 0.58)
}

fn bound_width(available: f32, requested: f32, minimum: f32, maximum_fraction: f32) -> f32 {
    let max = (available * maximum_fraction).min(MAX_PANEL_WIDTH);
    requested.clamp(minimum.min(max), max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_round_trips_and_rejects_unsupported_or_malformed_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let root = GameRoot::resolve(Some(dir.path())).unwrap();
        let mut layout = Layout::restore(Some(root.clone()));
        layout.edit_panel(Tab::World, |panel| {
            panel.side = DockSide::Left;
            panel.width = Some(326.25);
        });
        layout.edit_panel(Tab::Records, |panel| panel.visible = false);
        layout.save();
        assert_eq!(
            Layout::restore(Some(root.clone())).preferences,
            layout.preferences
        );

        let path = dir.path().join(LAYOUT_PATH);
        let mut wrong_version = layout.preferences.clone();
        wrong_version.version = 2;
        write_json(&path, &wrong_version).unwrap();
        assert!(Preferences::open(&path).is_err());
        let mut invalid_size = layout.preferences;
        invalid_size.world_inspector.width = Some(-100.);
        write_json(&path, &invalid_size).unwrap();
        assert!(Preferences::open(&path).is_err());
        std::fs::write(&path, vec![b' '; MAX_LAYOUT_BYTES as usize + 1]).unwrap();
        assert!(Preferences::open(&path).is_err());
        let fallback = Layout::restore(Some(root));
        assert_eq!(fallback.preferences, Preferences::default());
        assert!(fallback.error.is_some());
    }

    #[test]
    fn native_cursor_and_ui_choose_the_same_boundary_at_fractional_dpi_and_zoom() {
        use crate::editor::viewport_pick::viewport_sample;
        use bevy::math::DVec2;
        let scale = 1.25;
        let zoom = 1.1;
        let size = UVec2::new(1281, 841);
        for (side, viewport_offset, panel_offset) in
            [(DockSide::Left, 0, -1), (DockSide::Right, -1, 0)]
        {
            let rect = scene_rect(size, scale * zoom, Some((side, Some(325.))));
            let seam = match side {
                DockSide::Left => rect.min.x,
                DockSide::Right => rect.max.x,
            };
            let logical = |offset: i32| {
                (DVec2::new(f64::from(seam) + f64::from(offset), 400.) / f64::from(scale)).as_vec2()
            };
            assert!(viewport_sample(rect, scale, logical(panel_offset)).is_none());
            assert_eq!(
                viewport_sample(rect, scale, logical(viewport_offset)),
                Some(UVec2::new(
                    seam.checked_add_signed(viewport_offset).unwrap(),
                    400
                ))
            );
        }
    }

    #[test]
    fn compact_windows_clamp_without_changing_user_width() {
        assert_eq!(inspector_width(600., Some(500.)), 390.);
        assert_eq!(inspector_width(1000., Some(500.)), 500.);
        assert_eq!(records_tree_width(1000., Some(110.)), 152.);
        assert_eq!(records_tree_width(200., None), 116.);
    }
}
