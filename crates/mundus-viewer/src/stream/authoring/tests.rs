use super::super::*;
use crate::{launch::Source, test_content::open_editor};
use std::{fs, path::Path, time::Instant};

#[test]
fn authored_pose_edit_rebuilds_only_the_affected_static_instance_group() {
    use super::{DrawLayout, DrawSnapshot};
    use mundus_world::{Pose, WorldIndex};

    let world = WorldIndex::from_bytes(include_bytes!(
        "../../../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    let index = SceneIndex::new(crate::test_content::portal_world(Arc::new(world)));
    let records = [1.0, 2.0, 130.0, 131.0]
        .into_iter()
        .enumerate()
        .map(|(ordinal, x)| Placement {
            id: format!("tree-{ordinal}"),
            base: "sculpture".into(),
            marker: None,
            origin: None,
            pose: Pose {
                translation: [x, 0.0, 0.0],
                ..Pose::IDENTITY
            },
        })
        .collect();
    let mut prepared = PreparedPlacements::new(records, &index.0, &index.2, true).unwrap();
    let mut plan = batches::BatchPlan::build(
        &prepared,
        &index.0,
        &index.2,
        batches::BatchSettings {
            origin: [0.0; 3],
            cell_meters: NonZeroU32::new(128).unwrap(),
            capacity: 256,
            forest_leaves: None,
            model_page_budget: None,
            model_page_pool: None,
        },
    );
    assert_eq!(plan.groups.len(), 2);
    let snapshot = DrawSnapshot {
        layout: Some(Arc::new(DrawLayout::new(&plan))),
        poses: plan
            .groups
            .iter()
            .map(|group| group.instances.pose_lifetime())
            .collect(),
        ray: None,
    };
    assert!(snapshot.refresh_batches(&prepared, &index.0).is_empty());

    prepared.records[1].pose.translation[0] = 260.0;
    let mut updates = snapshot.refresh_batches(&prepared, &index.0);
    assert_eq!(updates.len(), 1);
    let edited = updates.pop().unwrap();
    assert_eq!(edited.batch, plan.by_ordinal[1].unwrap());
    assert_eq!(edited.instances.transforms()[0].translation.x, 1.0);
    assert_eq!(edited.instances.transforms()[1].translation.x, 260.0);
    assert!(edited.bounds.center.x + edited.bounds.half_extents.x >= 260.0);
    let original = &mut plan.groups[edited.batch].instances;
    assert_eq!(original.instance_range(), 0..2);
    assert_eq!(original.page_instance_count(), 4);
    assert!(original.replace_transforms(edited.instances));
    assert_eq!(original.instance_range(), 0..2);
    assert_eq!(original.page_instance_count(), 4);
}

#[test]
fn named_parts_share_authored_ordinals_and_keep_independent_draw_groups() {
    use super::{DrawLayout, DrawSnapshot};
    use mundus_records::{Operation, storage::OperationDocument};
    use mundus_world::{
        Pose, WorldIndex,
        records_native::{MODEL_SCHEMA, PreparedModel, PreparedModelSlot, ResourceBindings},
    };
    use serde_json::json;

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let assets = Vfs::new(vec![mundus_vfs::Mount::loose(&source).unwrap()]);
    let world = Arc::new(
        WorldIndex::from_bytes(&assets.read(mundus_world::WORLD_INDEX_KEY).unwrap()).unwrap(),
    );
    let mut document = crate::test_content::portal_document();
    let model = document.allocate_key().unwrap();
    document.records.push(OperationDocument {
        key: model.clone(),
        schema: MODEL_SCHEMA.parse().unwrap(),
        version: 1,
        op: Operation::Put,
        editor_id: None,
        value: Some(json!({"payload": "models/sculpture.glb"})),
    });
    let object = document
        .records
        .iter_mut()
        .find(|row| row.key == "mundus.base:0x10".parse().unwrap())
        .unwrap();
    object.value.as_mut().unwrap()["visual"] =
        json!({"geometry": {"kind": "model", "model": model}});
    let bark = world
        .meshes
        .iter()
        .find(|mesh| mesh.id == "obelisk")
        .unwrap();
    let stone = world
        .meshes
        .iter()
        .find(|mesh| mesh.id == "sculpture")
        .unwrap();
    let texture = world
        .textures
        .iter()
        .find(|asset| asset.id == "mosaic")
        .unwrap();
    let model_parts = PreparedModel {
        bounds: bark.bounds.union(stone.bounds),
        slots: vec![
            PreparedModelSlot {
                mesh: bark.key.clone(),
                slot: Some("bark".into()),
                color: [0.2, 0.3, 0.4],
                alpha: BaseAlpha::Opaque {},
                base_color_texture: None,
                metallic_roughness_texture: None,
            },
            PreparedModelSlot {
                mesh: stone.key.clone(),
                slot: Some("stone".into()),
                color: [0.4, 0.3, 0.2],
                alpha: BaseAlpha::Mask { cutoff: 0.5 },
                base_color_texture: Some(texture.key.clone()),
                metallic_roughness_texture: None,
            },
        ],
    };
    let mut resources = ResourceBindings::default();
    resources.models.insert(model, model_parts);
    let index = SceneIndex::new(crate::test_content::from_document_with_resources(
        &assets, world, &document, &resources,
    ));
    let records: Vec<_> = ["sculpture", "obelisk", "sculpture"]
        .into_iter()
        .enumerate()
        .map(|(ordinal, base)| Placement {
            id: format!("part-owner-{ordinal}"),
            base: base.into(),
            marker: None,
            origin: None,
            pose: Pose {
                translation: [ordinal as f32 + 1.0, 0., 0.],
                ..Pose::IDENTITY
            },
        })
        .collect();
    for editor in [false, true] {
        let mut prepared =
            PreparedPlacements::new(records.clone(), &index.0, &index.2, editor).unwrap();
        assert_eq!(prepared.index.placement_count(), 3);
        assert_eq!(prepared.index.draw_range(0), 0..2);
        assert_eq!(prepared.index.draw_range(1), 2..3);
        assert_eq!(prepared.index.draw_range(2), 3..5);
        assert_eq!(prepared.index.draw_part(4), (2, 1));
        assert_eq!(prepared.index.subject(0).mesh, index.0.mesh_slot("obelisk"));
        assert_eq!(
            prepared.index.subject(1).mesh,
            index.0.mesh_slot("sculpture")
        );
        assert_eq!(prepared.index.subject(0).textures.base_color(), None);
        assert_eq!(
            prepared.index.subject(1).textures.base_color(),
            Some(index.2.textures["mosaic"])
        );

        let plan = batches::BatchPlan::build(
            &prepared,
            &index.0,
            &index.2,
            batches::BatchSettings {
                origin: [0.0; 3],
                cell_meters: NonZeroU32::new(128).unwrap(),
                capacity: 256,
                forest_leaves: None,
                model_page_budget: None,
                model_page_pool: None,
            },
        );
        assert_eq!(plan.groups.len(), 2);
        assert_ne!(plan.by_ordinal[0], plan.by_ordinal[1]);
        assert_eq!(plan.by_ordinal[0], plan.by_ordinal[3]);
        assert_eq!(plan.by_ordinal[1], plan.by_ordinal[4]);
        assert_eq!(plan.by_ordinal[2], None);
        let snapshot = DrawSnapshot {
            layout: Some(Arc::new(DrawLayout::new(&plan))),
            poses: plan
                .groups
                .iter()
                .map(|group| group.instances.pose_lifetime())
                .collect(),
            ray: None,
        };
        prepared.records[2].pose.translation[0] = 8.0;
        let updates = snapshot.refresh_batches(&prepared, &index.0);
        assert_eq!(updates.len(), 2);
        for update in updates {
            assert_eq!(update.instances.transforms()[0].translation.x, 1.0);
            assert_eq!(update.instances.transforms()[1].translation.x, 8.0);
        }
    }
}

#[test]
fn authored_sun_updates_the_live_light_without_replacing_placement_draws() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let user = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(source.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let space = &index.spawn.space;
    let mut app = test_app(&source, user.path(), &index);
    app.add_systems(Update, apply_sun_edits.after(stream_spaces));
    until(&mut app, &|stream| stream.resident.contains_key(space));

    let original = app
        .world()
        .resource::<Editor>()
        .world
        .scene(space)
        .unwrap()
        .sun
        .unwrap();
    let edited = Sun {
        direction: [0.2, -0.9, -0.35],
        illuminance: 73_000.0,
        ..original
    };
    let placement_state = |world: &World| {
        let stream = world.resource::<Stream>();
        let room = &stream.resident[space];
        (
            room.root,
            room.sun,
            room.placements.assets.clone(),
            room.revision,
            stream.placement_revision,
        )
    };
    let before = placement_state(app.world());
    let light = before.1.unwrap();
    let initial_revision = app.world().resource::<Stream>().room_revision(space);
    let change = |app: &mut App, new_value: Option<Sun>| {
        app.world_mut()
            .resource_scope(|world, mut stream: Mut<Stream>| {
                world.resource_scope(|world, mut index: Mut<SceneIndex>| {
                    let mut editor = world.resource_mut::<Editor>();
                    if let Some(sun) = new_value {
                        let result = editor.world.set_sun(space, sun.direction, sun.illuminance);
                        assert!(editor.feedback(result, &mut index, &mut stream));
                    } else {
                        assert!(editor.undo(&mut index, &mut stream));
                    }
                });
            });
        app.update();
    };
    let assert_sun = |world: &World, expected: Sun| {
        assert_eq!(
            world.get::<DirectionalLight>(light).unwrap().illuminance,
            expected.illuminance
        );
        assert_eq!(
            world.get::<Transform>(light).unwrap().rotation,
            environment::sun_transform(&expected).rotation
        );
        assert_eq!(placement_state(world), before);
        let stream = world.resource::<Stream>();
        assert!(stream.inflight.is_none());
        assert_eq!(
            stream.reflection_room(space).unwrap().1,
            stream.room_revision(space)
        );
    };

    change(&mut app, Some(edited));
    assert_sun(app.world(), edited);
    let edited_revision = app.world().resource::<Stream>().room_revision(space);
    assert!(edited_revision > initial_revision);

    change(&mut app, None);
    assert_sun(app.world(), original);
    assert!(app.world().resource::<Stream>().room_revision(space) > edited_revision);
}

#[test]
fn authored_water_draws_publish_on_the_room_layer_and_join_gpu_readiness() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let space = index.space(&index.spawn.space).unwrap();
    let scene = SpaceScene::from_bytes(&fs::read(fixture.join(&space.scene)).unwrap()).unwrap();
    assert_eq!(scene.water_surfaces.len(), 2);
    let mut app = test_app(&fixture, layer.path(), &index);
    until(&mut app, &|stream| stream.resident.contains_key(&space.id));

    let world = app.world();
    let room = &world.resource::<Stream>().resident[&space.id];
    assert_eq!(room.water_draws.len(), scene.water_surfaces.len());
    for ((entity, mesh, material), surface) in room.water_draws.iter().zip(&scene.water_surfaces) {
        let draw = (*entity, *mesh, *material);
        assert!(room.draws().any(|candidate| candidate == draw));
        assert_eq!(
            world.get::<RenderLayers>(*entity),
            Some(&RenderLayers::layer(room.layer)),
        );
        assert!(world.get::<NotShadowCaster>(*entity).is_some());
        let handle = world
            .get::<MeshMaterial3d<StandardWaterMaterial>>(*entity)
            .unwrap();
        assert_eq!(handle.id().untyped(), *material);
        let material = world
            .resource::<Assets<StandardWaterMaterial>>()
            .get(handle)
            .unwrap();
        assert_eq!(material.base.base_color.alpha(), surface.opacity);
    }
}

#[test]
fn weighted_draws_stage_whole_placed_rigs_and_hold_optional_admission_until_release() {
    use bevy::{
        ecs::world::CommandQueue,
        mesh::{VertexAttributeValues, skinning::SkinnedMesh},
        transform::TransformPlugin,
    };
    use mundus_world::{
        Pose, RotationKey, RotationTrack, SkinJoint, SkinLayout, SkinPlayback, SkinRig,
    };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let mut index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let slot = index
        .meshes
        .iter()
        .position(|m| m.id == "sculpture")
        .unwrap();
    let joint_count = 129;
    index.meshes[slot].skin = Some(SkinLayout {
        palette_translation_bound: 2.0,
        joint_count,
        rig_bytes: 1,
    });
    index.meshes[slot].lods.truncate(1);
    let fixture_rig = || SkinRig {
        joints: (0..joint_count)
            .map(|i| SkinJoint {
                parent: (i > 0).then_some(0),
                rest: Pose {
                    translation: if i == 0 {
                        [0.3, 0.5, 0.1]
                    } else {
                        [0.0, 0.3, 0.0]
                    },
                    rotation: Quat::from_rotation_x(0.2).to_array().map(|v| v * 1.00002),
                },
            })
            .collect(),
        playback: SkinPlayback::Spread { seed: 42 },
        duration: 2.0,
        tracks: vec![RotationTrack {
            joint: 1,
            keys: [(0.0, 0.0), (1.0, 1.0), (2.0, 0.0)]
                .map(|(time, angle)| RotationKey {
                    time,
                    rotation: Quat::from_rotation_z(angle).to_array(),
                })
                .into(),
        }],
    };
    let rig = fixture_rig();
    let backed = write_weighted_fixture(&fixture, &mut index, &rig);
    let asset = index.meshes[slot].clone();
    let main = index.spawn.space.clone();
    let target = index.portals[0].endpoints(&main).unwrap().1.space.clone();
    let mut app = test_app(backed.path(), layer.path(), &index);
    app.add_plugins(TransformPlugin)
        .insert_resource(Time::<Real>::default())
        .insert_resource(crate::skin::SkinClock(0.25))
        .add_systems(Update, crate::skin::animate.after(stream_spaces));
    let per_rig = crate::skin::pose_bytes(joint_count);
    app.world_mut().resource_mut::<Stream>().skin_settings = crate::config::SkinSettings {
        pose_bytes: 2 * per_rig,
        install_budget_us: std::num::NonZeroU64::new(1_000).unwrap(),
    };
    until(&mut app, &|s| s.resident.contains_key(&main));
    let mut geometry = MeshStream::new(
        Arc::new(Vfs::new(vec![])),
        app.world().resource::<SceneIndex>().0.clone(),
        default(),
        Duration::ZERO,
        None,
    )
    .unwrap();
    geometry.publish_test_lod(&mut app.world_mut().resource_mut::<Assets<Mesh>>(), slot, 0);
    let mesh = geometry.selected(slot).unwrap().1.clone();
    {
        let mut assets = app.world_mut().resource_mut::<Assets<Mesh>>();
        let mut weighted = assets.get_mut(&mesh).unwrap();
        let n = weighted.count_vertices();
        weighted.insert_attribute(
            Mesh::ATTRIBUTE_JOINT_INDEX,
            VertexAttributeValues::Uint16x4(vec![[0; 4]; n]),
        );
        weighted.insert_attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT, vec![[1.0, 0.0, 0.0, 0.0]; n]);
    }
    geometry.set_test_skin(
        slot,
        0,
        crate::geometry::PreparedSkin {
            rig: Arc::new(fixture_rig().prepare().unwrap().0),
            inverse_bindposes: default(),
        },
    );
    let mut now = Instant::now();
    let mut bind = |app: &mut App| {
        let mut queue = CommandQueue::default();
        app.world_mut()
            .resource_scope(|world, mut stream: Mut<Stream>| {
                stream
                    .bind_geometry_timed(
                        &mut geometry,
                        &PlacementDemand::default(),
                        None,
                        &mut Commands::new(&mut queue, world),
                        || {
                            now += Duration::from_micros(1_500);
                            now
                        },
                    )
                    .unwrap();
            });
        queue.apply(app.world_mut());
    };
    let ids = {
        let room = &app.world().resource::<Stream>().resident[&main].placements;
        room.mesh_groups[&slot]
            .draws
            .iter()
            .map(|&i| room.assets[i].0)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids.len(), 2);
    for installed in 0..=2 {
        let group = &app.world().resource::<Stream>().resident[&main]
            .placements
            .mesh_groups[&slot];
        assert_eq!(group.installed_skins, Some(installed));
        assert_eq!(group.bound.is_some(), installed == 2);
        for (i, draw) in ids.iter().enumerate() {
            let world = app.world();
            assert_eq!(world.get::<Mesh3d>(*draw).is_some(), i < installed);
            assert_eq!(world.get::<SkinnedMesh>(*draw).is_some(), i < installed);
            assert!(world.get::<NoAutoAabb>(*draw).is_some());
        }
        if installed < 2 {
            bind(&mut app);
            app.update();
        }
    }
    let [first, second] = [ids[0], ids[1]];
    let joints = app
        .world()
        .get::<SkinnedMesh>(first)
        .unwrap()
        .joints
        .clone();
    let other = &app.world().get::<SkinnedMesh>(second).unwrap().joints;
    let world = app.world();
    let root_rotation = Quat::from_array(rig.joints[0].rest.rotation).normalize();
    assert_eq!(
        world
            .get::<Transform>(joints[0])
            .unwrap()
            .rotation
            .to_array()
            .map(f32::to_bits),
        root_rotation.to_array().map(f32::to_bits)
    );
    assert_ne!(
        world.get::<Transform>(joints[1]).unwrap().rotation,
        world.get::<Transform>(other[1]).unwrap().rotation
    );
    let expected_root = |w: &World| {
        w.get::<GlobalTransform>(first)
            .unwrap()
            .transform_point(Vec3::from_array(rig.joints[0].rest.translation))
    };
    assert!(
        world
            .get::<GlobalTransform>(joints[0])
            .unwrap()
            .translation()
            .abs_diff_eq(expected_root(world), 1e-5)
    );
    let entry = world
        .get::<PlacementIdentity>(first)
        .unwrap()
        .record
        .clone();
    let mut edited = entry.pose;
    edited.translation[0] = -9.0;
    edited.rotation = Quat::from_rotation_y(0.3).to_array().map(|v| v * 1.00002);
    let original_bounds = *world.get::<bevy::camera::primitives::Aabb>(first).unwrap();
    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .world
            .set_placement_pose(&main, &entry.id, edited)
            .unwrap()
    );
    app.world_mut()
        .resource_mut::<Stream>()
        .placement_changed(&main);
    until(&mut app, &|s| {
        s.resident[&main].revision == s.resident[&main].requested_revision
    });
    assert_eq!(
        app.world().get::<SkinnedMesh>(first).unwrap().joints,
        joints
    );
    let authored_bounds = asset.local_bounds_at(edited).unwrap();
    let expected = crate::skin::aabb(authored_bounds);
    let live = app
        .world()
        .get::<bevy::camera::primitives::Aabb>(first)
        .unwrap();
    assert_ne!(original_bounds.half_extents, live.half_extents);
    assert_eq!(
        (live.center, live.half_extents),
        (expected.center, expected.half_extents)
    );
    assert_eq!(
        app.world().get::<Transform>(first).unwrap().rotation,
        Quat::from_array(edited.rotation).normalize()
    );
    let room = &app.world().resource::<Stream>().resident[&main];
    let static_root = room.root;
    let room = &room.placements;
    let static_draw = room
        .assets
        .iter()
        .find(|(e, _, _)| !ids.contains(e))
        .unwrap()
        .0;
    let placement = room
        .mesh_placements
        .iter()
        .find(|p| p.record.id == entry.id)
        .unwrap();
    let expected_subject =
        SubjectBounds::authored_mesh(crate::skin::placed_transform(edited), authored_bounds);
    assert_eq!(
        room.index.subject(placement.ordinal).bounds.world_bounds(),
        expected_subject.world_bounds()
    );
    assert!(
        app.world()
            .get::<GlobalTransform>(joints[0])
            .unwrap()
            .translation()
            .abs_diff_eq(expected_root(app.world()), 1e-5)
    );
    let global = app.world().get::<GlobalTransform>(first).unwrap();
    assert!(
        global
            .translation()
            .abs_diff_eq(edited.translation.into(), 1e-5)
    );
    assert!(
        global
            .rotation()
            .abs_diff_eq(Quat::from_rotation_y(0.3), 1e-5)
    );
    let global_tick = |world: &World, entity: Entity| {
        world
            .entity(entity)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed()
    };
    let static_ticks = [static_root, static_draw].map(|e| global_tick(app.world(), e));
    let posed = *app.world().get::<GlobalTransform>(joints[1]).unwrap();
    let seconds = 0.75;
    app.world_mut().resource_mut::<crate::skin::SkinClock>().0 = seconds;
    app.update();
    assert_ne!(
        *app.world().get::<GlobalTransform>(joints[1]).unwrap(),
        posed
    );
    assert_eq!(
        [static_root, static_draw].map(|e| global_tick(app.world(), e)),
        static_ticks,
        "advancing SkinClock must leave the static transform tree untouched"
    );
    let rest = Quat::from_array(rig.joints[1].rest.rotation).normalize();
    let pose_ticks = [first, second].map(|draw| {
        let world = app.world();
        let placement = &world.get::<PlacementIdentity>(draw).unwrap().record;
        let phase = rig.phase_seconds(&main, &placement.id);
        let expected = (rest * rig.tracks[0].sample(rig.loop_time(seconds, phase))).normalize();
        let joint = world.get::<SkinnedMesh>(draw).unwrap().joints[1];
        let transform = world.entity(joint).get_ref::<Transform>().unwrap();
        assert_eq!(
            transform.rotation.to_array().map(f32::to_bits),
            expected.to_array().map(f32::to_bits)
        );
        (joint, transform.last_changed())
    });
    app.update();
    for (joint, tick) in pose_ticks {
        assert_eq!(
            app.world()
                .entity(joint)
                .get_ref::<Transform>()
                .unwrap()
                .last_changed(),
            tick,
            "sampling the same pose must preserve the local transform change tick"
        );
    }
    let animated_root = app.world().get::<ChildOf>(first).unwrap().parent();
    assert_ne!(static_root, animated_root);
    assert!(app.world().get::<ChildOf>(animated_root).is_none());
    assert_eq!(
        app.world().get::<ChildOf>(static_draw).unwrap().parent(),
        static_root
    );
    assert_eq!(
        app.world().get::<ChildOf>(second).unwrap().parent(),
        animated_root
    );
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.held_skins.contains_key(&target));
    let requested = app.world().resource::<Stream>().requested;
    for _ in 0..12 {
        app.update();
    }
    assert_eq!(app.world().resource::<Stream>().requested, requested);
    {
        let mut pilot = app.world_mut().resource_mut::<Pilot>();
        pilot.space = target.clone();
        pilot.open = false;
    }
    app.update();
    for entity in [static_root, static_draw, animated_root, first, second] {
        assert!(app.world().get_entity(entity).is_err());
    }
    assert!(
        joints
            .iter()
            .all(|&joint| app.world().get_entity(joint).is_err())
    );
    let mut stream = app.world_mut().resource_mut::<Stream>();
    assert_eq!(stream.available_pose_bytes(), 0);
    stream.acknowledge_skin_release(|e| e == first);
    assert_eq!(stream.available_pose_bytes(), 0);
    stream.acknowledge_skin_release(|_| false);
    assert_eq!(stream.available_pose_bytes(), u128::from(2 * per_rig));
    until(&mut app, &|s| s.resident.contains_key(&target));
    let target_room = &app.world().resource::<Stream>().resident[&target];
    assert_eq!(target_room.pose_bytes(), per_rig);
    let static_root = target_room.root;
    let target_room = &target_room.placements;
    let shell = target_room.assets[target_room.mesh_groups[&slot].draws[0]].0;
    assert!(app.world().get::<SkinnedMesh>(shell).is_none());
    let animated_root = app.world().get::<ChildOf>(shell).unwrap().parent();
    app.world_mut().resource_mut::<Pilot>().space = main.clone();
    app.update();
    for entity in [static_root, animated_root, shell] {
        assert!(app.world().get_entity(entity).is_err());
    }
    assert_eq!(
        app.world().resource::<Stream>().available_pose_bytes(),
        u128::from(2 * per_rig)
    );
}

#[test]
fn oversized_main_room_exits_before_any_weighted_placement_is_published() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let mut index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let mesh = index
        .meshes
        .iter_mut()
        .find(|m| m.id == "sculpture")
        .unwrap();
    mesh.skin = Some(mundus_world::SkinLayout {
        joint_count: 4,
        rig_bytes: 1,
        palette_translation_bound: 2.0,
    });
    mesh.lods.truncate(1);
    let rig = mundus_world::SkinRig {
        joints: (0..4)
            .map(|i| mundus_world::SkinJoint {
                parent: (i > 0).then_some(0),
                rest: mundus_world::Pose::IDENTITY,
            })
            .collect(),
        duration: 1.0,
        tracks: Vec::new(),
        playback: default(),
    };
    let backed = write_weighted_fixture(&fixture, &mut index, &rig);
    let mut app = test_app(backed.path(), layer.path(), &index);
    app.world_mut()
        .resource_mut::<Stream>()
        .skin_settings
        .pose_bytes = 0;
    let started = Instant::now();
    loop {
        app.update();
        if let Some(exit) = app.should_exit() {
            assert!(!exit.is_success());
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
    let stream = app.world().resource::<Stream>();
    assert_eq!(stream.requested, 1);
    assert_eq!(stream.held_skins[&index.spawn.space].bytes, 1024);
    assert!(stream.resident.is_empty());
}

#[test]
fn spatial_batches_bind_confirmed_near_far_shadow_and_portal_handles() {
    use crate::texture::TextureView;
    use bevy::ecs::world::CommandQueue;
    use mundus_world::{Pose, WorldIndex};

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let index =
        WorldIndex::from_bytes(&fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap())
            .unwrap();
    let main = &index.spawn.space;
    let space = index.space(main).unwrap();
    let mut app = test_app(&fixture, layer.path(), &index);
    app.world_mut().remove_resource::<Editor>();
    let mut scene = SpaceScene::from_bytes(&fs::read(fixture.join(&space.scene)).unwrap()).unwrap();
    assert!(scene.sun.is_some());
    let zs = [-5., -6., -2000., -2001., 5., 6., -4000.];
    scene.placements = zs
        .into_iter()
        .enumerate()
        .map(|(i, z)| Placement {
            id: format!("member-{i}"),
            base: "sculpture".into(),
            marker: None,
            origin: None,
            pose: Pose {
                translation: [0., 0., z],
                ..Pose::IDENTITY
            },
        })
        .collect();
    let scene_index = app.world().resource::<SceneIndex>();
    let slots = &scene_index.2;
    let slot = slots.meshes["sculpture"];
    let mut prepared = prepare(scene, space.bounds, false, &scene_index.0, slots).unwrap();
    prepared.static_batches = batches::BatchPlan::build(
        &prepared.placements,
        &scene_index.0,
        slots,
        batches::BatchSettings {
            origin: [0.; 3],
            cell_meters: DEFAULT_STATIC_MESH_BATCH_CELL_METERS,
            capacity: 256,
            forest_leaves: None,
            model_page_budget: None,
            model_page_pool: None,
        },
    );
    assert_eq!(prepared.static_batches.groups.len(), 3);
    {
        let mut stream = app.world_mut().resource_mut::<Stream>();
        stream.static_mesh_batch_spatial_lod = true;
        stream.trace_draw_lods(layer.path()).unwrap();
        // Headless admission supplies the device capacity above. Publication
        // and subsequent handle replacements run through their normal systems.
        stream.inflight = Some(Load {
            id: 1,
            space: main.clone(),
            revision: 0,
            author_revision: 0,
            source: "runtime",
            cancelled: false,
            changed_surface_bases: default(),
            task: IoTaskPool::get().spawn(async move {
                LoadResult {
                    raw_bytes: 0,
                    result: Ok(LoadedRoom::Admission(prepared, None)),
                    direct_surface_bases: default(),
                }
            }),
        });
    }
    until(&mut app, &|s| s.resident.contains_key(main));
    let mut geometry = MeshStream::new(
        Arc::new(Vfs::new(vec![])),
        app.world().resource::<SceneIndex>().0.clone(),
        default(),
        Duration::ZERO,
        None,
    )
    .unwrap();
    let coarse = index.meshes[slot].lods.len() - 1;
    let size = UVec2::new(900, 600);
    let main_view = TextureView::main(Transform::IDENTITY, size);
    let mut demand = PlacementDemand::default();
    assert!(demand.collect(
        app.world().resource::<Stream>(),
        main,
        &main_view,
        None,
        true,
        None
    ));
    let bind = |app: &mut App, geometry: &mut MeshStream, demand: &PlacementDemand| {
        let mut queue = CommandQueue::default();
        app.world_mut()
            .resource_scope(|world, mut stream: Mut<Stream>| {
                stream
                    .bind_geometry(
                        geometry,
                        demand,
                        None,
                        &mut Commands::new(&mut queue, world),
                    )
                    .unwrap();
            });
        let changed = !queue.is_empty();
        queue.apply(app.world_mut());
        changed
    };
    let bindings = |world: &World| {
        std::array::from_fn::<_, 7, _>(|i| {
            let p = world
                .resource::<Stream>()
                .mesh_placement(main, &format!("member-{i}"))
                .unwrap();
            assert_eq!(world.get::<Mesh3d>(p.entity).unwrap().id(), p.mesh);
            assert_eq!(world.get::<StaticMeshInstances>(p.entity).is_some(), i < 6);
            (p.entity, p.material, p.member, p.mesh)
        })
    };
    geometry.publish_test_lod(
        &mut app.world_mut().resource_mut::<Assets<Mesh>>(),
        slot,
        coarse,
    );
    assert!(bind(&mut app, &mut geometry, &demand));
    let original = bindings(app.world());
    let coarse_id = original[0].3;
    assert!(original.iter().all(|p| p.3 == coarse_id));
    let set_shadows = |app: &mut App, shadows| {
        let view = RoomView {
            camera: Entity::PLACEHOLDER,
            shadows,
        };
        app.world_mut()
            .resource_mut::<Stream>()
            .resident
            .get_mut(main)
            .unwrap()
            .preparation
            .assign(view, false);
    };
    set_shadows(&mut app, true);
    geometry.publish_test_lod(&mut app.world_mut().resource_mut::<Assets<Mesh>>(), slot, 0);
    assert!(bind(&mut app, &mut geometry, &demand));
    let detail_id = geometry.selected(slot).unwrap().1.id();
    let split = bindings(app.world());
    assert_ne!(coarse_id, detail_id);
    // The near pair behind the camera can cast onto the visible scene. The
    // distant singleton retains the shared direct-draw detail selection.
    assert_eq!(
        split.map(|p| p.3),
        [
            detail_id, detail_id, coarse_id, coarse_id, detail_id, detail_id, detail_id
        ]
    );
    assert_eq!(
        split.map(|(e, m, i, _)| (e, m, i)),
        original.map(|(e, m, i, _)| (e, m, i))
    );
    assert!(!demand.collect(
        app.world().resource::<Stream>(),
        main,
        &main_view,
        None,
        true,
        None
    ));
    assert!(!bind(&mut app, &mut geometry, &demand));
    // Removing the shadow consumer leaves the prepared hidden binding in place.
    set_shadows(&mut app, false);
    assert!(!bind(&mut app, &mut geometry, &demand));
    assert_eq!(bindings(app.world()), split);

    // Move the main camera to the other room. The mapped eye looks through
    // its aperture at the far pair in the original room.
    let mut gate = index.portals[0].clone();
    let source = &mut gate.b;
    source.pose = Pose {
        translation: [0., 0., -3.],
        ..Pose::IDENTITY
    };
    gate.a.pose = Pose {
        translation: [0., 0., -1998.],
        rotation: Quat::from_rotation_y(std::f32::consts::PI).to_array(),
    };
    let (source, target) = (&gate.b, &gate.a);
    assert_ne!(source.space, target.space);
    assert_eq!(&target.space, main);
    let portal_view = |visible| {
        let candidate = portal::Candidate {
            portal: &gate,
            source,
            target,
            visible,
            demand: true,
        };
        let mapped = gate.map_pose(&source.space, Pose::IDENTITY).unwrap();
        main_view.portal(&candidate, transform(mapped)).unwrap()
    };
    assert!(demand.collect(
        app.world().resource::<Stream>(),
        &source.space,
        &main_view,
        Some((main, &portal_view(true))),
        true,
        None
    ));
    assert!(bind(&mut app, &mut geometry, &demand));
    assert!(bindings(app.world()).iter().all(|p| p.3 == detail_id));
    for (visible, active) in [(true, false), (false, true)] {
        assert!(demand.collect(
            app.world().resource::<Stream>(),
            &source.space,
            &main_view,
            Some((main, &portal_view(visible))),
            active,
            None
        ));
        assert!(!bind(&mut app, &mut geometry, &demand));
        assert!(bindings(app.world()).iter().all(|p| p.3 == detail_id));
    }
    let ledger = fs::read_to_string(layer.path().join("mesh-draw-lods.csv")).unwrap();
    assert_eq!(
        ledger
            .lines()
            .filter(|line| line.contains(",bind,"))
            .count(),
        6
    );

    // Warm the middle LOD from a real view, then move so the two nearby
    // batches straddle its one-pixel threshold. The third batch stays coarse.
    let update = |app: &App, geometry: &mut MeshStream, demand: &mut PlacementDemand, z| {
        let view = TextureView::main(Transform::from_xyz(0., 0., z), size);
        assert!(demand.collect(
            app.world().resource::<Stream>(),
            main,
            &view,
            None,
            true,
            None
        ));
        geometry.update_test_demand(demand);
    };
    update(&app, &mut geometry, &mut demand, 90.);
    let middle =
        geometry.confirm_test_lod(&mut app.world_mut().resource_mut::<Assets<Mesh>>(), slot, 1);
    assert!(bind(&mut app, &mut geometry, &demand));
    update(&app, &mut geometry, &mut demand, 30.);
    assert!(bind(&mut app, &mut geometry, &demand));
    let three = bindings(app.world());
    assert_eq!(
        three.map(|p| p.3),
        [
            middle, middle, coarse_id, coarse_id, detail_id, detail_id, detail_id
        ]
    );
    assert_eq!(
        three.map(|(e, m, i, _)| (e, m, i)),
        original.map(|(e, m, i, _)| (e, m, i))
    );
    // The active fine handle and camera stay fixed. A new cold coarse mesh
    // makes the retained middle handle unavailable before its GPU release.
    geometry
        .request_test_coarse_at_capacity(app.world().resource::<SceneIndex>().2.meshes["obelisk"]);
    assert_eq!(geometry.selected(slot).unwrap().1.id(), detail_id);
    assert!(bind(&mut app, &mut geometry, &demand));
    assert_eq!(
        bindings(app.world()).map(|p| p.3),
        [
            detail_id, detail_id, coarse_id, coarse_id, detail_id, detail_id, detail_id
        ]
    );
    assert!(!bind(&mut app, &mut geometry, &demand));
}

#[test]
fn grouped_binding_skips_unchanged_handles_and_rebinds_reopened_entities() {
    use bevy::ecs::world::CommandQueue;

    fn bind(world: &mut World, geometry: &mut MeshStream) -> bool {
        let mut queue = CommandQueue::default();
        world.resource_scope(|w, mut stream: Mut<Stream>| {
            stream
                .bind_geometry(
                    geometry,
                    &PlacementDemand::default(),
                    None,
                    &mut Commands::new(&mut queue, w),
                )
                .unwrap();
        });
        let changed = !queue.is_empty();
        queue.apply(world);
        changed
    }

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let main = &index.spawn.space;
    let target = &index.portals[0].endpoints(main).unwrap().1.space;
    let mut app = test_app(&fixture, layer.path(), &index);
    until(&mut app, &|s| s.resident.contains_key(main));
    let mut geometry = MeshStream::new(
        Arc::new(Vfs::new(vec![])),
        app.world().resource::<SceneIndex>().0.clone(),
        default(),
        Duration::ZERO,
        None,
    )
    .unwrap();
    let slot = app.world().resource::<SceneIndex>().2.meshes["sculpture"];
    let coarse = index.meshes[slot].lods.len() - 1;
    assert!(coarse > 0);
    assert!(!bind(app.world_mut(), &mut geometry));

    geometry.publish_test_lod(
        &mut app.world_mut().resource_mut::<Assets<Mesh>>(),
        slot,
        coarse,
    );
    assert!(bind(app.world_mut(), &mut geometry));
    let identity = |w: &World| {
        let binding = w
            .resource::<Stream>()
            .mesh_placement(main, "sculpture-west")
            .unwrap();
        assert!(binding.member.is_none());
        assert_eq!(
            w.get::<Mesh3d>(binding.entity).unwrap().0.id(),
            binding.mesh
        );
        assert_eq!(
            w.get::<PlacementIdentity>(binding.entity)
                .unwrap()
                .record
                .id,
            "sculpture-west"
        );
        (binding.entity, binding.mesh, binding.material)
    };
    let (entity, original, material) = identity(app.world());
    assert!(!bind(app.world_mut(), &mut geometry));
    geometry.publish_test_lod(&mut app.world_mut().resource_mut::<Assets<Mesh>>(), slot, 0);
    assert!(bind(app.world_mut(), &mut geometry));
    let (retained, detail, retained_mat) = identity(app.world());
    assert_eq!((retained, retained_mat), (entity, material));
    assert_ne!(detail, original);
    assert!(!bind(app.world_mut(), &mut geometry));
    app.world_mut().resource_mut::<Pilot>().space = target.clone();
    until(&mut app, &|s| {
        s.resident.contains_key(target) && !s.resident.contains_key(main)
    });
    app.world_mut().resource_mut::<Pilot>().space = main.clone();
    until(&mut app, &|s| {
        s.resident.contains_key(main) && !s.resident.contains_key(target)
    });
    assert!(bind(app.world_mut(), &mut geometry));
    let (reopened, rebound, _) = identity(app.world());
    assert_ne!(reopened, entity);
    assert_eq!(rebound, detail);
    assert!(!bind(app.world_mut(), &mut geometry));
}

#[test]
fn shared_demand_matches_full_placement_scan_for_main_portal_and_prefetch() {
    use crate::texture::TextureView;
    use mundus_world::records_native::authoring::{
        AuthoredGeometry, AuthoredMaterial, NativeAuthoring,
    };

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let base = tempfile::tempdir().unwrap();
    let layer = tempfile::tempdir().unwrap();
    let mut index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let stock = crate::test_content::portal_world(Arc::new(index.clone()));
    let jamb = &stock.bases()[stock.base_slot("courtyard-portal-jamb-east").unwrap()];
    let BaseGeometry::Primitive { primitive } = jamb.geometry else {
        panic!("Portal Lab jamb primitive");
    };
    let package = crate::test_content::portal_document();
    let mut author = NativeAuthoring::new(package.id.clone(), Some(package)).unwrap();
    index.record_bases.push(
        author
            .base(
                "alternate-jamb",
                None,
                AuthoredGeometry::Primitive(primitive),
                AuthoredMaterial {
                    color: [0.2, 0.3, 0.4],
                    alpha: jamb.alpha,
                    base_color_texture: Some("mundus.base:0x20".parse().unwrap()),
                    ..default()
                },
            )
            .unwrap(),
    );
    author.write(base.path(), false).unwrap();
    copy_fixture_payloads(&fixture, base.path(), &index);
    for space in &index.spaces {
        let raw = fs::read(fixture.join(&space.scene)).unwrap();
        let mut scene = SpaceScene::from_bytes(&raw).unwrap();
        if space.id == index.spawn.space {
            let mut copy = scene
                .placements
                .iter()
                .find(|p| p.base == "courtyard-portal-jamb-east")
                .unwrap()
                .clone();
            copy.id = "repeated-material".into();
            scene.placements.push(copy.clone());
            copy.id = "other-material".into();
            copy.base = "alternate-jamb".into();
            scene.placements.push(copy);
        }
        let path = base.path().join(&space.scene);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&scene).unwrap()).unwrap();
    }
    fs::write(
        base.path().join(mundus_world::WORLD_INDEX_KEY),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    let mut app = test_app(base.path(), layer.path(), &index);
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.resident.len() == 2);
    let stream = app.world().resource::<Stream>();
    let main_space = &index.spawn.space;
    let other = &index.portals[0].endpoints(main_space).unwrap().1.space;
    let mut projected = PlacementDemand::default();
    let main = TextureView::main(transform(index.spawn.pose), UVec2::new(960, 600));

    let mut subjects = Vec::new();
    let scene_index = app.world().resource::<SceneIndex>();
    let model = &scene_index.2;
    for space in &index.spaces {
        let raw = fs::read(base.path().join(&space.scene)).unwrap();
        let scene = SpaceScene::from_bytes(&raw).unwrap();
        let room = &stream.resident[&space.id];
        let mut expected_material_bindings = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let start = room.placements.assets.len() - scene.placements.len();
        for (ordinal, p) in scene.placements.iter().enumerate() {
            let base = &scene_index.0.render_bases()[model.bases[&p.base]];
            let pose = transform(p.pose);
            let (bounds, mesh) = match &base.geometry {
                BaseGeometry::Primitive { primitive } => {
                    (SubjectBounds::new(pose, *primitive), None)
                }
                BaseGeometry::Mesh { mesh } => {
                    let slot = model.meshes[mesh];
                    (
                        SubjectBounds::authored_mesh(pose, index.meshes[slot].bounds),
                        Some(slot),
                    )
                }
                BaseGeometry::MeshParts { .. } => {
                    unreachable!("fixture uses one draw per placement")
                }
            };
            let texture = base
                .base_color_texture
                .as_ref()
                .map(|id| model.textures[id]);
            if let Some(slot) = texture {
                let material = room.placements.assets[start + ordinal].2;
                if seen.insert((slot, material)) {
                    expected_material_bindings.push((ordinal, slot, material));
                }
            }
            subjects.push((&space.id, bounds, texture, mesh));
        }
        if space.id == *main_space {
            let repeated = scene.placements.len() - 2;
            let alternate = repeated + 1;
            assert!(
                !expected_material_bindings
                    .iter()
                    .any(|&(i, _, _)| i == repeated)
            );
            let &(last, slot, material) = expected_material_bindings.last().unwrap();
            assert_eq!(last, alternate);
            assert!(
                expected_material_bindings
                    .iter()
                    .any(|&(i, s, m)| i < repeated && s == slot && m != material)
            );
        }
        assert_eq!(
            room.placements
                .texture_bindings
                .iter()
                .map(|b| (b.ordinal, b.slot, b.material))
                .collect::<Vec<_>>(),
            expected_material_bindings
        );
    }
    let mut check = |stream: &Stream,
                     main_space: &str,
                     main: &TextureView,
                     portal: Option<(&str, &TextureView)>,
                     active: bool| {
        assert!(projected.collect(stream, main_space, main, portal, active, None));
        assert!(!projected.collect(stream, main_space, main, portal, active, None));
        let mut textures = BTreeMap::<(usize, bool), u32>::new();
        let mut meshes = BTreeMap::<(usize, bool), u32>::new();
        for &(room, ref bounds, texture, mesh) in &subjects {
            if !stream.resident.contains_key(room) {
                continue;
            }
            let is_main = room == main_space;
            let portal_view = portal
                .filter(|(target, _)| room.as_str() == *target)
                .map(|(_, view)| view);
            if let Some(slot) = texture {
                for (primary, view) in [(true, is_main.then_some(main)), (false, portal_view)] {
                    if let Some(pixels) = view.and_then(|v| v.pixels(bounds)) {
                        let max = textures.entry((slot, primary)).or_default();
                        *max = (*max).max(pixels);
                    }
                }
            }
            if let Some(slot) = mesh {
                let view = if is_main {
                    Some(main)
                } else {
                    portal_view.filter(|view| active && !view.prefetch)
                };
                let max = meshes.entry((slot, is_main)).or_default();
                *max = (*max).max(view.and_then(|v| v.pixels(bounds)).unwrap_or(0));
            }
        }
        for (expected, actual) in [
            (&textures, &projected.textures),
            (&meshes, &projected.meshes),
        ] {
            let actual: BTreeMap<_, _> = actual
                .iter()
                .flat_map(|(&slot, v)| {
                    [(true, v.main), (false, v.portal)]
                        .into_iter()
                        .filter_map(move |(main, p)| Some(((slot, main), p?)))
                })
                .collect();
            assert_eq!(&actual, expected);
        }
    };
    let mapped = Transform::from_xyz(0., 5., 12.).looking_at(Vec3::ZERO, Vec3::Y);
    for target in [other, main_space] {
        for prefetch in [true, false] {
            for active in [true, false] {
                let mut portal = TextureView::main(mapped, UVec2::new(960, 600));
                portal.prefetch = prefetch;
                check(stream, main_space, &main, Some((target, &portal)), active);
            }
        }
    }
    check(stream, main_space, &main, None, false);
    let resized = TextureView::main(transform(index.spawn.pose), UVec2::new(1280, 720));
    check(stream, main_space, &resized, None, false);
    let moved = TextureView::main(Transform::from_xyz(1., 2., 7.), UVec2::new(1280, 720));
    check(stream, main_space, &moved, None, false);
    check(stream, other, &moved, None, false);
    check(stream, main_space, &moved, None, false);

    let through = |gate: &mundus_world::Portal, eye| {
        let (source, target) = gate.endpoints(main_space).unwrap();
        main.portal(
            &crate::portal::Candidate {
                portal: gate,
                source,
                target,
                visible: true,
                demand: true,
            },
            eye,
        )
        .unwrap()
    };
    let mut gate = index.portals[0].clone();
    let wide = through(&gate, mapped);
    check(stream, main_space, &main, Some((main_space, &wide)), true);
    check(stream, main_space, &main, Some((other, &wide)), true);
    let mut prefetch = wide.clone();
    prefetch.prefetch = true;
    check(stream, main_space, &main, Some((other, &prefetch)), true);
    check(stream, main_space, &main, Some((other, &wide)), true);
    gate.half_size[0] *= 0.5;
    let narrow = through(&gate, mapped);
    check(stream, main_space, &main, Some((other, &narrow)), true);
    gate.b.pose.translation[2] += 1.0;
    let shifted_plane = through(&gate, mapped);
    check(
        stream,
        main_space,
        &main,
        Some((other, &shifted_plane)),
        true,
    );
    let turned = through(&gate, mapped.with_rotation(Quat::from_rotation_y(0.1)));
    let portal = Some((other.as_str(), &turned));
    check(stream, main_space, &main, portal, true);
    app.world_mut().resource_mut::<Pilot>().open = false;
    until(&mut app, &|s| !s.resident.contains_key(other));
    check(
        app.world().resource::<Stream>(),
        main_space,
        &main,
        portal,
        true,
    );
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.resident.contains_key(other));
    check(
        app.world().resource::<Stream>(),
        main_space,
        &main,
        portal,
        true,
    );
}

fn copy_fixture_payloads(source: &Path, destination: &Path, index: &mundus_world::WorldIndex) {
    for key in index
        .meshes
        .iter()
        .map(|mesh| &mesh.key)
        .chain(index.textures.iter().map(|texture| &texture.key))
    {
        copy_fixture_file(source, destination, key);
    }
}

fn copy_fixture_file(source: &Path, destination: &Path, key: &str) {
    let path = destination.join(key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(source.join(key), path).unwrap();
}

fn write_weighted_fixture(
    source: &Path,
    index: &mut mundus_world::WorldIndex,
    rig: &mundus_world::SkinRig,
) -> tempfile::TempDir {
    let fixture = tempfile::tempdir().unwrap();
    copy_fixture_payloads(source, fixture.path(), index);
    copy_fixture_file(
        source,
        fixture.path(),
        mundus_records::storage::AUTHORING_KEY,
    );
    for space in &index.spaces {
        copy_fixture_file(source, fixture.path(), &space.scene);
    }
    let stock = crate::test_content::portal_world(Arc::new(
        mundus_world::WorldIndex::from_bytes(
            &fs::read(source.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
        )
        .unwrap(),
    ));
    let source_mesh = &stock.meshes()[stock.mesh_slot("sculpture").unwrap()];
    let target_mesh = index
        .meshes
        .iter_mut()
        .find(|mesh| mesh.id == "sculpture")
        .unwrap();
    let source_bytes = fs::read(source.join(&source_mesh.key)).unwrap();
    let range = source_mesh.range(0).unwrap();
    let lod = &source_bytes[range.start as usize..range.end as usize];
    let stride = if source_mesh.tangents { 48 } else { 32 };
    let vertices_end = source_mesh.lods[0].vertices as usize * stride;
    let rig_bytes = serde_json::to_vec(rig).unwrap();
    target_mesh.skin.as_mut().unwrap().rig_bytes = rig_bytes.len() as u64;
    let mut weighted = Vec::new();
    for vertex in lod[..vertices_end].chunks_exact(stride) {
        weighted.extend_from_slice(vertex);
        weighted.extend_from_slice(&[0; 8]);
        for weight in [1.0_f32, 0.0, 0.0, 0.0] {
            weighted.extend_from_slice(&weight.to_le_bytes());
        }
    }
    weighted.extend_from_slice(&lod[vertices_end..]);
    weighted.extend_from_slice(&rig_bytes);
    assert_eq!(weighted.len() as u64, target_mesh.byte_len().unwrap());
    fs::write(fixture.path().join(&target_mesh.key), weighted).unwrap();
    fs::write(
        fixture.path().join(mundus_world::WORLD_INDEX_KEY),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    fixture
}

pub(crate) fn test_app(base: &Path, layer: &Path, index: &mundus_world::WorldIndex) -> App {
    IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(2).build());
    let (vfs, editor) = open_editor(&[Source::Loose(base.to_owned())], layer);
    assert_eq!(editor.world.resident_scene_count(), 0);
    let native = Arc::new(
        editor
            .world
            .index()
            .with_header(Arc::new(index.clone()))
            .unwrap(),
    );
    let mut stream = Stream::new(vfs, Duration::from_millis(12));
    // These fixtures exercise the authored whole-room owner retained by ray views.
    stream.ray_environment = Some(crate::rtgi::environment::EnvironmentBudget::new(0));
    stream.trace_authoring(layer, &editor).unwrap();
    let mut app = App::new();
    app.insert_resource(Pilot {
        space: index.spawn.space.clone(),
        pose: index.portals[0]
            .endpoints(&index.spawn.space)
            .unwrap()
            .0
            .pose,
        open: false,
        crossings: 0,
        blocked: 0,
    })
    .insert_resource(SceneIndex::new(native))
    .insert_resource(editor)
    .insert_resource(stream)
    .init_resource::<Assets<StandardWaterMaterial>>()
    .init_resource::<Assets<Mesh>>()
    .init_resource::<Assets<StandardMaterial>>()
    .add_systems(Update, stream_spaces);
    app.world_mut().spawn((Window::default(), PrimaryWindow));
    app
}

pub(crate) fn until(app: &mut App, condition: &dyn Fn(&Stream) -> bool) {
    let start = Instant::now();
    loop {
        app.update();
        assert!(app.should_exit().is_none());
        if condition(app.world().resource::<Stream>()) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
}

#[test]
fn save_waits_for_delayed_admission_and_validates_before_the_next_request() {
    use mundus_world::{SpaceScene, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldIndex};
    use serde_json::{Value, json};
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let index = WorldIndex::from_bytes(&fs::read(fixture.join(WORLD_INDEX_KEY)).unwrap()).unwrap();
    let target = index.space("observatory").unwrap();
    let raw = fs::read(fixture.join(&target.scene)).unwrap();
    let p = SpaceScene::from_bytes(&raw).unwrap().placements.remove(0);
    let record = json!({
        "version": mundus_world::USER_LAYER_FORMAT_VERSION, "world": index.id, "portals": [],
        "placements": [{"space": target.id, "id": p.id, "pose": p.pose}],
        "suns": [],
        "terrain_heights": [],
        "terrain_paint": [{"space": "courtyard", "coordinate": [1,1], "material": 17}]
    });
    let path = layer.path().join(USER_LAYER_KEY);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = serde_json::to_vec(&record).unwrap();
    fs::write(&path, &original).unwrap();
    let mut app = test_app(&fixture, layer.path(), &index);
    app.update();
    assert_eq!(
        app.world().resource::<Stream>().loading(),
        Some("courtyard")
    );
    app.world_mut().resource_mut::<Pilot>().open = true;
    app.world_mut()
        .resource_scope(|world, mut stream: Mut<Stream>| {
            let mut editor = world.resource_mut::<Editor>();
            editor.request_save();
            stream.service_save(&mut editor).unwrap();
            assert!(editor.save_queued());
        });
    assert_eq!(fs::read(&path).unwrap(), original);
    until(&mut app, &|s| s.requested == 2);
    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .request_or_poll_save()
            .unwrap()
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["terrain_paint"], record["terrain_paint"]);
    assert_eq!(saved["terrain_heights"], json!([]));
    assert_eq!(saved["placements"], json!([]));
    let log = fs::read_to_string(layer.path().join("authoring_save.csv")).unwrap();
    assert_eq!(
        log.lines().skip(1).collect::<Vec<_>>(),
        [
            "1,begin,1,\"\",",
            &format!("1,read,1,\"{}\",{}", target.scene, raw.len()),
            "1,published,1,\"\","
        ]
    );
}

#[test]
fn failed_file_replacement_keeps_inherited_overlay_pending_and_rechecks_the_source() {
    use mundus_world::{SpaceScene, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldIndex};
    use serde_json::json;

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let base = tempfile::tempdir().unwrap();
    let layer = tempfile::tempdir().unwrap();
    let index_bytes = fs::read(fixture.join(WORLD_INDEX_KEY)).unwrap();
    let index = WorldIndex::from_bytes(&index_bytes).unwrap();
    let space = index.space("observatory").unwrap();
    let scene_path = base.path().join(&space.scene);
    fs::create_dir_all(scene_path.parent().unwrap()).unwrap();
    fs::write(base.path().join(WORLD_INDEX_KEY), index_bytes).unwrap();
    let base_scene = fs::read(fixture.join(&space.scene)).unwrap();
    fs::write(&scene_path, &base_scene).unwrap();
    let mut scene = SpaceScene::from_bytes(&base_scene).unwrap();
    let placement = scene.placements.remove(0);
    let original = serde_json::to_vec(&json!({
        "version": mundus_world::USER_LAYER_FORMAT_VERSION, "world": index.id, "portals": [], "terrain_paint": [], "terrain_heights": [], "suns": [],
        "placements": [{"space": space.id, "id": placement.id, "pose": placement.pose}]
    }))
    .unwrap();
    let output = layer.path().join(USER_LAYER_KEY);
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::write(&output, &original).unwrap();
    let (vfs, mut editor) = open_editor(&[Source::Loose(base.path().to_owned())], layer.path());
    let mut stream = Stream::new(vfs, Duration::ZERO);

    // A nonempty directory reliably prevents rename/replacement on Windows and Unix
    // after the temporary file was written, flushed and synced.
    let previous = output.with_extension("previous");
    fs::rename(&output, &previous).unwrap();
    fs::create_dir(&output).unwrap();
    let retained = output.join("previous");
    fs::rename(&previous, &retained).unwrap();
    editor.request_save();
    stream.service_save(&mut editor).unwrap();
    assert!(editor.request_or_poll_save().is_err());
    assert_eq!(editor.world.scene_revision(&space.id), 0);
    assert_eq!(fs::read(&retained).unwrap(), original);
    fs::rename(&retained, &previous).unwrap();
    fs::remove_dir(&output).unwrap();
    fs::rename(&previous, &output).unwrap();

    fs::write(&scene_path, serde_json::to_vec(&scene).unwrap()).unwrap();
    editor.request_save();
    stream.service_save(&mut editor).unwrap();
    let error = editor.request_or_poll_save().unwrap_err();
    assert!(
        error.contains("unknown placement") && error.contains(&placement.id),
        "{error}"
    );
    assert_eq!(editor.world.scene_revision(&space.id), 0);
    assert_eq!(fs::read(&output).unwrap(), original);

    fs::write(scene_path, base_scene).unwrap();
    editor.request_save();
    stream.service_save(&mut editor).unwrap();
    assert!(editor.request_or_poll_save().unwrap());
    assert_eq!(editor.world.scene_revision(&space.id), 1);
    let published: serde_json::Value = serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
    assert_eq!(published["placements"], json!([]));
}

#[test]
fn failed_and_abandoned_portal_reads_leave_main_intact_and_retry_on_new_demand() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let base = tempfile::tempdir().unwrap();
    let layer = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let main = &index.spawn.space;
    let (_, target) = index.portals[0].endpoints(main).unwrap();
    let dest = &target.space;
    let key = &index.space(dest).unwrap().scene;
    for key in [
        mundus_world::WORLD_INDEX_KEY,
        index.space(main).unwrap().scene.as_str(),
    ] {
        let path = base.path().join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(fixture.join(key), path).unwrap();
    }
    fs::write(base.path().join(key), b"invalid-scene").unwrap();
    let mut app = test_app(base.path(), layer.path(), &index);
    until(&mut app, &|s| s.resident.contains_key(main));
    let root = app.world().resource::<Stream>().resident[main].root;
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.failed.contains_key(dest));
    assert_eq!(app.world().resource::<Stream>().requested, 2);
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(app.world().resource::<Stream>().requested, 2);
    assert_eq!(app.world().resource::<Stream>().resident[main].root, root);
    assert!(app.world().resource::<Editor>().world.scene(dest).is_none());

    fs::copy(fixture.join(key), base.path().join(key)).unwrap();
    app.world_mut().resource_mut::<Pilot>().open = false;
    app.update();
    app.world_mut().resource_mut::<Pilot>().open = true;
    app.update();
    assert_eq!(
        app.world().resource::<Stream>().loading(),
        Some(dest.as_str())
    );
    app.world_mut().resource_mut::<Pilot>().open = false;
    app.update();
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.resident.contains_key(dest));
    let stream = app.world().resource::<Stream>();
    assert_eq!((stream.requested, stream.discarded), (4, 1));
    assert_eq!(stream.resident[main].root, root);
    assert_eq!(
        app.world()
            .resource::<Editor>()
            .world
            .resident_scene_count(),
        2
    );
    app.world_mut().resource_mut::<Pilot>().open = false;
    app.update();
    assert_eq!(
        app.world()
            .resource::<Editor>()
            .world
            .resident_scene_count(),
        1
    );
    let trace = fs::read_to_string(layer.path().join("authoring_residency.csv")).unwrap();
    assert!(
        trace
            .lines()
            .any(|l| l.starts_with(&format!("failure,2,{dest},0,authoring,13,")))
    );
    assert!(
        trace
            .lines()
            .any(|l| l.starts_with(&format!("discard,3,{dest},0,authoring,")))
    );

    // A pose-only metadata refresh must keep the room root that owns staged GPU terrain work.
    let draw = app.world_mut().spawn_empty().id();
    {
        let mut stream = app.world_mut().resource_mut::<Stream>();
        stream.bind_coarse(
            main,
            draw,
            AssetId::default(),
            AssetId::<StandardMaterial>::default().untyped(),
        );
        stream.set_coverage(main, true);
    }
    let original_bounds = app
        .world()
        .resource::<Stream>()
        .mesh_bounds(main, "sculpture-west")
        .unwrap();
    let view = crate::texture::TextureView::main(
        Transform::from_translation(original_bounds.center + Vec3::Z * 0.5),
        UVec2::new(960, 600),
    );
    let slot = app.world().resource::<SceneIndex>().2.meshes["sculpture"];
    let mut demand = PlacementDemand::default();
    let mut check = |app: &App, rebuilt| {
        let stream = app.world().resource::<Stream>();
        assert_eq!(
            demand.collect(stream, main, &view, None, false, None),
            rebuilt
        );
        let pixels = stream.resident[main]
            .placements
            .mesh_placements
            .iter()
            .filter(|p| p.record.base == "sculpture")
            .filter_map(|p| {
                view.pixels(&SubjectBounds::authored_mesh(
                    transform(p.record.pose),
                    index.meshes[slot].bounds,
                ))
            })
            .max()
            .unwrap_or_default();
        assert_eq!(demand.meshes[&slot].main, Some(pixels));
        pixels
    };
    let before = check(&app, true);
    let (entity, id, mut changed) = {
        let mut query = app.world_mut().query::<(Entity, &PlacementIdentity)>();
        let (entity, identity) = query
            .iter(app.world())
            .find(|(_, p)| p.space.as_ref() == main && p.record.id == "sculpture-west")
            .unwrap();
        let mut pose = identity.record.pose;
        pose.translation[0] += 0.0625;
        (entity, identity.record.id.clone(), pose)
    };
    let edit = |app: &mut App, pose| {
        assert!(
            app.world_mut()
                .resource_mut::<Editor>()
                .world
                .set_placement_pose(main, &id, pose)
                .unwrap()
        );
        app.world_mut()
            .resource_mut::<Stream>()
            .placement_changed(main);
    };
    edit(&mut app, changed);
    app.update();
    assert_eq!(
        app.world().resource::<Stream>().loading(),
        Some(main.as_str())
    );
    assert_eq!(check(&app, false), before);
    changed.translation[0] += 4.0 - 0.0625;
    edit(&mut app, changed);
    until(&mut app, &|s| s.discarded == 2);
    assert_eq!(check(&app, false), before);
    until(&mut app, &|s| {
        s.resident[main].revision == s.room_revision(main)
    });
    assert!(check(&app, true) < before);
    check(&app, false);
    let refreshed = app
        .world()
        .resource::<Stream>()
        .mesh_bounds(main, &id)
        .unwrap();
    assert!((refreshed.center - original_bounds.center).abs_diff_eq(Vec3::X * 4.0, 1e-6));
    let r = &app.world().resource::<Stream>().resident[main];
    assert_eq!(r.root, root);
    assert!(r.coverage_ready && r.terrain_draws.contains_key(&draw));
    assert_eq!(
        app.world()
            .get::<PlacementIdentity>(entity)
            .unwrap()
            .record
            .pose,
        changed
    );
    assert_eq!(
        r.placements
            .mesh_placements
            .iter()
            .find(|p| p.record.id == id)
            .unwrap()
            .record
            .pose,
        changed
    );
    assert_eq!(
        app.world()
            .get::<Transform>(entity)
            .unwrap()
            .translation
            .to_array(),
        changed.translation
    );
    let trace = fs::read_to_string(layer.path().join("authoring_residency.csv")).unwrap();
    assert!(
        trace
            .lines()
            .any(|l| l.starts_with(&format!("refresh,6,{main},")) && l.contains(",resident,0,0,"))
    );
}

#[test]
fn placement_tag_requires_current_authoring_revision_and_owning_camera() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let main = &index.spawn.space;
    let mut app = test_app(&fixture, layer.path(), &index);
    until(&mut app, &|s| s.resident.contains_key(main));
    let (ordinal, mut pose) = {
        let editor = app.world().resource::<Editor>();
        let (ordinal, record) = editor
            .world
            .scene(main)
            .unwrap()
            .placements
            .iter()
            .enumerate()
            .find(|(_, record)| record.id == "portal-lintel")
            .unwrap();
        (ordinal, record.pose)
    };
    let camera = Entity::PLACEHOLDER;
    let wrong_camera = app.world_mut().spawn_empty().id();
    let tag = editor_pick_tag(ordinal).unwrap();
    assert!(
        app.world()
            .resource::<Stream>()
            .placement_pick_context(main, camera)
            .is_none()
    );
    app.world_mut()
        .resource_mut::<Stream>()
        .mark_test_view_ready(main);
    let context = {
        let stream = app.world().resource::<Stream>();
        assert!(stream.placement_pick_context(main, wrong_camera).is_none());
        let context = stream.placement_pick_context(main, camera).unwrap();
        assert_eq!(
            stream.editor_pick_ordinal(main, context, tag),
            Some(ordinal)
        );
        context
    };

    pose.translation[2] += 1.0;
    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .world
            .set_placement_pose(main, "portal-lintel", pose)
            .unwrap()
    );
    app.world_mut()
        .resource_mut::<Stream>()
        .placement_changed(main);
    let stream = app.world().resource::<Stream>();
    assert!(stream.placement_pick_context(main, camera).is_none());
    assert_eq!(stream.editor_pick_ordinal(main, context, tag), None);

    until(&mut app, &|s| {
        s.placement_pick_context(main, camera).is_some()
    });
    let stream = app.world().resource::<Stream>();
    let refreshed = stream.placement_pick_context(main, camera).unwrap();
    assert_ne!(context, refreshed);
    assert_eq!(stream.editor_pick_ordinal(main, context, tag), None);
    assert_eq!(
        stream.editor_pick_ordinal(main, refreshed, tag),
        Some(ordinal)
    );

    let mut stream = app.world_mut().resource_mut::<Stream>();
    stream.resident.get_mut(main).unwrap().root = wrong_camera;
    assert_eq!(stream.editor_pick_ordinal(main, refreshed, tag), None);
    let room = stream.resident.get_mut(main).unwrap();
    room.placements.index = PlacementIndex::new(Vec::new());
    assert!(stream.placement_pick_context(main, camera).is_none());
}
