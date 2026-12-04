use super::*;
use bevy::tasks::{IoTaskPool, TaskPool};
use mundus_world::{Bounds, MeshLod, Pose, SpawnPoint, WorldIndex, WorldRepresentation};

pub(super) fn stream() -> MeshStream {
    stream_with_evidence(None)
}

pub(super) fn edit_mesh_headers(stream: &mut MeshStream, edit: impl FnOnce(&mut Vec<MeshAsset>)) {
    let mut header = stream.index.header().as_ref().clone();
    edit(&mut header.meshes);
    stream.index = Arc::new(stream.index.with_header(Arc::new(header)).unwrap());
}

fn stream_with_evidence(evidence: Option<(&Path, MeshAttachments)>) -> MeshStream {
    let mesh = MeshAsset {
        tangents: false,
        skin: None,
        id: "test".into(),
        key: "test.mesh".into(),
        bounds: Bounds {
            min: [-1.; 3],
            max: [1.; 3],
        },
        lods: [(12, 18, 0.), (8, 12, 0.025), (4, 6, 0.2)]
            .into_iter()
            .map(|(vertices, indices, error)| MeshLod {
                vertices,
                indices,
                error,
            })
            .collect(),
    };
    let index = WorldIndex {
        version: mundus_world::WORLD_INDEX_FORMAT_VERSION,
        record_bases: Vec::new(),
        representation: WorldRepresentation::Cooked,
        id: "world".into(),
        spawn: SpawnPoint {
            space: "room".into(),
            pose: Pose::IDENTITY,
        },
        spaces: vec![],
        portals: vec![],
        textures: vec![],
        meshes: vec![mesh],
    };
    let mut stream = MeshStream::new(
        Arc::new(Vfs::new(vec![])),
        crate::test_content::portal_world(Arc::new(index)),
        Budgets::default(),
        Duration::ZERO,
        evidence,
    )
    .unwrap();
    stream.max_buffer_size = Some(u64::MAX);
    stream.demand.insert(
        0,
        Demand {
            main: Some(0),
            portal: None,
            spatial: false,
            ..default()
        },
    );
    stream
}

fn publish(stream: &mut MeshStream, assets: &mut Assets<Mesh>, level: usize) {
    stream.publish_test_lod(assets, 0, level);
}

#[test]
fn records_lod_override_reaches_ordinary_mesh_and_shadow_classification() {
    use mundus_records::{
        Registry, authoring,
        storage::{AUTHORING_KEY, RecordStore},
    };
    use mundus_vfs::Mount;
    use mundus_world::{
        NativeWorld, WORLD_INDEX_KEY,
        records_native::{self, NativeCatalog},
    };
    use serde_json::{Value, json};

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let assets = Arc::new(Vfs::new(vec![Mount::loose(&source).unwrap()]));
    let canonical =
        Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let root = tempfile::tempdir().unwrap();
    let source = fs::read_to_string(source.join(AUTHORING_KEY)).unwrap();
    let mut document = authoring::parse(&source).unwrap();
    let mut update = |id: &str, value: &dyn Fn(&mut Value)| {
        let key = id.parse().unwrap();
        let row = document
            .records
            .iter_mut()
            .find(|row| row.key == key)
            .unwrap();
        value(row.value.as_mut().unwrap());
    };
    update("mundus.base:0x1", &|value| {
        value["alpha"] = json!({"mode":"mask","cutoff":0.35})
    });
    update("mundus.base:0x10", &|value| {
        value["visual"]["material"] = json!("mundus.base:0x23");
        value["visual"]["tiers"] = json!([{"level": 1, "material": "mundus.base:0x1"}]);
    });
    document
        .records
        .retain(|row| row.schema.as_str() != mundus_game::WEAPON_SCHEMA);
    fs::create_dir(root.path().join("records")).unwrap();
    fs::write(
        root.path().join(AUTHORING_KEY),
        authoring::render(&document),
    )
    .unwrap();
    let mut registry = Registry::default();
    records_native::register(&mut registry).unwrap();
    let records = Vfs::new(vec![Mount::loose(root.path()).unwrap()]);
    let store = RecordStore::open_for_cooking(&records, &registry)
        .unwrap()
        .unwrap();
    let catalog = Arc::new(NativeCatalog::build(&canonical, &store, &assets, None).unwrap());
    let scene = crate::SceneIndex::new(Arc::new(
        NativeWorld::new(canonical.clone(), catalog).unwrap(),
    ));
    let mesh_slot = scene.2.meshes["sculpture"];
    let base_slot = scene.2.bases["sculpture"];

    assert!(Arc::ptr_eq(scene.0.header(), &canonical));
    assert_eq!(scene.0.render_bases()[base_slot].lod_materials.len(), 1);
    let mut meshes =
        MeshStream::for_scene(assets, &scene, default(), Duration::ZERO, None).unwrap();
    assert!(Arc::ptr_eq(&meshes.index, &scene.0));
    assert!(meshes.has_binding_materials(mesh_slot));
    meshes.install_shadow_materials();
    assert_eq!(
        meshes.shadow_materials("sculpture"),
        [
            shadow::TierShadowMaterial::Opaque,
            shadow::TierShadowMaterial::Mask(0),
            shadow::TierShadowMaterial::Opaque
        ]
    );
}

#[test]
fn visible_work_tracks_demand_publication_fallback_and_withdrawal() {
    let mut stream = stream();
    let mut meshes = Assets::default();
    let mut demand = PlacementDemand::default();
    demand.meshes.entry(0).or_default().main = Some(0);
    stream.collect_if_changed(&demand).unwrap();
    assert_eq!(stream.unmatched_visible_slots, BTreeSet::from([0]));

    stream.confirm_test_lod(&mut meshes, 0, 2);
    assert!(stream.unmatched_visible_slots.is_empty());

    demand.aggregate_revision += 1;
    demand.meshes.entry(0).or_default().main = Some(u32::MAX);
    stream.collect_if_changed(&demand).unwrap();
    assert_eq!(stream.unmatched_visible_slots, BTreeSet::from([0]));
    stream.confirm_test_lod(&mut meshes, 0, 0);
    assert!(stream.unmatched_visible_slots.is_empty());

    stream.fall_back(Tier { slot: 0, level: 0 });
    assert_eq!(stream.unmatched_visible_slots, BTreeSet::from([0]));
    stream.confirm_test_lod(&mut meshes, 0, 0);
    demand.aggregate_revision += 1;
    demand.meshes.entry(0).or_default().main = Some(0);
    stream.collect_if_changed(&demand).unwrap();
    stream.reconcile_with_budget(&mut FrameBudget::new(Duration::MAX, Instant::now));
    assert_eq!(stream.selected(0).unwrap().0.level, 2);
    assert!(stream.unmatched_visible_slots.is_empty());

    demand.aggregate_revision += 1;
    demand.meshes.clear();
    stream.collect_if_changed(&demand).unwrap();
    assert_eq!(stream.unmatched_visible_slots, BTreeSet::from([0]));
    stream.reconcile_with_budget(&mut FrameBudget::new(Duration::MAX, Instant::now));
    assert!(stream.live.is_empty());
    assert!(stream.unmatched_visible_slots.is_empty());
}

#[test]
fn binding_wakeups_mark_changed_demand_even_before_backing_changes() {
    let mut stream = stream();
    let mut projected = PlacementDemand::default();
    projected.meshes.entry(0).or_default().main = Some(u32::MAX);
    stream.collect_if_changed(&projected).unwrap();
    assert!(stream.binding_changes().is_empty());

    projected.aggregate_revision += 1;
    projected.spatial_meshes.insert(0);
    stream.collect_if_changed(&projected).unwrap();
    assert_eq!(stream.binding_changes(), &HashSet::from([0]));
    stream.clear_binding_changes();

    projected.aggregate_revision += 1;
    projected.meshes.clear();
    projected.spatial_meshes.clear();
    stream.collect_if_changed(&projected).unwrap();
    assert_eq!(stream.binding_changes(), &HashSet::from([0]));
}

#[test]
fn forest_model_stock_backing_survives_demand_withdrawal_until_invalidation() {
    let mut stream = stream();
    let (_, account) = crate::memory::install(&mut App::new(), Default::default());
    stream.memory = Some(account);
    let mut assets = Assets::default();
    let tier = Tier { slot: 0, level: 1 };
    let revision = stream.forest_model_backing_revision();
    publish(&mut stream, &mut assets, tier.level);
    let mesh = stream.confirmed_asset("test", tier.level).unwrap().id();
    assert_eq!(stream.forest_model_backing_revision(), revision);
    assert!(stream.resident_forest_stock_mesh("test", tier.level, mesh));

    let loaded = stream.live.remove(&tier).unwrap();
    stream.preserve_standby(loaded, "fixture");
    assert!(stream.confirmed_asset("test", tier.level).is_none());
    assert!(stream.resident_forest_stock_mesh("test", tier.level, mesh));
    assert_eq!(stream.forest_model_backing_revision(), revision);

    stream.taint_authored_mesh(mesh);
    assert!(!stream.resident_forest_stock_mesh("test", tier.level, mesh));
    assert_ne!(stream.forest_model_backing_revision(), revision);
}

#[test]
fn forest_model_stock_backing_rejects_tainted_live_and_withdrawn_tiers() {
    let mut stream = stream();
    let mut assets = Assets::default();
    publish(&mut stream, &mut assets, 2);
    publish(&mut stream, &mut assets, 1);
    let revision = stream.forest_model_backing_revision();
    let coarse = stream.confirmed_asset("test", 2).unwrap().id();
    let fine = stream.confirmed_asset("test", 1).unwrap().id();
    stream.taint_authored_mesh(coarse);
    assert!(!stream.resident_forest_stock_mesh("test", 2, coarse));
    assert_ne!(stream.forest_model_backing_revision(), revision);
    let revision = stream.forest_model_backing_revision();

    stream.fall_back(Tier { slot: 0, level: 1 });
    assert!(!stream.resident_forest_stock_mesh("test", 1, fine));
    assert_ne!(stream.forest_model_backing_revision(), revision);
}

#[test]
fn forest_standby_resolves_fine_and_coarse_and_rejects_retired_meshes() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("loose");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("fixture"), b"fixture").unwrap();
    let pack = root.path().join("pack");
    let loose = Vfs::new(vec![mundus_vfs::Mount::loose(&source).unwrap()]);
    mundus_vfs::publish(&loose, &pack).unwrap();
    let packed = Arc::new(Vfs::new(vec![mundus_vfs::Mount::packed(&pack).unwrap()]));
    let mut stream = stream();
    stream.vfs = packed.clone();
    let mut assets = Assets::default();
    publish(&mut stream, &mut assets, 2);
    publish(&mut stream, &mut assets, 1);
    let fine = stream.handle("test", 1).unwrap();
    let coarse = stream.handle("test", 2).unwrap();
    assert_eq!(stream.authored_stock_index_floors()[&fine], 6);
    let stock_revision = stream.authored_stock_revision();
    for (level, id) in [(1, fine), (2, coarse)] {
        let (bound_level, handle, bytes) =
            stream.confirmed_forest_source_mesh(&packed, 0, id).unwrap();
        assert_eq!(
            (bound_level, handle.id(), bytes),
            (level, id, stream.mesh_range(Tier { slot: 0, level }).bytes,)
        );
    }
    let another_cut = Arc::new(Vfs::new(vec![mundus_vfs::Mount::packed(&pack).unwrap()]));
    assert!(
        stream
            .confirmed_forest_source_mesh(&another_cut, 0, fine)
            .is_none()
    );
    let handle = stream.confirmed_asset("test", 1).unwrap().clone();
    stream.fall_back(Tier { slot: 0, level: 1 });
    assert!(
        stream
            .confirmed_forest_source_mesh(&packed, 0, fine)
            .is_none()
    );
    assert_eq!(handle.id(), fine);
    stream.taint_authored_mesh(coarse);
    assert_ne!(stream.authored_stock_revision(), stock_revision);
    assert!(!stream.authored_stock_index_floors().contains_key(&coarse));
    assert!(
        stream
            .confirmed_forest_source_mesh(&packed, 0, coarse)
            .is_none()
    );
}

#[test]
fn reflected_lod_uses_current_leases_and_its_own_projected_error() {
    let mut stream = stream();
    stream.demand.get_mut(&0).unwrap().spatial = true;
    let mut assets = Assets::default();
    let [coarse, middle, fine] =
        [2, 1, 0].map(|level| stream.confirm_test_lod(&mut assets, 0, level));
    stream.planar_sources = Some([fine, middle, coarse].into());

    let choose = |stream: &MeshStream, source, scale| {
        stream.planar_lod_choice(0, stream.planar_lod_leases(0), source, scale)
    };
    assert_eq!(choose(&stream, fine, 4.), Some((0, 2, coarse)));
    assert_eq!(choose(&stream, middle, 4.8), Some((1, 2, coarse)));
    assert_eq!(choose(&stream, fine, 10.), Some((0, 1, middle)));
    assert_eq!(choose(&stream, coarse, 10.), Some((2, 1, middle)));
    assert_eq!(choose(&stream, coarse, 80.), Some((2, 0, fine)));
    assert_eq!(choose(&stream, middle, 10.), None);
    assert_eq!(choose(&stream, coarse, f64::NAN), None);

    stream.taint_authored_mesh(fine);
    // No ready tier meets the near target. Use the finest current tier rather
    // than inheriting the coarse base assignment or waiting on another upload.
    assert_eq!(choose(&stream, coarse, 80.), Some((2, 1, middle)));
    assert_eq!(choose(&stream, fine, 4.), None);
    stream.planar_sources.as_mut().unwrap().remove(&middle);
    assert_eq!(choose(&stream, coarse, 80.), None);
}

#[test]
fn dormant_mesh_edit_taints_the_generation_until_it_is_replaced() {
    let mut app = App::new();
    let mut meshes = stream();
    let mut assets = Assets::default();
    publish(&mut meshes, &mut assets, 2);
    let old = meshes.selected(0).unwrap().1.id();
    app.insert_resource(meshes)
        .add_message::<AssetEvent<Mesh>>()
        .add_systems(Update, track_authored_mesh_changes);
    assert!(
        !app.world()
            .resource::<MeshStream>()
            .shadow_mesh_bytes_tainted(0)
    );

    // No scene or render sub-app is using the mesh at the time of the edit.
    app.world_mut()
        .write_message(AssetEvent::Modified { id: old });
    app.update();
    app.world_mut().write_message(AssetEvent::Added { id: old });
    app.update();
    let mut meshes = app.world_mut().resource_mut::<MeshStream>();
    assert!(meshes.shadow_mesh_bytes_tainted(0));
    publish(&mut meshes, &mut assets, 2);
    assert_ne!(meshes.selected(0).unwrap().1.id(), old);
    assert!(!meshes.shadow_mesh_bytes_tainted(0));
}

#[test]
fn live_position_edit_withdraws_directional_lod_pairs_until_replacement() {
    for edited_level in [0, 2] {
        let mut app = App::new();
        let mut meshes = stream();
        let mut assets = Assets::default();
        publish(&mut meshes, &mut assets, 0);
        publish(&mut meshes, &mut assets, 2);
        let coarse = meshes.handle("test", 2).unwrap();
        let fine = meshes.handle("test", 0).unwrap();
        assert_eq!(
            meshes.rigid_shadow_levels("test"),
            Some([Some((coarse, 0.2)), Some((fine, 0.)), None, None])
        );
        let edited = meshes.handle("test", edited_level).unwrap();
        app.insert_resource(meshes)
            .add_message::<AssetEvent<Mesh>>();
        install_authored_mesh_tracking(&mut app);

        {
            let mut mesh = assets.get_mut(edited).unwrap();
            let Some(bevy::mesh::VertexAttributeValues::Float32x3(positions)) =
                mesh.attribute_mut(Mesh::ATTRIBUTE_POSITION)
            else {
                panic!("cube fixture has float32 positions");
            };
            positions[0][0] += 4.;
        }
        app.world_mut()
            .write_message(AssetEvent::Modified { id: edited });
        app.update();

        let mut meshes = app.world_mut().resource_mut::<MeshStream>();
        assert!(meshes.rigid_shadow_levels("test").is_none());
        assert_eq!(meshes.selected(0).unwrap().1.id(), fine);
        let mut resident = Vec::new();
        assert_eq!(
            meshes.resident_shadow_levels("test", &mut resident),
            Some(0)
        );
        assert!(resident.is_empty());

        publish(&mut meshes, &mut assets, edited_level);
        let replacement = meshes.handle("test", edited_level).unwrap();
        assert_ne!(replacement, edited);
        let levels = meshes.rigid_shadow_levels("test").unwrap();
        assert!(levels.iter().flatten().any(|(id, _)| *id == replacement));
        assert!(levels.iter().flatten().all(|(id, _)| *id != edited));
    }
}

#[test]
fn far_opaque_family_requires_current_vfs_tiers_and_withdraws_on_a_mesh_edit() {
    let mut meshes = stream();
    let mut assets = Assets::default();
    meshes.enable_compact_shadow_sources();
    for level in [0, 1, 2] {
        publish(&mut meshes, &mut assets, level);
    }
    // Only two of these resident handles have the normal decode's source authority.
    for level in [0, 2] {
        let loaded = &meshes.live[&Tier { slot: 0, level }];
        meshes.record_compact_shadow_source(
            loaded.mesh.id(),
            loaded.allocation,
            compact_shadow_sources::StockBytes::PinnedCatalog,
        );
    }
    let coarse = meshes.handle("test", 2).unwrap();
    let fine = meshes.handle("test", 0).unwrap();
    let mut families = Vec::new();
    meshes.opaque_shadow_families(&mut families, true);
    let certified = families[0]
        .iter()
        .map(|tier| (tier.level, tier.mesh, tier.error))
        .collect::<Vec<_>>();
    assert_eq!(certified, [(2, Some(coarse), 0.2), (0, Some(fine), 0.)]);

    let evicted = meshes.live.remove(&Tier { slot: 0, level: 2 }).unwrap();
    meshes.retire(evicted, "test");
    meshes.opaque_shadow_families(&mut families, false);
    assert_eq!(families[0].len(), 3);
    assert_eq!(families[0][0].mesh, None);
    assert_eq!(families[0].last().unwrap().mesh, Some(fine));

    meshes.taint_authored_mesh(fine);
    for compact_sources_only in [true, false] {
        meshes.opaque_shadow_families(&mut families, compact_sources_only);
        assert!(families.is_empty());
    }
}

impl MeshStream {
    pub(super) fn only_job(&self) -> Option<&Job> {
        assert!(self.jobs.len() <= 1);
        self.jobs.values().next()
    }

    pub(super) fn only_job_mut(&mut self) -> Option<&mut Job> {
        assert!(self.jobs.len() <= 1);
        self.jobs.values_mut().next()
    }

    pub(super) fn has_jobs(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub(super) fn poll(
        &mut self,
        meshes: &mut Assets<Mesh>,
        inverse_bindposes: &mut Assets<SkinnedMeshInverseBindposes>,
    ) -> io::Result<()> {
        self.poll_with_budget(
            meshes,
            inverse_bindposes,
            &mut FrameBudget::new(Duration::MAX, Instant::now),
            None,
            None,
        )
    }

    fn poll_started_coverage(
        &mut self,
        generation: u64,
        meshes: &mut Assets<Mesh>,
        inverse_bindposes: &mut Assets<SkinnedMeshInverseBindposes>,
    ) -> io::Result<()> {
        self.poll_with_budget(
            meshes,
            inverse_bindposes,
            &mut FrameBudget::new(Duration::MAX, Instant::now),
            None,
            Some(generation),
        )
    }

    fn refresh_fixture_visible_work(&mut self) {
        // Older fixtures set the demand map or seed live tiers directly.
        let slots: BTreeSet<_> = self
            .demand
            .keys()
            .copied()
            .chain(self.live.keys().map(|tier| tier.slot))
            .chain(self.unmatched_visible_slots.iter().copied())
            .collect();
        for slot in slots {
            self.refresh_visible_work(slot);
        }
    }

    pub(super) fn reconcile(&mut self) {
        self.refresh_fixture_visible_work();
        self.reconcile_with_budget(&mut FrameBudget::new(Duration::MAX, Instant::now));
    }

    pub(super) fn schedule(&mut self) {
        self.refresh_fixture_visible_work();
        self.schedule_with_budget(&mut FrameBudget::new(Duration::MAX, Instant::now));
    }

    pub(crate) fn update_test_demand(&mut self, projected: &PlacementDemand) {
        self.collect(projected, None).unwrap();
        self.reconcile();
    }

    /// Supply the render acknowledgement without starting a GPU device; use
    /// the production upload-completion path to hand off the allocation.
    pub(crate) fn confirm_test_lod(
        &mut self,
        assets: &mut Assets<Mesh>,
        slot: usize,
        level: usize,
    ) -> AssetId<Mesh> {
        let tier = Tier { slot, level };
        self.generation += 1;
        let mesh = assets.add(Mesh::from(Cuboid::default()));
        let id = mesh.id();
        self.jobs.insert(
            tier,
            Job {
                admission_priority: ManagedMeshPriority::Ordinary,
                allocation: Reservation {
                    tier,
                    generation: self.generation,
                    origin: shadow::Owner::Visible,
                    owner: shadow::Owner::Visible,
                    bytes: self.mesh_range(tier).bytes,
                    authored_bytes_current: true,
                },
                wanted: self.demand[&slot].level(),
                stale: false,
                discard_for_backing: false,
                host_retained_bytes: 0,
                stage: Stage::Uploading {
                    mesh,
                    skin: None,
                    state: UploadState::Ready,
                },
            },
        );
        self.poll(assets, &mut Assets::default()).unwrap();
        id
    }

    pub(crate) fn request_test_coarse_at_capacity(&mut self, slot: usize) {
        self.budgets.gpu_bytes = self.reserved();
        self.max_buffer_size = Some(u64::MAX);
        self.demand.insert(
            slot,
            Demand {
                main: Some(self.coarse(slot)),
                ..default()
            },
        );
        self.schedule();
    }

    pub(crate) fn set_test_skin(&mut self, slot: usize, level: usize, skin: PreparedSkin) {
        self.live.get_mut(&Tier { slot, level }).unwrap().skin = Some(skin);
    }

    pub(crate) fn publish_test_lod(
        &mut self,
        assets: &mut Assets<Mesh>,
        slot: usize,
        level: usize,
    ) {
        let tier = Tier { slot, level };
        self.binding_changes.insert(slot);
        let bytes = self.mesh_range(tier).bytes;
        let mesh = assets.add(Mesh::from(Cuboid::default()));
        self.live.insert(
            tier,
            Loaded {
                allocation: Reservation {
                    tier,
                    generation: level as u64 + 1,
                    origin: shadow::Owner::Visible,
                    owner: shadow::Owner::Visible,
                    bytes,
                    authored_bytes_current: true,
                },
                mesh,
                skin: None,
            },
        );
    }

    pub(crate) fn retire_test_lod(&mut self, slot: usize, level: usize) {
        let loaded = self.live.remove(&Tier { slot, level }).unwrap();
        self.retire(loaded, "retire_test");
    }
}

#[test]
fn startup_requires_main_lod_and_every_physical_binding_to_its_gpu_handle() {
    let mut stream = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut stream, &mut assets, 2);
    let coarse = Some(stream.selected(0).unwrap().1.id());
    stream.hold(Tier { slot: 0, level: 0 });
    let direct = |id| (id, StartupMeshSelection::Shared);
    let spatial = |pixels, mesh| {
        (
            mesh,
            StartupMeshSelection::Spatial {
                pixels,
                visible: true,
                shadows: false,
            },
        )
    };
    let held = stream.startup_slot(0, coarse, [direct(coarse)].into_iter());
    assert_eq!(
        (held.required, held.selected, held.held_lod),
        (Some(0), Some(2), Some(0))
    );
    assert!(!held.ready());

    publish(&mut stream, &mut assets, 0);
    let fine = Some(stream.selected(0).unwrap().1.id());
    assert!(
        !stream
            .startup_slot(0, coarse, [direct(fine)].into_iter())
            .ready()
    );
    let mixed = stream.startup_slot(0, fine, [fine, coarse, None].map(direct).into_iter());
    assert_eq!((mixed.confirmed_draws, mixed.draws), (1, 3));
    assert!(!mixed.ready());
    let split = stream.startup_slot(
        0,
        fine,
        [spatial(120, fine), spatial(2, coarse)].into_iter(),
    );
    assert!(split.ready());
    assert_eq!(split.confirmed_draws_by_lod, [(0, 1), (2, 1)].into());
    assert!(
        !stream
            .startup_slot(0, fine, [spatial(2, fine)].into_iter())
            .ready()
    );
    stream.demand.get_mut(&0).unwrap().main = Some(1);
    assert!(
        stream
            .startup_slot(0, fine, [direct(fine); 2].into_iter())
            .ready()
    );
    assert!(!stream.startup_slot(0, fine, std::iter::empty()).ready());
    stream.demand.get_mut(&0).unwrap().main = None;
    assert!(
        !stream
            .startup_slot(0, fine, [direct(fine)].into_iter())
            .ready()
    );
}

#[test]
fn startup_accepts_valid_stock_with_a_separate_color_tier() {
    let mut stream = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut stream, &mut assets, 2);
    let coarse = stream.selected(0).unwrap().1.id();
    publish(&mut stream, &mut assets, 0);
    let fine = stream.selected(0).unwrap().1.id();
    let split = |stock, color| {
        (
            stock,
            StartupMeshSelection::Separate {
                color,
                material_lods: true,
            },
        )
    };
    let ready = stream.startup_slot(0, Some(fine), [split(Some(coarse), Some(fine))].into_iter());
    assert!(ready.ready());
    assert_eq!(ready.confirmed_draws_by_lod, [(0, 1)].into());
    assert!(stream.startup_material_color_satisfies(0, Some(fine), 0));
    assert!(!stream.startup_material_color_satisfies(0, Some(coarse), 0));
    assert!(stream.startup_material_color_satisfies(0, Some(coarse), 2));
    for (stock, color) in [(None, Some(fine)), (Some(coarse), Some(AssetId::default()))] {
        assert!(
            !stream
                .startup_slot(0, Some(fine), [split(stock, color)].into_iter())
                .ready()
        );
    }
}

#[test]
fn group_trace_counts_bindings_without_visiting_members_and_detail_keeps_their_poses() {
    let temp = tempfile::tempdir().unwrap();
    let p = mundus_world::Placement {
        id: "west".into(),
        base: "stone".into(),
        pose: Pose::IDENTITY,
        origin: None,
        marker: None,
    };
    let mut q = p.clone();
    q.id = "east".into();
    q.pose.translation = [1., 2., 3.];
    for mode in [
        None,
        Some(MeshAttachments::Summary),
        Some(MeshAttachments::Placements),
    ] {
        let directory = temp.path().join(format!("{mode:?}"));
        let mut s = stream_with_evidence(mode.map(|v| (directory.as_path(), v)));
        let mut assets = Assets::<Mesh>::default();
        publish(&mut s, &mut assets, 0);
        let (tier, handle) = s.selected(0).unwrap();
        let mesh = handle_text(handle.id());
        let material = AssetId::<StandardMaterial>::default();
        let visited = std::cell::Cell::new(0);
        s.attachments(
            tier,
            "outdoor",
            &mut None,
            [&p, &q].into_iter().map(|p| {
                visited.set(visited.get() + 1);
                (p, material)
            }),
        );
        s.note("gpu_release", tier, None, None, 0, None);
        s.flush().unwrap();
        let path = directory.join("meshes.csv");
        assert_eq!(
            visited.get(),
            if mode == Some(MeshAttachments::Placements) {
                2
            } else {
                0
            }
        );
        let Some(mode) = mode else {
            assert!(!path.exists());
            continue;
        };
        let csv = fs::read_to_string(path).unwrap();
        let lines: Vec<_> = csv
            .lines()
            .map(|r| r.split(',').collect::<Vec<_>>())
            .collect();
        assert_eq!(lines[0][27], "instances");
        assert!(lines.iter().all(|row| row.len() == 31));
        let last = lines.last().unwrap();
        assert_eq!(last[1], "gpu_release");
        assert!(last[16..28].iter().all(|field| field.is_empty()));
        for row in &lines[1..lines.len() - 1] {
            assert_eq!(
                (row[2], row[3], row[6], row[15], row[16]),
                ("test", "1", "0", mesh.as_str(), "outdoor")
            );
            assert_eq!(row[12], last[12]);
            assert_eq!(row[30], last[30]);
        }
        match mode {
            MeshAttachments::Summary => {
                assert_eq!(lines.len(), 3);
                assert_eq!((lines[1][1], lines[1][27]), ("attach_group", "2"));
                assert!(lines[1][17..27].iter().all(|field| field.is_empty()));
            }
            MeshAttachments::Placements => {
                assert_eq!(lines.len(), 4);
                let mat = handle_text(material);
                for (row, id, translation) in [
                    (&lines[1], "west", ["0", "0", "0"]),
                    (&lines[2], "east", ["1", "2", "3"]),
                ] {
                    assert_eq!(
                        (row[1], row[17], row[18], row[19]),
                        ("attach", id, "stone", mat.as_str())
                    );
                    assert_eq!(&row[20..23], &translation);
                    assert_eq!(&row[23..28], &["0", "0", "0", "1", "1"]);
                    assert_eq!(&row[28..], &["visible", "visible", "0"]);
                }
            }
        }
    }
}

#[test]
fn exact_and_intermediate_ready_swaps_share_time_and_resume_with_the_same_handles() {
    let mut s = stream();
    let mut meshes = Assets::default();
    let mut middle = Vec::new();
    for slot in 0..4 {
        if slot != 0 {
            let mut asset = s.index.meshes[0].clone();
            asset.id = format!("mesh-{slot}");
            edit_mesh_headers(&mut s, |meshes| meshes.push(asset));
        }
        s.demand.insert(
            slot,
            Demand {
                main: Some(1),
                spatial: true,
                ..default()
            },
        );
        s.confirm_test_lod(&mut meshes, slot, 2);
        middle.push(s.confirm_test_lod(&mut meshes, slot, 1));
        s.demand.get_mut(&slot).unwrap().main = Some(2);
    }
    s.reconcile();
    let reserved = s.reserved();
    let generation = s.generation;
    // Slot 0 is an exact reversal. Slots 1–3 can improve to the retained
    // intermediate without a read even though LOD0 exceeds the read budget.
    s.budgets.read_bytes = 0;
    for (&slot, d) in &mut s.demand {
        d.main = Some(usize::from(slot == 0));
        s.retained_dirty.insert(slot);
    }
    s.refresh_fixture_visible_work();
    for advanced in [2, 4] {
        let mut now = Instant::now();
        let mut budget = FrameBudget::new(Duration::from_micros(1_000), || {
            now += Duration::from_micros(600);
            now
        });
        s.reconcile_with_budget(&mut budget);
        s.schedule_with_budget(&mut budget);
        assert_eq!(budget.completed, 2);
        for (slot, &id) in middle.iter().enumerate() {
            assert_eq!(s.selected(slot).unwrap().1.id() == id, slot < advanced);
        }
        assert_eq!(s.settled(), advanced == 4);
        assert!(s.jobs.is_empty() && s.retired.is_empty());
        assert_eq!((s.reserved(), s.generation), (reserved, generation));
    }
}

#[test]
fn deferred_exact_swaps_leave_free_capacity_available_to_cold_coarse() {
    IoTaskPool::get_or_init(TaskPool::default);
    let mut s = stream();
    let mut meshes = Assets::default();
    for slot in 0..3 {
        if slot != 0 {
            let asset = s.index.meshes[0].clone();
            edit_mesh_headers(&mut s, |meshes| meshes.push(asset));
        }
        s.demand.insert(
            slot,
            Demand {
                main: Some(2),
                spatial: true,
                ..default()
            },
        );
        if slot != 2 {
            s.confirm_test_lod(&mut meshes, slot, 2);
            s.confirm_test_lod(&mut meshes, slot, 1);
        }
    }
    s.reconcile();
    for slot in 0..2 {
        s.demand.get_mut(&slot).unwrap().main = Some(1);
        s.retained_dirty.insert(slot);
    }
    s.refresh_fixture_visible_work();
    let mut now = Instant::now();
    let mut budget = FrameBudget::new(Duration::from_micros(1), || {
        now += Duration::from_micros(2);
        now
    });
    s.reconcile_with_budget(&mut budget);
    assert!(s.ready_deferred);
    s.schedule_with_budget(&mut budget);
    let cold = s.only_job().unwrap().allocation.tier;
    assert_eq!((cold.slot, cold.level), (2, 2));
}

#[test]
fn warm_detail_reversal_reuses_handles_and_selects_all_three_spatial_tiers() {
    let mut s = stream();
    let mut assets = Assets::default();
    s.demand.get_mut(&0).unwrap().spatial = true;
    let coarse = s.confirm_test_lod(&mut assets, 0, 2);
    let fine = s.confirm_test_lod(&mut assets, 0, 0);
    s.demand.get_mut(&0).unwrap().main = Some(1);
    let middle = s.confirm_test_lod(&mut assets, 0, 1);
    assert_eq!(s.selected(0).unwrap().1.id(), middle);
    assert_eq!(
        s.spatial_lods(0).handles(),
        [Some(coarse), Some(middle), None]
    );
    assert_eq!(s.handle("test", 0), Some(fine));
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), middle);
    let charge = s.reserved();
    s.demand.get_mut(&0).unwrap().main = Some(0);
    s.retained_dirty.insert(0);
    s.reconcile();
    s.schedule();
    assert!(s.settled() && s.jobs.is_empty());
    assert_eq!(s.generation, 3);
    assert_eq!(s.selected(0).unwrap().1.id(), fine);
    assert_eq!(
        s.spatial_lods(0).handles(),
        [Some(coarse), Some(middle), Some(fine)]
    );
    for (px, expected) in [(500, fine), (50, middle), (3, coarse)] {
        assert_eq!(s.selected_for_draw(0, Some(px)).unwrap().1.id(), expected);
    }
    assert_eq!(s.selected(0).unwrap().1.id(), fine);
    assert_eq!(s.reserved(), charge);
    s.demand.clear();
    s.retained_dirty.insert(0);
    s.reconcile();
    assert!(s.retained.is_empty() && s.live.is_empty());
    assert!(!s.released("test") && s.handle("test", 1).is_none());
    assert_eq!(s.reserved(), charge);
    s.retired.clear();
    assert!(s.released("test"));
}

#[test]
fn culled_then_far_batch_keeps_finer_detail_warm_until_exact_demand_returns() {
    let mut s = stream();
    let mut assets = Assets::default();
    s.demand.get_mut(&0).unwrap().spatial = true;
    let coarse = s.confirm_test_lod(&mut assets, 0, 2);
    let fine = s.confirm_test_lod(&mut assets, 0, 0);
    // The conservative batch projection still scores 500 pixels, even when
    // the exact placement query reports nothing visible and later LOD1.
    s.demand.get_mut(&0).unwrap().main = Some(2);
    s.reconcile();
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), coarse);
    let choices = s.spatial_lods(0);
    assert_eq!(choices.retained_handle(), Some(fine));
    // Camera turns retain a valid hidden binding without changing what a
    // visible draw or a clearly coarse stock caster selects.
    for (visible, shadows, expected) in [
        (false, false, fine),
        (false, true, coarse),
        (true, false, coarse),
    ] {
        assert_eq!(
            choices.for_draw(0, visible, shadows, Some(fine)).unwrap().1,
            expected,
        );
    }
    assert_eq!(
        choices.for_draw(500, false, true, Some(fine)).unwrap().1,
        fine
    );
    assert_eq!(choices.for_draw(500, false, false, None).unwrap().1, coarse);
    s.demand.get_mut(&0).unwrap().main = Some(1);
    let middle = s.confirm_test_lod(&mut assets, 0, 1);
    assert_eq!(s.handle("test", 0), Some(fine));
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), middle);
    assert!(
        !s.startup_slot(
            0,
            Some(middle),
            [(
                Some(fine),
                StartupMeshSelection::Spatial {
                    pixels: 500,
                    visible: true,
                    shadows: true,
                }
            )]
            .into_iter(),
        )
        .ready()
    );
    s.demand.get_mut(&0).unwrap().main = Some(0);
    s.retained_dirty.insert(0);
    s.reconcile();
    s.schedule();
    assert!(s.settled());
    assert_eq!(s.generation, 3);
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), fine);
    assert_eq!(s.selected_for_draw(0, Some(50)).unwrap().1.id(), middle);
}

#[test]
fn cold_coarse_and_other_active_detail_preempt_standby_with_deferred_gpu_release() {
    IoTaskPool::get_or_init(TaskPool::default);
    for cold in [true, false] {
        let mut s = stream();
        let mut second = s.index.meshes[0].clone();
        second.id = "second".into();
        edit_mesh_headers(&mut s, |meshes| meshes.push(second));
        let mut meshes = Assets::default();
        s.demand.get_mut(&0).unwrap().spatial = true;
        s.confirm_test_lod(&mut meshes, 0, 2);
        let retained = s.confirm_test_lod(&mut meshes, 0, 0);
        s.demand.get_mut(&0).unwrap().main = Some(1);
        let active = s.confirm_test_lod(&mut meshes, 0, 1);
        let level = if cold { 2 } else { 0 };
        s.demand.insert(
            1,
            Demand {
                main: Some(level),
                ..default()
            },
        );
        if !cold {
            s.confirm_test_lod(&mut meshes, 1, 2);
        }
        let charge = s.reserved();
        s.budgets.gpu_bytes = charge;
        s.schedule();
        assert_eq!(s.retired[0].1, retained);
        assert_eq!(s.selected(0).unwrap().1.id(), active);
        assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), active);
        assert_eq!(s.spatial_lods(0).retained_handle(), None);
        assert_ne!(
            s.spatial_lods(0)
                .for_draw(500, false, false, Some(retained))
                .unwrap()
                .1,
            retained,
        );
        assert_eq!(s.retained_bytes, 0);
        assert_eq!(s.reserved(), charge);
        s.schedule();
        assert!(s.jobs.is_empty());
        s.retired.clear();
        s.schedule();
        assert_eq!(s.only_job().unwrap().allocation.tier.level, level);
        assert!(s.reserved() <= charge);
    }
}

#[test]
fn retained_details_share_headroom_and_removed_spatial_groups_park_their_tier() {
    let (_, account) = crate::memory::install(&mut App::new(), crate::memory::Settings::default());
    let mut s = stream().with_memory(account.clone());
    let mut second = s.index.meshes[0].clone();
    second.id = "second".into();
    edit_mesh_headers(&mut s, |meshes| meshes.push(second));
    let mut meshes = Assets::default();
    let bytes = s.mesh_range(Tier { slot: 0, level: 0 }).bytes;
    let mut handles = Vec::new();
    for slot in 0..2 {
        s.demand.insert(
            slot,
            Demand {
                main: Some(0),
                spatial: true,
                ..default()
            },
        );
        s.confirm_test_lod(&mut meshes, slot, 2);
        handles.push(s.confirm_test_lod(&mut meshes, slot, 0));
        s.demand.get_mut(&slot).unwrap().main = Some(1);
        s.confirm_test_lod(&mut meshes, slot, 1);
        assert_eq!(s.retained_bytes, (slot as u64 + 1) * bytes);
    }
    for detail in s.retained.values() {
        let r = detail.loaded.allocation;
        let mut lease = account.reserve(r.bytes).unwrap();
        lease.confirm();
        s.memory_leases.insert(r.generation, lease);
    }
    assert!(s.retired.is_empty());
    let free = account.coverage_free();
    let charge = s.reserved();
    let mut projected = PlacementDemand::default();
    projected.spatial_meshes.insert(0);
    for slot in 0..2 {
        projected.meshes.entry(slot).or_default().main = Some(50);
    }
    s.update_test_demand(&projected);
    assert_eq!(s.retained_bytes, bytes);
    assert_eq!(
        s.standby.handle(Tier { slot: 1, level: 0 }),
        Some(handles[1])
    );
    assert_eq!(s.reserved(), charge);
    assert_eq!(account.coverage_free(), free);
    assert_eq!(s.selected(1).unwrap().0.level, 1);
}

#[test]
fn direct_only_previous_detail_never_becomes_a_spatial_candidate() {
    let mut s = stream();
    let mut meshes = Assets::default();
    s.confirm_test_lod(&mut meshes, 0, 2);
    let old = s.confirm_test_lod(&mut meshes, 0, 0);
    s.demand.get_mut(&0).unwrap().main = Some(1);
    s.confirm_test_lod(&mut meshes, 0, 1);
    assert_eq!(s.retired[0].1, old);
    assert!(s.retained.is_empty());
}

#[test]
fn pinned_coarse_covers_tight_detail_downgrade_until_render_release() {
    let mut s = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut s, &mut assets, 2);
    let coarse = s.handle("test", 2).unwrap();
    publish(&mut s, &mut assets, 0);
    s.budgets.gpu_bytes = s.reserved();
    s.demand.get_mut(&0).unwrap().main = Some(1);
    s.schedule();
    assert_eq!(s.draw_level("test", None), Some(2));
    assert_eq!(s.handle("test", 2), Some(coarse));
    assert_eq!(s.retired.len(), 1);
    assert_eq!(s.reserved(), s.budgets.gpu_bytes);
    s.schedule();
    assert!(s.jobs.is_empty());
    s.retired.clear(); // RenderMesh and both allocator slices have disappeared.
    IoTaskPool::get_or_init(TaskPool::default);
    s.schedule();
    assert_eq!(s.only_job().unwrap().allocation.tier.level, 1);
    assert!(s.reserved() <= s.budgets.gpu_bytes);
}

fn mount_test_tier(s: &mut MeshStream, tier: Tier, read: &MeshRange) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let asset = s.asset(tier.slot);
    let mut data = vec![0u8; read.resource_len as usize];
    for i in 0..asset.lods[tier.level].vertices as usize {
        let offset = read.range.start as usize + i * 32 + 16;
        data[offset..offset + 4].copy_from_slice(&1f32.to_le_bytes());
    }
    fs::write(temp.path().join(&asset.key), data).unwrap();
    s.vfs = Arc::new(Vfs::new(vec![
        mundus_vfs::Mount::loose(temp.path()).unwrap(),
    ]));
    temp
}

#[test]
fn cold_coverage_uses_spare_headroom_while_an_unrelated_mesh_retires() {
    IoTaskPool::get_or_init(TaskPool::default);
    let limit = 1024;
    let (_, account) = crate::memory::install(
        &mut App::new(),
        crate::memory::Settings {
            streaming_limit_bytes: NonZeroU64::new(limit),
            ..Default::default()
        },
    );
    let mut s = stream().with_memory(account.clone());
    let mut assets = Assets::default();
    let coarse = s.confirm_test_lod(&mut assets, 0, 2);
    let fine = s.confirm_test_lod(&mut assets, 0, 0);
    let detail = Tier { slot: 0, level: 0 };
    let allocation = s.live[&detail].allocation;
    let mut lease = account.reserve_staged(allocation.bytes, 0, 0).unwrap();
    lease.confirm();
    s.memory_leases.insert(allocation.generation, lease);
    s.fall_back(detail);

    let mut asset = s.index.meshes[0].clone();
    asset.id = "cold".into();
    edit_mesh_headers(&mut s, |meshes| meshes.push(asset));
    s.demand.insert(
        1,
        Demand {
            main: Some(2),
            ..default()
        },
    );
    let cold = Tier { slot: 1, level: 2 };
    let read = s.mesh_range(cold);
    let _payload = mount_test_tier(&mut s, cold, &read);
    let previous_generation = s.generation;
    s.schedule();

    assert_eq!(s.ordered_jobs().next(), Some(cold));
    let job = &s.jobs[&cold];
    assert_eq!(job.allocation.tier, cold);
    assert_eq!(job.admission_priority, ManagedMeshPriority::Coverage);
    assert_eq!(s.selected(0).unwrap().1.id(), coarse);
    assert_eq!(s.retired.len(), 1);
    assert_eq!(s.retired[0].1, fine);
    assert!(s.memory_leases.contains_key(&allocation.generation));
    let pending: u64 = s.jobs.values().map(|job| job.allocation.bytes).sum();
    assert!(s.jobs.values().all(|job| {
        s.memory_leases.contains_key(&job.allocation.generation)
            && (job.allocation.tier == cold
                || job.admission_priority == ManagedMeshPriority::Ordinary)
    }));
    assert_eq!(account.coverage_free(), limit - allocation.bytes - pending);

    let generation = s.generation;
    let mut inverse_bindposes = Assets::default();
    s.poll_started_coverage(generation, &mut assets, &mut inverse_bindposes)
        .unwrap();
    assert!(matches!(s.jobs[&cold].stage, Stage::Reading(_)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(s.jobs[&cold].stage, Stage::Reading(_)) {
        assert!(Instant::now() < deadline);
        s.poll_started_coverage(previous_generation, &mut assets, &mut inverse_bindposes)
            .unwrap();
        std::thread::yield_now();
    }
    assert!(matches!(
        s.jobs[&cold].stage,
        Stage::Uploading {
            state: UploadState::Waiting,
            ..
        }
    ));
}

#[test]
fn distinct_coverage_jobs_stage_together_and_publish_out_of_order() {
    IoTaskPool::get_or_init(TaskPool::default);
    let mut stream =
        stream().with_memory(crate::memory::install(&mut App::new(), Default::default()).1);
    let mut meshes = Assets::default();
    let mut skins = Assets::default();

    let mut second = stream.index.meshes[0].clone();
    second.id = "second".to_owned();
    edit_mesh_headers(&mut stream, |meshes| meshes.push(second));
    stream.demand.insert(1, stream.demand[&0]);
    let first = Tier { slot: 0, level: 2 };
    let second = Tier { slot: 1, level: 2 };
    let read = stream.mesh_range(first);
    let _payload = mount_test_tier(&mut stream, first, &read);
    stream.schedule();
    assert_eq!(stream.ordered_jobs().collect::<Vec<_>>(), [first, second]);
    assert_eq!(stream.memory_leases.len(), 2);
    for job in stream.jobs.values() {
        assert_eq!(job.admission_priority, ManagedMeshPriority::Coverage);
        assert!(matches!(job.stage, Stage::Reading(_)));
    }
    stream.schedule();
    assert_eq!(stream.jobs.len(), 2);
    assert_eq!(stream.generation, 2);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline);
        stream.poll(&mut meshes, &mut skins).unwrap();
        if stream.jobs.values().all(|job| {
            matches!(
                job.stage,
                Stage::Uploading {
                    state: UploadState::Waiting,
                    ..
                }
            )
        }) {
            break;
        }
        std::thread::yield_now();
    }

    let Stage::Uploading { mesh, state, .. } = &mut stream.jobs.get_mut(&second).unwrap().stage
    else {
        unreachable!()
    };
    let second_id = mesh.id();
    *state = UploadState::Ready;
    stream.poll(&mut meshes, &mut skins).unwrap();
    assert!(stream.active(first.slot).is_none());
    assert_eq!(stream.active(second.slot).unwrap().mesh.id(), second_id);
    assert!(stream.jobs.contains_key(&first));
}

#[test]
fn ready_publications_share_the_frame_budget_and_keep_priority() {
    let mut stream = stream();
    let mut meshes = Assets::default();
    let mut skins = Assets::default();
    let mut second = stream.index.meshes[0].clone();
    second.id = "second".to_owned();
    edit_mesh_headers(&mut stream, |meshes| meshes.push(second));
    stream.demand.insert(1, stream.demand[&0]);
    let ordinary = Tier { slot: 0, level: 2 };
    let coverage = Tier { slot: 1, level: 2 };
    for (tier, admission_priority) in [
        (ordinary, ManagedMeshPriority::Ordinary),
        (coverage, ManagedMeshPriority::Coverage),
    ] {
        stream.generation += 1;
        stream.jobs.insert(
            tier,
            Job {
                allocation: Reservation {
                    tier,
                    generation: stream.generation,
                    origin: shadow::Owner::Visible,
                    owner: shadow::Owner::Visible,
                    bytes: stream.mesh_range(tier).bytes,
                    authored_bytes_current: true,
                },
                admission_priority,
                wanted: tier.level,
                stale: false,
                discard_for_backing: false,
                host_retained_bytes: 0,
                stage: Stage::Uploading {
                    mesh: meshes.add(Mesh::from(Cuboid::default())),
                    skin: None,
                    state: UploadState::Ready,
                },
            },
        );
    }

    let mut now = Instant::now();
    let step = Duration::from_micros(10);
    let mut budget = FrameBudget::new(step, || {
        now += step;
        now
    });
    stream
        .poll_with_budget(&mut meshes, &mut skins, &mut budget, None, None)
        .unwrap();
    assert!(stream.active(coverage.slot).is_some());
    assert!(stream.active(ordinary.slot).is_none());
    assert!(stream.ready_deferred);
    assert_eq!(budget.completed, 1);

    stream.poll(&mut meshes, &mut skins).unwrap();
    assert!(stream.active(ordinary.slot).is_some());
    assert!(stream.jobs.is_empty());
}

#[test]
fn shadow_read_is_bounded_camera_invisible_and_promotes_the_same_allocation() {
    IoTaskPool::get_or_init(TaskPool::default);
    let mut s = stream();
    let mut meshes = Assets::default();
    let coarse = s.confirm_test_lod(&mut meshes, 0, 2);
    let fine = s.confirm_test_lod(&mut meshes, 0, 0);
    let tier = Tier { slot: 0, level: 1 };
    let read = s.mesh_range(tier);
    let _payload = mount_test_tier(&mut s, tier, &read);
    let MeshRange {
        bytes,
        read_bound: bound,
        ..
    } = read;
    s.shadow.wanted.insert(0, 1);
    let incumbent_bytes = s.reserved();
    s.budgets.gpu_bytes = incumbent_bytes + bytes - 1;
    s.shadow.admit = true;
    s.schedule();
    assert!(s.jobs.is_empty());
    s.budgets.gpu_bytes = incumbent_bytes + bytes;
    s.budgets.read_bytes = bound - 1;
    s.schedule();
    assert!(s.jobs.is_empty());
    s.budgets.read_bytes = bound;
    s.shadow.admit = false;
    s.schedule();
    assert!(s.jobs.is_empty());
    s.shadow.admit = true;
    s.schedule();
    assert_eq!(s.shadow_reserved(), bytes);
    let generation = s.generation;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        s.poll(&mut meshes, &mut Assets::default()).unwrap();
        if let Stage::Uploading { state, .. } = &mut s.only_job_mut().expect("range decoded").stage
        {
            *state = UploadState::Ready;
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    s.poll(&mut meshes, &mut Assets::default()).unwrap();
    let middle = s.shadow.confirmed(0).unwrap().mesh.id();
    assert!(
        s.rigid_shadow_levels("test")
            .unwrap()
            .iter()
            .flatten()
            .any(|(id, _)| *id == middle)
    );
    assert_eq!(
        s.spatial_lods(0).handles(),
        [Some(coarse), Some(fine), None]
    );
    assert!(s.handle("test", 1).is_none());
    s.schedule();
    assert_eq!(s.generation, generation);
    s.shadow.wanted.clear();
    s.demand.get_mut(&0).unwrap().main = Some(1);
    s.reconcile();
    assert_eq!(s.selected(0).unwrap().1.id(), middle);
    assert_eq!(s.shadow_reserved(), 0);
    s.shadow.wanted.insert(0, 1);
    s.demand.get_mut(&0).unwrap().main = Some(0);
    s.confirm_test_lod(&mut meshes, 0, 0);
    assert_eq!(s.shadow.confirmed(0).unwrap().mesh.id(), middle);
    assert_eq!(s.shadow_reserved(), bytes);
    // A different (portal) slot's cold coarse takes priority, even though the
    // main intermediate is still wanted. Bytes remain charged until release.
    s.retired.clear(); // ACK the previous visible fine mesh.
    let second = s.index.meshes[0].clone();
    edit_mesh_headers(&mut s, |meshes| meshes.push(second));
    s.demand.insert(
        1,
        Demand {
            portal: Some(2),
            ..default()
        },
    );
    s.budgets.gpu_bytes = s.reserved();
    s.schedule();
    assert_eq!(s.retired[0].1, middle);
    assert_eq!(s.shadow_reserved(), bytes);
    assert_eq!(s.reserved(), s.budgets.gpu_bytes);
    s.retired.clear();
    s.schedule();
    assert_eq!(s.only_job().unwrap().allocation.tier.slot, 1);
    assert_eq!(s.shadow_reserved(), 0);
}

#[test]
fn covered_portal_allows_shadow_prefetch_and_adopts_its_upload() {
    IoTaskPool::get_or_init(TaskPool::default);
    let mut s = stream();
    let mut meshes = Assets::default();
    let other = s.index.meshes[0].clone();
    edit_mesh_headers(&mut s, |meshes| meshes.push(other));
    s.confirm_test_lod(&mut meshes, 0, 2);
    s.confirm_test_lod(&mut meshes, 0, 0);
    s.demand.insert(
        1,
        Demand {
            portal: Some(0),
            ..default()
        },
    );
    let portal_coarse = s.confirm_test_lod(&mut meshes, 1, 2);
    s.failed_detail.insert(1, 0);
    s.shadow.wanted.insert(0, 1);
    s.shadow.admit = true;
    s.schedule();
    // A failed detail read leaves the portal on confirmed coarse coverage.
    // The independent caster can use the available slot.
    assert_eq!(s.selected(1).unwrap().1.id(), portal_coarse);
    let allocation = &s.only_job().unwrap().allocation;
    assert_eq!(allocation.tier, Tier { slot: 0, level: 1 });
    assert_eq!(allocation.owner, shadow::Owner::Shadow);
    let generation = s.generation;
    let mesh = meshes.add(Mesh::from(Cuboid::default()));
    let id = mesh.id();
    s.only_job_mut().unwrap().stage = Stage::Uploading {
        mesh,
        skin: None,
        state: UploadState::Waiting,
    };
    s.shadow.wanted.clear();
    s.poll(&mut meshes, &mut Assets::default()).unwrap();
    assert!(s.only_job().unwrap().stale);
    s.demand.insert(
        0,
        Demand {
            portal: Some(1),
            ..default()
        },
    );
    s.poll(&mut meshes, &mut Assets::default()).unwrap();
    let job = s.only_job_mut().unwrap();
    assert_eq!(
        (job.allocation.origin, job.allocation.owner),
        (shadow::Owner::Shadow, shadow::Owner::Visible)
    );
    assert!(!job.stale);
    let Stage::Uploading { state, .. } = &mut job.stage else {
        unreachable!()
    };
    *state = UploadState::Ready;
    s.poll(&mut meshes, &mut Assets::default()).unwrap();
    assert_eq!(s.selected(0).unwrap().1.id(), id);
    assert_eq!(s.generation, generation);
    assert_eq!(s.shadow_reserved(), 0);
}

#[test]
fn shadow_failures_and_stale_uploads_do_not_control_visible_retries() {
    IoTaskPool::get_or_init(TaskPool::default);
    for adopt in [false, true] {
        let mut s = stream();
        let mut meshes = Assets::default();
        s.confirm_test_lod(&mut meshes, 0, 2);
        s.confirm_test_lod(&mut meshes, 0, 0);
        s.shadow.admit = true;
        s.shadow.wanted.insert(0, 1);
        s.schedule();
        let generation = s.generation;
        if adopt {
            s.demand.get_mut(&0).unwrap().main = Some(1);
        }
        // No mounted payload: this uses the production decoder/error path.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while s.has_jobs() {
            assert!(std::time::Instant::now() < deadline);
            s.poll(&mut meshes, &mut Assets::default()).unwrap();
            std::thread::yield_now();
        }
        assert_eq!(s.shadow.failed.get(&0), Some(&1));
        assert!(s.failed_detail.is_empty());
        s.schedule();
        assert_eq!(s.generation, generation + u64::from(adopt));
        if adopt {
            assert_eq!(
                s.only_job().unwrap().allocation.origin,
                shadow::Owner::Visible
            );
        }
    }
    for invalid in [false, true] {
        let mut s = stream();
        let mut meshes = Assets::default();
        s.confirm_test_lod(&mut meshes, 0, 2);
        s.confirm_test_lod(&mut meshes, 0, 0);
        s.shadow.admit = true;
        s.shadow.wanted.insert(0, 1);
        s.schedule();
        let charge = s.shadow_reserved();
        let mesh = meshes.add(Mesh::from(Cuboid::default()));
        let id = mesh.id();
        s.only_job_mut().unwrap().stage = Stage::Uploading {
            mesh,
            skin: None,
            state: UploadState::Waiting,
        };
        s.shadow.wanted.clear();
        s.poll(&mut meshes, &mut Assets::default()).unwrap();
        assert!(s.only_job().unwrap().stale);
        assert_eq!(s.shadow_reserved(), charge);
        if invalid {
            let job = s.jobs.remove(&Tier { slot: 0, level: 1 }).unwrap();
            s.reject_shadow_upload(job);
        } else {
            let Stage::Uploading { state, .. } = &mut s.only_job_mut().unwrap().stage else {
                unreachable!()
            };
            *state = UploadState::Ready;
            s.poll(&mut meshes, &mut Assets::default()).unwrap();
        }
        assert_eq!(s.retired[0].1, id);
        assert_eq!(s.shadow_reserved(), charge);
        assert!(s.shadow.loaded.is_empty() && s.failed_detail.is_empty());
        s.retired.clear();
        assert_eq!(s.shadow_reserved(), 0);
    }
}

#[test]
fn rejected_shadow_upload_keeps_its_host_peak_until_renderer_cleanup() {
    IoTaskPool::get_or_init(TaskPool::default);
    let (_, account) = crate::memory::install(&mut App::new(), Default::default());
    let mut stream = stream().with_memory(account.clone());
    let tier = Tier { slot: 0, level: 1 };
    let read = stream.mesh_range(tier);
    let mut meshes = Assets::default();
    let _payload = mount_test_tier(&mut stream, tier, &read);
    stream.shadow.wanted.insert(tier.slot, tier.level);
    let peak = stream
        .staging_cost(tier, &read, false)
        .unwrap()
        .host_peak_bytes()
        .unwrap();
    let headroom = account.host_headroom(0, false);
    // Logical slots do not consume host headroom before the allocator grows.
    let charge = peak;
    assert!(stream.start(tier, tier.level, shadow::Owner::Shadow, read));
    assert_eq!(account.host_headroom(0, false), headroom - charge);

    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(&stream.only_job().unwrap().stage, Stage::Reading(_)) {
        assert!(Instant::now() < deadline);
        stream.poll(&mut meshes, &mut Assets::default()).unwrap();
        std::thread::yield_now();
    }
    let job = stream.jobs.remove(&tier).unwrap();
    stream.reject_shadow_upload(job);
    assert_eq!(account.host_headroom(0, false), headroom - charge);
    let (allocation, ..) = stream.retired.pop().unwrap();
    let callback_lease = stream.memory_leases.remove(&allocation.generation).unwrap();
    assert_eq!(account.host_headroom(0, false), headroom - charge);
    drop(callback_lease);
    assert_eq!(account.host_headroom(0, false), headroom);
}

#[test]
fn unallocated_upload_releases_private_payload_without_retiring_the_incumbent() {
    IoTaskPool::get_or_init(TaskPool::default);
    for reason in [
        UploadDiscard::Canceled,
        UploadDiscard::Rejected,
        UploadDiscard::DeviceLost,
    ] {
        let (_, account) = crate::memory::install(&mut App::new(), Default::default());
        let mut stream = stream().with_memory(account.clone());
        let mut meshes = Assets::default();
        let mut skins = Assets::default();
        let incumbent = stream.confirm_test_lod(&mut meshes, 0, 2);
        stream.planar_sources = Some(Default::default());
        stream.cooked_bounds = Some(Default::default());
        let tier = Tier { slot: 0, level: 1 };
        let read = stream.mesh_range(tier);
        let _payload = mount_test_tier(&mut stream, tier, &read);
        stream.shadow.wanted.insert(tier.slot, tier.level);
        let initial = account.host_headroom(0, false);
        assert!(stream.start(tier, tier.level, shadow::Owner::Shadow, read));
        assert_eq!(
            stream.only_job().unwrap().admission_priority,
            ManagedMeshPriority::Ordinary
        );
        let charged = account.host_headroom(0, false);
        assert!(charged < initial);

        let deadline = Instant::now() + Duration::from_secs(5);
        let (id, generation) = loop {
            assert!(Instant::now() < deadline);
            stream.poll(&mut meshes, &mut skins).unwrap();
            let job = stream.only_job().unwrap();
            if let Stage::Uploading {
                mesh,
                state: UploadState::Waiting,
                ..
            } = &job.stage
            {
                break (mesh.id(), job.allocation.generation);
            }
            std::thread::yield_now();
        };
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert_eq!(account.host_headroom(0, false), charged);
        assert!(stream.planar_sources.as_ref().unwrap().contains(&id));
        assert!(stream.cooked_bounds.as_ref().unwrap().contains_key(&id));
        let Stage::Uploading { state, .. } = &mut stream.only_job_mut().unwrap().stage else {
            unreachable!()
        };
        *state = UploadState::Unallocated(reason);
        stream.poll(&mut meshes, &mut skins).unwrap();
        assert!(stream.jobs.is_empty());
        assert!(stream.retired.is_empty());
        assert!(!stream.memory_leases.contains_key(&generation));
        assert_eq!(account.host_headroom(0, false), initial);
        assert!(!stream.planar_sources.as_ref().unwrap().contains(&id));
        assert!(!stream.cooked_bounds.as_ref().unwrap().contains_key(&id));
        assert!(meshes.get(id).is_none());
        assert_eq!(stream.selected(0).unwrap().1.id(), incumbent);
        assert_eq!(
            stream.shadow.failed.contains_key(&tier.slot),
            reason == UploadDiscard::Rejected
        );
    }
}

#[test]
fn sampled_mesh_changes_preserve_full_demand_and_binding_wakeups() {
    let mut incremental = stream();
    let mut full = stream();
    for geometry in [&mut incremental, &mut full] {
        let asset = geometry.index.meshes[0].clone();
        edit_mesh_headers(geometry, |meshes| *meshes = vec![asset; 4]);
    }
    let mut projected = PlacementDemand::default();
    projected.meshes.entry(0).or_default().main = Some(0);
    projected.meshes.entry(1).or_default().main = Some(50);
    projected.meshes.entry(2).or_default().portal = Some(25);
    for geometry in [&mut incremental, &mut full] {
        geometry.collect(&projected, None).unwrap();
        geometry.clear_binding_changes();
    }

    projected.meshes.remove(&0);
    projected.spatial_meshes.insert(1);
    projected.meshes.entry(3).or_default().main = Some(50);
    incremental.collect(&projected, Some(&[0, 1, 3])).unwrap();
    full.collect(&projected, None).unwrap();

    assert!(incremental.demand == full.demand);
    assert_eq!(incremental.binding_changes(), full.binding_changes());
    assert_eq!(incremental.binding_changes(), &HashSet::from([0, 1, 3]));
}

#[test]
fn projected_coarse_reads_precede_caster_only_reads() {
    IoTaskPool::get_or_init(TaskPool::default);
    let (_, account) = crate::memory::install(&mut App::new(), Default::default());
    let mut stream = stream().with_memory(account);
    let asset = stream.index.meshes[0].clone();
    edit_mesh_headers(&mut stream, |meshes| meshes.push(asset));
    let mut projected = PlacementDemand::default();
    projected.meshes.entry(0).or_default().main = Some(0);
    projected.meshes.entry(1).or_default().main = Some(50);
    stream.update_test_demand(&projected);
    stream.schedule();
    assert_eq!(
        stream.ordered_jobs().collect::<Vec<_>>(),
        [Tier { slot: 1, level: 2 }, Tier { slot: 0, level: 2 }]
    );
}

#[test]
fn coverage_wave_protects_multiple_misses_and_rebuilds_after_real_admission() {
    IoTaskPool::get_or_init(TaskPool::default);
    let mut stream = stream();
    let coarse = Tier { slot: 0, level: 2 };
    let bytes = stream.mesh_range(coarse).bytes;
    let settings = crate::memory::Settings {
        streaming_limit_bytes: NonZeroU64::new(4 * bytes),
        ..Default::default()
    };
    let (texture, mesh) = crate::memory::install(&mut App::new(), settings);
    let mut occupants: Vec<_> = (0..4).map(|_| texture.reserve(bytes).unwrap()).collect();
    stream = stream.with_memory(mesh.clone());
    let asset = stream.index.meshes[0].clone();
    edit_mesh_headers(&mut stream, |meshes| *meshes = vec![asset; 4]);
    let mut projected = PlacementDemand::default();
    for slot in 0..4 {
        projected.meshes.entry(slot).or_default().main = Some(0);
    }
    stream.update_test_demand(&projected);
    let available = stream.mesh_start_room(ManagedMeshPriority::Coverage);
    stream.schedule();
    let initial = available.min(4);
    assert_eq!(stream.memory_coverage.len(), initial);
    assert_eq!(mesh.pressure(), initial as u64 * bytes);
    assert!(stream.jobs.is_empty());

    drop(occupants.pop());
    assert!(texture.reserve(1).is_none());
    stream.schedule();
    assert_eq!(stream.jobs.len(), 1);
    assert_eq!(stream.ordered_jobs().next(), Some(coarse));
    assert_eq!(stream.memory_coverage.len(), initial - 1);
    assert_eq!(mesh.pressure(), (initial as u64 - 1) * bytes);
    assert!(stream.memory_coverage.iter().all(|c| c.tier != coarse));
    assert_eq!(stream.memory_leases.len(), 1);

    projected.meshes.retain(|&slot, _| slot == 0);
    stream.update_test_demand(&projected);
    assert!(stream.memory_coverage.is_empty());
    assert_eq!(mesh.pressure(), 0);
}

#[test]
fn coverage_wave_keeps_an_exact_lead_when_combined_host_peaks_do_not_fit() {
    let mut stream = stream();
    let coarse = Tier { slot: 0, level: 2 };
    let range = stream.mesh_range(coarse);
    let peak = stream
        .staging_cost(coarse, &range, false)
        .unwrap()
        .host_peak_bytes()
        .unwrap();
    let settings = crate::memory::Settings {
        streaming_limit_bytes: NonZeroU64::new(range.bytes * 3),
        host_limit_bytes: NonZeroU64::new(peak),
        ..Default::default()
    };
    let (texture, mesh) = crate::memory::install(&mut App::new(), settings);
    let occupant = texture.reserve(range.bytes * 3).unwrap();
    stream = stream.with_memory(mesh.clone());
    let asset = stream.index.meshes[0].clone();
    edit_mesh_headers(&mut stream, |meshes| *meshes = vec![asset; 3]);
    let mut projected = PlacementDemand::default();
    for slot in 0..3 {
        projected.meshes.entry(slot).or_default().main = Some(0);
    }
    stream.update_test_demand(&projected);
    stream.schedule();
    let [candidate] = stream.memory_coverage.as_slice() else {
        panic!("only one exact staging peak fits the host policy");
    };
    assert_eq!(candidate.tier, coarse);
    assert_eq!(
        (candidate.gpu_bytes, candidate.host_peak),
        (range.bytes, peak)
    );
    assert_eq!(mesh.pressure(), range.bytes);
    drop(occupant);
}

#[test]
fn deferred_detail_yields_to_feasible_uncovered_main_coarse_after_acknowledgment() {
    IoTaskPool::get_or_init(TaskPool::default);
    let mut stream = stream();
    let detail = Tier { slot: 0, level: 0 };
    let detail_range = stream.mesh_range(detail);
    let _detail_payload = mount_test_tier(&mut stream, detail, &detail_range);
    let settings = crate::memory::Settings {
        streaming_limit_bytes: NonZeroU64::new(detail_range.bytes + 16),
        ..Default::default()
    };
    let (texture, mesh) = crate::memory::install(&mut App::new(), settings);
    let _texture_lease = texture.reserve_staged(16, 16, 0).unwrap();
    stream = stream.with_memory(mesh.clone());
    let mut meshes = Assets::default();
    let mut skins = Assets::default();
    let incumbent = stream.confirm_test_lod(&mut meshes, 0, 2);
    assert!(stream.start(detail, detail.level, shadow::Owner::Visible, detail_range));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline);
        stream.poll(&mut meshes, &mut skins).unwrap();
        if matches!(stream.only_job().unwrap().stage, Stage::Uploading { .. }) {
            break;
        }
        std::thread::yield_now();
    }
    let deferred = Some(ManagedMeshUploadStatus::Deferred {
        additional_buffer_bytes: 4096,
    });
    assert!(!stream.should_cancel_managed_upload(stream.only_job().unwrap(), deferred));
    assert_eq!(mesh.coverage_free(), 0);

    let mut asset = stream.index.meshes[0].clone();
    asset.id = "cold".to_owned();
    edit_mesh_headers(&mut stream, |meshes| meshes.push(asset));
    let cold = Tier { slot: 1, level: 2 };
    let cold_range = stream.mesh_range(cold);
    let _cold_payload = mount_test_tier(&mut stream, cold, &cold_range);
    stream.demand.insert(
        1,
        Demand {
            portal: Some(2),
            ..default()
        },
    );
    assert!(!stream.should_cancel_managed_upload(stream.only_job().unwrap(), deferred));
    stream.demand.get_mut(&1).unwrap().main = Some(2);
    let old_read_budget = stream.budgets.read_bytes;
    stream.budgets.read_bytes = 0;
    assert!(!stream.should_cancel_managed_upload(stream.only_job().unwrap(), deferred));
    stream.budgets.read_bytes = old_read_budget;
    assert!(!stream.should_cancel_managed_upload(stream.only_job().unwrap(), None));
    assert!(stream.should_cancel_managed_upload(stream.only_job().unwrap(), deferred));
    let generation = stream.only_job().unwrap().allocation.generation;
    stream.schedule();
    assert_eq!(stream.only_job().unwrap().allocation.generation, generation);
    assert_eq!(mesh.coverage_free(), 0);

    let Stage::Uploading { state, .. } = &mut stream.only_job_mut().unwrap().stage else {
        unreachable!()
    };
    *state = UploadState::Unallocated(UploadDiscard::Canceled);
    stream.poll(&mut meshes, &mut skins).unwrap();
    stream.schedule();
    assert_eq!(stream.ordered_jobs().next(), Some(cold));
    assert_eq!(
        stream.jobs[&cold].admission_priority,
        ManagedMeshPriority::Coverage
    );
    assert!(
        !stream.jobs.contains_key(&detail),
        "the denied tier cannot immediately reacquire the released capacity"
    );
    assert!(!stream.memory_leases.contains_key(&generation));
    assert_eq!(stream.memory_leases.len(), stream.jobs.len());
    assert!(stream.jobs.values().all(|job| {
        stream
            .memory_leases
            .contains_key(&job.allocation.generation)
            && (job.allocation.tier == cold
                || job.admission_priority == ManagedMeshPriority::Ordinary)
    }));
    let pending: u64 = stream.jobs.values().map(|job| job.allocation.bytes).sum();
    assert_eq!(
        mesh.coverage_free(),
        settings.streaming_limit_bytes.unwrap().get() - 16 - pending
    );
    assert_eq!(stream.selected(0).unwrap().1.id(), incumbent);
    assert!(stream.retired.is_empty());
}

#[test]
fn detail_read_failure_keeps_coarse_and_prevents_same_demand_retry() {
    let mut s = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut s, &mut assets, 2);
    let coarse = s.handle("test", 2);
    // This VFS has no mounts. Exercise the normal read and error path.
    IoTaskPool::get_or_init(TaskPool::default);
    s.schedule();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut bindposes = Assets::default();
    while s.has_jobs() {
        assert!(std::time::Instant::now() < deadline);
        s.poll(&mut assets, &mut bindposes).unwrap();
        std::thread::yield_now();
    }
    s.schedule();
    assert!(s.settled());
    assert_eq!(s.handle("test", 2), coarse);
    assert_eq!(s.failed_detail.get(&0), Some(&0));
}

#[test]
fn main_room_reports_insufficient_coarse_budget_before_reading() {
    let mut s = stream();
    let MeshRange {
        bytes,
        read_bound: read,
        ..
    } = s.mesh_range(Tier { slot: 0, level: 2 });
    s.budgets = Budgets {
        gpu_bytes: bytes,
        read_bytes: read,
    };
    s.check_main_budget().unwrap();
    s.budgets.gpu_bytes -= 1;
    assert!(
        s.check_main_budget()
            .unwrap_err()
            .to_string()
            .contains("GPU bytes")
    );
    s.budgets.gpu_bytes = bytes;
    s.budgets.read_bytes -= 1;
    assert!(
        s.check_main_budget()
            .unwrap_err()
            .to_string()
            .contains("coarse read")
    );
}

#[test]
fn device_caps_apply_to_individual_buffers_and_keep_the_pinned_mesh() {
    let mut s = stream();
    let coarse = Tier { slot: 0, level: 2 };
    let vertices = u64::from(s.index.meshes[0].lods[2].vertices) * 32;
    s.max_buffer_size = Some(vertices - 1);
    assert!(
        s.check_main_budget()
            .unwrap_err()
            .to_string()
            .contains("max_buffer_size")
    );
    s.max_buffer_size = Some(vertices);
    assert!(s.device_fits(coarse));
    assert!(s.mesh_range(coarse).bytes > vertices);
    s.check_main_budget().unwrap();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut s, &mut assets, 2);
    s.schedule();
    assert!(s.jobs.is_empty());
    assert_eq!(s.draw_level("test", None), Some(2));
    assert!(s.budget_held("test"));
}

#[test]
fn coarsest_lod_with_subpixel_error_respects_the_finer_camera_demand() {
    let s = stream();
    let asset = &s.index.meshes[0];
    let mut demand = Demand::default();
    demand.add(true, projected_level(asset, 5));
    demand.add(false, projected_level(asset, 50));
    assert_eq!(demand.main, Some(2));
    assert_eq!(demand.portal, Some(1));
    assert_eq!(demand.level(), 1);
    demand.add(true, projected_level(asset, 500));
    assert_eq!(demand.level(), 0);
}

#[test]
fn weighted_mesh_preserves_palette_indices_weights_and_inverse_bindposes() {
    use mundus_world::{MeshSkin, MeshVertex, SkinJoint, SkinRig, VertexInfluences};
    let child = Pose {
        translation: [0., 2., 0.],
        ..Pose::IDENTITY
    };
    let influences = [
        VertexInfluences {
            joints: [0, 1, 0, 0],
            weights: [0.25, 0.75, 0., 0.],
        },
        VertexInfluences {
            joints: [1, 0, 0, 0],
            weights: [1., 0., 0., 0.],
        },
        VertexInfluences {
            joints: [0, 0, 0, 0],
            weights: [1., 0., 0., 0.],
        },
    ];
    let decoded = render_mesh(MeshGeometry {
        tangents: Vec::new(),
        vertices: [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]]
            .map(|position| MeshVertex {
                position,
                normal: [0., 0., 1.],
                uv: [0.; 2],
            })
            .to_vec(),
        indices: vec![0, 1, 2],
        skin: Some(MeshSkin {
            influences: influences.to_vec(),
            rig: SkinRig {
                joints: vec![
                    SkinJoint {
                        parent: None,
                        rest: Pose::IDENTITY,
                    },
                    SkinJoint {
                        parent: Some(0),
                        rest: child,
                    },
                ],
                tracks: Vec::new(),
                duration: 1.,
                playback: default(),
            },
        }),
    })
    .unwrap();
    let Some(VertexAttributeValues::Uint16x4(joints)) =
        decoded.mesh.attribute(Mesh::ATTRIBUTE_JOINT_INDEX)
    else {
        panic!("expected four u16 joint indices");
    };
    let Some(VertexAttributeValues::Float32x4(weights)) =
        decoded.mesh.attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT)
    else {
        panic!("expected four f32 weights");
    };
    assert_eq!(joints.as_slice(), influences.map(|v| v.joints));
    assert_eq!(weights.as_slice(), influences.map(|v| v.weights));
    let (rig, matrices) = decoded.skin.unwrap();
    assert_eq!(rig.joints().len(), 2);
    assert_eq!(
        &*matrices,
        &[Mat4::IDENTITY, Mat4::from_translation(Vec3::NEG_Y * 2.)]
    );
}

#[test]
fn weighted_admission_separates_rig_reads_from_gpu_geometry_and_rejects_oversized_palettes() {
    let mut s = stream();
    edit_mesh_headers(&mut s, |meshes| {
        let asset = &mut meshes[0];
        asset.lods.truncate(1);
        asset.skin = Some(mundus_world::SkinLayout {
            joint_count: 2,
            rig_bytes: 123,
            palette_translation_bound: 4.0,
        });
    });
    let asset = &s.index.meshes()[0];
    let vertex_bytes = u64::from(asset.lods[0].vertices) * 56;
    let gpu = vertex_bytes + u64::from(asset.lods[0].indices) * 4;
    let tier = Tier { slot: 0, level: 0 };
    let MeshRange {
        range,
        bytes: reservation,
        read_bound,
        ..
    } = s.mesh_range(tier);
    assert_eq!(range, 0..gpu + 123);
    assert_eq!(reservation, gpu);
    s.budgets = Budgets {
        gpu_bytes: gpu,
        read_bytes: read_bound,
    };
    s.max_buffer_size = Some(vertex_bytes);
    s.check_main_budget().unwrap();
    s.max_buffer_size = Some(vertex_bytes - 1);
    assert!(!s.device_fits(tier));
    s.max_buffer_size = Some(vertex_bytes);
    s.budgets.read_bytes -= 1;
    assert!(s.check_main_budget().is_err());

    edit_mesh_headers(&mut s, |meshes| {
        meshes[0].skin.as_mut().unwrap().joint_count = MAX_JOINTS as u32 + 1;
    });
    let Err(error) = MeshStream::new(s.vfs, s.index, s.budgets, Duration::ZERO, None) else {
        panic!("expected to reject over-limit rig before streaming");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("skin joints"));
}
