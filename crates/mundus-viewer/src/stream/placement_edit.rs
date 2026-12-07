//! One transient singleton shares the installed room's ordinary draw owners.
use super::*;
use mundus_records::{PackageId, PlacementKey};
use mundus_world::Pose;

pub(super) struct PreviewDraw {
    pub(super) root: Entity,
    pub(super) key: PlacementKey,
    pub(super) source: PackageId,
    pub(super) source_revision: u64,
    space: String,
    base: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlacementExclusion {
    pub space: String,
    pub page: PlacementPageId,
    pub id: Arc<str>,
}

impl Stream {
    pub(crate) fn set_placement_exclusion(&mut self, next: Option<PlacementExclusion>) {
        if self.editing_exclusion == next {
            return;
        }
        let previous = std::mem::replace(&mut self.editing_exclusion, next);
        self.edit_epoch += 1;
        if let Some(previous) = previous
            && let Some(pages) = self
                .resident
                .get_mut(&previous.space)
                .and_then(|room| room.pages.as_mut())
        {
            pages.set_editor_exclusion(None, self.edit_epoch);
        }
        if let Some(next) = &self.editing_exclusion
            && let Some(pages) = self
                .resident
                .get_mut(&next.space)
                .and_then(|room| room.pages.as_mut())
        {
            pages.set_editor_exclusion(Some((next.page, next.id.clone())), self.edit_epoch);
        }
    }

    pub(crate) fn placement_exclusion_ready(&self, space: &str) -> bool {
        self.editing_exclusion
            .as_ref()
            .filter(|exclusion| exclusion.space == space)
            .is_none_or(|exclusion| {
                self.resident
                    .get(space)
                    .and_then(|room| room.pages.as_ref())
                    .is_none_or(|pages| pages.editor_exclusion_ready(exclusion.page, &exclusion.id))
            })
    }

    pub(crate) fn clear_placement_preview(&mut self, commands: &mut Commands) {
        let Some(draw) = self.editing_draw.take() else {
            return;
        };
        let Some(room) = self
            .resident
            .get_mut(&draw.space)
            .filter(|room| room.placements.root == draw.root)
        else {
            return;
        };
        let removed = std::mem::replace(&mut room.placements, PlacementDraws::empty(room.root));
        self.skin_installs.release_direct(&draw.space);
        self.release_draw_set(&draw.space, &removed, commands);
        commands.entity(draw.root).despawn();
        self.placement_revision += 1;
    }

    pub(super) fn placement_preview_draw(&self, space: &str) -> Option<&PreviewDraw> {
        let draw = self.editing_draw.as_ref()?;
        (draw.space == space && self.resident.get(space)?.placements.root == draw.root)
            .then_some(draw)
    }

    pub(crate) fn placement_preview_root(&self, space: &str) -> Option<Entity> {
        Some(self.placement_preview_draw(space)?.root)
    }

    pub(crate) fn reuse_placement_preview(
        &mut self,
        space: &str,
        key: &PlacementKey,
        source: &PackageId,
        base: &str,
    ) -> Option<Entity> {
        let root = self.placement_preview_draw(space)?.root;
        let draw = self.editing_draw.as_mut()?;
        if &draw.key != key || draw.base != base {
            return None;
        }
        if &draw.source != source {
            draw.source.clone_from(source);
            draw.source_revision += 1;
        }
        Some(root)
    }

    pub(crate) fn placement_preview_binding(&self, space: &str) -> bool {
        self.placement_preview_root(space).is_some()
            && self.resident[space]
                .placements
                .assets
                .iter()
                .all(|asset| asset.1.is_some())
    }

    pub(crate) fn spawn_placement_preview(
        &mut self,
        space: &str,
        identity: (PlacementKey, PackageId),
        record: Placement,
        index: &SceneIndex,
        commands: &mut Commands,
        meshes: &mut Assets<Mesh>,
        materials: &mut Assets<StandardMaterial>,
    ) -> Result<bool, String> {
        let Some(room) = self.resident.get(space) else {
            return Ok(false);
        };
        if room.pages.is_none()
            || room.placements.root != room.root
            || !room.placements.assets.is_empty()
        {
            return Err("The space has no prepared installed placement pages.".into());
        }
        let base = record.base.clone();
        let pose = record.pose;
        let mut local_record = record;
        local_record.pose = Pose {
            translation: [0.; 3],
            rotation: [0., 0., 0., 1.],
        };
        let mut prepared = PreparedPlacements::new(vec![local_record], &index.0, &index.2, true)?;
        if u128::from(prepared.pose_bytes) > self.available_pose_bytes() {
            return Err("The preview is waiting for character pose memory.".into());
        }
        // Keep resource demand around the authored pose. The parent transform
        // moves all visual parts together without rebuilding placement pages.
        let world_record = prepared.records[0].clone();
        let mut world_record = world_record;
        world_record.pose = pose;
        prepared.index =
            PreparedPlacements::new(vec![world_record], &index.0, &index.2, true)?.index;
        let room_root = room.root;
        let layers = RenderLayers::layer(room.layer);
        let root = commands
            .spawn((transform(pose), Visibility::default(), ChildOf(room_root)))
            .id();
        let draws = spawn_placements(
            space,
            root,
            &layers,
            None,
            None,
            // Packed rows encode base + row + 1. This one-row draw owns the reserved tag.
            Some(packed_picking::PREVIEW_TAG - 1),
            prepared,
            batches::BatchPlan::default(),
            index,
            false,
            false,
            false,
            None,
            commands,
            &mut self.placement_assets,
            meshes,
            materials,
        );
        let room = self.resident.get_mut(space).expect("current room");
        // Skin roots are normally independent of the scene hierarchy. This
        // preview root owns both the rigid and the skinned visual parts.
        if let Some(skinned) = draws.skinned_root {
            commands.entity(skinned).insert(ChildOf(root));
        }
        if draws.pose_bytes != 0 {
            self.skin_installs.admit(
                &Arc::from(space),
                None,
                draws
                    .mesh_groups
                    .iter()
                    .filter_map(|(&slot, group)| group.installed_skins.map(|_| slot)),
            );
        }
        room.placements = draws;
        let (key, source) = identity;
        self.editing_draw = Some(PreviewDraw {
            root,
            key,
            source,
            source_revision: 0,
            space: space.to_owned(),
            base,
        });
        self.placement_revision += 1;
        Ok(true)
    }
}
