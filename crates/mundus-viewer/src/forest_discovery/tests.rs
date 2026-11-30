use super::*;
use ForestDiscoveryIntent::{Current, Near, Prefetch};
use HlodLevel::{Cell256, Cell512, Cell1024};
use mundus_world::hlod::selection::HlodDistanceBand;

const BUDGET: ForestDiscoveryBudget = ForestDiscoveryBudget {
    max_visits: 64,
    max_candidates: 16,
};

type Shard = (PlacementPageId, Bounds, u64);

fn shard(cell: [i128; 2], shard: u64, min_x: f32, max_x: f32) -> Shard {
    (
        PlacementPageId { cell, shard },
        Bounds {
            min: [min_x, 0.0, 0.0],
            max: [max_x, 20.0, 1.0],
        },
        4,
    )
}

fn index(shards: impl IntoIterator<Item = Shard>) -> Result<ForestDiscovery, WorldError> {
    let bands = HlodDistanceBands::new(
        [
            (250.0, 225.0, 235.0),
            (600.0, 550.0, 575.0),
            (1500.0, 1400.0, 1450.0),
            (4000.0, 3700.0, 3850.0),
        ]
        .map(|(enter, exit, prefetch)| {
            HlodDistanceBand::new(enter, exit, prefetch, prefetch).unwrap()
        }),
    )?;
    ForestDiscovery::from_shards(
        ResourceFingerprint {
            len: 122,
            digest: [7; 32],
        },
        [4; 32],
        HlodRequest {
            source_generation: 1,
            sequence: 2,
        },
        bands,
        shards,
    )
}

#[test]
fn directional_discovery_visits_an_off_eye_heavy_root_with_no_color_budget() {
    let near = shard([4, 0], 0, 1050.0, 1070.0);
    let mut distant = shard([24, 0], 0, 6200.0, 6250.0);
    distant.2 = 2000;
    let index = index([near, distant]).unwrap();
    let budget = ForestDiscoveryBudget {
        max_visits: 2,
        max_candidates: 1,
    };
    let mut cursor = ForestDiscoveryCursor::default();
    let mut chosen = Vec::new();
    let report = index
        .query_directional(
            &mut cursor,
            [0.; 3],
            budget,
            |bounds| bounds.max[0] >= 1000.,
            |candidate, rows| chosen.push((candidate.node, rows)),
        )
        .unwrap();
    assert_eq!(chosen, [(HlodNode::new(Cell1024, [6, 0]).unwrap(), 2000)]);
    assert!(report.truncated);
    assert!(
        index
            .query_directional(
                &mut cursor,
                [f32::NAN, 0., 0.],
                budget,
                |_| unreachable!(),
                |_, _| unreachable!(),
            )
            .is_err()
    );
    let report = index
        .query_directional(
            &mut cursor,
            [0.; 3],
            budget,
            |_| true,
            |candidate, rows| chosen.push((candidate.node, rows)),
        )
        .unwrap();
    assert_eq!(chosen[1], (HlodNode::new(Cell1024, [1, 0]).unwrap(), 4));
    assert!(!report.truncated);
    let heavy = chosen[0];
    chosen.clear();
    for eye in [[0.; 3], [1., 0., 0.]] {
        let report = index
            .query_directional(
                &mut cursor,
                eye,
                budget,
                |_| true,
                |candidate, rows| chosen.push((candidate.node, rows)),
            )
            .unwrap();
        assert!(report.truncated);
    }
    assert_eq!(chosen, [heavy, heavy]);
}

#[test]
fn directional_subtrees_leave_unready_and_outside_siblings_in_stock() {
    let ready_near = shard([24, 0], 0, 6200.0, 6210.0);
    let same_branch = shard([25, 0], 0, 6450.0, 6460.0);
    let unready = shard([26, 0], 0, 6700.0, 6710.0);
    let outside = shard([27, 0], 0, 6950.0, 6960.0);
    let index = index([ready_near, same_branch, unready, outside]).unwrap();
    let root = HlodNode::new(Cell1024, [6, 0]).unwrap();
    let collect = |max_rows, all_ready: bool, clip: f32| {
        let mut choices = BTreeMap::new();
        index.directional_subtrees(
            root,
            [0.; 3],
            max_rows,
            |bounds| bounds.min[0] < clip,
            |id| all_ready || id != unready.0,
            |candidate, rows| {
                choices.insert(candidate.node, rows);
            },
        );
        choices
    };
    let partial = collect(20, false, 6800.);
    assert_eq!(partial[&HlodNode::new(Cell512, [12, 0]).unwrap()], 8);
    assert!(!partial.contains_key(&root));
    assert!(!partial.contains_key(&HlodNode::new(Cell512, [13, 0]).unwrap()));
    assert!(!partial.contains_key(&HlodNode::new(Cell256, [26, 0]).unwrap()));
    assert!(!partial.contains_key(&HlodNode::new(Cell256, [27, 0]).unwrap()));
    assert_eq!(collect(20, true, 7000.)[&root], 16);
    assert!(!collect(15, true, 7000.).contains_key(&root));
    assert!(!collect(20, true, 6800.).contains_key(&root));
}

#[test]
fn preserves_canonical_shards_and_negative_root_order() {
    let first = shard([-4, -4], 0, -1030.0, -1000.0);
    let second = shard([-4, -4], 2, -1020.0, -995.0);
    let last = shard([-1, -1], 0, -100.0, -80.0);
    let index = index([first, second, last]).unwrap();
    let report = index
        .query(
            &mut ForestDiscoveryCursor::default(),
            [6000.0, 0.0, 0.0],
            BUDGET,
            false,
            |_| true,
            |_| HlodCoverage::Source,
            |candidate| {
                assert_eq!(candidate.node, HlodNode::new(Cell1024, [-1, -1]).unwrap());
                assert_eq!(candidate.intent, Current);
                assert_eq!(
                    candidate.bounds,
                    Bounds {
                        min: [-1030., 0., 0.],
                        max: [-80., 20., 1.],
                    }
                );
                let source = &index.nodes[&candidate.node];
                assert_eq!(source.rows_upper_bound, 12);
                let slabs = slab_nodes(candidate.node).collect::<Vec<_>>();
                assert_eq!(
                    slabs.iter().map(|slab| slab.xz()).collect::<Vec<_>>(),
                    [
                        [-4, -4],
                        [-4, -3],
                        [-3, -4],
                        [-3, -3],
                        [-4, -2],
                        [-4, -1],
                        [-3, -2],
                        [-3, -1],
                        [-2, -4],
                        [-2, -3],
                        [-1, -4],
                        [-1, -3],
                        [-2, -2],
                        [-2, -1],
                        [-1, -2],
                        [-1, -1],
                    ],
                );
                let first_slab = &index.nodes[&slabs[0]];
                assert_eq!(
                    first_slab.bounds,
                    Bounds {
                        min: [-1030., 0., 0.],
                        max: [-995., 20., 1.],
                    }
                );
                assert_eq!(index.shards[first_slab.shards.clone()], [first.0, second.0]);
                assert_eq!(first_slab.rows_upper_bound, 8);
                let last_slab = &index.nodes[&slabs[15]];
                assert_eq!(index.shards[last_slab.shards.clone()], [last.0]);
                assert!(
                    slabs[1..15]
                        .iter()
                        .all(|slab| !index.nodes.contains_key(slab))
                );
                true
            },
        )
        .unwrap();
    assert_eq!(report.admitted, 1);
    assert!(!report.truncated);
}

#[test]
fn a_visible_grazing_shard_counts_but_the_gap_between_slabs_does_not() {
    let index = index([shard([0, 0], 0, -8.0, 10.0), shard([3, 0], 0, 780.0, 800.0)]).unwrap();
    for (x, admitted) in [(350.0, 0), (-8.0, 1), (800.0, 1)] {
        let report = index
            .query(
                &mut ForestDiscoveryCursor::default(),
                [6000.0, 0.0, 0.0],
                BUDGET,
                false,
                |bounds| bounds.min[0] <= x && x <= bounds.max[0],
                |_| HlodCoverage::Source,
                |candidate| {
                    assert_eq!(candidate.node.level(), Cell1024);
                    assert_eq!(
                        candidate.distance,
                        HlodDistance::from_meters(5200.0).unwrap()
                    );
                    true
                },
            )
            .unwrap();
        assert_eq!(report.admitted, admitted);
    }
}

#[test]
fn bands_admit_disjoint_current_cuts_and_prefetch_the_adjacent_frontier() {
    let index = index([shard([0, 0], 0, 0.0, 10.0)]).unwrap();
    for (distance, previous_root, expected) in [
        (130.0, HlodCoverage::Source, &[(Cell256, Near)][..]),
        (575.0, HlodCoverage::Source, &[(Cell256, Near)]),
        (600.0, HlodCoverage::Source, &[(Cell256, Current)]),
        (
            1450.0,
            HlodCoverage::Source,
            &[(Cell256, Current), (Cell512, Prefetch)],
        ),
        (1500.0, HlodCoverage::Source, &[(Cell512, Current)]),
        (
            3850.0,
            HlodCoverage::Source,
            &[(Cell512, Current), (Cell1024, Prefetch)],
        ),
        (4000.0, HlodCoverage::Source, &[(Cell1024, Current)]),
        (
            3850.0,
            HlodCoverage::Proxy,
            &[(Cell1024, Current), (Cell512, Prefetch)],
        ),
        (3700.0, HlodCoverage::Proxy, &[(Cell512, Current)]),
    ] {
        let mut found = Vec::new();
        index
            .query(
                &mut ForestDiscoveryCursor::default(),
                [-distance, 0.0, 0.0],
                BUDGET,
                false,
                |_| true,
                |node| {
                    if node.level() == Cell1024 {
                        previous_root
                    } else {
                        HlodCoverage::Source
                    }
                },
                |candidate| {
                    found.push((candidate.node.level(), candidate.intent));
                    true
                },
            )
            .unwrap();
        assert_eq!(
            found, expected,
            "distance {distance}, previous {previous_root:?}"
        );
    }
}

#[test]
fn budgeted_walk_resumes_in_deterministic_order_and_restarts_for_a_new_index() {
    let shard_at = |root: i128| {
        shard(
            [root * 4, 0],
            0,
            root as f32 * 1024.0,
            root as f32 * 1024.0 + 2.0,
        )
    };
    let world = index((0..12).map(shard_at)).unwrap();
    let query = |current: &ForestDiscovery,
                 cursor: &mut ForestDiscoveryCursor,
                 budget,
                 found: &mut Vec<_>| {
        current
            .query(
                cursor,
                [0.0; 3],
                budget,
                false,
                |_| true,
                |_| HlodCoverage::Source,
                |candidate| {
                    found.push((candidate.node, candidate.intent));
                    true
                },
            )
            .unwrap()
    };
    let mut full = Vec::new();
    let mut cursor = ForestDiscoveryCursor::default();
    assert!(!query(&world, &mut cursor, BUDGET, &mut full).truncated);
    assert_eq!(full.len(), 12);
    let budget = ForestDiscoveryBudget {
        max_visits: 3,
        max_candidates: 1,
    };
    let mut partial = Vec::new();
    loop {
        let report = query(&world, &mut cursor, budget, &mut partial);
        assert!(report.visited <= 3 && report.admitted <= 1);
        if !report.truncated {
            break;
        }
    }
    assert_eq!(partial, full);

    assert!(query(&world, &mut cursor, budget, &mut partial).truncated);
    let other = index([shard_at(21)]).unwrap();
    partial.clear();
    assert!(!query(&other, &mut cursor, BUDGET, &mut partial).truncated);
    assert_eq!(
        partial,
        [(HlodNode::new(Cell1024, [21, 0]).unwrap(), Current)]
    );

    let report = world
        .query(
            &mut cursor,
            [0.0; 3],
            BUDGET,
            false,
            |_| false,
            |_| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap();
    assert_eq!(report.visited, 1);
    assert_eq!(report.admitted, 0);
    assert!(!report.truncated);
}

#[test]
fn rejects_overflow_and_nonfinite_view_positions() {
    let mut first = shard([0, 0], 0, 0.0, 10.0);
    first.2 = u64::MAX;
    assert!(index([first, shard([0, 0], 1, 0.0, 10.0)]).is_err());
    let empty = index([]).unwrap();
    assert!(
        empty
            .query(
                &mut ForestDiscoveryCursor::default(),
                [f32::NAN; 3],
                BUDGET,
                false,
                |_| true,
                |_| unreachable!(),
                |_| unreachable!()
            )
            .is_err()
    );
}
