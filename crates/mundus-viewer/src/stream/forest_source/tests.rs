use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use bevy::material::OpaqueRendererMethod;
use mundus_vfs::{Mount, Vfs};
use mundus_world::hlod::HlodReadBudget;
use mundus_world::hlod::donors::{DonorRecipe, DonorResolver};
use mundus_world::hlod::node_packet::{NodePacketGrant, NodePacketRecipe};

use super::*;
use crate::SceneIndex;
use crate::stream::placement_page_tests::{cooked_viewer_placements, until};
use crate::stream::placement_pages::publish_test_page;
use crate::stream::{EffectivePlacementSource, StartupPlacementCut};

const REQUEST: HlodRequest = HlodRequest {
    source_generation: 1,
    sequence: 2,
};
const AUTHORITY: [u8; 32] = [5; 32];

struct Fixture {
    _pack: tempfile::TempDir,
    app: App,
    source: Arc<PlacementPages>,
    page: PlacementPageId,
    bases: GroupPlacementBases,
}

impl Fixture {
    fn new() -> Self {
        Self::with_uncovered(true)
    }

    fn with_uncovered(uncovered: bool) -> Self {
        let (loose, mut app, space) =
            cooked_viewer_placements("sculpture-east", None, |scene, template| {
                let obelisk = scene
                    .placements
                    .iter()
                    .find(|row| row.id == "obelisk")
                    .unwrap();
                [
                    ("covered-west", 20.0, template),
                    ("covered-east", 130.0, template),
                    ("covered-direct", 251.0, template),
                    ("uncovered", 15.0, obelisk),
                ]
                .map(|(id, x, row)| Placement {
                    id: id.into(),
                    pose: Pose {
                        translation: [x, 1.0, 3.0],
                        ..Pose::IDENTITY
                    },
                    ..row.clone()
                })
                .into_iter()
                .filter(|row| uncovered || row.id != "uncovered")
                .collect()
            });
        let pack = tempfile::tempdir().unwrap();
        let output = pack.path().join("pack");
        let loose = Vfs::new(vec![Mount::loose(loose.path()).unwrap()]);
        mundus_vfs::publish(&loose, &output).unwrap();
        let vfs = Arc::new(Vfs::new(vec![Mount::packed(&output).unwrap()]));
        let world = app.world().resource::<SceneIndex>().0.clone();
        let source = Arc::new(PlacementPages::read(&vfs, world.clone(), &space).unwrap());
        assert_eq!(source.pages().len(), 1);
        let page = source.pages()[0].id;
        let mut stream = Stream::new(vfs.clone(), Duration::ZERO);
        stream.placement_page_jobs = 0;
        stream.static_mesh_batch_cell_meters = NonZeroU32::new(256).unwrap();
        stream.static_mesh_batch = true;
        crate::memory::install(
            &mut app,
            crate::memory::Settings {
                host_limit_bytes: NonZeroU64::new(1 << 20),
                ..default()
            },
        );
        let owner = app.world().resource::<crate::memory::Memory>().account(
            crate::memory::Consumer::StaticModel,
            crate::memory::BackingKind::Dedicated,
        );
        stream.model_page_budget = Some(Arc::new(crate::memory::dedicated_render_budget(
            owner.clone(),
        )));
        stream.model_host_account = Some(owner);
        stream
            .install_effective_placements(
                &world,
                StartupPlacementCut {
                    vfs,
                    world: world.clone(),
                    rooms: BTreeMap::from([(
                        space.clone(),
                        EffectivePlacementSource {
                            pages: source.clone(),
                            authority: AUTHORITY,
                            lookup: Ok(None),
                            legacy_index_matches: true,
                        },
                    )]),
                    keyed: None,
                    receipts: BTreeMap::new(),
                },
            )
            .unwrap();
        app.insert_resource(stream);
        until(&mut app, |w| {
            w.resource::<Stream>().mounted_placement_authority(&space) == Some(AUTHORITY)
        });
        Self {
            _pack: pack,
            app,
            source,
            page,
            bases: bases("sculpture"),
        }
    }

    fn stream(&self) -> &Stream {
        self.app.world().resource::<Stream>()
    }

    fn packet(&self, bases: &GroupPlacementBases) -> Arc<NodePacket> {
        let (assets, world) = self.source.source();
        let resolver = DonorResolver::new(assets, world);
        Arc::new(
            NodePacket::build(
                &self.source,
                &resolver,
                HlodNode::new(HlodLevel::Cell256, self.page.cell).unwrap(),
                REQUEST,
                NodePacketRecipe {
                    bases,
                    donor: DonorRecipe {
                        name: "forest-source-test",
                        version: 1,
                        profile: "fixture",
                        tier: 0,
                    },
                },
                |_| Some(0),
                NodePacketGrant {
                    shard_reads: &mut HlodReadBudget::new(1 << 20),
                    max_rows: 4,
                },
            )
            .unwrap(),
        )
    }

    fn begin(
        &self,
        packet: Arc<NodePacket>,
        coverage: ForestSourceCoverage,
        row_limit: usize,
    ) -> Result<ForestSourcePartitionBuild, String> {
        self.stream().begin_forest_source_partition(
            ForestSourceInput {
                source: &self.source,
                authority: AUTHORITY,
                request: REQUEST,
                bases: &self.bases,
            },
            packet,
            coverage,
            row_limit,
        )
    }

    fn publish(&mut self) {
        assert!(publish_test_page(
            self.app.world_mut(),
            &self.source.space().id,
            self.page,
            32
        ));
    }
}

fn bases(base: &str) -> GroupPlacementBases {
    GroupPlacementBases::try_from(BTreeSet::from([base.to_owned()])).unwrap()
}

#[test]
fn startup_can_find_an_outside_source_page_before_preparing_the_cut() {
    use crate::stream::placement_pages::ViewSettings;

    let mut fixture = Fixture::new();
    let packet = fixture.packet(&fixture.bases);
    let space = fixture.source.space().id.clone();
    let room = fixture.stream().resident[&space].root;
    let demand = |fixture: &mut Fixture, eye_z| {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        let pages = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap();
        pages.demand(
            &space,
            Pose {
                translation: [128., 1., eye_z],
                ..Pose::IDENTITY
            },
            None,
            ViewSettings {
                aspect: 2.,
                far: 512.,
                mirror_height: None,
                sun: None,
                proposed_sun: None,
                motion_sun: None,
                shadow_map_size: 2048,
                all: false,
            },
        );
    };
    let outside_page = |fixture: &Fixture, allow_unpublished| {
        fixture.stream().forest_source_outside_main_color(
            room,
            ForestSourceInput {
                source: &fixture.source,
                authority: AUTHORITY,
                request: REQUEST,
                bases: &fixture.bases,
            },
            &packet,
            allow_unpublished,
        )
    };

    demand(&mut fixture, -200.);
    assert_eq!(outside_page(&fixture, false), Some(fixture.page));
    assert_eq!(outside_page(&fixture, true), None);

    demand(&mut fixture, 200.);
    assert_eq!(outside_page(&fixture, false), None);

    demand(&mut fixture, -200.);
    fixture.publish();
    assert_eq!(outside_page(&fixture, false), None);
}

#[test]
fn packed_stock_reconciles_before_mesh_binding_and_keeps_logical_authority() {
    let mut fixture = Fixture::new();
    let packet = fixture.packet(&fixture.bases);
    let build = |fixture: &Fixture, authority, bases: &GroupPlacementBases| {
        fixture.stream().begin_packed_forest_stock(
            ForestSourceInput {
                source: &fixture.source,
                authority,
                request: REQUEST,
                bases,
            },
            packet.clone(),
            4,
        )
    };
    assert!(build(&fixture, AUTHORITY, &fixture.bases).is_err());
    {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        stream.static_mesh_batch_deferred = true;
        stream.configure_forest_leaf_batches(&fixture.source, fixture.bases.clone());
    }
    assert!(build(&fixture, [0; 32], &fixture.bases).is_err());
    assert!(build(&fixture, AUTHORITY, &bases("obelisk")).is_err());
    let reconcile = |fixture: &Fixture| {
        let mut builder = build(fixture, AUTHORITY, &fixture.bases).unwrap();
        assert_eq!(
            builder.advance(fixture.stream(), REQUEST, 4).unwrap(),
            ForestSourceStep::Ready
        );
        builder.finish(fixture.stream(), REQUEST).unwrap()
    };
    let absent = reconcile(&fixture);
    assert_eq!(absent.census.unpublished_pages, 1);
    assert_eq!(absent.census.unpublished_rows, 4);
    assert_eq!(absent.census.selected_rows, 3);
    let absent = absent.partition.unwrap();
    assert!(absent.is_packed_stock());
    assert!(!absent.covers_complete_packed_cell());
    assert!(!absent.packed_stock_complete());
    assert!(absent.stock_is_current(fixture.stream(), REQUEST));
    assert_eq!(
        absent
            .canonical_draws(fixture.stream(), REQUEST)
            .unwrap()
            .count(),
        0
    );
    assert!(!absent.source_is_current(
        fixture.stream(),
        HlodRequest {
            sequence: REQUEST.sequence + 1,
            ..REQUEST
        }
    ));

    fixture.publish();

    assert!(absent.source_is_current(fixture.stream(), REQUEST));
    assert!(!absent.stock_is_current(fixture.stream(), REQUEST));
    let stock = reconcile(&fixture);
    assert_eq!(stock.census.whole_rows, 3);
    assert_eq!(stock.census.unpublished_rows, 0);
    let stock = stock.partition.unwrap();
    assert!(stock.packed_stock_complete());
    assert_eq!(
        stock
            .canonical_draws(fixture.stream(), REQUEST)
            .unwrap()
            .count(),
        2
    );
    assert!(
        stock
            .replaced_draws(fixture.stream(), REQUEST)
            .unwrap()
            .all(|draw| draw.mesh.is_none())
    );

    let stock = Arc::new(stock);
    let mut renewal = build(&fixture, AUTHORITY, &fixture.bases)
        .unwrap()
        .reuse_packed_routing(stock.clone());
    assert_eq!(
        renewal.advance(fixture.stream(), REQUEST, 0).unwrap(),
        ForestSourceStep::Ready,
    );
    let renewed = renewal.finish(fixture.stream(), REQUEST).unwrap();
    assert_eq!(renewed.census.whole_rows, 3);
    assert!(renewed.partition.unwrap().packed_stock_complete());

    fixture
        .app
        .world_mut()
        .resource_mut::<Stream>()
        .resident
        .get_mut(&fixture.source.space().id)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .remove(&fixture.page)
        .unwrap();
    fixture.publish();
    let mut relocated = build(&fixture, AUTHORITY, &fixture.bases)
        .unwrap()
        .reuse_packed_routing(stock);
    assert_eq!(
        relocated.advance(fixture.stream(), REQUEST, 0).unwrap(),
        ForestSourceStep::NeedsRows(4),
    );
}

#[test]
fn packed_cell_membership_is_complete_before_any_stock_is_published() {
    let mut fixture = Fixture::with_uncovered(false);
    {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        stream.static_mesh_batch_deferred = true;
        stream.configure_forest_leaf_batches(&fixture.source, fixture.bases.clone());
    }
    let mut build = fixture
        .stream()
        .begin_packed_forest_stock(
            ForestSourceInput {
                source: &fixture.source,
                authority: AUTHORITY,
                request: REQUEST,
                bases: &fixture.bases,
            },
            fixture.packet(&fixture.bases),
            3,
        )
        .unwrap();
    assert_eq!(
        build.advance(fixture.stream(), REQUEST, 0).unwrap(),
        ForestSourceStep::Ready
    );
    let mut report = build.finish(fixture.stream(), REQUEST).unwrap();
    assert_eq!(report.census.unpublished_rows, 3);
    let partition = report.partition.take().unwrap();
    assert!(partition.covers_complete_packed_cell());
    assert!(!partition.packed_stock_complete());
}

#[test]
fn editor_uses_verified_packet_rows_with_live_page_ownership_until_sequence_changes() {
    use crate::stream::placement_pages::prepare_authoring;

    let mut fixture = Fixture::new();
    fixture.publish();
    let mut scene = fixture.source.read_metadata().unwrap();
    scene.placements = fixture.source.read_page(fixture.page).unwrap();
    let index = fixture.app.world().resource::<SceneIndex>();
    let mut authored = PageRoom::new(
        prepare_authoring(
            &scene,
            fixture.source.space(),
            &index.0,
            &index.2,
            Some(Arc::new(fixture.bases.clone())),
        )
        .unwrap(),
    );
    let sequence = Arc::new(AtomicU64::new(REQUEST.sequence));
    let room = {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        let room = stream.resident.get_mut(&fixture.source.space().id).unwrap();
        authored.resident = std::mem::take(&mut room.pages.as_mut().unwrap().resident);
        room.pages = Some(authored);
        let root = room.root;
        assert!(stream.set_editor_forest_source(
            fixture.source.clone(),
            AUTHORITY,
            REQUEST,
            sequence.clone(),
        ));
        root
    };
    assert!(fixture.stream().forest_coverage_source_current(
        room,
        &fixture.source,
        AUTHORITY,
        REQUEST,
    ));
    let packet = fixture.packet(&fixture.bases);
    let mut build = fixture
        .begin(packet.clone(), ForestSourceCoverage::Parent, 4)
        .unwrap()
        .with_canonical_rows();
    assert_eq!(
        build.advance(fixture.stream(), REQUEST, 4).unwrap(),
        ForestSourceStep::Ready
    );
    let partition = build
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let authored_rows: u32 = partition
        .canonical_draws(fixture.stream(), REQUEST)
        .unwrap()
        .flat_map(|draw| draw.rows)
        .map(|span| span.end - span.start)
        .sum();
    assert_eq!(authored_rows as usize, packet.members().len());

    sequence.fetch_add(1, Ordering::Release);
    assert!(!fixture.stream().forest_coverage_source_current(
        room,
        &fixture.source,
        AUTHORITY,
        REQUEST,
    ));
    assert!(!partition.is_current(fixture.stream(), REQUEST));
}

#[test]
fn authored_singleton_scope_uses_deferred_only_for_covered_rigid_members() {
    let mut fixture = Fixture::new();
    let parent = HlodNode::new(HlodLevel::Cell256, fixture.page.cell).unwrap();
    {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        stream.static_mesh_batch_deferred = true;
        stream
            .configure_forest_deferred_singletons(&fixture.source, parent, fixture.bases.clone())
            .unwrap();
    }
    fixture.publish();
    let placements = &fixture.stream().resident[&fixture.source.space().id]
        .pages
        .as_ref()
        .unwrap()
        .resident[&fixture.page]
        .draws;
    let materials = fixture.app.world().resource::<Assets<StandardMaterial>>();
    for (id, method) in [
        ("covered-direct", OpaqueRendererMethod::Deferred),
        ("uncovered", OpaqueRendererMethod::Auto),
    ] {
        let member = placements
            .mesh_placements
            .iter()
            .find(|p| p.record.id == id)
            .unwrap();
        assert_eq!(draw_instances(placements, member.draw), 1);
        let material = materials.get(placements.assets[member.draw].2).unwrap();
        assert_eq!(material.opaque_render_method, method);
    }
}

#[test]
fn authored_leaf_scope_keeps_ordinary_singletons_on_the_configured_render_path() {
    for deferred in [false, true] {
        let mut fixture = Fixture::new();
        {
            let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
            stream.static_mesh_batch_deferred = deferred;
            stream.configure_forest_leaf_batches(&fixture.source, fixture.bases.clone());
        }
        fixture.publish();
        let placements = &fixture.stream().resident[&fixture.source.space().id]
            .pages
            .as_ref()
            .unwrap()
            .resident[&fixture.page]
            .draws;
        let materials = fixture.app.world().resource::<Assets<StandardMaterial>>();
        for (id, enrolled) in [("covered-west", true), ("uncovered", false)] {
            let row = placements
                .mesh_placements
                .iter()
                .find(|row| row.record.id == id)
                .unwrap();
            assert_eq!(draw_instances(placements, row.draw), 1);
            let expected = if enrolled && deferred {
                OpaqueRendererMethod::Deferred
            } else {
                OpaqueRendererMethod::Auto
            };
            assert_eq!(
                materials
                    .get(placements.assets[row.draw].2)
                    .unwrap()
                    .opaque_render_method,
                expected
            );
        }
    }
}

#[test]
fn parent_uses_whole_batches_and_singletons_and_retains_only_uncovered_primary_rows() {
    let mut fixture = Fixture::new();
    let packet = fixture.packet(&fixture.bases);
    assert_eq!(packet.members().len(), 3);
    assert!(
        fixture
            .begin(packet.clone(), ForestSourceCoverage::Parent, 3)
            .is_err()
    );
    let mut build = fixture
        .begin(packet, ForestSourceCoverage::Parent, 4)
        .unwrap();
    assert_eq!(
        build.advance(fixture.stream(), REQUEST, 4).unwrap(),
        ForestSourceStep::WaitingForPage(fixture.page)
    );
    fixture.publish();
    assert_eq!(
        build.advance(fixture.stream(), REQUEST, 3).unwrap(),
        ForestSourceStep::NeedsRows(4)
    );
    assert_eq!(
        build.advance(fixture.stream(), REQUEST, 4).unwrap(),
        ForestSourceStep::Ready
    );
    let report = build.finish(fixture.stream(), REQUEST).unwrap();
    let partition = report.partition.unwrap();
    assert_eq!(
        (report.census.whole_draws, report.census.whole_rows),
        (2, 3)
    );
    assert_eq!(
        (report.census.uncovered_draws, report.census.uncovered_rows),
        (1, 1)
    );
    assert_eq!(report.census.mixed_draws, 0);
    assert!(report.census.retained_bytes > 0);

    let draws: Vec<_> = partition
        .replaced_draws(fixture.stream(), REQUEST)
        .unwrap()
        .collect();
    assert_eq!(
        draws.iter().map(|draw| draw.instances).collect::<Vec<_>>(),
        [2, 1]
    );
    assert_ne!(draws[0].entity, draws[1].entity);
    let original = &fixture.stream().resident[&fixture.source.space().id]
        .pages
        .as_ref()
        .unwrap()
        .resident[&fixture.page]
        .draws;
    let uncovered = original
        .mesh_placements
        .iter()
        .find(|row| row.record.id == "uncovered")
        .unwrap();
    let residual = partition
        .residual(fixture.stream(), REQUEST, fixture.page)
        .unwrap();
    assert_eq!(*residual.ordinals, [uncovered.ordinal]);
    assert_eq!(*residual.draws, [uncovered.draw]);
    assert_eq!(residual.index.len(), 1);
    assert_eq!(original.index.len(), 4);
    assert_eq!(original.assets.len(), 3);
    let revoked = HlodRequest {
        sequence: REQUEST.sequence + 1,
        ..REQUEST
    };
    assert!(
        partition
            .replaced_draws(fixture.stream(), revoked)
            .is_none()
    );
    assert!(
        partition
            .residual(fixture.stream(), revoked, fixture.page)
            .is_none()
    );
    assert_eq!(original.index.len(), 4);
}

#[test]
fn partial_projection_reuses_canonical_whole_draws_and_keeps_sibling_placements() {
    let mut fixture = Fixture::new();
    fixture
        .app
        .world_mut()
        .resource_mut::<Stream>()
        .configure_forest_leaf_batches(&fixture.source, fixture.bases.clone());
    fixture.publish();
    let packet = fixture.packet(&fixture.bases);
    let mut build = fixture
        .begin(packet.clone(), ForestSourceCoverage::Parent, 4)
        .unwrap()
        .with_canonical_rows();
    build.advance(fixture.stream(), REQUEST, 4).unwrap();
    let whole = build
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let coverage = ForestSourceCoverage::Children([true, false, false, false]);
    let peak = whole
        .projection_peak_bytes(fixture.stream(), REQUEST)
        .unwrap();
    let available = fixture.stream().forest_host_headroom();
    let texture = fixture
        .app
        .world()
        .resource::<crate::memory::Memory>()
        .account(
            crate::memory::Consumer::Texture,
            crate::memory::BackingKind::Dedicated,
        );
    {
        let _other_owner = texture.reserve_staged(0, available - peak + 1, 0).unwrap();
        assert!(matches!(
            whole.project_children(fixture.stream(), &packet, coverage),
            Err(ForestProjectionRejection::Budget(required)) if required == peak
        ));
        assert_eq!(fixture.stream().forest_host_headroom(), peak - 1);
    }
    let projected = whole
        .project_children(fixture.stream(), &packet, coverage)
        .unwrap();
    let retained = available - fixture.stream().forest_host_headroom();
    let expected = projected.retained_bytes() + ForestSourcePartition::PROJECTION_OVERHEAD;
    assert_eq!(retained, expected as u64);
    assert!(retained < peak);
    texture.set_coverage_need(Some(texture.budget()));
    assert!(!fixture.stream().allows_new_forest_standby());
    assert!(matches!(
        whole.project_children(fixture.stream(), &packet, coverage),
        Err(ForestProjectionRejection::Budget(required)) if required == peak
    ));
    let original = &fixture.stream().resident[&fixture.source.space().id]
        .pages
        .as_ref()
        .unwrap()
        .resident[&fixture.page]
        .draws;
    let residual = projected
        .residual(fixture.stream(), REQUEST, fixture.page)
        .unwrap();
    let ids: BTreeSet<_> = original
        .mesh_placements
        .iter()
        .filter(|row| residual.ordinals.contains(&row.ordinal))
        .map(|row| row.record.id.as_str())
        .collect();
    assert_eq!(
        ids,
        BTreeSet::from(["covered-direct", "covered-east", "uncovered"])
    );
    assert_eq!(residual.index.len(), 3);
    assert_eq!(
        projected
            .replaced_draws(fixture.stream(), REQUEST)
            .unwrap()
            .count(),
        1
    );
    assert_eq!(original.index.len(), 4);
    assert!(
        projected
            .page_at(fixture.page, Entity::PLACEHOLDER)
            .is_none()
    );
    texture.set_coverage_need(None);
    let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
    stream
        .resident
        .get_mut(&fixture.source.space().id)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .get_mut(&fixture.page)
        .unwrap()
        .draws
        .root = Entity::PLACEHOLDER;
    stream.placement_revision += 1;
    assert!(projected.residual(&stream, REQUEST, fixture.page).is_none());
    let shared = Arc::clone(&projected);
    drop(projected);
    assert_eq!(stream.forest_host_headroom(), available - retained);
    drop(shared);
    assert_eq!(stream.forest_host_headroom(), available);
}

#[test]
fn capture_binding_revisions_follow_the_current_page_and_its_mesh_rebinds() {
    let mut fixture = Fixture::new();
    fixture.publish();
    let mut build = fixture
        .begin(
            fixture.packet(&fixture.bases),
            ForestSourceCoverage::Parent,
            4,
        )
        .unwrap()
        .with_canonical_rows();
    build.advance(fixture.stream(), REQUEST, 4).unwrap();
    let partition = build
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let bindings = |stream: &Stream| {
        let mut revisions = Vec::new();
        let current = partition.visit_binding_revisions(stream, REQUEST, &mut |root, revision| {
            revisions.push((root, revision));
            true
        });
        current.then_some(revisions)
    };
    let first = bindings(fixture.stream()).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(bindings(fixture.stream()).unwrap(), first);

    let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
    let page = fixture.page;
    let space = &fixture.source.space().id;
    let apply = |stream: &mut Stream, change: fn(&mut PlacementDraws)| {
        let pages = stream
            .resident
            .get_mut(space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap();
        change(&mut pages.resident.get_mut(&page).unwrap().draws);
    };
    apply(&mut stream, |draws| draws.mesh_binding_revision += 1);
    assert_eq!(bindings(&stream).unwrap(), [(first[0].0, first[0].1 + 1)]);
    apply(&mut stream, |draws| draws.root = Entity::PLACEHOLDER);
    assert!(bindings(&stream).is_none());
}

#[test]
fn partial_projection_rejects_a_stock_draw_crossing_two_children() {
    let mut fixture = Fixture::new();
    fixture.publish();
    let packet = fixture.packet(&fixture.bases);
    let mut build = fixture
        .begin(packet.clone(), ForestSourceCoverage::Parent, 4)
        .unwrap()
        .with_canonical_rows();
    build.advance(fixture.stream(), REQUEST, 4).unwrap();
    let whole = build
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let coverage = ForestSourceCoverage::Children([true, false, false, false]);
    let available = fixture.stream().forest_host_headroom();
    assert!(matches!(
        whole.project_children(fixture.stream(), &packet, coverage),
        Err(ForestProjectionRejection::Invalid)
    ));
    assert_eq!(fixture.stream().forest_host_headroom(), available);
}

#[test]
fn checked_primary_source_uses_only_residual_rows_and_exact_current_roots() {
    let mut fixture = Fixture::new();
    fixture.publish();
    let packet = fixture.packet(&fixture.bases);
    let mut build = fixture
        .begin(packet.clone(), ForestSourceCoverage::Parent, 4)
        .unwrap();
    build.advance(fixture.stream(), REQUEST, 4).unwrap();
    let partition = build
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let space = fixture.source.space().id.as_str();
    let (room, _) = fixture.stream().placement_page_source(space).unwrap();
    let original = &fixture.stream().resident[space]
        .pages
        .as_ref()
        .unwrap()
        .resident[&fixture.page]
        .draws;
    let current = partition
        .current(fixture.stream(), &packet, room, space)
        .unwrap();
    let residual = current.page(fixture.page, original.root).unwrap();
    let uncovered = original
        .mesh_placements
        .iter()
        .find(|row| row.record.id == "uncovered")
        .unwrap();
    let slot = original.index.subject(uncovered.ordinal).mesh.unwrap();
    let group = residual.group(slot).unwrap();
    assert_eq!(
        group
            .spatial()
            .iter()
            .chain(group.nonspatial())
            .copied()
            .collect::<Vec<_>>(),
        [uncovered.draw]
    );
    for row in &original.mesh_placements {
        if row.draw != uncovered.draw {
            let slot = original.index.subject(row.ordinal).mesh.unwrap();
            assert!(residual.group(slot).is_none_or(|group| {
                !group.spatial().contains(&row.draw) && !group.nonspatial().contains(&row.draw)
            }));
        }
    }
    assert_eq!(residual.index.len(), 1);
    assert_eq!(original.index.len(), 4);
    assert!(current.page(fixture.page, room).is_none());
    assert!(
        partition
            .current(
                fixture.stream(),
                &fixture.packet(&fixture.bases),
                room,
                space
            )
            .is_none()
    );

    {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        stream.placement_revision += 1;
    }
    assert!(!current.applies(fixture.stream()));
    assert!(
        partition
            .current(fixture.stream(), &packet, room, space)
            .is_some()
    );
    {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        stream.resident.get_mut(space).unwrap().requested_revision += 1;
    }
    assert!(
        partition
            .current(fixture.stream(), &packet, room, space)
            .is_none()
    );
}

#[test]
fn held_placement_demand_folds_in_an_admitted_page_and_rebuilds_on_removal() {
    use crate::{stream::PlacementDemand, texture::TextureView};

    let mut fixture = Fixture::new();
    let space = fixture.source.space().id.clone();
    let eye = TextureView::main(Transform::from_xyz(20., 1., 30.), UVec2::new(900, 600));
    let mut demand = PlacementDemand::default();
    demand.collect(fixture.stream(), &space, &eye, None, false, None);
    let binding_view = demand.binding_view_revision;
    let aggregate = demand.aggregate_revision;
    assert!(demand.meshes.is_empty());

    fixture.publish();
    assert!(demand.collect(fixture.stream(), &space, &eye, None, false, None));
    assert_eq!(demand.binding_view_revision, binding_view);
    assert_eq!(demand.aggregate_revision, aggregate + 1);
    assert!(!demand.meshes.is_empty());

    let mut rebuilt = PlacementDemand::default();
    rebuilt.collect(fixture.stream(), &space, &eye, None, false, None);
    assert_eq!(demand.meshes, rebuilt.meshes);
    assert_eq!(demand.textures, rebuilt.textures);
    assert_eq!(demand.spatial_meshes, rebuilt.spatial_meshes);

    fixture
        .app
        .world_mut()
        .resource_scope(|_, mut stream: Mut<Stream>| {
            stream.placement_demand_additions.clear();
            stream
                .resident
                .get_mut(&space)
                .unwrap()
                .pages
                .as_mut()
                .unwrap()
                .resident
                .remove(&fixture.page)
                .unwrap();
            stream.placement_revision += 1;
        });
    assert!(demand.collect(fixture.stream(), &space, &eye, None, false, None));
    assert!(demand.meshes.is_empty());
    assert!(demand.textures.is_empty());
    assert!(demand.spatial_meshes.is_empty());
}

#[test]
fn warm_placement_demand_keeps_resource_priorities_across_camera_reversals() {
    use crate::{stream::PlacementDemand, texture::TextureView};

    let mut fixture = Fixture::new();
    fixture.publish();
    let space = fixture.source.space().id.clone();
    let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
    stream.static_mesh_batch_spatial_lod = true;
    stream
        .resident
        .get_mut(&space)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .main_ready_once = true;

    let pose = Transform::from_xyz(20., 8., 28.);
    let viewport = UVec2::new(900, 600);
    let view = |pose| TextureView::main(pose, viewport);
    let turn = pose.with_rotation(Quat::from_rotation_y(std::f32::consts::PI));
    let mut demand = PlacementDemand::default();
    assert!(demand.collect(&stream, &space, &view(pose), None, false, None));
    let meshes = demand.meshes.clone();
    let textures = demand.textures.clone();
    let aggregate = demand.aggregate_revision;
    let binding_view = demand.binding_view_revision;
    assert!(
        meshes
            .values()
            .any(|demand| demand.main_room().unwrap() > 0)
    );

    for (offset, pose) in [turn, pose, turn, pose].into_iter().enumerate() {
        demand.application_frame = offset as u32 * 5 + 5;
        assert!(demand.collect(&stream, &space, &view(pose), None, false, None));
        assert_eq!(demand.aggregate_revision, aggregate);
        assert_eq!(demand.meshes, meshes);
        assert_eq!(demand.textures, textures);
    }
    assert_eq!(demand.binding_view_revision, binding_view + 4);

    let moved = pose.with_translation(Vec3::new(500., 500., 500.));
    assert!(demand.collect(&stream, &space, &view(moved), None, false, None));
    assert_eq!(demand.aggregate_revision, aggregate + 1);
    assert_ne!(demand.meshes, meshes);
}

#[test]
fn sampled_demand_wakes_current_page_owners_and_removes_reflected_contributions() {
    use crate::{stream::PlacementDemand, texture::TextureView};

    let mut fixture = Fixture::new();
    fixture.publish();
    let space = fixture.source.space().id.clone();
    let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
    stream.static_mesh_batch_spatial_lod = true;
    stream.planar_lods = true;
    let room = stream.resident.get_mut(&space).unwrap();
    let owner = room.root;
    room.pages.as_mut().unwrap().main_ready_once = true;
    stream.placement_demand_changes = default();

    let view = |x| TextureView::main(Transform::from_xyz(x, 8., 28.), UVec2::new(900, 600));
    let main = view(20.);
    let reflected = TextureView::main(Transform::from_xyz(15., 3., 3.), UVec2::new(900, 600));
    let mut demand = PlacementDemand::default();
    assert!(demand.collect(&stream, &space, &main, None, false, Some(&reflected)));
    let original = demand.meshes.clone();
    assert!(
        original
            .values()
            .any(|pixels| pixels.main_room() > pixels.main)
    );
    assert_eq!(demand.sampled_visits(), 4);

    let moved = view(20.01);
    assert!(demand.collect(&stream, &space, &moved, None, false, Some(&reflected)));
    assert_eq!(demand.meshes, original);
    assert!(demand.sampled_visits() < 2);

    assert!(demand.collect(&stream, &space, &moved, None, false, None));
    assert_eq!(demand.sampled_visits(), 0);
    assert!(
        demand
            .meshes
            .values()
            .all(|pixels| pixels.main_room() == pixels.main)
    );
    let revision = demand.aggregate_revision;

    let page = stream
        .resident
        .get_mut(&space)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .remove(&fixture.page)
        .unwrap();
    stream.placement_demand_page_changed(owner, fixture.page);
    assert!(demand.collect(&stream, &space, &moved, None, false, None));
    assert_eq!(demand.sampled_visits(), 0);
    assert!(demand.meshes.is_empty());
    assert!(demand.textures.is_empty());
    assert!(demand.spatial_meshes.is_empty());
    assert_eq!(demand.aggregate_revision, revision + 1);
    assert!(demand.mesh_changes_since(Some(revision)).is_some());

    // Loss of a precise change event still reconciles the live sections.
    stream.placement_demand_changes = default();
    stream
        .resident
        .get_mut(&space)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .insert(fixture.page, page);
    stream.placement_revision += 1;
    assert!(demand.collect(&stream, &space, &moved, None, false, None));
    assert!(
        demand
            .meshes
            .values()
            .any(|pixels| pixels.main.unwrap_or(0) > 0)
    );
}

#[test]
fn held_pose_rebuilds_primary_demand_when_residual_is_admitted_or_withdrawn() {
    use crate::stream::PlacementDemand;
    use crate::stream::forest_projection::{ForestProjectionPass, ForestResidualProjection};
    use crate::texture::TextureView;

    let mut fixture = Fixture::new();
    fixture.publish();
    let packet = fixture.packet(&fixture.bases);
    let mut build = fixture
        .begin(packet, ForestSourceCoverage::Parent, 4)
        .unwrap();
    build.advance(fixture.stream(), REQUEST, 4).unwrap();
    let partition = build
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let stream = fixture.stream();
    let projection = ForestResidualProjection::test_partition(Arc::new(partition), stream);
    let space = fixture.source.space().id.as_str();
    let main = TextureView::main(Transform::from_xyz(20., 1., 30.), UVec2::new(900, 600));
    let mut demand = PlacementDemand::default();
    assert!(demand.collect(stream, space, &main, None, false, None));
    let original_meshes = demand.meshes.clone();
    let original_textures = demand.textures.clone();
    let original = demand.aggregate_revision;
    let main_view = demand.main_revision;
    assert!(demand.collect_scoped(
        stream,
        space,
        &main,
        None,
        false,
        None,
        [Some(&projection), None]
    ));
    assert_eq!(demand.aggregate_revision, original + 1);
    assert!(!demand.collect_scoped(
        stream,
        space,
        &main,
        None,
        false,
        None,
        [Some(&projection), None]
    ));
    assert_eq!(demand.aggregate_revision, original + 1);
    demand.restore_forest_sources(stream, [true, false]);
    assert_eq!(demand.aggregate_revision, original + 2);
    assert!(demand.forest(ForestProjectionPass::Main).is_none());
    assert_eq!(demand.main_revision, main_view);
    assert_eq!(demand.meshes, original_meshes);
    assert_eq!(demand.textures, original_textures);

    let mirror = TextureView::reflected(
        Transform::from_xyz(20., -1., 30.),
        UVec2::new(450, 300),
        1.,
        0.,
    );
    assert!(demand.collect(stream, space, &main, None, false, Some(&mirror)));
    let main_revision = demand.main_revision;
    let binding_revision = demand.revision;
    let reflected = [None, Some(&projection)];
    assert!(demand.collect_scoped(stream, space, &main, None, false, Some(&mirror), reflected));
    assert_eq!(demand.main_revision, main_revision);
    assert_eq!(demand.revision, binding_revision);
    assert_eq!(demand.visits.reflected_sparse_projection_rebuilds, 1);
    assert_eq!(demand.visits.reflected_covered_demand_rows, 3);
    let both = [Some(&projection), Some(&projection)];
    assert!(demand.collect_scoped(stream, space, &main, None, false, Some(&mirror), both));
    assert!(!demand.collect_scoped(stream, space, &main, None, false, Some(&mirror), both));
    demand.restore_forest_sources(stream, [false, true]);
    assert!(demand.forest(ForestProjectionPass::Main).is_some());
    assert!(demand.forest(ForestProjectionPass::Reflected).is_none());
    assert_eq!(demand.main_revision, main_revision);
    assert_eq!(demand.revision, binding_revision + 1);
    assert_eq!(demand.visits.main_sparse_projection_rebuilds, 1);
    assert_eq!(demand.visits.reflected_sparse_projection_rebuilds, 0);
}

#[test]
fn mixed_child_batch_blocks_the_whole_frontier_and_eviction_revokes_it() {
    let mut fixture = Fixture::new();
    fixture.publish();
    let packet = fixture.packet(&fixture.bases);
    let mut build = fixture
        .begin(
            packet.clone(),
            ForestSourceCoverage::Children([false, false, true, false]),
            4,
        )
        .unwrap();
    assert_eq!(
        build.advance(fixture.stream(), REQUEST, 4).unwrap(),
        ForestSourceStep::Ready
    );
    let report = build.finish(fixture.stream(), REQUEST).unwrap();
    assert!(report.partition.is_none());
    assert_eq!(
        (report.census.whole_draws, report.census.whole_rows),
        (1, 1)
    );
    assert_eq!(
        (
            report.census.mixed_draws,
            report.census.mixed_rows,
            report.census.mixed_selected_rows
        ),
        (1, 2, 1)
    );
    assert_eq!(
        (report.census.uncovered_draws, report.census.uncovered_rows),
        (1, 1)
    );

    let mut complete = fixture
        .begin(packet, ForestSourceCoverage::Parent, 4)
        .unwrap();
    complete.advance(fixture.stream(), REQUEST, 4).unwrap();
    let partition = complete
        .finish(fixture.stream(), REQUEST)
        .unwrap()
        .partition
        .unwrap();
    let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
    let page = stream
        .resident
        .get_mut(&fixture.source.space().id)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .remove(&fixture.page);
    assert!(page.is_some());
    stream.placement_revision += 1;
    assert!(!partition.is_current(&stream, REQUEST));
    assert!(partition.residual(&stream, REQUEST, fixture.page).is_none());
}

#[test]
fn packet_missing_an_entire_authorized_base_cannot_claim_source() {
    let mut fixture = Fixture::new();
    fixture.publish();
    let packet = fixture.packet(&bases("absent"));
    assert!(packet.members().is_empty());
    let mut build = fixture
        .begin(packet, ForestSourceCoverage::Parent, 4)
        .unwrap();
    let error = build.advance(fixture.stream(), REQUEST, 4).unwrap_err();
    assert!(error.contains("omits source placement"));
    assert!(build.finish(fixture.stream(), REQUEST).is_err());
}

#[test]
fn member_pose_requires_the_exact_packet_bits() {
    let mut changed = Pose::IDENTITY;
    assert!(same_pose(changed, Pose::IDENTITY));
    changed.translation[0] = -0.0;
    assert!(!same_pose(changed, Pose::IDENTITY));
    changed = Pose::IDENTITY;
    changed.rotation[3] = -1.0;
    assert!(!same_pose(changed, Pose::IDENTITY));
}

#[test]
fn donor_recovery_keeps_the_residual_root_and_draw_identity() {
    donor_recovery(false);
}

#[test]
fn retained_donor_rows_yield_to_shared_host_pressure() {
    donor_recovery(true);
}

fn donor_recovery(pressure: bool) {
    use super::super::placement_pages::{publish_test_section, retained_donor_input, schedule};
    use crate::memory::{BackingKind, Consumer, Memory};

    let mut fixture = Fixture::new();
    let space = fixture.source.space().id.clone();
    let packet = fixture.packet(&fixture.bases);
    let plan = PackedForestCoverage::from_packet(packet.clone(), Arc::new(fixture.bases.clone()));
    {
        let mut stream = fixture.app.world_mut().resource_mut::<Stream>();
        stream.static_mesh_batch_deferred = true;
        stream.configure_forest_leaf_batches(&fixture.source, fixture.bases.clone());
    }

    let generation = fixture.stream().resident[&space].root;
    let available = fixture.stream().forest_host_headroom();
    assert!(publish_test_section(
        fixture.app.world_mut(),
        &space,
        fixture.page,
        32,
        Some(plan)
    ));
    let page = fixture.stream().resident[&space]
        .pages
        .as_ref()
        .unwrap()
        .current_forest_page(fixture.page)
        .unwrap();
    assert_eq!(page.draws.index.len(), 1);
    assert_eq!(page.draws.mesh_placements[0].record.id, "uncovered");
    assert!(page.forest_section().is_none());
    let residual = (page.draws.root, page.draws.assets[0].0);

    let (donors, decoded, retained) =
        retained_donor_input(fixture.stream(), &space, fixture.page, generation).unwrap();
    assert_eq!((donors, decoded), (3, 4));
    assert!(retained > 0);
    assert_eq!(
        fixture.stream().forest_host_headroom(),
        available - retained
    );
    assert_eq!(
        retained_donor_input(fixture.stream(), &space, fixture.page, Entity::PLACEHOLDER),
        None
    );

    if pressure {
        let texture = fixture
            .app
            .world()
            .resource::<Memory>()
            .account(Consumer::Texture, BackingKind::Dedicated);
        texture.set_staged_coverage_need(Some((1, available - retained + 1)));
        assert_eq!(texture.host_reclaim_pressure(), 1);
        fixture
            .app
            .world_mut()
            .resource_scope(|world, mut stream: Mut<Stream>| {
                schedule(
                    &mut stream,
                    world.resource::<SceneIndex>(),
                    None,
                    &space,
                    None,
                    None,
                    (None, None),
                    crate::frame_budget::StreamingPhase::Gameplay,
                );
            });
        assert_eq!(
            retained_donor_input(fixture.stream(), &space, fixture.page, generation),
            None
        );
        assert_eq!(texture.host_reclaim_pressure(), 0);
        texture.set_staged_coverage_need(None);
        assert_eq!(fixture.stream().forest_host_headroom(), available);
    }

    assert!(publish_test_section(
        fixture.app.world_mut(),
        &space,
        fixture.page,
        32,
        None
    ));
    let page = fixture.stream().resident[&space]
        .pages
        .as_ref()
        .unwrap()
        .current_forest_page(fixture.page)
        .unwrap();
    assert_eq!((page.draws.root, page.draws.assets[0].0), residual);
    let (donor, _) = page.forest_section().unwrap();
    assert_eq!(donor.index.len(), 3);
    assert_ne!(donor.root, residual.0);
    assert!(
        donor
            .mesh_placements
            .iter()
            .all(|row| row.record.id != "uncovered")
    );
    assert_eq!(
        fixture
            .app
            .world()
            .get::<ChildOf>(donor.root)
            .unwrap()
            .parent(),
        residual.0
    );
    let (donors, decoded, _) =
        retained_donor_input(fixture.stream(), &space, fixture.page, generation).unwrap();
    assert_eq!((donors, decoded), (3, 4));

    let mut proof = fixture
        .stream()
        .begin_packed_forest_stock(
            ForestSourceInput {
                source: &fixture.source,
                authority: AUTHORITY,
                request: REQUEST,
                bases: &fixture.bases,
            },
            packet,
            4,
        )
        .unwrap();
    assert_eq!(
        proof.advance(fixture.stream(), REQUEST, 4).unwrap(),
        ForestSourceStep::Ready
    );
    let report = proof.finish(fixture.stream(), REQUEST).unwrap();
    assert_eq!(report.census.whole_rows, 3);
    assert_eq!(report.census.uncovered_rows, 1);
    assert!(report.partition.is_some());
}
