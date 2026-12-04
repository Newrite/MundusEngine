//! Ray inputs for directly drawn editor rooms. Streaming builds the compact manifest
//! alongside the pick index, after applying and validating the user layer. Terrain
//! positions and colors come from the confirmed raster allocation.
use super::{
    environment::{Charge, Environment},
    exterior::Region,
};
use crate::{
    Pilot, SceneIndex,
    editor::Editor,
    frame_budget::FrameBudget,
    stream::Stream,
    terrain::{
        TerrainStream,
        ray::{TerrainRayGeometry, TerrainRayKey, TerrainRaySources},
    },
};
use bevy::prelude::*;
use mundus_world::{Bounds, NativeWorld, Pose, Sun, TerrainLayout};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) struct Placed {
    pub base: usize,
    pub pose: Pose,
    pub bounds: Option<Bounds>,
}

pub(crate) struct Manifest {
    pub placements: Box<[Placed]>,
    pub context: Arc<Context>,
}

pub(crate) struct Context {
    pub count: usize,
    pub environment: Arc<Environment>,
    pub layout: Option<TerrainLayout>,
    pub _charge: Charge,
}

impl Context {
    pub(crate) fn reserve(
        budget: &super::environment::EnvironmentBudget,
        count: usize,
        scene: &mundus_world::SpaceScene,
        bounds: Bounds,
    ) -> Option<Arc<Self>> {
        // One admitted manifest, one streaming pose refresh, one in-flight ray load.
        // Edits keep the placement count fixed. Charge all three slots once so a
        // replacement never depends on the previous generation's drop timing.
        let bytes = count.checked_mul(size_of::<Placed>())?.checked_mul(3)?;
        let charge = budget.reserve(bytes as u64)?;
        Some(Arc::new(Self {
            count,
            environment: budget.capture(scene, bounds)?,
            layout: scene.terrain.as_ref().map(Into::into),
            _charge: charge,
        }))
    }
}

pub(super) struct Input {
    pub manifest: Arc<Manifest>,
    pub sun: Option<Sun>,
    pub region: Region,
    pub terrain: Option<(TerrainRayKey, Arc<TerrainRayGeometry>)>,
    index: Arc<NativeWorld>,
    root: Entity,
    revision: u64,
}

impl Input {
    pub(super) fn uses_index(&self, index: &Arc<NativeWorld>) -> bool {
        Arc::ptr_eq(index, &self.index)
    }

    pub(super) fn owns_editor_scene(
        &self,
        root: Entity,
        revision: u64,
        manifest: &Arc<Manifest>,
    ) -> bool {
        self.root == root && self.revision == revision && Arc::ptr_eq(manifest, &self.manifest)
    }

    fn current(
        &self,
        root: Entity,
        revision: u64,
        index: &Arc<NativeWorld>,
        manifest: &Arc<Manifest>,
        region: Region,
        key: Option<&TerrainRayKey>,
    ) -> bool {
        self.owns_editor_scene(root, revision, manifest)
            && self.uses_index(index)
            && self.region == region
            && self.terrain.as_ref().map(|(key, _)| key) == key
    }
}

#[derive(Resource, Default)]
pub(super) struct State {
    /// The private input currently also meets the original raster and terrain admission.
    pub draw_ready: bool,
    pub ready: Option<Arc<Input>>,
    pub serial: u64,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Joins independently owned editor, room, and confirmed terrain sources"
)]
pub(super) fn update(
    mut state: ResMut<State>,
    rt: Res<super::Runtime>,
    editor: Res<Editor>,
    stream: Res<Stream>,
    terrain: Res<TerrainStream>,
    sources: Res<TerrainRaySources>,
    meshes: Res<Assets<Mesh>>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
    sun: super::exterior::RasterSun,
) {
    let name = &pilot.space;
    let prewarm = rt.settings.prewarm_authored_scene;
    let manifest = if prewarm {
        stream.prepared_authored_ray_scene(name)
    } else {
        stream.authored_ray_scene(name)
    };
    let mut draw_ready = stream.ready(name);
    let demand = manifest.and_then(|(root, manifest)| {
        let authored_sun = editor.world.scene(name)?.sun;
        if !sun.current(
            root,
            authored_sun,
            stream.room_sun(name),
            &stream.layers(name),
        ) {
            return None;
        }
        let world = index.space(name)?.bounds;
        let revision = editor.world.scene_revision(name);
        let (region, page) = if let Some(layout) = manifest.context.layout {
            let committed = terrain.committed_editor_ray_layout(name, root) == Some(layout);
            draw_ready &= committed;
            let region = Region::new(
                world,
                pilot.pose.translation.into(),
                rt.settings.field_meters,
                Some(layout),
            )?;
            // A CPU job whose domain includes no terrain page needs no
            // vertices from pending terrain. Its GPU admission still waits
            // for this exact root and layout to be committed.
            if !committed && (!prewarm || region.coord.is_some()) {
                return None;
            }
            let page = match region.coord {
                Some(coord) => Some(terrain.ray_page_at(name, root, coord)?),
                None => None,
            };
            (region, page)
        } else {
            (
                Region {
                    field: world,
                    domain: world,
                    coord: None,
                },
                None,
            )
        };
        Some((root, revision, manifest, authored_sun, region, page))
    });
    state.draw_ready = demand.is_some() && draw_ready;
    let Some((root, revision, manifest, authored_sun, region, page)) = demand else {
        if state.ready.take().is_some() {
            state.serial += 1;
        }
        return;
    };
    if state.ready.as_ref().is_some_and(|held| {
        held.current(
            root,
            revision,
            &index.0,
            manifest,
            region,
            page.as_ref().map(|p| &p.key),
        )
    }) {
        return;
    }
    // Release the previous charge before attempting to capture the replacement.
    if state.ready.take().is_some() {
        state.serial += 1;
    }
    let terrain = if let Some(page) = page {
        let mut budget = FrameBudget::new(
            Duration::from_micros(rt.settings.build_budget_us),
            Instant::now,
        );
        let Some(geometry) = sources.capture(&page, &meshes, &mut budget) else {
            return;
        };
        Some((page.key, geometry))
    } else {
        None
    };
    state.serial += 1;
    info!(
        "ray_irradiance editor_source space={name} root={root:?} scene_revision={revision} source_generation={} placements={} terrain={:?}",
        state.serial,
        manifest.placements.len(),
        terrain.as_ref().map(|(key, _)| key)
    );
    state.ready = Some(Arc::new(Input {
        root,
        revision,
        sun: authored_sun,
        index: index.0.clone(),
        manifest: manifest.clone(),
        terrain,
        region,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{test_editor_app, wait_for_editor_stream};
    use mundus_world::WorldIndex;
    use std::{fs, path::Path};

    #[test]
    fn edited_then_undone_lintel_rebuilds_the_actual_tlas_transform_and_rejects_old_inputs() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let layer = tempfile::tempdir().unwrap();
        let mut world =
            WorldIndex::from_bytes(&fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap())
                .unwrap();
        let space = "observatory";
        world.spawn.space = space.into();
        let open = |directory: &Path| {
            let mut app = test_editor_app(&fixture, directory, &world);
            app.world_mut().resource_mut::<Stream>().ray_environment =
                Some(super::super::environment::EnvironmentBudget::new(1 << 20));
            wait_for_editor_stream(&mut app, &|s| s.resident_names().any(|name| name == space));
            let private = {
                let stream = app.world().resource::<Stream>();
                assert!(stream.authored_ray_scene(space).is_none());
                let (root, manifest) = stream.prepared_authored_ray_scene(space).unwrap();
                (root, Arc::clone(manifest))
            };
            app.world_mut()
                .resource_mut::<Stream>()
                .mark_test_view_ready(space);
            let ready = app
                .world()
                .resource::<Stream>()
                .authored_ray_scene(space)
                .unwrap();
            assert_eq!(private.0, ready.0);
            assert!(Arc::ptr_eq(&private.1, ready.1));
            app
        };
        let mut app = open(layer.path());
        // The ray worker cannot replay a mounted scene record during this test.
        let vfs = mundus_vfs::Vfs::new(vec![]);
        let record = app
            .world()
            .resource::<Editor>()
            .world
            .scene(space)
            .unwrap()
            .placements
            .iter()
            .find(|p| p.id == "portal-wall-lintel")
            .unwrap()
            .clone();
        let snapshot = |app: &App| {
            let editor = app.world().resource::<Editor>();
            let stream = app.world().resource::<Stream>();
            let index = app.world().resource::<SceneIndex>();
            let (root, manifest) = stream.authored_ray_scene(space).unwrap();
            let bounds = index.space(space).unwrap().bounds;
            Input {
                root,
                sun: editor.world.scene(space).unwrap().sun,
                manifest: manifest.clone(),
                index: index.0.clone(),
                revision: editor.world.scene_revision(space),
                region: Region {
                    field: bounds,
                    domain: bounds,
                    coord: None,
                },
                terrain: None,
            }
        };
        let before = snapshot(&app);
        assert!(before.current(
            before.root,
            before.revision,
            &before.index,
            &before.manifest,
            before.region,
            None
        ));
        assert!(!before.current(
            before.root,
            before.revision + 1,
            &before.index,
            &before.manifest,
            before.region,
            None
        ));
        // Reopening or changing a portal can replace an index with equal-valued source records.
        assert!(!before.current(
            before.root,
            before.revision,
            &Arc::new((*before.index).clone()),
            &before.manifest,
            before.region,
            None
        ));
        assert!(!before.current(
            Entity::PLACEHOLDER,
            before.revision,
            &before.index,
            &before.manifest,
            before.region,
            None
        ));
        let index = SceneIndex::new(before.index.clone());
        let transform = |input: &Input| {
            let baked = super::super::scene::authored(
                &vfs,
                &index.0,
                &index.2,
                index.space(space).unwrap(),
                default(),
                input,
            )
            .unwrap();
            let slot = index.2.bases[&record.base];
            let position = input
                .manifest
                .placements
                .iter()
                .find(|p| p.base == slot)
                .unwrap()
                .pose
                .translation;
            let matches = baked
                .instances
                .iter()
                .filter(|instance| {
                    let m = instance.transform;
                    [m[3], m[7], m[11]] == position
                })
                .count();
            assert_eq!(matches, 1);
            position
        };
        let original = record.pose;
        assert_eq!(transform(&before), original.translation);
        let mut moved = original;
        moved.translation[2] += 1.;
        app.world_mut()
            .resource_mut::<Editor>()
            .world
            .set_placement_pose(space, &record.id, moved)
            .unwrap();
        app.world_mut()
            .resource_mut::<Stream>()
            .placement_changed(space);
        let updating = app.world().resource::<Stream>();
        assert!(updating.authored_ray_scene(space).is_none());
        assert!(updating.prepared_authored_ray_scene(space).is_none());
        wait_for_editor_stream(&mut app, &|s| s.authored_ray_scene(space).is_some());
        let changed = snapshot(&app);
        assert!(!before.current(
            changed.root,
            changed.revision,
            &changed.index,
            &changed.manifest,
            changed.region,
            None
        ));
        assert_eq!(transform(&changed), moved.translation);
        let saved = tempfile::tempdir().unwrap();
        let key = saved.path().join(mundus_world::USER_LAYER_KEY);
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        app.world()
            .resource::<Editor>()
            .world
            .write_user_layer(fs::File::create(key).unwrap())
            .unwrap();
        let reopened = open(saved.path());
        let inherited = snapshot(&reopened);
        assert_eq!(transform(&inherited), moved.translation);
        assert!(!changed.current(
            inherited.root,
            inherited.revision,
            &inherited.index,
            &inherited.manifest,
            inherited.region,
            None
        ));

        assert!(app.world_mut().resource_mut::<Editor>().world.undo());
        app.world_mut()
            .resource_mut::<Stream>()
            .placement_changed(space);
        wait_for_editor_stream(&mut app, &|s| s.authored_ray_scene(space).is_some());
        let restored = snapshot(&app);
        assert!(!changed.current(
            restored.root,
            restored.revision,
            &restored.index,
            &restored.manifest,
            restored.region,
            None
        ));
        assert!(!before.current(
            restored.root,
            restored.revision,
            &restored.index,
            &restored.manifest,
            restored.region,
            None
        ));
        assert_eq!(transform(&restored), original.translation);
    }
}
