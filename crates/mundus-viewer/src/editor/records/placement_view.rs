//! Bind the active edit to the current installed room and egui viewport.
use bevy::{ecs::system::SystemParam, prelude::*, window::PrimaryWindow};
use bevy_egui::{EguiContexts, egui};
use serde_json::{Value, json};

use super::{
    Workspace,
    placements::{PointerEvent, PointerViewport},
};
use crate::{Pilot, SceneIndex, render::MainEye, stream::Stream, transform};

#[derive(Resource)]
pub(crate) struct HostGrant(pub u64);

#[derive(Resource, Default)]
pub(crate) struct PlacementPointer {
    pub(in crate::editor) awaiting: bool,
    pub(in crate::editor) scale: f32,
    pub(in crate::editor) physical_handle: Option<Vec2>,
    pub(in crate::editor) observation: Option<Value>,
    pub(in crate::editor) accepted: Option<bool>,
}

pub(crate) fn update_placement_preview(
    mut commands: Commands,
    mut workspace: ResMut<Workspace>,
    mut pilot: ResMut<Pilot>,
    mut stream: ResMut<Stream>,
    index: Res<SceneIndex>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut transforms: Query<&mut Transform>,
    mut shown: Local<Option<(String, String, String)>>,
) {
    let active = workspace.active.clone();
    let Some(browser) = &mut workspace.placement_browser else {
        return;
    };
    browser.restore_navigation(&mut pilot);
    let preview = match browser.preview(active.as_ref(), &index.0) {
        Ok(preview) => preview,
        Err(error) => {
            workspace.status = error;
            None
        }
    };
    stream.set_placement_exclusion(
        preview
            .as_ref()
            .and_then(|preview| preview.exclusion.clone()),
    );
    let Some(preview) = preview else {
        *shown = None;
        stream.clear_placement_preview(&mut commands);
        return;
    };
    let next = (
        preview.room.clone(),
        preview.record.id.clone(),
        preview.record.base.clone(),
    );
    if shown.as_ref() != Some(&next) {
        stream.clear_placement_preview(&mut commands);
        *shown = Some(next);
    }
    if !stream.placement_exclusion_ready(&preview.room) {
        return;
    }
    if let Some(root) = stream.placement_preview_root(&preview.room) {
        if let Ok(mut current) = transforms.get_mut(root) {
            current.set_if_neq(transform(preview.record.pose));
        }
    } else if let Err(error) = stream.spawn_placement_preview(
        &preview.room,
        preview.record,
        &index,
        &mut commands,
        &mut meshes,
        &mut materials,
    ) {
        workspace.status = error;
    }
}

#[derive(SystemParam)]
pub(crate) struct PlacementGesture<'w, 's> {
    workspace: ResMut<'w, Workspace>,
    pilot: Res<'w, Pilot>,
    index: Res<'w, SceneIndex>,
    stream: Res<'w, Stream>,
    eye: Query<'w, 's, (&'static Camera, &'static GlobalTransform), With<MainEye>>,
}

impl PlacementGesture<'_, '_> {
    pub(in crate::editor) fn apply(
        &mut self,
        event: crate::editor::workbench::PlacementEvent,
        window_scale: f32,
        egui_scale: f32,
    ) -> bool {
        use crate::editor::workbench::PlacementEvent;
        let active = self.workspace.active.clone();
        let Some(browser) = &mut self.workspace.placement_browser else {
            return false;
        };
        let event = match event {
            PlacementEvent::Cancel => return browser.cancel_pointer(),
            PlacementEvent::Press(point) => PointerEvent::Press(point * window_scale),
            PlacementEvent::Move(point) => PointerEvent::Move(point * window_scale),
            PlacementEvent::Release(point) => PointerEvent::Release(point * window_scale),
        };
        if !matches!(event, PointerEvent::Press(_)) && !browser.moving_placement() {
            return false;
        }
        if !browser.viewing_placement_edit(active.as_ref()) {
            return browser.cancel_pointer();
        }
        let Ok(Some(preview)) = browser.preview(active.as_ref(), &self.index.0) else {
            return browser.cancel_pointer();
        };
        let Ok((camera, view)) = self.eye.single() else {
            return browser.cancel_pointer();
        };
        let ready = preview.room == self.pilot.space
            && self.stream.ready(&preview.room)
            && self.stream.placement_preview_binding(&preview.room);
        match browser.pointer(&PointerViewport { camera, view }, event, egui_scale, ready) {
            Ok(accepted) => accepted,
            Err(error) => {
                self.workspace.status = error;
                false
            }
        }
    }
}

pub(crate) fn placement_pointer(
    mut contexts: EguiContexts,
    mut workspace: ResMut<Workspace>,
    mut pointer: ResMut<PlacementPointer>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
    stream: Res<Stream>,
    eye: Query<(&Camera, &GlobalTransform), With<MainEye>>,
    tab: Option<Res<super::Tab>>,
    primary: Query<&Window, With<PrimaryWindow>>,
    proof: Option<Res<crate::editor::mod_target::proof::Proof>>,
) -> Result {
    pointer.physical_handle = None;
    pointer.observation = None;
    let active = workspace.active.clone();
    let Some(browser) = &mut workspace.placement_browser else {
        return Ok(());
    };
    if !browser.viewing_placement_edit(active.as_ref()) {
        return Ok(());
    }
    let Ok(Some(preview)) = browser.preview(active.as_ref(), &index.0) else {
        return Ok(());
    };
    if preview.room != pilot.space {
        return Ok(());
    }
    let Ok((camera, global)) = eye.single() else {
        return Ok(());
    };
    let view = PointerViewport {
        camera,
        view: global,
    };
    let context = contexts.ctx_mut()?;
    let scale = context.pixels_per_point();
    let ready = stream.ready(&preview.room) && stream.placement_preview_binding(&preview.room);
    if tab.as_deref().is_some_and(|tab| !tab.shows_world_view())
        || primary.single().is_ok_and(|window| !window.focused)
    {
        if browser.moving_placement() {
            browser.pointer(&view, PointerEvent::Cancel, scale, ready)?;
        }
        return Ok(());
    }
    let owns_pointer = context.is_pointer_over_egui() || context.egui_wants_pointer_input();
    // The automated placement proof injects egui events into this context.
    // Native input is dispatched only by the viewport's gesture owner.
    let events = if pointer.awaiting {
        context.input(|state| state.events.clone())
    } else {
        Vec::new()
    };
    for event in events {
        let physical = |position: egui::Pos2| Vec2::new(position.x, position.y) * scale;
        let sample = match event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers,
            } => {
                if pressed
                    && (owns_pointer
                        || !view.contains(physical(pos))
                        || modifiers.alt
                        || context.input(|state| state.pointer.secondary_down()))
                {
                    if pointer.awaiting {
                        pointer.accepted = Some(false);
                    }
                    continue;
                }
                if pressed {
                    PointerEvent::Press(physical(pos))
                } else {
                    PointerEvent::Release(physical(pos))
                }
            }
            egui::Event::PointerMoved(pos) if browser.moving_placement() => {
                PointerEvent::Move(physical(pos))
            }
            egui::Event::WindowFocused(false)
            | egui::Event::PointerGone
            | egui::Event::Key {
                key: egui::Key::Escape,
                pressed: true,
                ..
            } => PointerEvent::Cancel,
            _ => continue,
        };
        let accepted = browser.pointer(&view, sample, scale, ready)?;
        if pointer.awaiting {
            pointer.accepted = Some(accepted);
        }
    }
    if let Ok(Some(preview)) = browser.preview(active.as_ref(), &index.0) {
        let physical = view.physical(preview.record.pose.translation.into());
        let handle = physical.filter(|&point| ready && view.contains(point));
        if let Some(point) = handle {
            browser.paint_handle(context, &view, point);
        }
        if proof.is_some() {
            pointer.scale = scale;
            pointer.physical_handle = handle;
            pointer.observation = Some(json!({
                "key": preview.key, "target": preview.target, "source": preview.source,
                "room": preview.room, "space": preview.space, "pose": preview.record.pose, "base": preview.record.base,
                "ready": ready, "dragging": browser.moving_placement(),
                "handle": pointer.physical_handle,
            }));
        }
    }
    Ok(())
}
