use super::*;
use mundus_vfs::publish;
use serde_json::{Value, json};
use std::sync::Arc;

const MESH_KEY: &str = "world/portal-lab/meshes/receiver.mesh";
const WORK: ShadowWork = ShadowWork {
    source_bytes: 1 << 20,
    product_header_bytes: 1 << 20,
    staged_bytes: 1 << 20,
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
