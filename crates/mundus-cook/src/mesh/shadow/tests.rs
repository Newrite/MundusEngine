use super::*;
use mundus_vfs::publish;
use mundus_world::{
    BaseAlpha, Primitive, RecordBase,
    records_native::authoring::{AuthoredGeometry, AuthoredMaterial, NativeAuthoring},
};
use serde_json::{Value, json};
use std::sync::Arc;

const MESH_KEY: &str = "world/portal-lab/meshes/receiver.mesh";
const WORK: ShadowWork = ShadowWork {
    source_bytes: 1 << 20,
    product_header_bytes: 1 << 20,
    staged_bytes: 1 << 20,
    working_bytes: 1 << 20,
    publish_bytes: 1 << 20,
};

fn pack(root: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let dir = tempfile::tempdir_in(root).unwrap();
    for &(key, bytes) in files {
        crate::staged_file(dir.path(), key)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }
    if let Some((_, bytes)) = files.iter().find(|(key, _)| *key == WORLD_INDEX_KEY) {
        let mut world = WorldIndex::from_bytes(bytes).unwrap();
        let mut records = NativeAuthoring::new("test.shadow".parse().unwrap(), None).unwrap();
        let texture = records.texture("mask", &world.textures[0]).unwrap();
        crate::staged_file(dir.path(), "mask.rgba8")
            .unwrap()
            .write_all(&[0, 0, 0, 255])
            .unwrap();
        let mesh = |slot: usize| AuthoredGeometry::Mesh(world.meshes[slot].key.clone());
        let receiver = records
            .base(
                "receiver",
                None,
                mesh(0),
                AuthoredMaterial {
                    base_color_texture: Some(texture.clone()),
                    ..AuthoredMaterial::default()
                },
            )
            .unwrap();
        let material = records
            .material(
                "masked",
                AuthoredMaterial {
                    alpha: BaseAlpha::Mask { cutoff: 0.5 },
                    base_color_texture: Some(texture),
                    ..AuthoredMaterial::default()
                },
            )
            .unwrap();
        let tiers = if world.meshes[0].lods.len() > 1 {
            BTreeMap::from([(1, material.clone())])
        } else {
            BTreeMap::new()
        };
        let definition = records.object("masked", mesh(0), material, &tiers).unwrap();
        let masked = RecordBase {
            id: "masked".into(),
            definition,
            origin: None,
        };
        let solid = records
            .base(
                "solid-box",
                None,
                AuthoredGeometry::Primitive(Primitive::Box { size: [1.0; 3] }),
                AuthoredMaterial::default(),
            )
            .unwrap();
        let other = (world.meshes.len() > 1).then(|| {
            records
                .base("other-base", None, mesh(1), AuthoredMaterial::default())
                .unwrap()
        });
        world.record_bases = [receiver, masked, solid].into_iter().chain(other).collect();
        fs::write(
            dir.path().join(WORLD_INDEX_KEY),
            serde_json::to_vec(&world).unwrap(),
        )
        .unwrap();
        records.write(dir.path(), false).unwrap();
        let authored = Vfs::new(vec![Mount::loose(dir.path()).unwrap()]);
        crate::records::stage_authored_fixture(&authored, dir.path());
    }
    let path = root.join(name);
    publish(&Vfs::new(vec![Mount::loose(dir.path()).unwrap()]), &path).unwrap();
    path
}

fn world() -> Value {
    let mut record: Value = serde_json::from_slice(include_bytes!(
        "../../../../../data/rtgi-wall/world/portal-lab/index.json"
    ))
    .unwrap();
    record["representation"] = json!("cooked");
    record["meshes"][0]["lods"] =
        json!([{"vertices":4,"indices":6,"error":0},{"vertices":3,"indices":3,"error":0.2}]);
    record["textures"] =
        json!([{"id":"mask","key":"mask.rgba8","width":1,"height":1,"format":"base_color_srgb"}]);
    record["record_bases"] = json!([]);
    record
}

fn mesh() -> Vec<u8> {
    let vertices = [
        ([0., 0., 0.], [0., 0.]),
        ([1., 0., 0.], [1., 0.]),
        ([0., 1., 0.], [0., 1.]),
        ([0., 0., 0.], [0.25, 0.]),
    ];
    let mut body = Vec::new();
    for (count, indices) in [(4, &[0u32, 1, 2, 2, 1, 3][..]), (3, &[2, 1, 0][..])] {
        for &(position, uv) in &vertices[..count] {
            for word in position.into_iter().chain([0f32, 0., 1.]).chain(uv) {
                body.extend_from_slice(&word.to_le_bytes());
            }
        }
        for index in indices {
            body.extend_from_slice(&index.to_le_bytes());
        }
    }
    body
}

fn open(roots: &[&Path]) -> ShadowCompiler {
    ShadowCompiler::open(
        Vfs::new(roots.iter().map(|p| Mount::packed(p).unwrap()).collect()),
        1 << 20,
    )
    .unwrap()
}

fn material_overlay(root: &Path, compiler: &ShadowCompiler) -> PathBuf {
    use mundus_records::{
        Operation, authoring,
        storage::{OperationDocument, PackageDocument, stage_overlay_document},
    };

    let (registry, store) = crate::records::open_catalog(&compiler.source)
        .unwrap()
        .unwrap();
    let mut document = PackageDocument::empty("test.shadow-mod".parse().unwrap());
    document.requires.insert("mundus.core".parse().unwrap(), 1);
    document.requires.insert("test.shadow".parse().unwrap(), 1);
    for (base, path, value) in [
        ("receiver", "/color", json!([0.3, 0.2, 0.1])),
        ("masked", "/alpha/cutoff", json!(0.87)),
    ] {
        let slot = compiler.world.base_slot(base).unwrap();
        let key = compiler
            .world
            .catalog()
            .material_key(slot, 0)
            .unwrap()
            .clone();
        let mut body = store.view(&key).unwrap().to_document();
        *body.pointer_mut(path).unwrap() = value;
        document.records.push(OperationDocument {
            key,
            schema: "mundus.native.material".parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: Some(body),
        });
    }
    let source = root.join("material-source");
    let stage = root.join("material-stage");
    fs::create_dir(&source).unwrap();
    let key = "override.kdl";
    fs::write(source.join(key), authoring::render(&document)).unwrap();
    let source = Vfs::new(vec![Mount::loose(&source).unwrap()]);
    stage_overlay_document(&source, key, &registry, &stage).unwrap();
    crate::staged_file(&stage, "mask.rgba8")
        .unwrap()
        .write_all(&[0, 0, 0, 127])
        .unwrap();
    let overlay = root.join("material");
    publish(&Vfs::new(vec![Mount::loose(&stage).unwrap()]), &overlay).unwrap();
    overlay
}

fn grid(side: u32) -> (Value, Vec<u8>) {
    let mut body = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let x = x as f32 / (side - 1) as f32;
            let y = y as f32 / (side - 1) as f32;
            for word in [x, y, 0., 0., 0., 1., x, y] {
                body.extend_from_slice(&word.to_le_bytes());
            }
        }
    }
    for y in 0..side - 1 {
        for x in 0..side - 1 {
            let start = x + y * side;
            for index in [
                start,
                start + 1,
                start + side,
                start + 1,
                start + side + 1,
                start + side,
            ] {
                body.extend_from_slice(&index.to_le_bytes());
            }
        }
    }
    let mut record = world();
    record["meshes"][0]["bounds"] = json!({"min":[0,0,0], "max":[1,1,0]});
    record["meshes"][0]["lods"] =
        json!([{"vertices": side * side, "indices": 6 * (side - 1).pow(2), "error": 0}]);
    (record, body)
}

#[test]
fn multilevel_casting_alternate_requires_the_effective_forest_category() {
    let temp = tempfile::tempdir().unwrap();
    let (mut record, mut body) = grid(13);
    let world = record["id"].as_str().unwrap().to_owned();
    let mesh = record["meshes"][0]["id"].as_str().unwrap().to_owned();
    let (fine, _) = grid(13);
    let (coarse, tail) = grid(9);
    record["meshes"][0]["lods"] =
        json!([fine["meshes"][0]["lods"][0], coarse["meshes"][0]["lods"][0]]);
    body.extend(tail);
    let catalog = serde_json::to_vec(&record).unwrap();
    let source = pack(
        temp.path(),
        "source",
        &[(WORLD_INDEX_KEY, &catalog), (MESH_KEY, &body)],
    );
    let category = serde_json::to_vec(&json!({
        "version": 1, "world": world, "categories": [{"id":"forest-tree", "mesh_ids":[mesh]}]
    }))
    .unwrap();
    let overlay = pack(
        temp.path(),
        "category",
        &[(&LodCategories::key(&world), &category)],
    );
    let plain = open(&[&source]);
    let forest = open(&[&source, &overlay]);
    let position = ShadowLayout::Position;
    let masked = ShadowLayout::PositionUv;
    let plain_recipe = plain.recipe(&mesh, position).unwrap().unwrap();
    let recipe = forest.recipe(&mesh, position).unwrap().unwrap();
    assert_eq!(plain_recipe.generated_source(), None);
    assert_eq!(recipe.generated_source(), Some(1));
    assert_ne!(plain_recipe.key(), recipe.key());
    assert_eq!(
        forest
            .recipe(&mesh, masked)
            .unwrap()
            .unwrap()
            .generated_source(),
        None
    );
    let output = temp.path().join("store");
    let mut store =
        ShadowCache::open(&output, [source.as_path(), overlay.as_path()], || true).unwrap();
    let work = ShadowWork::for_asset(recipe.mesh(), position, true).unwrap();
    let built = forest
        .reconcile(
            &mut store,
            [(mesh.as_str(), position)],
            ShadowWork {
                publish_bytes: 1 << 20,
                ..work
            },
            || true,
        )
        .unwrap();
    assert_eq!(built.generated_source_triangles, 128);
    let product = forest
        .lookup(&recipe, &store, work.product_header_bytes)
        .unwrap()
        .unwrap();
    assert_eq!(product.tiers()[0].indices, 864);
    assert_eq!(product.tiers()[1].indices, 384);
    assert!(product.generated_tier().unwrap().indices < 384);
    assert!(
        plain
            .lookup(&plain_recipe, &store, work.product_header_bytes)
            .unwrap()
            .is_none()
    );
}

#[test]
fn generates_and_warm_reuses_a_certified_opaque_tier_with_an_authored_override() {
    let temp = tempfile::tempdir().unwrap();
    let (record, body) = grid(13);
    let base = pack(
        temp.path(),
        "grid",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&record).unwrap()),
            (MESH_KEY, &body),
        ],
    );
    let compiler = open(&[&base]);
    let output = ShadowCache::beside(&base).unwrap();
    let stats = prewarm(&output, std::slice::from_ref(&base), || true).unwrap();
    assert_eq!((stats.built, stats.generated), (2, 1));
    assert_eq!(stats.generated_source_triangles, 288);
    assert!(stats.generated_triangles < stats.generated_source_triangles);
    assert!(stats.max_generated_surface_error <= 0.01);
    assert!(stats.max_generated_meshopt_error.is_finite());
    let mut cache = ShadowCache::open(&output, [base.as_path()], || true).unwrap();
    let layout = ShadowLayout::Position;
    let recipe = compiler.recipe("receiver-panel", layout).unwrap().unwrap();
    let work = ShadowWork::for_asset(recipe.mesh(), layout, false).unwrap();
    let standard = compiler
        .lookup(&recipe, &cache, work.product_header_bytes)
        .unwrap()
        .unwrap();
    let generated = standard.generated_tier().unwrap();
    let bytes = standard
        .read_generated(standard.generated_read_bound().unwrap())
        .unwrap();
    assert_eq!(
        bytes.len(),
        generated.vertices as usize * 12 + generated.indices as usize * 4
    );
    assert!(standard.read_generated(0).is_err());
    assert_eq!(standard.tiers()[0].indices, 864);
    let warm = prewarm(&output, std::slice::from_ref(&base), || true).unwrap();
    assert_eq!(
        (
            warm.built,
            warm.reused,
            warm.reused_generated,
            warm.source_bytes
        ),
        (0, 2, 1, 0)
    );

    let exact = standard
        .read_tier(0, standard.read_bound(0).unwrap())
        .unwrap();
    let mut override_bytes = recipe
        .header(&[standard.tiers()[0].vertices], None)
        .unwrap();
    override_bytes.extend_from_slice(&exact);
    let overlay = pack(
        temp.path(),
        "exact-only",
        &[(standard.key(), &override_bytes)],
    );
    let compiler = open(&[&base, &overlay]);
    let recipe = compiler.recipe("receiver-panel", layout).unwrap().unwrap();
    let override_product = compiler
        .lookup(&recipe, &cache, work.product_header_bytes)
        .unwrap()
        .unwrap();
    assert!(override_product.generated_tier().is_none());
    assert_ne!(override_product.fingerprint(), standard.fingerprint());
    let stats = compiler
        .reconcile(
            &mut cache,
            [("receiver-panel", layout)],
            ShadowWork {
                source_bytes: 0,
                staged_bytes: 0,
                working_bytes: 0,
                publish_bytes: 0,
                ..work
            },
            || true,
        )
        .unwrap();
    assert_eq!(
        (stats.built, stats.reused, stats.reused_generated),
        (0, 1, 0)
    );

    let mut corrupt = cache
        .snapshot
        .as_ref()
        .unwrap()
        .read(standard.key())
        .unwrap();
    corrupt[recipe.header_len() - 4..recipe.header_len()].copy_from_slice(&f32::NAN.to_le_bytes());
    let overlay = pack(temp.path(), "invalid-bound", &[(standard.key(), &corrupt)]);
    let compiler = open(&[&base, &overlay]);
    let recipe = compiler.recipe("receiver-panel", layout).unwrap().unwrap();
    assert!(
        compiler
            .lookup(&recipe, &cache, work.product_header_bytes)
            .is_err()
    );
}

#[test]
fn forest_startup_reuses_only_the_selected_layouts_from_valid_stores() {
    use mundus_world::hlod::donors::geometry::GroupPlacementBases;

    let temp = tempfile::tempdir().unwrap();
    let (record, body) = grid(13);
    let base = pack(
        temp.path(),
        "forest",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&record).unwrap()),
            (MESH_KEY, &body),
        ],
    );
    let compiler = open(&[&base]);
    let bases = GroupPlacementBases::try_from(BTreeSet::from(["masked".to_owned()])).unwrap();
    let local = temp.path().join("local");
    let mut cache = ShadowCache::open(&local, [base.as_path()], || true).unwrap();
    let prepare = |cache: &mut ShadowCache, sidecars: &[ShadowCache], grant| {
        prewarm_forest(
            &compiler.source,
            &compiler.world,
            &bases,
            cache,
            sidecars,
            grant,
            || true,
        )
    };
    let cold = prepare(&mut cache, &[], 1 << 20).unwrap();
    assert_eq!((cold.stats().built, cold.stats().reused), (1, 0));
    assert!(cold.contains("receiver-panel", ShadowLayout::PositionUv));
    assert!(!cold.contains("receiver-panel", ShadowLayout::Position));
    let warm = prepare(&mut cache, &[], 0).unwrap();
    assert_eq!((warm.stats().built, warm.stats().reused), (0, 1));
    assert_eq!(warm.stats().source_bytes, 0);

    let alternate = temp.path().join("alternate");
    let mut empty = ShadowCache::open(&alternate, [base.as_path()], || true).unwrap();
    let seeded = prepare(&mut empty, &[cache], 0).unwrap();
    assert_eq!((seeded.stats().built, seeded.stats().reused), (0, 1));
    assert_eq!(seeded.stats().source_bytes, 0);
    assert!(!alternate.exists());
}

#[test]
fn a_locked_border_persists_an_exact_only_cache_hit_even_without_working_grant() {
    let temp = tempfile::tempdir().unwrap();
    let (record, body) = grid(2);
    let base = pack(
        temp.path(),
        "card",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&record).unwrap()),
            (MESH_KEY, &body),
        ],
    );
    let compiler = open(&[&base]);
    let layout = ShadowLayout::Position;
    let recipe = compiler.recipe("receiver-panel", layout).unwrap().unwrap();
    assert!(layout.can_generate(recipe.mesh()));
    let mut cache =
        ShadowCache::open(&temp.path().join("cache"), [base.as_path()], || true).unwrap();
    let denied = ShadowWork {
        working_bytes: 0,
        ..WORK
    };
    assert!(
        compiler
            .reconcile(&mut cache, [("receiver-panel", layout)], denied, || true)
            .is_err()
    );
    assert!(
        compiler
            .lookup(&recipe, &cache, WORK.product_header_bytes)
            .unwrap()
            .is_none()
    );
    let cold = compiler
        .reconcile(&mut cache, [("receiver-panel", layout)], WORK, || true)
        .unwrap();
    assert_eq!((cold.built, cold.generated), (1, 0));
    let found = compiler
        .lookup(&recipe, &cache, WORK.product_header_bytes)
        .unwrap()
        .unwrap();
    assert!(found.generated_tier().is_none());
    assert!(found.generated_read_bound().is_none());
    let warm = compiler
        .reconcile(&mut cache, [("receiver-panel", layout)], denied, || true)
        .unwrap();
    assert_eq!((warm.built, warm.reused, warm.source_bytes), (0, 1, 0));
}

#[test]
fn exact_streams_preserve_winding_uv_seams_and_authored_lod_errors() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = mesh();
    let base = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&world()).unwrap()),
            (MESH_KEY, &bytes),
        ],
    );
    let compiler = open(&[&base]);
    let mut cache =
        ShadowCache::open(&temp.path().join("cache"), [base.as_path()], || true).unwrap();
    let stats = compiler
        .reconcile(&mut cache, compiler.selections(), WORK, || true)
        .unwrap();
    assert_eq!(stats.built, 2);
    for (layout, expected) in [(ShadowLayout::Position, 3), (ShadowLayout::PositionUv, 4)] {
        let recipe = compiler.recipe("receiver-panel", layout).unwrap().unwrap();
        let product = compiler.lookup(&recipe, &cache, 1 << 20).unwrap().unwrap();
        assert_eq!(product.tiers()[0].vertices, expected);
        assert_eq!(product.tiers()[1].error, 0.2);
        assert!(product.read_tier(0, 0).is_err());
        for (level, tier) in product.tiers().iter().enumerate() {
            let cooked = product
                .read_tier(level, product.read_bound(level).unwrap())
                .unwrap();
            let (vertices, indices) = cooked.split_at(tier.vertices as usize * layout.stride());
            let range = recipe.mesh().range(level).unwrap();
            let source = recipe
                .mesh()
                .decode_lod(level, &bytes[range.start as usize..range.end as usize])
                .unwrap();
            for (compact, original) in indices.chunks_exact(4).zip(&source.indices) {
                let slot = u32::from_le_bytes(compact.try_into().unwrap()) as usize;
                let vertex = &vertices[slot * layout.stride()..][..layout.stride()];
                let original = source.vertices[*original as usize];
                let expected: Vec<_> = original
                    .position
                    .into_iter()
                    .chain(original.uv)
                    .take(layout.stride() / 4)
                    .flat_map(f32::to_le_bytes)
                    .collect();
                assert_eq!(vertex, expected);
            }
        }
    }
    let warm = compiler
        .reconcile(
            &mut cache,
            compiler.selections(),
            ShadowWork {
                source_bytes: 0,
                staged_bytes: 0,
                publish_bytes: 0,
                ..WORK
            },
            || true,
        )
        .unwrap();
    assert_eq!(
        (
            warm.reused,
            warm.built,
            warm.source_bytes,
            warm.staged_bytes
        ),
        (2, 0, 0, 0)
    );
}

#[test]
fn same_recipe_packed_override_identifies_its_actual_payload() {
    let temp = tempfile::tempdir().unwrap();
    let base = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&world()).unwrap()),
            (MESH_KEY, &mesh()),
        ],
    );
    let compiler = open(&[&base]);
    let mut cache =
        ShadowCache::open(&temp.path().join("cache"), [base.as_path()], || true).unwrap();
    let layout = ShadowLayout::Position;
    let recipe = compiler.recipe("receiver-panel", layout).unwrap().unwrap();
    compiler
        .reconcile(&mut cache, [("receiver-panel", layout)], WORK, || true)
        .unwrap();
    let standard = compiler.lookup(&recipe, &cache, 1 << 20).unwrap().unwrap();
    let mut authored_bytes = cache
        .snapshot
        .as_ref()
        .unwrap()
        .read(standard.key())
        .unwrap();
    let tier = &standard.tiers()[0];
    let indices = tier.bytes.start as usize + tier.vertices as usize * layout.stride();
    // Rotate the starting vertex while preserving the first triangle's geometry and winding.
    authored_bytes[indices..indices + 12].rotate_left(4);
    let overlay = pack(
        temp.path(),
        "override",
        &[(standard.key(), &authored_bytes)],
    );
    let overridden = open(&[&base, &overlay]);
    let recipe = overridden
        .recipe("receiver-panel", layout)
        .unwrap()
        .unwrap();
    let authored = overridden
        .lookup(&recipe, &cache, 1 << 20)
        .unwrap()
        .unwrap();
    assert_eq!(standard.key(), authored.key());
    assert_ne!(standard.fingerprint(), authored.fingerprint());
    assert_eq!(
        authored.fingerprint().digest,
        *blake3::hash(&authored_bytes).as_bytes()
    );
}

#[test]
fn interrupted_and_denied_prewarm_retry_and_overlays_resolve_changed_products() {
    let temp = tempfile::tempdir().unwrap();
    let record = world();
    let mut body = mesh();
    let base = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&record).unwrap()),
            (MESH_KEY, &body),
        ],
    );
    let output = ShadowCache::beside(&base).unwrap();
    let compiler = open(&[&base]);
    let mut cache = ShadowCache::open(&output, [base.as_path()], || true).unwrap();
    assert!(
        compiler
            .reconcile(&mut cache, compiler.selections(), WORK, || false)
            .is_err()
    );
    assert!(
        compiler
            .reconcile(
                &mut cache,
                compiler.selections(),
                ShadowWork {
                    publish_bytes: 1,
                    ..WORK
                },
                || true
            )
            .is_err()
    );
    let first = prewarm(&output, std::slice::from_ref(&base), || true).unwrap();
    assert_eq!((first.built, first.reused), (2, 0));
    let overlay = material_overlay(temp.path(), &compiler);
    let warm = prewarm(&output, &[base.clone(), overlay.clone()], || true).unwrap();
    assert_eq!((warm.built, warm.reused, warm.source_bytes), (0, 2, 0));
    body[..4].copy_from_slice(&0.25f32.to_le_bytes());
    let changed = pack(temp.path(), "changed", &[(MESH_KEY, &body)]);
    let rebuilt = prewarm(&output, &[base.clone(), overlay, changed.clone()], || true).unwrap();
    assert_eq!((rebuilt.built, rebuilt.reused), (2, 0));
    let original = prewarm(&output, std::slice::from_ref(&base), || true).unwrap();
    assert_eq!((original.built, original.reused), (0, 2));
    // A shipped compatible product resolves without any private output on this host.
    let baked = open(&[&base, &changed, &output]);
    let mut empty = ShadowCache::open(
        &temp.path().join("fresh"),
        [base.as_path(), changed.as_path(), output.as_path()],
        || true,
    )
    .unwrap();
    let stats = baked
        .reconcile(
            &mut empty,
            baked.selections(),
            ShadowWork {
                source_bytes: 0,
                staged_bytes: 0,
                publish_bytes: 0,
                ..WORK
            },
            || true,
        )
        .unwrap();
    assert_eq!((stats.built, stats.reused), (0, 2));
}

#[test]
fn stock_fallback_for_unknown_material_behavior() {
    let temp = tempfile::tempdir().unwrap();
    let packed = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&world()).unwrap()),
            (MESH_KEY, &mesh()),
        ],
    );
    let compiler = open(&[&packed]);
    let mut base = compiler.world.bases()[0].clone();
    base.alpha = mundus_world::BaseAlpha::Blend { opacity: 0.3 };
    assert_eq!(ShadowLayout::for_base(&base), Err(SourceRaster::Blended));
    base.alpha = mundus_world::BaseAlpha::Mask { cutoff: 0.5 };
    base.base_color_texture = None;
    assert_eq!(
        ShadowLayout::for_base(&base),
        Err(SourceRaster::MissingMask)
    );
    assert_eq!(
        ShadowLayout::for_base(&compiler.world.bases()[2]),
        Err(SourceRaster::Primitive)
    );
}

#[test]
fn sparse_reconciliation_preserves_other_products_across_writers_and_edits() {
    let temp = tempfile::tempdir().unwrap();
    let mut record = world();
    let mut other_mesh = record["meshes"][0].clone();
    other_mesh["id"] = json!("other");
    other_mesh["key"] = json!("other.mesh");
    record["meshes"].as_array_mut().unwrap().push(other_mesh);
    let mut other_body = mesh();
    other_body[..4].copy_from_slice(&0.5f32.to_le_bytes());
    let base = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&record).unwrap()),
            (MESH_KEY, &mesh()),
            ("other.mesh", &other_body),
        ],
    );
    let output = ShadowCache::beside(&base).unwrap();
    let compiler = open(&[&base]);
    let open_cache = || ShadowCache::open(&output, [base.as_path()], || true).unwrap();
    let mut first = open_cache();
    let mut second = open_cache();
    let one = [("other", ShadowLayout::Position)];
    assert_eq!(
        compiler
            .reconcile(&mut first, one, WORK, || true)
            .unwrap()
            .built,
        1
    );
    let race = compiler
        .reconcile(&mut second, one, WORK, || true)
        .unwrap_err();
    assert_eq!(
        race.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    let rest = prewarm(&output, std::slice::from_ref(&base), || true).unwrap();
    assert_eq!((rest.built, rest.reused), (2, 1));
    other_body[..4].copy_from_slice(&0.75f32.to_le_bytes());
    let overlay = pack(temp.path(), "overlay", &[("other.mesh", &other_body)]);
    let modified = open(&[&base, &overlay]);
    let old_recipe = compiler
        .recipe("other", ShadowLayout::Position)
        .unwrap()
        .unwrap();
    assert!(
        modified
            .lookup(&old_recipe, &first, WORK.product_header_bytes)
            .is_err()
    );
    let changed = prewarm(&output, &[base, overlay], || true).unwrap();
    assert_eq!((changed.built, changed.reused), (1, 2));
}

#[test]
fn registered_caster_startup_seals_mixed_sources_and_reuses_opaque_geometry_after_rgb_change() {
    let temp = tempfile::tempdir().unwrap();
    let base = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&world()).unwrap()),
            (MESH_KEY, &mesh()),
        ],
    );
    let compiler = open(&[&base]);
    let overlay = temp.path().join("assets");
    fs::create_dir(&overlay).unwrap();
    let source = Vfs::new(vec![
        Mount::packed(&base).unwrap(),
        Mount::loose(&overlay).unwrap(),
    ]);
    let cache_path = temp.path().join("cache");
    let prepare = |source, world| {
        let mut cache =
            ShadowCache::open(&cache_path, [base.as_path(), overlay.as_path()], || true).unwrap();
        prewarm_registered(
            source,
            world,
            &mut cache,
            &[],
            WORK.working_bytes,
            || true,
            |asset| asset.key == MESH_KEY,
        )
        .unwrap()
    };
    let cold = prepare(&source, &compiler.world);
    assert_eq!((cold.stats().built, cold.stats().reused), (2, 0));
    assert!(cold.stats().source_bytes > 0);
    let product = cold
        .product(&compiler.world.meshes()[0], ShadowLayout::Position)
        .unwrap();
    let bytes = product
        .read_tier(0, product.read_bound(0).unwrap())
        .unwrap();

    fs::write(overlay.join("mask.rgba8"), [255, 0, 0, 255]).unwrap();
    let canonical =
        Arc::new(WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let world = crate::records::cooked_world_view(&source, &canonical).unwrap();
    assert_eq!(world.bases()[0].base_color_texture.as_deref(), Some("mask"));
    let changed = prepare(&source, &world);
    assert_eq!((changed.stats().built, changed.stats().reused), (0, 2));
    assert_eq!(
        (changed.stats().source_bytes, changed.stats().staged_bytes),
        (0, 0)
    );
    let reused = changed
        .product(&world.meshes()[0], ShadowLayout::Position)
        .unwrap();
    assert_eq!(reused.fingerprint(), product.fingerprint());
    assert_eq!(
        reused.read_tier(0, reused.read_bound(0).unwrap()).unwrap(),
        bytes
    );
}

#[test]
fn registered_caster_budget_miss_keeps_stock_and_reuses_other_warm_layouts() {
    let temp = tempfile::tempdir().unwrap();
    let base = pack(
        temp.path(),
        "base",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&world()).unwrap()),
            (MESH_KEY, &mesh()),
        ],
    );
    let compiler = open(&[&base]);
    let asset = &compiler.world.meshes()[0];
    let mut cache =
        ShadowCache::open(&temp.path().join("cache"), [base.as_path()], || true).unwrap();
    let warm = compiler
        .reconcile(
            &mut cache,
            [(asset.id.as_str(), ShadowLayout::Position)],
            WORK,
            || true,
        )
        .unwrap();
    assert_eq!(warm.built, 1);
    let accepted = prewarm_registered(
        &compiler.source,
        &compiler.world,
        &mut cache,
        &[],
        0,
        || true,
        |asset| asset.key == MESH_KEY,
    )
    .unwrap();
    let stats = accepted.stats();
    assert_eq!((stats.built, stats.reused, stats.budget_skipped), (0, 1, 1));
    assert_eq!((stats.source_bytes, stats.staged_bytes), (0, 0));
    assert!(accepted.product(asset, ShadowLayout::Position).is_some());
    assert!(accepted.product(asset, ShadowLayout::PositionUv).is_none());
}

#[test]
fn named_stock_parts_share_layouts_across_bases_and_reuse_depth_after_a_leaf_rgb_edit() {
    use mundus_records::storage::{AUTHORING_KEY, RecordStore};
    use mundus_world::records_native::{
        CatalogInputs, PreparedModel, PreparedModelSlot, ResourceBindings,
    };

    let temp = tempfile::tempdir().unwrap();
    let records = tempfile::tempdir_in(temp.path()).unwrap();
    crate::staged_file(records.path(), AUTHORING_KEY)
        .unwrap()
        .write_all(
            br#"
package "test.shadow" version=1 release=1 next="0x4" {
    requires "mundus.core" 1
    put "test.shadow:0x1" "mundus.native.model" version=1 {
        field "payload" "tree.glb"
    }
    put "test.shadow:0x2" "mundus.native.base-object" version=4 {
        struct "visual" {
            struct "geometry" {
                field "kind" "model"
                field "model" "test.shadow:0x1"
            }
        }
    }
    put "test.shadow:0x3" "mundus.native.base-object" version=4 {
        struct "visual" {
            struct "geometry" {
                field "kind" "model"
                field "model" "test.shadow:0x1"
            }
        }
    }
}
"#,
        )
        .unwrap();
    let authoring = Vfs::new(vec![Mount::loose(records.path()).unwrap()]);
    let store = RecordStore::open_for_cooking(&authoring, &crate::records::registry().unwrap())
        .unwrap()
        .unwrap();

    let mut header = WorldIndex::from_bytes(&serde_json::to_vec(&world()).unwrap()).unwrap();
    let mut leaves = header.meshes[0].clone();
    leaves.id = "leaves".into();
    leaves.key = "leaves.mesh".into();
    let leaf_key = leaves.key.clone();
    header.meshes.push(leaves);
    header.record_bases = ["tree", "tree-variant"]
        .into_iter()
        .zip(["test.shadow:0x2", "test.shadow:0x3"])
        .map(|(id, key)| RecordBase {
            id: id.into(),
            definition: key.parse().unwrap(),
            origin: None,
        })
        .collect();
    let header = Arc::new(header);
    let resources = ResourceBindings {
        models: BTreeMap::from([(
            "test.shadow:0x1".parse().unwrap(),
            PreparedModel {
                bounds: header.meshes[0].bounds,
                slots: vec![
                    PreparedModelSlot {
                        mesh: MESH_KEY.into(),
                        slot: Some("bark".into()),
                        color: [1.0; 3],
                        alpha: BaseAlpha::Opaque {},
                        base_color_texture: None,
                        metallic_roughness_texture: None,
                    },
                    PreparedModelSlot {
                        mesh: leaf_key.clone(),
                        slot: Some("leaves".into()),
                        color: [1.0; 3],
                        alpha: BaseAlpha::Mask { cutoff: 0.5 },
                        base_color_texture: Some("mask.rgba8".into()),
                        metallic_roughness_texture: None,
                    },
                ],
            },
        )]),
        ..ResourceBindings::default()
    };
    let mesh_body = mesh();
    let base = pack(
        temp.path(),
        "base",
        &[
            (MESH_KEY, &mesh_body),
            (&leaf_key, &mesh_body),
            ("mask.rgba8", &[0, 0, 0, 255]),
        ],
    );
    let rgb_patch = pack(temp.path(), "rgb", &[("mask.rgba8", &[255, 0, 0, 255])]);
    let base_mount = Mount::packed(&base).unwrap();
    let build = |assets: &Vfs| {
        let catalog = CatalogInputs::resolve_with_resources(&header, &store, &resources)
            .unwrap()
            .build(assets, None)
            .unwrap();
        let world = NativeWorld::new(header.clone(), Arc::new(catalog)).unwrap();
        let mut cache = ShadowCache::open(
            &temp.path().join("cache"),
            [base.as_path(), rgb_patch.as_path()],
            || true,
        )
        .unwrap();
        prewarm_registered(
            assets,
            &world,
            &mut cache,
            &[],
            WORK.working_bytes,
            || true,
            |_| true,
        )
        .unwrap()
    };
    let cold = build(&Vfs::new(vec![base_mount.clone()]));
    let rgb = build(&Vfs::new(vec![
        base_mount,
        Mount::packed(&rgb_patch).unwrap(),
    ]));
    assert_eq!((cold.stats().built, cold.stats().reused), (2, 0));
    assert_eq!((rgb.stats().built, rgb.stats().reused), (0, 2));
    assert_eq!((rgb.stats().source_bytes, rgb.stats().staged_bytes), (0, 0));
    for (asset, layout, wrong_layout) in [
        (
            &header.meshes[0],
            ShadowLayout::Position,
            ShadowLayout::PositionUv,
        ),
        (
            &header.meshes[1],
            ShadowLayout::PositionUv,
            ShadowLayout::Position,
        ),
    ] {
        let before = cold.product(asset, layout).unwrap();
        let after = rgb.product(asset, layout).unwrap();
        assert_eq!(before.fingerprint(), after.fingerprint());
        assert!(rgb.product(asset, wrong_layout).is_none());
    }
}

#[test]
fn capture_pins_exact_loose_winner_and_attests_stock_tiers_after_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let original = mesh();
    let mut replacement = original.clone();
    replacement[..4].copy_from_slice(&0.25f32.to_le_bytes());
    let base = pack(temp.path(), "base", &[(MESH_KEY, &original)]);
    let loose = tempfile::tempdir_in(temp.path()).unwrap();
    crate::staged_file(loose.path(), MESH_KEY)
        .unwrap()
        .write_all(&replacement)
        .unwrap();
    let loose_mount = Mount::loose(loose.path()).unwrap();
    let packed_mount = Mount::packed(&base).unwrap();
    let mixed = Vfs::new(vec![packed_mount.clone(), loose_mount.clone()]);
    let reversed = Vfs::new(vec![loose_mount, packed_mount.clone()]);
    let packed = Vfs::new(vec![packed_mount]);
    let world = WorldIndex::from_bytes(&serde_json::to_vec(&world()).unwrap()).unwrap();
    let mesh = Arc::new(world.meshes[0].clone());
    let len = original.len() as u64;
    let capture = |vfs, grant| {
        ShadowMeshSource::capture(vfs, mesh.clone(), grant, false, || true)
            .unwrap()
            .unwrap()
    };
    assert!(ShadowMeshSource::capture(&mixed, mesh.clone(), len - 1, false, || true).is_err());
    let layout = ShadowLayout::PositionUv;
    let old = capture(&mixed, len);
    let packed_source = capture(&packed, 0);
    let lower = capture(&reversed, len);
    assert_eq!(old.captured_bytes(), len);
    assert_eq!(packed_source.captured_bytes(), 0);
    assert_ne!(old.recipe(layout).key(), lower.recipe(layout).key());
    assert_eq!(
        lower.recipe(layout).key(),
        packed_source.recipe(layout).key()
    );
    assert_eq!(
        packed_source.recipe(layout).key(),
        ShadowRecipe::resolve(&packed, &mesh, layout, false)
            .unwrap()
            .unwrap()
            .key()
    );
    fs::write(loose.path().join(MESH_KEY), &original).unwrap();
    let new = capture(&mixed, len);
    assert_eq!(new.recipe(layout).key(), packed_source.recipe(layout).key());
    let consumed = |bytes: &[u8], level| {
        let range = mesh.range(level).unwrap();
        let tier = &bytes[range.start as usize..range.end as usize];
        mundus_vfs::ResourceFingerprint {
            len: tier.len() as u64,
            digest: *blake3::hash(tier).as_bytes(),
        }
    };
    assert_eq!(
        old.captured_tier_fingerprint(0),
        Some(consumed(&replacement, 0))
    );
    assert_ne!(
        old.captured_tier_fingerprint(0),
        Some(consumed(&original, 0))
    );
    assert_eq!(
        new.captured_tier_fingerprint(0),
        Some(consumed(&original, 0))
    );
    assert_eq!(
        old.captured_tier_fingerprint(1),
        new.captured_tier_fingerprint(1)
    );
    assert!(new.captured_tier_fingerprint(2).is_none());
    let output = temp.path().join("cache");
    let mut cache = ShadowCache::open(&output, [base.as_path(), loose.path()], || true).unwrap();
    let work = ShadowWork {
        source_bytes: 0,
        ..WORK
    };
    let built = cache.reconcile_asset(&old, layout, work, || true).unwrap();
    assert_eq!((built.built, built.source_bytes), (1, 0));
    let product = cache
        .lookup_asset(&old, layout, WORK.product_header_bytes)
        .unwrap()
        .unwrap();
    let tier = product
        .read_tier(0, product.read_bound(0).unwrap())
        .unwrap();
    assert_eq!(tier[..4], replacement[..4]);
    assert!(
        cache
            .lookup_asset(&new, layout, WORK.product_header_bytes)
            .unwrap()
            .is_none()
    );
    // A packed producer warms the identical product for the recaptured loose winner.
    let built = cache
        .reconcile_asset(&packed_source, layout, WORK, || true)
        .unwrap();
    assert_eq!(built.built, 1);
    let warm = cache
        .reconcile_asset(
            &new,
            layout,
            ShadowWork {
                staged_bytes: 0,
                publish_bytes: 0,
                ..work
            },
            || true,
        )
        .unwrap();
    assert_eq!(
        (
            warm.reused,
            warm.built,
            warm.source_bytes,
            warm.staged_bytes
        ),
        (1, 0, 0, 0)
    );
}

#[test]
fn revoked_capture_and_transaction_do_not_install_an_asset() {
    use std::cell::Cell;
    let loose = tempfile::tempdir().unwrap();
    let bytes = mesh();
    crate::staged_file(loose.path(), MESH_KEY)
        .unwrap()
        .write_all(&bytes)
        .unwrap();
    let vfs = Vfs::new(vec![Mount::loose(loose.path()).unwrap()]);
    let record = WorldIndex::from_bytes(&serde_json::to_vec(&world()).unwrap()).unwrap();
    let asset = Arc::new(record.meshes[0].clone());
    let first_check = Cell::new(true);
    assert!(
        ShadowMeshSource::capture(&vfs, asset.clone(), bytes.len() as u64, false, || {
            first_check.replace(false)
        })
        .is_err()
    );
    let source = ShadowMeshSource::capture(&vfs, asset, bytes.len() as u64, false, || true)
        .unwrap()
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("cache");
    let mut cache = ShadowCache::open(&output, [loose.path()], || true).unwrap();
    // The VFS publisher creates its lock after compilation and polls revocation
    // while holding it before the catalog commit.
    let current = || !output.join("publish.lock").exists();
    assert!(
        cache
            .reconcile_asset(&source, ShadowLayout::Position, WORK, current)
            .is_err()
    );
    assert!(
        cache
            .lookup_asset(&source, ShadowLayout::Position, WORK.product_header_bytes)
            .unwrap()
            .is_none()
    );
    let mut cache = ShadowCache::open(&output, [loose.path()], || true).unwrap();
    let recovered = cache
        .reconcile_asset(&source, ShadowLayout::Position, WORK, || true)
        .unwrap();
    assert_eq!(recovered.built, 1);
}
