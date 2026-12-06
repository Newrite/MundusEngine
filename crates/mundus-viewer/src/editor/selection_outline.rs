use bevy::prelude::*;

use super::{Editor, records::Workspace};
use crate::{
    Pilot,
    forest_view::runtime::ForestRuntime,
    render::{MainEye, selection_outline::SelectionOutline},
    stream::{OutlinePlacement, Stream},
};

pub(crate) fn update(
    editor: Option<Res<Editor>>,
    records: Option<Res<Workspace>>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    eye: Query<Entity, With<MainEye>>,
    forest: Option<Res<ForestRuntime>>,
    mut outline: ResMut<SelectionOutline>,
) {
    let space = pilot.space.as_str();
    let lookup_pending = editor.is_none()
        && records
            .as_ref()
            .is_some_and(|workspace| workspace.outline_lookup_pending());
    let camera = eye.single().ok();
    let mut authored_pose = None;
    let target = if let Some(editor) = editor {
        editor.selections.get(space).and_then(|selected| {
            let scene = editor.world.scene(space)?;
            let placement = scene.placements.get(selected.ordinal)?;
            if placement.id != selected.id {
                return None;
            }
            authored_pose = Some(placement.pose.translation);
            Some(OutlinePlacement::Authored(selected.ordinal))
        })
    } else {
        records.and_then(|workspace| workspace.into_inner().outline_placement(space))
    };
    outline.update(camera, lookup_pending, |draws| {
        if let Some(OutlinePlacement::Authored(ordinal)) = target.as_ref()
            && let Some(forest) = forest.as_ref()
            && let Some(room) = stream.outline_room_root(space)
            && let Some(camera) = camera
            && let Some(position) = authored_pose
            && let Some(tag) = u32::try_from(*ordinal)
                .ok()
                .and_then(|ordinal| ordinal.checked_add(1))
        {
            forest.outline_rows(room, camera, position, tag, draws);
        }
        if let Some(target) = target {
            stream.outline_draws(space, target, draws);
        }
    });
}
