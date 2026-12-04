use std::collections::BTreeSet;
use std::io::Write;

use mundus_cook::hlod::forest_packets;
use mundus_cook::hlod::forest_preprocess::{ForestPreprocess, ForestPreprocessOptions};
use mundus_cook::hlod::forest_tiers::{self, ForestTierPolicy, ForestTierReport};
use mundus_cook::mesh::forest_lods;
use mundus_world::hlod::node_packet::NodeChildMembership;
use mundus_world::{
    LodCategories, PackedPlacementStartup, Placement, Pose, SpaceScene, WORLD_FORMAT_VERSION,
    WorldRepresentation,
};

use super::*;
use crate::placement_startup::{ForestStartupInputs, Startup, forest_product_store};

const RECIPE: &str = "settings/forest-far-lods.json";
const MOVED: &str = "test-tree";

#[test]
#[ignore = "requires the ordinary packed Coastal forest world as a donor fixture"]
fn full_forest_reseals_after_dependencies_change_before_publication() {
    full_forest_reseals_after_competing_source(false);
}

#[test]
#[ignore = "requires the ordinary packed Coastal forest world as a donor fixture"]
fn full_forest_reseals_after_committed_inventory_is_superseded() {
    full_forest_reseals_after_competing_source(true);
}

fn full_forest_reseals_after_competing_source(after_commit: bool) {
    use mundus_world::placement_overrides::{self, PlacementOverride};
    use std::sync::atomic::{AtomicBool, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let (raw, baseline) = fixture_with_control_root(temp.path(), true);
    let base = Mount::packed(&baseline).unwrap();
    let assets = Arc::new(Vfs::new(vec![base.clone()]));
    let tiers = ForestTierPolicy::read_optional(&assets).unwrap().unwrap();
    let lower = ForestPacketPolicy::read_optional(&assets).unwrap().unwrap();
    let (world, space) = tiers.scope();
    let header = Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world_index = crate::test_content::world(&assets, header);
    let scene = SpaceScene::from_bytes(
        &fs::read(raw.join(&world_index.space(space).unwrap().scene)).unwrap(),
    )
    .unwrap();
    let mut placement = scene
        .placements
        .into_iter()
        .find(|item| item.id == MOVED)
        .unwrap();
    placement.pose.translation[0] += 10.;
    let stage = temp.path().join("mod-loose");
    let overlay = temp.path().join("mod-pack");
    let key = placement_overrides::key(world, space, MOVED).unwrap();
    let bytes = PlacementOverride::Put { placement }
        .into_bytes(world, space, MOVED)
        .unwrap();
    mundus_cook::staged_file(&stage, &key)
        .unwrap()
        .write_all(&bytes)
        .unwrap();
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&stage).unwrap()]), &overlay).unwrap();
    let cache = temp.path().join("cache");
    let start = |mounts: &[Mount], paths: &[&Path]| {
        Startup::prepare_game(
            Arc::new(Vfs::new(mounts.to_vec())),
            world_index.clone(),
            &baseline,
            paths,
            Some(&cache),
            None,
            Some(ForestStartupInputs {
                scope: (world, space),
                tiers: Some(&tiers),
                mounts,
            }),
            None,
            || true,
        )
        .unwrap()
    };
    let first = start(std::slice::from_ref(&base), &[&baseline]);
    let second = start(
        &[base, Mount::packed(&overlay).unwrap()],
        &[&baseline, &overlay],
    );
    let store = first.forest_products.as_ref().unwrap();
    assert_eq!(second.forest_products.as_ref(), Some(store));
    let pages_a = first.cut.as_ref().unwrap().room(space).unwrap().0;
    let pages_b = second.cut.as_ref().unwrap().room(space).unwrap().0;
    assert_ne!(pages_a.index_fingerprint(), pages_b.index_fingerprint());

    let root = HlodNode::new(HlodLevel::Cell1024, [0, 0]).unwrap();
    let control_root = HlodNode::new(HlodLevel::Cell1024, [1, 0]).unwrap();
    let control_leaf = HlodNode::new(HlodLevel::Cell256, [5, 0]).unwrap();
    let moved_leaf = HlodNode::new(HlodLevel::Cell256, [1, 0]).unwrap();
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let live = || true;
    let open = |pages| {
        ForestPreprocess::validate(
            pages,
            &lower,
            &tiers,
            store,
            ForestPreprocessOptions {
                canopy: false,
                visual: true,
                host_budget_bytes: 0,
                selected: None,
            },
            &live,
        )
        .unwrap()
    };
    let compete = || {
        let report = open(pages_b).generate(request, &live).unwrap();
        let window = report
            .prepared
            .unwrap()
            .load_window(&[root], request, &Default::default(), live)
            .unwrap()
            .unwrap();
        assert!(window.slabs[&moved_leaf].packet().members().is_empty());
    };
    let sealing = AtomicBool::new(false);
    let overtaken = AtomicBool::new(false);
    let current = || {
        // This check first sees A's inventory before opening its readback, after
        // the publication lock has been released. B uses the normal producer.
        let marker = b"/prepared-forest.json";
        if after_commit
            && sealing.load(Ordering::Relaxed)
            && !overtaken.load(Ordering::Relaxed)
            && fs::read(store.join("active.idx"))
                .unwrap()
                .windows(marker.len())
                .any(|key| key == marker)
        {
            overtaken.store(true, Ordering::Relaxed);
            compete();
        }
        true
    };
    let result = open(pages_a).generate_with_publication(request, &current, || {
        if after_commit {
            sealing.store(true, Ordering::Relaxed);
        } else {
            overtaken.store(true, Ordering::Relaxed);
            compete();
        }
    });
    assert!(overtaken.load(Ordering::Relaxed));
    let recovered = result.expect("the original effective forest must recover after B publishes");
    assert_eq!(recovered.stats.private_scrub.checked_shards, 0);
    assert_eq!(recovered.stats.repaired_windows, 1);
    let prepared = recovered.prepared.unwrap();
    let window = prepared
        .load_window(&[root], request, &Default::default(), live)
        .unwrap()
        .unwrap();
    assert_eq!(window.slabs[&moved_leaf].packet().members().len(), 1);
    let control = prepared
        .load_window(&[control_root], request, &Default::default(), live)
        .unwrap()
        .unwrap();
    assert_eq!(control.slabs[&control_leaf].packet().members().len(), 1);
    assert!(
        open(pages_a)
            .generate(request, &live)
            .unwrap()
            .stats
            .reused_completion
    );
}

#[test]
#[ignore = "requires the ordinary packed Coastal forest world as a donor fixture"]
fn packed_startup_recovers_a_damaged_private_tier_body() {
    let temp = tempfile::tempdir().unwrap();
    let (_, baseline) = fixture(temp.path());
    let mounts = [Mount::packed(&baseline).unwrap()];
    let assets = Arc::new(Vfs::new(mounts.to_vec()));
    let tiers = ForestTierPolicy::read_optional(&assets).unwrap().unwrap();
    let lower = ForestPacketPolicy::read_optional(&assets).unwrap().unwrap();
    let scope = tiers.scope();
    let header = Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::test_content::world(&assets, header);
    let game = Startup::prepare_game(
        assets,
        world,
        &baseline,
        &[&baseline],
        Some(&temp.path().join("cache")),
        None,
        Some(ForestStartupInputs {
            scope,
            tiers: Some(&tiers),
            mounts: &mounts,
        }),
        None,
        || true,
    )
    .unwrap();
    let (pages, _) = game.cut.as_ref().unwrap().room(scope.1).unwrap();
    let store = game.forest_products.as_ref().unwrap();
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let root = HlodNode::new(HlodLevel::Cell1024, [0, 0]).unwrap();
    let prepare = || {
        ForestPreprocess::validate(
            pages,
            &lower,
            &tiers,
            store,
            ForestPreprocessOptions {
                canopy: false,
                visual: false,
                host_budget_bytes: 0,
                selected: None,
            },
            &|| true,
        )
        .unwrap()
        .generate(request, &|| true)
        .unwrap()
    };
    let cold = prepare().prepared.unwrap();
    assert!(prepare().stats.reused_completion);
    let load = |prepared: &mundus_cook::hlod::forest_preprocess::PreparedForest| {
        prepared.load_window(&[root], request, &Default::default(), || true)
    };
    assert!(load(&cold).unwrap().unwrap().plans.contains_key(&root));

    let private = Vfs::new(vec![Mount::packed(store).unwrap()]);
    let key = private
        .keys()
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with("/node-tiers/1024/0/0/tier.json"))
        .unwrap();
    let body = private.read(&key).unwrap();
    let shard = fs::read_dir(store)
        .unwrap()
        .map(Result::unwrap)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "raw"))
        .find_map(|path| {
            let bytes = fs::read(&path).unwrap();
            let offset = bytes
                .windows(body.len())
                .position(|window| window == body)?;
            Some((path, bytes, offset))
        })
        .unwrap();
    let mut damaged = shard.1;
    damaged[shard.2 + body.len() / 2] ^= 1;
    fs::write(shard.0, damaged).unwrap();
    assert_eq!(private.resource_len(&key).unwrap(), body.len() as u64);
    assert_eq!(
        private.read(&key).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert!(load(&cold).is_err(), "checked reads must detect the damage");

    let repaired = prepare();
    assert!(
        load(&repaired.prepared.unwrap())
            .unwrap()
            .unwrap()
            .plans
            .contains_key(&root)
    );
    assert!(!repaired.stats.reused_completion);
    assert_eq!(
        Vfs::new(vec![Mount::packed(store).unwrap()])
            .read(&key)
            .unwrap(),
        body
    );
    assert!(prepare().stats.reused_completion);
}

#[test]
#[ignore = "requires the ordinary packed Coastal forest world as a donor fixture"]
fn seedless_editor_moves_and_restores_current_upper_tiers_in_the_game_store() {
    let temp = tempfile::tempdir().unwrap();
    let (raw, baseline) = fixture(temp.path());
    let output = temp.path().join("shared");
    let mount = Mount::packed(&baseline).unwrap();
    let mounts = [mount];
    let packed = Arc::new(Vfs::new(mounts.to_vec()));
    let tiers = ForestTierPolicy::read_optional(&packed).unwrap().unwrap();
    let lower = ForestPacketPolicy::read_optional(&packed).unwrap().unwrap();
    assert!(tiers.startup_nodes().is_empty() && lower.startup_parents().is_empty());
    let scope = tiers.scope();
    let root = HlodNode::new(HlodLevel::Cell1024, [0, 0]).unwrap();
    let old_path = ForestTierPolicy::affected_tiers([1, 0]).unwrap();
    let new_path = ForestTierPolicy::affected_tiers([2, 0]).unwrap();
    let affected: BTreeSet<_> = old_path.into_iter().chain(new_path).collect();
    assert_eq!(affected.len(), 5);
    let header = Arc::new(WorldIndex::from_bytes(&packed.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::test_content::world(&packed, header);
    let start = || {
        Startup::prepare_game(
            packed.clone(),
            world.clone(),
            &baseline,
            &[&baseline],
            Some(&output),
            None,
            Some(ForestStartupInputs {
                scope,
                tiers: Some(&tiers),
                mounts: &mounts,
            }),
            None,
            || true,
        )
        .unwrap()
    };
    let game = start();
    assert!(game.forest_geometry_ready());
    let (pages, _) = game.cut.as_ref().unwrap().room(scope.1).unwrap();
    let store = forest_product_store(&output, &baseline, &[&baseline, &raw]).unwrap();
    assert_eq!(game.forest_products.as_deref(), Some(store.as_path()));
    let request = |sequence| HlodRequest {
        source_generation: 1,
        sequence,
    };
    let open = |pages: &PlacementPages, sequence| {
        let result = ForestPreprocess::validate(
            pages,
            &lower,
            &tiers,
            &store,
            ForestPreprocessOptions {
                canopy: false,
                visual: false,
                host_budget_bytes: 0,
                selected: Some(root),
            },
            &|| true,
        )
        .unwrap()
        .generate(request(sequence), &|| true)
        .unwrap();
        (result.window.unwrap().1, result.stats.regenerated_slabs)
    };
    let (cold, regenerated_slabs) = open(pages, 1);
    assert!(regenerated_slabs > 0);
    assert_eq!((cold.warm, cold.plans.len()), (0, 21));
    assert!(cold.publication.is_some());

    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    let world = WorldEditor::open_index_with_catalog(
        |key| loose.read(key),
        |header| {
            Ok(crate::test_content::world(&loose, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
    let mut editor = Editor::new(world, temp.path().join("edits"));
    let editor_policy = ForestPacketPolicy::read_editor_optional(&loose, None)
        .unwrap()
        .unwrap();
    editor
        .enable_hlod_products(None, Some((editor_policy, store.clone())), output.clone())
        .unwrap();
    editor
        .attach_hlod_base(&baseline, &raw, loose.clone())
        .unwrap();
    let scene = editor
        .world
        .begin_scene_load(scope.1)
        .unwrap()
        .load(|key| loose.read(key))
        .unwrap();
    assert!(editor.world.install_scene(scene));
    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    let mut app = App::new();
    app.insert_resource(editor)
        .add_systems(Update, editor::poll_hlod);
    wait_until(&mut app, |editor| {
        editor.hlod.as_ref().unwrap().status() == "No forest packets requested"
    });
    let initial = app
        .world()
        .resource::<Editor>()
        .hlod
        .as_ref()
        .unwrap()
        .request();
    let move_to = |app: &mut App, x| {
        let mut pose = Pose::IDENTITY;
        pose.translation = [x, 0., 20.];
        assert!(
            app.world_mut()
                .resource_mut::<Editor>()
                .world
                .set_placement_pose(scope.1, MOVED, pose)
                .unwrap()
        );
    };
    move_to(&mut app, 514.);
    wait_until(&mut app, |editor| {
        upper_publication(editor).is_some_and(|receipt| receipt.request.sequence > initial.sequence)
    });
    let moved = upper_publication(app.world().resource::<Editor>()).unwrap();
    assert_eq!(moved.warm, 16);
    assert!(moved.publication.is_some());
    assert_eq!(moved.geometry.fingerprint(), cold.geometry.fingerprint());
    assert_eq!(
        moved.plans[&old_path[0]].membership(),
        NodeChildMembership::Empty
    );
    assert!(
        matches!(moved.plans[&new_path[0]].membership(), NodeChildMembership::Members { rows, .. } if rows.get() == 1)
    );
    let changed: BTreeSet<_> = moved
        .plans
        .iter()
        .filter_map(|(&node, plan)| {
            (cold.plans[&node].membership() != plan.membership()).then_some(node)
        })
        .collect();
    assert_eq!(changed, affected);

    let moved_request = moved.request;
    assert!(app.world_mut().resource_mut::<Editor>().world.undo());
    wait_until(&mut app, |editor| {
        upper_publication(editor)
            .is_some_and(|receipt| receipt.request.sequence > moved_request.sequence)
    });
    let restored = upper_publication(app.world().resource::<Editor>()).unwrap();
    assert_eq!(restored.warm, 16);
    assert!(restored.publication.is_some());
    for (&node, plan) in &restored.plans {
        assert_eq!(plan.membership(), cold.plans[&node].membership());
    }
    let catalog = fs::read(store.join("active.idx")).unwrap();
    let game = start();
    let (pages, _) = game.cut.as_ref().unwrap().room(scope.1).unwrap();
    let (reopened, regenerated_slabs) = open(pages, 2);
    assert_eq!(reopened.warm, 21);
    assert_eq!(regenerated_slabs, 0);
    assert!(reopened.publication.is_none());
    assert_eq!(fs::read(store.join("active.idx")).unwrap(), catalog);

    // Withdraw a real editor worker while a cold destination's canonical publication
    // waits on the catalog. The replacement must still finish the pending root.
    let gate = open_lock(&store.join("catalog.lock"));
    gate.lock_shared().unwrap();
    let publisher = open_lock(&store.join("publish.lock"));
    let held_root = HlodNode::new(HlodLevel::Cell1024, [1, 0]).unwrap();
    move_to(&mut app, 1050.);
    wait_until(&mut app, |editor| {
        assert!(upper_publication(editor).is_none());
        match publisher.try_lock_shared() {
            Err(TryLockError::WouldBlock) => true,
            Ok(()) => {
                publisher.unlock().unwrap();
                false
            }
            Err(error) => panic!("could not inspect forest publisher lock: {error}"),
        }
    });
    let withdrawn = app
        .world()
        .resource::<Editor>()
        .hlod
        .as_ref()
        .unwrap()
        .request();
    move_to(&mut app, 514.);
    wait_until(&mut app, |editor| {
        let owner = editor.hlod.as_ref().unwrap();
        assert!(upper_publication(editor).is_none());
        owner.request().sequence > withdrawn.sequence && owner.pages.is_some()
    });
    assert_eq!(fs::read(store.join("active.idx")).unwrap(), catalog);
    gate.unlock().unwrap();
    wait_until(&mut app, |editor| {
        upper_publication(editor).is_some_and(|receipt| {
            receipt.request.sequence > withdrawn.sequence && receipt.plans.contains_key(&root)
        })
    });
    let newest = upper_publication(app.world().resource::<Editor>()).unwrap();
    assert!(
        matches!(newest.plans[&new_path[0]].membership(), NodeChildMembership::Members { rows, .. } if rows.get() == 1)
    );
    wait_until(&mut app, |editor| {
        upper_publication(editor).is_some_and(|receipt| {
            receipt.request.sequence > withdrawn.sequence && receipt.plans.contains_key(&held_root)
        })
    });
    assert_eq!(
        upper_publication(app.world().resource::<Editor>())
            .unwrap()
            .plans[&held_root]
            .membership(),
        NodeChildMembership::Empty
    );

    // The live visual consumer receives one current aggregate with both
    // roots, including the explicitly empty region from the same snapshot.
    app.world_mut()
        .resource_mut::<Editor>()
        .request_visual_forest_roots([root, held_root]);
    wait_until(&mut app, |editor| {
        editor
            .with_current_visual_forest(Entity::PLACEHOLDER, |roots, tiers, sequence| {
                roots.len() == 2
                    && tiers
                        .plans
                        .get(&held_root)
                        .is_some_and(|plan| plan.membership() == NodeChildMembership::Empty)
                    && tiers
                        .plans
                        .get(&root)
                        .is_some_and(|plan| plan.request() == tiers.request)
                    && sequence.load(Ordering::Acquire) == tiers.request.sequence
            })
            .unwrap_or_default()
    });
    let mut editor = app.world_mut().resource_mut::<Editor>();
    assert!(editor.world.undo());
    assert!(
        editor
            .with_current_visual_forest(Entity::PLACEHOLDER, |_, _, _| ())
            .is_none()
    );
}

fn upper_publication(editor: &Editor) -> Option<&ForestTierReport> {
    editor.hlod.as_ref()?.forest.as_ref()?.published_upper()
}

#[test]
#[ignore = "requires the ordinary packed Coastal forest world as a donor fixture"]
fn editor_undo_restores_baked_canopy_and_private_ordinary_tier() {
    use mundus_cook::hlod::forest_tiers::canopy::ForestCanopyRecipe;
    use mundus_vfs::PublicationGuard;
    use mundus_world::hlod::donors::DonorResolver;
    use mundus_world::hlod::forest_canopy::{
        ForestCanopyBuild, ForestCanopyMeshData, ForestCanopyOutcome, ForestCanopyQuality,
    };
    use mundus_world::hlod::node_packet::codec::NodePacketSource;
    use mundus_world::hlod::service::HlodProductService;

    let temp = tempfile::tempdir().unwrap();
    let (raw, base) = fixture_with_options(temp.path(), false, true);
    let base = Mount::packed(&base).unwrap();
    let assets = Vfs::new(vec![base.clone()]);
    let tiers = ForestTierPolicy::read_optional(&assets).unwrap().unwrap();
    let lower = ForestPacketPolicy::read_optional(&assets).unwrap().unwrap();
    let canopy = ForestCanopyRecipe::read_optional(&assets).unwrap().unwrap();
    let scope = tiers.scope();
    let root = HlodNode::new(HlodLevel::Cell1024, [0, 0]).unwrap();
    let request = HlodRequest {
        source_generation: 1,
        sequence: 1,
    };
    let header = Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::test_content::world(&assets, header);
    let pages = PlacementPages::read(&assets, world, scope.1).unwrap();
    let bake = temp.path().join("bake");
    let prepare = |pages, output, with_canopy, request| {
        ForestPreprocess::validate(
            pages,
            &lower,
            &tiers,
            output,
            ForestPreprocessOptions {
                canopy: with_canopy,
                visual: false,
                host_budget_bytes: 0,
                selected: Some(root),
            },
            &|| true,
        )
        .unwrap()
        .generate(request, &|| true)
        .unwrap()
    };
    let open = |output: &Path| {
        HlodProductService::open_node_packets(
            output,
            lower.target().clone(),
            canopy.publication_grant(tiers.publication_grant(lower.publication_grant())),
        )
        .unwrap()
    };
    let ordinary = prepare(&pages, &bake, false, request).window.unwrap().1;
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let baked_source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    // The small fixture tests publication using a qualified-format mesh bound to
    // the real tier. The renderer's fit quality is covered by the native fixture.
    let mesh = ForestCanopyBuild {
        mesh: ForestCanopyMeshData {
            positions: vec![[510., 0., 20.], [511., 1., 20.], [510., 0., 21.]],
            indices: vec![0, 1, 2],
        },
        origin: [0.; 3],
        quality: ForestCanopyQuality {
            sample_spacing_meters: 3.,
            directions: 4,
            worst_missing_coverage: 0.,
            worst_added_coverage: 0.,
            min_world_units_per_texel: 6.,
            light_elevation_degrees: [0., 90.],
        },
        source_draws: vec![0],
    };
    let tier_grant = tiers.node_tier_grant();
    open(&bake)
        .publish_canopies(
            baked_source,
            request,
            &ordinary.geometry,
            &ordinary.reader,
            canopy.fingerprint(),
            [(&ordinary.plans[&root], Some(&mesh))],
            tier_grant,
            PublicationGuard::request_only(&|| true),
        )
        .unwrap();
    let baked = prepare(&pages, &bake, true, request);
    assert_eq!(baked.stats.ready_canopies, 1);
    let baked_store = open(&bake);
    let baked_catalogue = baked_store
        .canopy_catalogue(baked_source, 1 << 20)
        .unwrap()
        .unwrap();
    let [baked_region] = baked_catalogue.regions() else {
        panic!("expected one baked region")
    };
    let baseline = temp.path().join("baked-baseline");
    mundus_vfs::publish(
        &Vfs::new(vec![base, Mount::packed(&bake).unwrap()]),
        &baseline,
    )
    .unwrap();

    let cache = temp.path().join("cache");
    let output = forest_product_store(&cache, &baseline, &[&baseline, &raw]).unwrap();
    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    let world = WorldEditor::open_index_with_catalog(
        |key| loose.read(key),
        |header| {
            Ok(crate::test_content::world(&loose, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
    let mut editor = Editor::new(world, temp.path().join("edits"));
    let editor_policy = ForestPacketPolicy::read_editor_optional(&loose, None)
        .unwrap()
        .unwrap();
    editor
        .enable_hlod_products(None, Some((editor_policy, output.clone())), cache)
        .unwrap();
    editor
        .attach_hlod_base(&baseline, &raw, loose.clone())
        .unwrap();
    let scene = editor
        .world
        .begin_scene_load(scope.1)
        .unwrap()
        .load(|key| loose.read(key))
        .unwrap();
    assert!(editor.world.install_scene(scene));
    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    let mut app = App::new();
    app.insert_resource(editor)
        .add_systems(Update, editor::poll_hlod);
    wait_until(&mut app, |editor| editor.current_canopy().is_some());
    let initial = app
        .world()
        .resource::<Editor>()
        .current_canopy()
        .unwrap()
        .request;
    let mut moved = Pose::IDENTITY;
    moved.translation = [514., 0., 20.];
    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .world
            .set_placement_pose(scope.1, MOVED, moved)
            .unwrap()
    );
    let settled = |editor: &Editor, after: HlodRequest| {
        editor.current_canopy().is_some_and(|source| {
            source.request.sequence > after.sequence
                && !source.catalogue_rebuilding
                && upper_publication(editor).is_some_and(|report| report.request == source.request)
        })
    };
    wait_until(&mut app, |editor| settled(editor, initial));
    let moved = upper_publication(app.world().resource::<Editor>()).unwrap();
    assert!(moved.reader.catalog_digest().is_some());
    let moved_request = moved.request;
    let moved_layout = moved.plans[&root].slabs().to_vec();
    let moved_catalogue = fs::read(output.join("active.idx")).unwrap();
    assert!(app.world_mut().resource_mut::<Editor>().world.undo());
    wait_until(&mut app, |editor| settled(editor, moved_request));
    let editor = app.world().resource::<Editor>();
    let current = editor.current_canopy().unwrap();
    let (assets, world) = current.pages.source();
    let resolver = DonorResolver::new(assets, world);
    let restored_source = NodePacketSource {
        pages: current.pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let plan = &upper_publication(editor).unwrap().plans[&root];
    assert_ne!(plan.slabs(), moved_layout);
    assert_eq!(plan.slabs(), ordinary.plans[&root].slabs());
    let store = open(&output);
    assert!(matches!(
        store
            .reopen_canopy_outcome(
                restored_source,
                plan,
                &upper_publication(editor).unwrap().geometry,
                tier_grant
            )
            .unwrap(),
        Some(ForestCanopyOutcome::Ready(_))
    ));
    let catalogue = store
        .canopy_catalogue(restored_source, 1 << 20)
        .unwrap()
        .unwrap();
    let [region] = catalogue.regions() else {
        panic!("expected the restored canopy")
    };
    assert_eq!(region.fingerprint(), baked_region.fingerprint());
    assert!(
        store
            .reopen_tier(restored_source, plan, tier_grant)
            .unwrap()
            .is_some(),
        "Undo left the moved ordinary tier active in the private store"
    );
    let restored_request = current.request;
    let warm = prepare(current.pages, &output, true, restored_request);
    assert_eq!(warm.stats.reused_canopies, 1);
    assert_eq!(
        warm.stats.fitted_canopies + warm.stats.publication_retries,
        0
    );
    assert_eq!(
        warm.stats.regenerated_slabs + warm.stats.regenerated_tiers,
        0
    );
    assert_eq!(warm.stats.written_bytes, 0);
    let catalogue = fs::read(output.join("active.idx")).unwrap();
    assert_ne!(catalogue, moved_catalogue);
    for _ in 0..8 {
        app.update();
        let editor = app.world().resource::<Editor>();
        let current = editor.current_canopy().unwrap();
        assert_eq!(current.request, restored_request);
        assert!(!current.catalogue_rebuilding);
    }
    assert_eq!(fs::read(output.join("active.idx")).unwrap(), catalogue);
}

fn fixture(temp: &Path) -> (PathBuf, PathBuf) {
    fixture_with_control_root(temp, false)
}

fn fixture_with_control_root(temp: &Path, control_root: bool) -> (PathBuf, PathBuf) {
    fixture_with_options(temp, control_root, false)
}

fn fixture_with_options(temp: &Path, control_root: bool, canopy: bool) -> (PathBuf, PathBuf) {
    use mundus_records::storage::RecordStore;
    use mundus_world::records_native::authoring::{
        AuthoredGeometry, AuthoredMaterial, NativeAuthoring,
    };

    let stock = PathBuf::from(
        std::env::var_os("MUNDUS_COASTAL_FOREST_PACK")
            .expect("ordinary cooked Coastal forest pack"),
    );
    let mounts = std::iter::once(stock)
        .chain(std::env::var_os("MUNDUS_COASTAL_FOREST_GEOMETRY_PACK").map(PathBuf::from))
        .map(|path| Mount::packed(&path).unwrap())
        .collect();
    let stock = Arc::new(Vfs::new(mounts));
    let mut world = WorldIndex::from_bytes(&stock.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let source_world = crate::test_content::world(&stock, Arc::new(world.clone()));
    let policy = ForestTierPolicy::read_optional(&stock).unwrap().unwrap();
    let geometry = policy
        .open_geometry(stock.clone(), source_world.clone())
        .unwrap()
        .unwrap();
    let donor = geometry
        .assets()
        .iter()
        .find(|asset| asset.texture.is_some())
        .unwrap();
    let texture = &donor.texture.as_ref().unwrap().asset;
    let base = &source_world.bases()[source_world.base_slot(&donor.base).unwrap()];
    world.representation = WorldRepresentation::Authoring;
    world.meshes.retain(|mesh| mesh.id == donor.source_mesh);
    world.textures.retain(|asset| asset.id == texture.id);
    let mut author = NativeAuthoring::new("test.forest-fixture".parse().unwrap(), None).unwrap();
    let color = author.texture(&texture.id, texture).unwrap();
    world.record_bases = vec![
        author
            .base(
                &donor.base,
                base.origin.clone(),
                AuthoredGeometry::Mesh(world.meshes[0].key.clone()),
                AuthoredMaterial {
                    color: base.color,
                    alpha: base.alpha,
                    base_color_texture: Some(color),
                    ..Default::default()
                },
            )
            .unwrap(),
    ];
    let room = world.spawn.space.clone();
    let scene_key = &world.space(&room).unwrap().scene;
    let placement = |id: &str, translation| Placement {
        id: id.into(),
        pose: Pose {
            translation,
            ..Pose::IDENTITY
        },
        base: donor.base.clone(),
        marker: None,
        origin: None,
    };
    let mut scene = SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: room,
        placements: vec![
            placement(MOVED, [510., 0., 20.]),
            placement("control-tree", [20., 0., 600.]),
        ],
        terrain: None,
        terrain_pages: None,
        sun: None,
        water_surfaces: Vec::new(),
        grass_patches: Vec::new(),
    };
    if control_root {
        scene
            .placements
            .push(placement("unaffected-tree", [1300., 0., 20.]));
    }
    let raw = temp.join("authoring");
    let stage = temp.join("stage");
    let write = |directory: &Path, key, bytes: &[u8]| {
        mundus_cook::staged_file(directory, key)
            .unwrap()
            .write_all(bytes)
            .unwrap()
    };
    let record = |key, bytes: &[u8]| write(&raw, key, bytes);
    record(WORLD_INDEX_KEY, &serde_json::to_vec(&world).unwrap());
    record(scene_key, &serde_json::to_vec(&scene).unwrap());
    let category = serde_json::json!({"version":1,"world":world.id,
        "categories":[{"id":"forest-tree","mesh_ids":[donor.source_mesh]}]});
    let category_key = LodCategories::key(&world.id);
    record(&category_key, &serde_json::to_vec(&category).unwrap());
    for key in [&world.meshes[0].key, &texture.key] {
        record(key, &stock.read(key).unwrap());
    }
    author.write(&raw, false).unwrap();
    let mut recipe: Value = serde_json::from_slice(&stock.read(RECIPE).unwrap()).unwrap();
    recipe["assets"]
        .as_array_mut()
        .unwrap()
        .retain(|asset| asset["base"].as_str() == Some(&donor.base));
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let mut lower: Value = serde_json::from_slice(
        &fs::read(data.join("coastal-forest").join(forest_packets::POLICY_KEY)).unwrap(),
    )
    .unwrap();
    lower["bases"] = serde_json::json!([donor.base]);
    for (key, bytes) in [
        (RECIPE, serde_json::to_vec(&recipe).unwrap()),
        (
            forest_packets::POLICY_KEY,
            serde_json::to_vec(&lower).unwrap(),
        ),
        (
            forest_tiers::POLICY_KEY,
            stock.read(forest_tiers::POLICY_KEY).unwrap(),
        ),
        (
            PackedPlacementStartup::KEY,
            stock.read(PackedPlacementStartup::KEY).unwrap(),
        ),
    ] {
        record(key, &bytes);
        if key != PackedPlacementStartup::KEY {
            write(&stage, key, &bytes);
        }
    }
    if canopy {
        let key = mundus_world::hlod::forest_canopy::FOREST_CANOPY_RECIPE_KEY;
        let bytes = fs::read(data.join("coastal-forest-canopy").join(key)).unwrap();
        record(key, &bytes);
        write(&stage, key, &bytes);
    }
    let loose = Vfs::new(vec![Mount::loose(&raw).unwrap()]);
    let provenance = RefCell::new(AuthoringProvenance::new());
    CookOptions {
        placement_pages: true,
    }
    .cook_to_with_catalog(
        |key| {
            let bytes = loose.read(key)?;
            provenance.borrow_mut().observe_record(key, &bytes);
            Ok(bytes)
        },
        |key, bytes| mundus_cook::staged_file(&stage, key)?.write_all(bytes),
        |key, len| {
            loose.copy_exact_to(key, len, &mut mundus_cook::staged_file(&stage, key)?)?;
            provenance
                .borrow_mut()
                .observe_asset(key, loose.resource_fingerprint(key, len)?.fingerprint);
            Ok(())
        },
        |header| {
            Ok(crate::test_content::world(&loose, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
    let registry = mundus_game::registry().unwrap();
    let store = RecordStore::open_for_cooking(&loose, &registry)
        .unwrap()
        .unwrap();
    store.stage(&registry, &stage).unwrap();
    write(
        &stage,
        PROVENANCE_KEY,
        &provenance.into_inner().to_bytes().unwrap(),
    );
    let cooked = temp.join("canonical");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&stage).unwrap()]), &cooked).unwrap();
    let cooked = Mount::packed(&cooked).unwrap();
    let far = temp.join("far");
    forest_lods::cook(&Vfs::new(vec![cooked.clone()]), RECIPE, &far).unwrap();
    let baseline = temp.join("baseline");
    mundus_vfs::publish(
        &Vfs::new(vec![cooked, Mount::packed(&far).unwrap()]),
        &baseline,
    )
    .unwrap();
    (raw, baseline)
}
