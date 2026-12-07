//! Installed Editor shell around the main camera's pixel-aligned viewport.
use bevy::{ecs::system::SystemParam, prelude::*};
use bevy_egui::egui;

use crate::render::MainEye;

mod camera_input;
mod dock;
mod layout;
mod navigation;
pub(crate) mod records_window;

pub(super) use camera_input::PlacementEvent;
pub(crate) use camera_input::{CameraInput, PickGesture, camera_input};
pub(super) use dock::records_columns;
#[cfg(test)]
pub(crate) use layout::scene_rect;
pub(crate) use layout::{DockSide, EditorViewport, Layout, install as install_layout};
pub(crate) use navigation::navigate;

pub(super) fn over_overlay(context: &egui::Context, zoom: f32, position: Vec2) -> bool {
    let position = position / zoom;
    context
        .layer_id_at(egui::pos2(position.x, position.y))
        .is_some_and(|layer| layer.order != egui::Order::Background)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Resource)]
pub(crate) enum Tab {
    #[default]
    World,
    Terrain,
    Records,
    Changes,
}

impl Tab {
    pub(super) fn shows_world_view(self) -> bool {
        matches!(self, Self::World | Self::Terrain)
    }
}

#[derive(SystemParam)]
pub(crate) struct UiViewport<'w, 's> {
    editor: Option<Res<'w, EditorViewport>>,
    eye: Query<'w, 's, (Entity, &'static Camera), With<MainEye>>,
}

impl UiViewport<'_, '_> {
    pub(super) fn camera(&self) -> Option<(Entity, &Camera)> {
        self.editor.as_ref()?;
        self.eye.single().ok()
    }
}

pub(super) fn view_rect(context: &egui::Context, viewport: &UiViewport) -> Option<egui::Rect> {
    let rect = viewport.camera()?.1.physical_viewport_rect()?;
    let point = |pixel: UVec2| {
        let point = pixel.as_vec2() / context.pixels_per_point();
        egui::pos2(point.x, point.y)
    };
    Some(egui::Rect::from_min_max(point(rect.min), point(rect.max)))
}

pub(super) fn header(
    context: &egui::Context,
    viewport: &UiViewport,
    show: impl FnOnce(&mut egui::Ui),
) {
    let Some(view) = view_rect(context, viewport) else {
        return;
    };
    let mut rect = context.viewport_rect();
    rect.max.y = view.top();
    workspace(context, "workbench header", rect, show);
}

pub(super) fn inspector(
    context: &egui::Context,
    viewport: &UiViewport,
    layout: &mut Layout,
    tab: Tab,
    show: impl FnOnce(&mut egui::Ui),
) {
    let (Some(view), Some(side)) = (
        view_rect(context, viewport),
        viewport.editor.as_ref().and_then(|viewport| viewport.side),
    ) else {
        return;
    };
    let mut body = context.viewport_rect();
    body.min.y = view.top();
    let mut bounds = body;
    match side {
        DockSide::Left => bounds.max.x = view.left(),
        DockSide::Right => bounds.min.x = view.right(),
    }
    if !bounds.is_positive() {
        return;
    }
    let id = egui::Id::new(("workbench inspector", tab));
    let rect = dock::panel(
        &mut region(context, id, bounds),
        layout,
        tab,
        side,
        body,
        bounds,
    );
    if rect.is_positive() {
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(&mut region(context, id.with("contents"), rect), show);
    }
}

pub(super) fn records(
    context: &egui::Context,
    viewport: Option<&UiViewport>,
    show: impl FnOnce(&mut egui::Ui),
) {
    if let Some(viewport) = viewport {
        authoring_workspace(context, viewport, "records workspace", show);
    } else {
        workspace(
            context,
            "detached records workspace",
            context.viewport_rect(),
            show,
        );
    }
}

pub(super) fn changes(
    context: &egui::Context,
    viewport: &UiViewport,
    show: impl FnOnce(&mut egui::Ui),
) {
    authoring_workspace(context, viewport, "changes workspace", show);
}

fn authoring_workspace(
    context: &egui::Context,
    viewport: &UiViewport,
    id: &str,
    show: impl FnOnce(&mut egui::Ui),
) {
    let Some(view) = view_rect(context, viewport) else {
        return;
    };
    let mut rect = context.viewport_rect();
    rect.min.y = view.top();
    workspace(context, id, rect, show);
}

fn workspace(
    context: &egui::Context,
    id: &str,
    rect: egui::Rect,
    show: impl FnOnce(&mut egui::Ui),
) {
    let style = context.global_style();
    context
        .layer_painter(egui::LayerId::background())
        .rect_filled(rect, 0., style.visuals.panel_fill);
    let margin = style.spacing.menu_margin;
    show(&mut region(context, egui::Id::new(id), rect - margin));
}

fn region(context: &egui::Context, id: egui::Id, rect: egui::Rect) -> egui::Ui {
    let mut ui = egui::Ui::new(context.clone(), id, egui::UiBuilder::new().max_rect(rect));
    ui.set_clip_rect(rect);
    ui
}

/// Use stock dark visuals for every installed Editor egui context.
pub(super) fn use_dark_theme(context: &egui::Context) {
    context.set_theme(egui::Theme::Dark);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_dark_editor_fonts_cover_cyrillic_and_tabular_digits() {
        let context = egui::Context::default();
        context.set_theme(egui::Theme::Light);
        use_dark_theme(&context);
        let _ = context.run_ui(egui::RawInput::default(), |ui| {
            assert!(ui.visuals().dark_mode);
            ui.ctx().fonts_mut(|fonts| {
                let proportional = egui::FontId::proportional(14.);
                let monospace = egui::FontId::monospace(14.);
                // Compare rasterized glyphs. A font face may contain both these
                // letters and egui's replacement glyph.
                let mut glyph = |font: &egui::FontId, character: char| {
                    let text =
                        fonts.layout_no_wrap(character.into(), font.clone(), egui::Color32::WHITE);
                    text.rows[0].glyphs[0].uv_rect
                };
                for font in [&proportional, &monospace] {
                    let replacement = glyph(font, '\u{0378}');
                    for letter in "Съешьещёэтихмягкихфранцузскихбулок".chars()
                    {
                        assert_ne!(glyph(font, letter), replacement, "missing {letter}");
                    }
                }
                let width = fonts.glyph_width(&monospace, '0');
                assert!(width > 0.);
                for digit in '1'..='9' {
                    assert_eq!(fonts.glyph_width(&monospace, digit), width);
                }
            });
        });
    }
}
