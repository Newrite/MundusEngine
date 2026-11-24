use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use mundus_cook::hlod::forest_packets;
use mundus_cook::hlod::forest_tiers::{
    self, ForestTierPolicy, ForestTierProgress, ForestTierReport, ForestTierWork,
};
use mundus_cook::mesh::forest_lods;
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::forest_geometry::FOREST_SOURCE_LOD;
use mundus_world::hlod::node_packet::{NodeChildMembership, codec::NodePacketSource};
use mundus_world::hlod::service::{HlodProductService, node_packet::NodePacketStore};
use mundus_world::{
    LodCategories, PackedPlacementStartup, Placement, Pose, SpaceScene, WORLD_FORMAT_VERSION,
    WorldError, WorldRepresentation,
};

use super::*;
use crate::placement_startup::{ForestStartupInputs, Startup, forest_product_store};

const RECIPE: &str = "settings/forest-far-lods.json";
const MOVED: &str = "test-tree";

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
    let start = || {
        Startup::prepare_game(
            packed.clone(),
            &baseline,
            &[&baseline],
            Some(&output),
            None,
            Some(ForestStartupInputs {
                scope,
                tiers: Some(&tiers),
                mounts: &mounts,
            }),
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
    let (cold, bytes) = reconcile_upper(pages, &tiers, &lower, root, &store, request(1), || true);
    assert!(bytes > 0);
    assert_eq!((cold.warm, cold.plans.len()), (0, 21));
    assert!(cold.publication.is_some());

    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    let world = WorldEditor::open_index(|key| loose.read(key)).unwrap();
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
    let cook_editor = |app: &App| {
        let editor = app.world().resource::<Editor>();
        let rebuild = editor.hlod.as_ref().unwrap();
        let request = rebuild.request();
        let proof = rebuild.verified.as_ref().unwrap();
        reconcile_upper(
            rebuild.pages.as_ref().unwrap(),
            &tiers,
            &lower,
            root,
            &store,
            request,
            || rebuild.sequence.load(Ordering::Acquire) == request.sequence && proof.current(),
        )
    };
    let (initial, bytes) = cook_editor(&app);
    assert_eq!(initial.warm, 21);
    assert_eq!(bytes, 0);
    assert!(initial.publication.is_none());

    let (obsolete_pages, sequence, proof) = {
        let owner = app.world().resource::<Editor>().hlod.as_ref().unwrap();
        (
            owner.pages.as_ref().unwrap().clone(),
            owner.sequence.clone(),
            owner.verified.as_ref().unwrap().clone(),
        )
    };
    let (assets, world) = obsolete_pages.source();
    let resolver = DonorResolver::new(assets, world);
    let obsolete_current =
        || sequence.load(Ordering::Acquire) == initial.request.sequence && proof.current();
    let (obsolete, _) = prepare_upper(
        NodePacketSource {
            pages: &obsolete_pages,
            resolver: &resolver,
            recipe: lower.node_packet_recipe(),
        },
        &tiers,
        &lower,
        root,
        &store,
        initial.request,
        &obsolete_current,
    );

    let mut pose = Pose::IDENTITY;
    pose.translation = [514., 0., 20.];
    let mut editor = app.world_mut().resource_mut::<Editor>();
    assert!(
        editor
            .world
            .set_placement_pose(scope.1, MOVED, pose)
            .unwrap()
    );
    drop(editor);
    wait_until(&mut app, |editor| {
        forest_publication(editor)
            .is_some_and(|receipt| receipt.request.sequence > initial.request.sequence)
    });
    let (moved, bytes) = cook_editor(&app);
    assert_eq!(moved.warm, 16);
    assert_eq!(
        bytes, 0,
        "the editor already reconciled both canonical slabs"
    );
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

    let catalog = fs::read(store.join("active.idx")).unwrap();
    assert!(proof.current());
    assert!(!obsolete_current());
    assert!(
        obsolete
            .publish(
                || unreachable!("withdrawn upper work must not open its store"),
                || proof.current(),
                obsolete_current
            )
            .is_err()
    );
    assert_eq!(fs::read(store.join("active.idx")).unwrap(), catalog);

    assert!(app.world_mut().resource_mut::<Editor>().world.undo());
    wait_until(&mut app, |editor| {
        forest_publication(editor)
            .is_some_and(|receipt| receipt.request.sequence > moved.request.sequence)
    });
    let (restored, bytes) = cook_editor(&app);
    assert_eq!(restored.warm, 16);
    assert_eq!(bytes, 0);
    assert!(restored.publication.is_some());
    for (&node, plan) in &restored.plans {
        assert_eq!(plan.membership(), cold.plans[&node].membership());
    }
    let catalog = fs::read(store.join("active.idx")).unwrap();
    let game = start();
    let (pages, _) = game.cut.as_ref().unwrap().room(scope.1).unwrap();
    let (reopened, bytes) =
        reconcile_upper(pages, &tiers, &lower, root, &store, request(2), || true);
    assert_eq!(reopened.warm, 21);
    assert_eq!(bytes, 0);
    assert!(reopened.publication.is_none());
    assert_eq!(fs::read(store.join("active.idx")).unwrap(), catalog);
}

fn reconcile_upper(
    pages: &PlacementPages,
    tiers: &ForestTierPolicy,
    lower: &ForestPacketPolicy,
    root: HlodNode,
    output: &Path,
    request: HlodRequest,
    current: impl Fn() -> bool,
) -> (ForestTierReport, u64) {
    let (assets, world) = pages.source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let (work, bytes) = prepare_upper(source, tiers, lower, root, output, request, &current);
    (
        work.publish(
            || open_upper(output, tiers, lower, &current),
            &current,
            &current,
        )
        .unwrap(),
        bytes,
    )
}

fn prepare_upper<'source>(
    source: NodePacketSource<'source>,
    tiers: &ForestTierPolicy,
    lower: &ForestPacketPolicy,
    root: HlodNode,
    output: &Path,
    request: HlodRequest,
    current: &impl Fn() -> bool,
) -> (ForestTierWork<'source>, u64) {
    let mut work = ForestTierWork::start(tiers, source, [root], request)
        .unwrap()
        .unwrap();
    let mut bytes = 0;
    let mut slabs = BTreeMap::new();
    for &node in work.required_slabs() {
        let canonical = forest_packets::reconcile(
            source.pages,
            lower,
            &[node],
            output,
            request,
            current,
            current,
        )
        .unwrap();
        bytes += canonical.placement_payload_bytes;
    }
    let store = open_upper(output, tiers, lower, current).unwrap();
    for &node in work.required_slabs() {
        let slab = store
            .reopen_tier_slab(
                source,
                node,
                request,
                lower.node_packet_read_grant(),
                |_| Some(FOREST_SOURCE_LOD),
            )
            .unwrap()
            .unwrap();
        slabs.insert(node, Arc::new(slab));
    }
    loop {
        match work.advance(&store, &slabs, current).unwrap() {
            ForestTierProgress::More => {}
            ForestTierProgress::Ready => break,
            other => panic!("unexpected upper forest status {other:?}"),
        }
    }
    (work, bytes)
}

fn open_upper(
    output: &Path,
    tiers: &ForestTierPolicy,
    lower: &ForestPacketPolicy,
    current: &impl Fn() -> bool,
) -> Result<NodePacketStore, WorldError> {
    HlodProductService::open_node_packets_if_current(
        output,
        lower.target().clone(),
        tiers.publication_grant(lower.publication_grant()),
        current,
    )
}

fn fixture(temp: &Path) -> (PathBuf, PathBuf) {
    let stock = PathBuf::from(
        std::env::var_os("MUNDUS_COASTAL_FOREST_PACK")
            .expect("ordinary cooked Coastal forest pack"),
    );
    let stock = Arc::new(Vfs::new(vec![Mount::packed(&stock).unwrap()]));
    let mut world = WorldIndex::from_bytes(&stock.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let policy = ForestTierPolicy::read_optional(&stock).unwrap().unwrap();
    let geometry = policy
        .open_geometry(stock.clone(), Arc::new(world.clone()))
        .unwrap()
        .unwrap();
    let donor = geometry
        .assets()
        .iter()
        .find(|asset| asset.texture.is_some())
        .unwrap();
    let texture = &donor.texture.as_ref().unwrap().asset;
    world.representation = WorldRepresentation::Authoring;
    world.base_objects.retain(|base| base.id == donor.base);
    world.meshes.retain(|mesh| mesh.id == donor.source_mesh);
    world.textures.retain(|asset| asset.id == texture.id);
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
    let scene = SpaceScene {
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
    let loose = Vfs::new(vec![Mount::loose(&raw).unwrap()]);
    let provenance = RefCell::new(AuthoringProvenance::new());
    CookOptions {
        placement_pages: true,
    }
    .cook_to(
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
    )
    .unwrap();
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
