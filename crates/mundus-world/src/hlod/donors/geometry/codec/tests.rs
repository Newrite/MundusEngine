use std::fs;

use mundus_vfs::{Mount, Vfs, publish};

use super::*;
use crate::hlod::donors::geometry::tests::{
    GRANT, RECIPE, SCOPE, fixture, fixture_with_neighbor_pose, fixture_with_placements, place,
    terrain,
};

fn receipt(bytes: &[u8]) -> ResourceFingerprint {
    ResourceFingerprint {
        len: bytes.len() as u64,
        digest: *blake3::hash(bytes).as_bytes(),
    }
}

fn prepare<'a>(
    pages: &'a PlacementPages,
    colors: &'a BTreeMap<u16, [f32; 3]>,
) -> ReferencePlan<'a> {
    prepare_scope(pages, SCOPE, colors)
}

fn prepare_scope<'a>(
    pages: &'a PlacementPages,
    scope: Bounds,
    colors: &'a BTreeMap<u16, [f32; 3]>,
) -> ReferencePlan<'a> {
    let mut budget = HlodReadBudget::new(0);
    let plan = plan(
        pages,
        scope,
        RECIPE,
        |_| Some((1, 1)),
        Some(terrain(TerrainDetail::Overview(1), colors)),
        &mut budget,
    )
    .unwrap()
    .unwrap();
    assert_eq!(budget.used_bytes(), 0);
    plan
}

fn prepare_group(pages: &PlacementPages, cell: HlodGroupCell) -> ReferencePlan<'_> {
    let bases = GroupPlacementBases::try_from(BTreeSet::from(["tree".into()])).unwrap();
    let mut budget = HlodReadBudget::new(0);
    let plan = plan_group(
        pages,
        cell,
        &bases,
        RECIPE,
        |base| {
            assert_eq!(base, "tree");
            Some((1, 1))
        },
        &mut budget,
    )
    .unwrap()
    .unwrap();
    assert_eq!(budget.used_bytes(), 0);
    plan
}

fn placement_ids(product: &GeometryProduct) -> Vec<&str> {
    product
        .pages()
        .iter()
        .flat_map(|page| &page.batches)
        .flat_map(|batch| &batch.placements)
        .map(|placement| placement.id.as_str())
        .collect()
}

#[test]
fn placement_group_owns_crossing_geometry_once_and_reopens_only_its_reference() {
    let (_dir, pages) = fixture();
    let home_cell = HlodGroupCell::Cell([-1, 0]);
    let neighbor_cell = HlodGroupCell::Cell([0, 0]);
    let home = prepare_group(&pages, home_cell);
    assert_eq!(home.inputs.owners.len(), 1);
    assert!(home.inputs.owners[0].bounds.max[0] > home.inputs.requested.max[0]);
    assert_eq!(home.inputs.owners[0].id.cell, [-1, 0]);
    let neighbor = prepare_group(&pages, neighbor_cell);
    assert_eq!(neighbor.inputs.owners.len(), 1);
    assert_eq!(neighbor.inputs.owners[0].id.cell, [0, 0]);
    let home_product = home.build(GRANT).unwrap();
    assert_eq!(home_product.group(), Some(home_cell));
    assert_eq!(placement_ids(&home_product), ["crosses", "owner-mate"]);
    assert_eq!(
        home_product.pages()[0].batches[0].placements[0]
            .pose
            .translation[0],
        -0.5
    );
    let neighbor_product = neighbor.build(GRANT).unwrap();
    assert_eq!(placement_ids(&neighbor_product), ["inside"]);
    assert!(neighbor_product.terrain().is_empty());

    let colors = BTreeMap::from([(7, [0.2, 0.3, 0.4])]);
    let overlap = prepare_scope(&pages, neighbor_product.scope(), &colors);
    let overlap_product = overlap.build(GRANT).unwrap();
    assert_eq!(
        placement_ids(&overlap_product),
        ["crosses", "owner-mate", "inside"]
    );
    let mut bytes = Vec::new();
    assert!(
        neighbor
            .write_reference(&overlap_product, &mut bytes, 32 << 10)
            .is_err()
    );
    overlap
        .write_reference(&overlap_product, &mut bytes, 32 << 10)
        .unwrap();
    let expected = receipt(&bytes);
    assert!(
        neighbor
            .reopen(&bytes, expected, expected.len, GRANT)
            .is_err()
    );

    bytes.clear();
    home.write_reference(&home_product, &mut bytes, 32 << 10)
        .unwrap();
    let expected = receipt(&bytes);
    let reopened = home.reopen(&bytes, expected, expected.len, GRANT).unwrap();
    assert_eq!(reopened.group(), Some(home_cell));
    assert_eq!(reopened.pages(), home_product.pages());
    assert_eq!(reopened.reads().placement_bytes, 0);
    assert_eq!(
        reopened.donors()[0].data.geometry,
        home_product.donors()[0].data.geometry
    );
    assert_eq!(
        reopened.donors()[0].data.texture_tail_rgba8,
        home_product.donors()[0].data.texture_tail_rgba8
    );

    let (_dir, edited) = fixture_with_neighbor_pose(-0.75);
    assert_eq!(
        neighbor.fingerprint(),
        prepare_group(&edited, neighbor_cell).fingerprint()
    );

    let (_dir, moved) = fixture_with_neighbor_pose(0.5);
    let changed_home = prepare_group(&moved, home_cell);
    let changed_neighbor = prepare_group(&moved, neighbor_cell);
    assert_ne!(
        home.group_placement_fingerprint().unwrap(),
        changed_home.group_placement_fingerprint().unwrap()
    );
    assert_ne!(neighbor.fingerprint(), changed_neighbor.fingerprint());
    assert!(
        changed_home
            .reopen(&bytes, expected, expected.len, GRANT)
            .is_err()
    );
    assert_eq!(
        placement_ids(&changed_home.build(GRANT).unwrap()),
        ["owner-mate"]
    );
    assert_eq!(
        placement_ids(&changed_neighbor.build(GRANT).unwrap()),
        ["crosses", "inside"]
    );
}

#[test]
fn placement_parent_keeps_selected_rows_from_each_home_shard() {
    let other = |id: &str, x| Placement {
        base: "unselected".into(),
        ..place(id, x)
    };
    let mut placements = vec![place("crosses-into-sibling", 255.5)];
    placements.extend((0..1024).map(|row| other(&format!("mixed-{row:04}"), 10.0)));
    placements.push(place("z-last-shard", 20.0));
    placements.push(place("sibling", 270.0));
    placements.push(other("outside-parent", -20.0));
    let (_dir, pages) = fixture_with_placements(placements);
    let leaf = prepare_group(&pages, HlodGroupCell::Cell([0, 0]));
    let sibling = prepare_group(&pages, HlodGroupCell::Cell([1, 0]));
    let parent = prepare_group(&pages, HlodGroupCell::Parent([0, 0]));
    let empty = prepare_group(&pages, HlodGroupCell::Parent([-1, 0]));

    assert!(empty.group_placement_fingerprint().unwrap().is_none());
    assert_eq!(
        parent
            .inputs
            .owners
            .iter()
            .map(|page| page.id)
            .collect::<Vec<_>>(),
        [
            PlacementPageId {
                cell: [0, 0],
                shard: 0
            },
            PlacementPageId {
                cell: [0, 0],
                shard: 1
            },
            PlacementPageId {
                cell: [1, 0],
                shard: 0
            },
        ]
    );
    let product = parent.build(GRANT).unwrap();
    assert_eq!(
        placement_ids(&product),
        ["crosses-into-sibling", "z-last-shard", "sibling"]
    );
    assert_eq!(
        placement_ids(&leaf.build(GRANT).unwrap()),
        ["crosses-into-sibling", "z-last-shard"]
    );
    assert_eq!(placement_ids(&sibling.build(GRANT).unwrap()), ["sibling"]);
    let mut bytes = Vec::new();
    parent
        .write_reference(&product, &mut bytes, 32 << 10)
        .unwrap();
    let expected = receipt(&bytes);
    let reopened = parent
        .reopen(&bytes, expected, expected.len, GRANT)
        .unwrap();
    assert_eq!(reopened.pages(), product.pages());
    assert!(leaf.reopen(&bytes, expected, expected.len, GRANT).is_err());
}

#[test]
fn unchanged_home_owner_does_not_hide_neighbor_changes() {
    let (_dir, adjacent_before) = fixture_with_neighbor_pose(-0.5);
    let (_dir, adjacent_moved) = fixture_with_neighbor_pose(-0.75);
    let (_dir, adjacent_departed) = fixture_with_neighbor_pose(-8.0);
    let colors = BTreeMap::from([(7, [0.2, 0.3, 0.4])]);
    let before = prepare(&adjacent_before, &colors);
    let moved = prepare(&adjacent_moved, &colors);
    let departed = prepare(&adjacent_departed, &colors);
    let home = |plan: &ReferencePlan<'_>| {
        plan.inputs
            .owners
            .iter()
            .find(|page| page.id.cell == [0, 0])
            .unwrap()
            .clone()
    };
    assert_eq!(home(&before), home(&moved));
    assert_eq!(home(&before), home(&departed));
    assert_eq!(before.inputs.donors, moved.inputs.donors);
    assert_eq!(before.inputs.donors, departed.inputs.donors);
    assert_eq!(before.inputs.owners.len(), 2);
    assert_eq!(moved.inputs.owners.len(), 2);
    assert_eq!(departed.inputs.owners.len(), 1);
    assert_ne!(before.fingerprint(), moved.fingerprint());
    assert_ne!(before.fingerprint(), departed.fingerprint());
    let mut bytes = Vec::new();
    before
        .write_reference(&before.build(GRANT).unwrap(), &mut bytes, 32 * 1024)
        .unwrap();
    for changed in [moved, departed] {
        assert!(
            changed
                .reopen(&bytes, receipt(&bytes), bytes.len() as u64, GRANT)
                .is_err()
        );
    }
}

#[test]
fn terrain_only_remains_a_product_and_invalidates_for_current_appearance() {
    let (_dir, pages) = fixture();
    let scope = Bounds {
        min: [20.0, -3.0, 0.0],
        max: [30.0, 3.0, 4.0],
    };
    let colors = BTreeMap::from([(7, [0.2, 0.3, 0.4])]);
    let plan = prepare_scope(&pages, scope, &colors);
    assert!(plan.inputs.owners.is_empty() && plan.inputs.donors.is_empty());
    let cold = plan.build(GRANT).unwrap();
    assert!(!cold.terrain().is_empty());
    let mut bytes = Vec::new();
    plan.write_reference(&cold, &mut bytes, 32 * 1024).unwrap();
    let warm = plan
        .reopen(&bytes, receipt(&bytes), bytes.len() as u64, GRANT)
        .unwrap();
    assert!(warm.pages().is_empty() && warm.donors().is_empty());
    assert_eq!(warm.terrain()[0].page, cold.terrain()[0].page);
    assert_eq!(warm.terrain_appearance(), cold.terrain_appearance());

    let changed_colors = BTreeMap::from([(7, [0.2, 0.1, 0.4])]);
    let changed = prepare_scope(&pages, scope, &changed_colors);
    assert_ne!(plan.fingerprint(), changed.fingerprint());
    assert!(
        changed
            .reopen(&bytes, receipt(&bytes), bytes.len() as u64, GRANT)
            .is_err()
    );
}

#[test]
fn authenticated_round_trip_restores_roster_without_source_placement_or_environment_reads() {
    let (_dir, pages) = fixture();
    let colors = BTreeMap::from([(7, [0.2, 0.3, 0.4])]);
    let plan = prepare(&pages, &colors);
    let cold = plan.build(GRANT).unwrap();
    assert!(cold.reads().placement_bytes > 0 && cold.reads().environment_bytes > 0);
    let mut bytes = Vec::new();
    plan.write_reference(&cold, &mut bytes, 32 * 1024).unwrap();
    let receipt = receipt(&bytes);
    let warm = plan.reopen(&bytes, receipt, receipt.len, GRANT).unwrap();
    assert_eq!(warm.pages(), cold.pages());
    assert_eq!(warm.terrain_appearance(), cold.terrain_appearance());
    assert_eq!(
        warm.donors()[0].data.geometry,
        cold.donors()[0].data.geometry
    );
    assert_eq!(
        warm.donors()[0].data.texture_tail_rgba8,
        cold.donors()[0].data.texture_tail_rgba8
    );
    assert_eq!(warm.terrain()[0].page, cold.terrain()[0].page);
    assert_eq!(warm.reads().placement_bytes, 0);
    assert_eq!(warm.reads().environment_bytes, 0);
    assert!(warm.reads().mesh_bytes > 0 && warm.reads().terrain_bytes > 0);
    let mut encoded_again = Vec::new();
    plan.write_reference(&warm, &mut encoded_again, receipt.len)
        .unwrap();
    assert_eq!(bytes, encoded_again);
}

#[test]
fn cap_version_content_and_changed_packed_winner_are_checked() {
    let (dir, pages) = fixture();
    let colors = BTreeMap::from([(7, [0.2, 0.3, 0.4])]);
    let plan = prepare(&pages, &colors);
    let cold = plan.build(GRANT).unwrap();
    let mut bytes = Vec::new();
    plan.write_reference(&cold, &mut bytes, 32 * 1024).unwrap();
    let expected = receipt(&bytes);
    assert!(
        plan.write_reference(&cold, &mut Vec::new(), expected.len - 1)
            .is_err()
    );
    assert!(
        plan.reopen(&bytes, expected, expected.len - 1, GRANT)
            .is_err()
    );
    let tiny = DonorReadGrant {
        max_buffer_bytes: 1,
        ..GRANT
    };
    assert!(plan.reopen(&bytes, expected, expected.len, tiny).is_err());
    let mut wrong = bytes.clone();
    wrong[1] ^= 1;
    assert!(plan.reopen(&wrong, expected, expected.len, GRANT).is_err());
    let mut parsed: Reference = decode(&bytes).unwrap();
    parsed.version += 1;
    let wrong = serde_json::to_vec(&parsed).unwrap();
    assert!(matches!(
        plan.reopen(&wrong, receipt(&wrong), wrong.len() as u64, GRANT),
        Err(WorldError::Version { .. })
    ));

    let overlay = dir.path().join("override-loose");
    fs::create_dir(&overlay).unwrap();
    let mut texture = fs::read(dir.path().join("loose/crown.rgba8")).unwrap();
    texture[19] ^= 1;
    fs::write(overlay.join("crown.rgba8"), texture).unwrap();
    let winner = dir.path().join("override");
    publish(&Vfs::new(vec![Mount::loose(&overlay).unwrap()]), &winner).unwrap();
    let merged = Vfs::new(vec![
        Mount::packed(&dir.path().join("pack")).unwrap(),
        Mount::packed(&winner).unwrap(),
    ]);
    let (_, world) = pages.source();
    let changed = PlacementPages::read(&merged, world.clone(), &pages.space().id).unwrap();
    let changed = prepare(&changed, &colors);
    assert_ne!(plan.fingerprint(), changed.fingerprint());
    assert!(
        changed
            .reopen(&bytes, expected, expected.len, GRANT)
            .is_err()
    );
    assert!(
        changed
            .write_reference(&cold, &mut Vec::new(), expected.len)
            .is_err()
    );
}
