use super::*;
use mundus_vfs::publish;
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

#[test]
#[ignore = "requires the current packed Coastal forest geometry"]
fn coastal_opaque_c3_products_reopen_against_the_exact_stock_tier() {
    use mundus_world::{BaseAlpha, hlod::forest_geometry::ForestGeometry};
    const POLICY: &str = "settings/opaque-coarse-shadow.json";
    let input =
        PathBuf::from(std::env::var_os("MUNDUS_FOREST_TIER_PACK").expect("current Coastal pack"));
    let temp = tempfile::tempdir().unwrap();
    let policy_pack = pack(
        temp.path(),
        "policy",
        &[(
            POLICY,
            include_bytes!(
                "../../../../../data/coastal-forest-tiers/settings/opaque-coarse-shadow.json"
            ),
        )],
    );
    let vfs = Arc::new(Vfs::new(vec![
        Mount::packed(&input).unwrap(),
        Mount::packed(&policy_pack).unwrap(),
    ]));
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let forest = ForestGeometry::open(
        vfs.clone(),
        world.clone(),
        "forest-far",
        "settings/forest-far-lods.json",
        262144,
    )
    .unwrap()
    .unwrap();
    let donors: Vec<_> = forest
        .assets()
        .iter()
        .filter(|asset| matches!(asset.alpha, BaseAlpha::Opaque {}))
        .map(|asset| {
            let ordinary = world
                .meshes
                .iter()
                .find(|mesh| mesh.id == asset.source_mesh)
                .unwrap();
            [
                (ordinary, asset.source_lod),
                (&asset.mesh, asset.levels.last().unwrap().variant_lod),
            ]
        })
        .flatten()
        .collect();
    let policy = CoarseOpaqueShadow::read_optional(&vfs).unwrap().unwrap();
    let make_recipe = |mesh| {
        ShadowRecipe::resolve(&vfs, mesh, ShadowLayout::Position)
            .unwrap()
            .unwrap()
            .with_coarse(policy)
    };
    let planned = || {
        donors.iter().map(|&(mesh, _)| {
            let recipe = make_recipe(mesh);
            (recipe.key(), recipe)
        })
    };
    let mut cache = ShadowCache::open(
        &temp.path().join("caster-cache"),
        [input.as_path(), policy_pack.as_path()],
        || true,
    )
    .unwrap();
    let work = ShadowWork {
        source_bytes: 16 << 20,
        staged_bytes: 16 << 20,
        publish_bytes: 32 << 20,
        ..WORK
    };
    let cold = cache.reconcile_recipes(planned(), work, || true).unwrap();
    println!("coarse donor cook {cold:?}");
    assert_eq!(cold.built, donors.len());
    assert!(cold.generated > 0 && cold.generated < donors.len());
    let warm = cache.reconcile_recipes(planned(), work, || true).unwrap();
    assert_eq!(warm.reused, cold.built);
    assert_eq!(warm.reused_generated, cold.generated);

    let positions = |bytes: &[u8]| -> Vec<[f32; 3]> {
        bytes
            .chunks_exact(12)
            .map(|vertex| {
                std::array::from_fn(|axis| {
                    let start = axis * 4;
                    f32::from_le_bytes(vertex[start..start + 4].try_into().unwrap())
                })
            })
            .collect()
    };
    for (mesh, level) in &donors {
        let source = ShadowMeshSource::capture(&vfs, Arc::new((*mesh).clone()), 0, || true)
            .unwrap()
            .unwrap();
        assert!(
            source
                .coarse_recipe(ShadowLayout::PositionUv)
                .unwrap()
                .is_none()
        );
        let configured = source
            .coarse_recipe(ShadowLayout::Position)
            .unwrap()
            .unwrap();
        assert_ne!(
            configured.key(),
            source.recipe(ShadowLayout::Position).key()
        );
        let product = cache
            .lookup_prepared_asset(&configured, WORK.product_header_bytes)
            .unwrap()
            .unwrap();
        assert_eq!(product.generated_source_level(), Some(*level));
        assert_eq!(product.min_directional_texel_meters(), Some(6.0));
        let exact = &product.tiers()[*level];
        let Some(generated) = product.generated_tier() else {
            println!(
                "{} level {level}: {} triangles, exact fallback",
                mesh.id,
                exact.indices / 3
            );
            continue;
        };
        let streams = [
            (
                exact.vertices,
                product.read_tier(*level, WORK.source_bytes).unwrap(),
            ),
            (
                generated.vertices,
                product.read_generated(WORK.source_bytes).unwrap(),
            ),
        ]
        .map(|(vertices, body)| {
            let (verts, indices) = body.split_at(vertices as usize * 12);
            let indices = indices
                .chunks_exact(4)
                .map(|i| u32::from_le_bytes(i.try_into().unwrap()))
                .collect::<Vec<_>>();
            (positions(verts), indices)
        });
        let proof = coarse_projection::compare_independent(
            mesh.bounds,
            (&streams[0].0, &streams[0].1),
            (&streams[1].0, &streams[1].1),
            6.0,
        )
        .unwrap();
        println!(
            "{} level {level}: {} -> {} triangles, held-out {proof:?}",
            mesh.id,
            exact.indices / 3,
            generated.indices / 3
        );
        assert!(proof.iter().all(|result| result.missing <= 0.04
            && result.added <= 0.04
            && result.depth_meters <= 6.0));
    }

    let (mesh, _) = donors[0];
    let old = make_recipe(mesh).key();
    let mut override_body = vfs.read(&mesh.key).unwrap();
    override_body[0] ^= 1;
    let edited_pack = pack(temp.path(), "mesh-edit", &[(&mesh.key, &override_body)]);
    let edited = Vfs::new(vec![
        Mount::packed(&input).unwrap(),
        Mount::packed(&policy_pack).unwrap(),
        Mount::packed(&edited_pack).unwrap(),
    ]);
    let source = ShadowMeshSource::capture(&edited, Arc::new(mesh.clone()), 0, || true)
        .unwrap()
        .unwrap();
    let revised = source
        .coarse_recipe(ShadowLayout::Position)
        .unwrap()
        .unwrap();
    assert_ne!(revised.key(), old);
    assert!(
        cache
            .lookup_prepared_asset(&revised, WORK.product_header_bytes)
            .unwrap()
            .is_none()
    );
}

fn pack(root: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let dir = tempfile::tempdir_in(root).unwrap();
    for &(key, bytes) in files {
        crate::staged_file(dir.path(), key)
            .unwrap()
            .write_all(bytes)
            .unwrap();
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
    let mut masked = record["base_objects"][0].clone();
    masked["id"] = json!("masked");
    masked["alpha"] = json!({"mode":"mask","cutoff":0.5});
    masked["base_color_texture"] = json!("mask");
    record["base_objects"].as_array_mut().unwrap().push(masked);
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
    let work = ShadowWork::for_asset(recipe.mesh(), layout).unwrap();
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
    let mut record = world();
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
    record["base_objects"][0]["color"] = json!([0.3, 0.2, 0.1]);
    record["base_objects"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap()["alpha"]["cutoff"] = json!(0.87);
    let overlay = pack(
        temp.path(),
        "material",
        &[
            (WORLD_INDEX_KEY, &serde_json::to_vec(&record).unwrap()),
            ("mask.rgba8", &[0, 0, 0, 127]),
        ],
    );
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
    let record = WorldIndex::from_bytes(&serde_json::to_vec(&world()).unwrap()).unwrap();
    let mut base = record.base_objects[0].clone();
    base.alpha = mundus_world::BaseAlpha::Blend { opacity: 0.3 };
    assert_eq!(ShadowLayout::for_base(&base), Err(SourceRaster::Blended));
    base.alpha = mundus_world::BaseAlpha::Mask { cutoff: 0.5 };
    assert_eq!(
        ShadowLayout::for_base(&base),
        Err(SourceRaster::MissingMask)
    );
    assert_eq!(
        ShadowLayout::for_base(&record.base_objects[1]),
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
    let mut other_base = record["base_objects"][0].clone();
    other_base["id"] = json!("other-base");
    other_base["geometry"]["mesh"] = json!("other");
    record["base_objects"]
        .as_array_mut()
        .unwrap()
        .push(other_base);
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
        ShadowMeshSource::capture(vfs, mesh.clone(), grant, || true)
            .unwrap()
            .unwrap()
    };
    assert!(ShadowMeshSource::capture(&mixed, mesh.clone(), len - 1, || true).is_err());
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
        ShadowRecipe::resolve(&packed, &mesh, layout)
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
        ShadowMeshSource::capture(&vfs, asset.clone(), bytes.len() as u64, || first_check
            .replace(false))
        .is_err()
    );
    let source = ShadowMeshSource::capture(&vfs, asset, bytes.len() as u64, || true)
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
