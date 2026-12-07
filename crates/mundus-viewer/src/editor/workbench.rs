//! Installed Editor shell around the main camera's pixel-aligned viewport.
use bevy::{ecs::system::SystemParam, prelude::*};
use bevy_egui::egui;

use crate::{main_view::EditorViewport, render::MainEye};

mod camera_input;
mod navigation;
pub(crate) use camera_input::PickGesture;
pub(super) use camera_input::PlacementEvent;
pub(crate) use navigation::navigate;
pub(crate) mod records_window;
pub(crate) use camera_input::{CameraInput, camera_input};

pub(super) fn over_overlay(context: &egui::Context, zoom: f32, position: Vec2) -> bool {
    let position = position / zoom;
    context
        .layer_id_at(egui::pos2(position.x, position.y))
        .is_some_and(|layer| layer.order != egui::Order::Background)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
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
    let mut ui = region(
        context,
        "workbench header",
        rect,
        egui::Color32::from_rgb(25, 39, 45),
    );
    show(&mut ui);
}

pub(super) fn inspector(
    context: &egui::Context,
    viewport: &UiViewport,
    id: &str,
    show: impl FnOnce(&mut egui::Ui),
) {
    let Some(view) = view_rect(context, viewport) else {
        return;
    };
    let rect = egui::Rect::from_min_max(view.right_top(), context.viewport_rect().right_bottom());
    let mut ui = region(context, id, rect, egui::Color32::from_rgb(27, 31, 35));
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(&mut ui, show);
}

pub(super) fn records(
    context: &egui::Context,
    viewport: Option<&UiViewport>,
    show: impl FnOnce(&mut egui::Ui),
) {
    if let Some(viewport) = viewport {
        authoring_workspace(context, viewport, "records workspace", show);
    } else {
        show(&mut region(
            context,
            "records workspace",
            context.viewport_rect(),
            egui::Color32::from_rgb(26, 30, 33),
        ));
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
    let rect = egui::Rect::from_min_max(view.left_top(), context.viewport_rect().right_bottom());
    let mut ui = region(context, id, rect, egui::Color32::from_rgb(26, 30, 33));
    show(&mut ui);
}

fn region(context: &egui::Context, id: &str, rect: egui::Rect, color: egui::Color32) -> egui::Ui {
    context
        .layer_painter(egui::LayerId::background())
        .rect_filled(rect, 0., color);
    let mut ui = egui::Ui::new(
        context.clone(),
        egui::Id::new(id),
        egui::UiBuilder::new().max_rect(rect.shrink2(egui::vec2(12., 7.))),
    );
    ui.spacing_mut().interact_size.y = 22.;
    ui
}
