//! Asset messages are the same typed inputs consumed by renderer extraction.
//! Keep only cursors and the last affected revision, never a world asset index.
use super::source_watch::SourceRoster;
use super::*;
use bevy_asset::{Asset, AssetEvent, Assets, VisitAssetDependencies};
use bevy_image::Image;

#[derive(Default, PartialEq)]
pub(super) struct AssetScope {
    meshes: Vec<AssetId<Mesh>>,
    materials: Vec<AssetId<StandardMaterial>>,
    images: Vec<AssetId<Image>>,
}

impl AssetScope {
    pub(super) fn new(source: &SourceRoster) -> Self {
        Self {
            meshes: source.meshes.to_vec(),
            materials: source.materials.to_vec(),
            images: Vec::new(),
        }
    }

    pub(super) fn image(&mut self, id: AssetId<Image>) {
        self.images.push(id);
    }

    pub(super) fn add(&mut self, mesh: AssetId<Mesh>, material: AssetId<StandardMaterial>) {
        self.meshes.push(mesh);
        self.materials.push(material);
    }

    pub(super) fn finish(&mut self, world: &World) -> Option<()> {
        self.meshes.sort_unstable();
        self.meshes.dedup();
        self.materials.sort_unstable();
        self.materials.dedup();
        let assets = world.get_resource::<Assets<StandardMaterial>>()?;
        for &id in &self.materials {
            let mut known = true;
            assets.get(id)?.visit_dependencies(&mut |untyped| {
                if let Ok(image) = untyped.try_typed::<Image>() {
                    self.images.push(image);
                } else {
                    known = false;
                }
            });
            if !known {
                return None;
            }
        }
        self.images.sort_unstable();
        self.images.dedup();
        Some(())
    }

    pub(super) fn pending(&self, render: &World) -> Option<&'static str> {
        use bevy_render::{erased_render_asset, render_asset::PrepareNextFrameAssets};
        if !PrepareNextFrameAssets::<RenderMesh>::is_quiescent_for(render, &self.meshes) {
            return Some("covered mesh GPU retry");
        }
        if !PrepareNextFrameAssets::<GpuImage>::is_quiescent_for(render, &self.images) {
            return Some("covered image GPU retry");
        }
        type Materials =
            erased_render_asset::PrepareNextFrameAssets<MeshMaterial3d<StandardMaterial>>;
        if !Materials::is_quiescent_for(render, &self.materials) {
            return Some("covered material GPU retry");
        }
        None
    }
}

#[derive(Default)]
pub(super) struct ScopeClock([Cursor; 3]);

impl ScopeClock {
    pub(super) fn sample(&mut self, world: &World, ids: &AssetScope) -> Option<[usize; 3]> {
        Some([
            self.0[0].observe(world.get_resource()?, &ids.meshes)?,
            self.0[1].observe(world.get_resource()?, &ids.images)?,
            self.0[2].observe(world.get_resource()?, &ids.materials)?,
        ])
    }
}

#[derive(Default)]
struct Cursor {
    next: Option<usize>,
    revision: usize,
}

impl Cursor {
    fn observe<A: Asset>(
        &mut self,
        events: &Messages<AssetEvent<A>>,
        ids: &[AssetId<A>],
    ) -> Option<usize> {
        let oldest = events.oldest_message_count();
        let end = oldest.checked_add(events.len())?;
        let start = self.next.replace(end);
        if let Some(start) = start.filter(|&start| oldest <= start && start <= end) {
            for sequence in start..end {
                let (event, _) = events.get_message(sequence)?;
                let id = match event {
                    AssetEvent::Added { id }
                    | AssetEvent::Modified { id }
                    | AssetEvent::Removed { id }
                    | AssetEvent::Unused { id }
                    | AssetEvent::LoadedWithDependencies { id } => id,
                };
                if ids.binary_search(id).is_ok() {
                    self.revision = sequence + 1;
                }
            }
        } else {
            // First use or unread messages expired: require a fresh physical capture.
            self.revision = end;
        }
        Some(self.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_and_secondary_texture_inputs_both_belong_to_the_material() {
        let mut world = World::new();
        let mut images = Assets::<Image>::default();
        let alpha = images.add(Image::default());
        let normal = images.add(Image::default());
        let mut materials = Assets::<StandardMaterial>::default();
        let material = materials.add(StandardMaterial {
            base_color_texture: Some(alpha.clone()),
            normal_map_texture: Some(normal.clone()),
            ..default()
        });
        world.insert_resource(materials);
        let mut scope = AssetScope {
            materials: vec![material.id(), material.id()],
            ..default()
        };
        scope.finish(&world).unwrap();
        assert_eq!(scope.materials, [material.id()]);
        assert_eq!(scope.images.len(), 2);
        assert!(scope.images.contains(&alpha.id()) && scope.images.contains(&normal.id()));
    }

    #[test]
    fn actual_material_mutation_reaches_the_guard_through_stock_asset_events() {
        use bevy_app::{App, TaskPoolPlugin};
        use bevy_asset::{AssetApp, AssetPlugin};
        let mut app = App::new();
        app.add_plugins((TaskPoolPlugin::default(), AssetPlugin::default()))
            .init_asset::<StandardMaterial>();
        let mut materials = app.world_mut().resource_mut::<Assets<StandardMaterial>>();
        let owned = materials.add(StandardMaterial::default());
        let foreign = materials.add(StandardMaterial::default());
        let mut cursor = Cursor::default();
        let read = |app: &App, cursor: &mut Cursor| {
            cursor
                .observe(
                    app.world()
                        .resource::<Messages<AssetEvent<StandardMaterial>>>(),
                    &[owned.id()],
                )
                .unwrap()
        };
        app.update();
        let start = read(&app, &mut cursor);
        app.world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(&foreign)
            .unwrap()
            .perceptual_roughness = 0.29;
        app.update();
        assert_eq!(read(&app, &mut cursor), start);
        app.world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .get_mut(&owned)
            .unwrap()
            .alpha_mode = AlphaMode::Mask(0.38);
        app.update();
        assert_ne!(read(&app, &mut cursor), start);
    }

    #[test]
    fn unrelated_upload_is_ignored_and_same_frame_owned_write_or_history_gap_revokes() {
        let mut events = Messages::<AssetEvent<Image>>::default();
        let watched = AssetId::default();
        let other = AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(91),
        };
        let mut cursor = Cursor::default();
        let initial = cursor.observe(&events, &[watched]).unwrap();
        events.write(AssetEvent::Modified { id: other });
        assert_eq!(cursor.observe(&events, &[watched]), Some(initial));
        events.write(AssetEvent::Modified { id: watched });
        let changed = cursor.observe(&events, &[watched]).unwrap();
        assert_ne!(changed, initial);
        events.write(AssetEvent::Removed { id: other });
        events.update();
        events.update();
        assert_ne!(cursor.observe(&events, &[watched]), Some(changed));
    }
}
