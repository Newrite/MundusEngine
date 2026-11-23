use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{BaseGeometry, PlacementPages, WORLD_INDEX_KEY, WorldIndex};

const PACKS: [&str; 3] = [
    "target/cooked-placement-pages/coastal-pack",
    "artifacts/rtgi-120/far-sun-runtime/spawn-pack",
    "artifacts/rtgi-120/sun-horizon-wide/union-pack",
];
const PRODUCT: &str =
    "hlod/coastal-highlands/coastal-highlands/coastal-shore/groups/cell/37/19.bin";

#[test]
#[ignore = "requires pinned Coastal packs under MUNDUS_COASTAL_INPUTS"]
fn coastal_cli_reuses_current_products_and_reconciles_authored_overrides() {
    let root = PathBuf::from(std::env::var_os("MUNDUS_COASTAL_INPUTS").expect("MundusEngine root"));
    let source = PACKS.map(|path| root.join(path));
    let recipe = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/coastal-shore");
    let run = tempfile::tempdir().unwrap();
    let derived = run.path().join("derived");

    let cold = cook(&recipe, &derived, &source);
    assert!(cold.contains("products=1 built=1 reused=0"), "{cold}");
    let warm = cook(&recipe, &derived, &source);
    assert!(warm.contains("products=1 built=0 reused=1"), "{warm}");
    for field in [
        "decoded_pages",
        "placement_input_bytes",
        "build_placement_bytes",
        "build_mesh_bytes",
        "build_texture_bytes",
        "build_terrain_bytes",
        "build_environment_bytes",
        "written_bytes",
        "catalog_bytes",
    ] {
        assert!(
            warm.split_whitespace()
                .any(|entry| entry == format!("{field}=0")),
            "{warm}"
        );
    }

    let model_mod = model_override(&source, run.path());
    let effective: Vec<_> = source.into_iter().chain([model_mod]).collect();
    let changed = cook(&recipe, &derived, &effective);
    assert!(changed.contains("products=1 built=1 reused=0"), "{changed}");
    assert!(
        changed
            .split_whitespace()
            .any(|entry| entry == "decoded_pages=0"),
        "{changed}"
    );
    let stable = cook(&recipe, &derived, &effective);
    assert!(stable.contains("products=1 built=0 reused=1"), "{stable}");

    let removal = placement_removal(&effective, run.path());
    let effective: Vec<_> = effective.into_iter().chain([removal]).collect();
    let removed = cook(&recipe, &derived, &effective);
    assert!(removed.contains("products=1 built=1 reused=0"), "{removed}");
    let derived = Vfs::new(vec![Mount::packed(&derived).unwrap()]);
    let product: serde_json::Value =
        serde_json::from_slice(&derived.read(PRODUCT).unwrap()).unwrap();
    assert!(!product["inputs"]["terrain"].as_array().unwrap().is_empty());
    assert!(
        product["inputs"]["owners"]
            .as_array()
            .unwrap()
            .iter()
            .all(|owner| { owner["id"]["cell"] != serde_json::json!([37, 19]) })
    );
}

fn cook(recipe: &Path, derived: &Path, source: &[PathBuf]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_mundus-cook"))
        .args(["hlod", "--recipe-root"])
        .arg(recipe)
        .arg(derived)
        .arg("hlod-recipe.json")
        .args(source)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = String::from_utf8(output.stdout).unwrap();
    print!("{receipt}");
    receipt
}

fn model_override(source: &[PathBuf], work: &Path) -> PathBuf {
    let vfs = Vfs::new(
        source
            .iter()
            .map(|pack| Mount::packed(pack).unwrap())
            .collect(),
    );
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let pages = PlacementPages::read(&vfs, world.clone(), "coastal-highlands").unwrap();
    let base_id = &pages
        .pages()
        .iter()
        .find(|page| page.id.cell == [37, 19])
        .unwrap()
        .bases[0];
    let base = world
        .base_objects
        .iter()
        .find(|base| &base.id == base_id)
        .unwrap();
    let BaseGeometry::Mesh { mesh } = &base.geometry else {
        panic!("the pinned Coastal shore donor has authored mesh geometry");
    };
    let mesh = world.meshes.iter().find(|asset| &asset.id == mesh).unwrap();
    let mut body = vfs.read(&mesh.key).unwrap();
    let level = 2;
    let range = mesh.range(level).unwrap();
    let start = range.start as usize;
    let end = range.end as usize;
    let before = mesh.decode_lod(level, &body[start..end]).unwrap();
    let (first, second) = before
        .indices
        .chunks_exact(3)
        .enumerate()
        .find_map(|(triangle, indices)| {
            indices
                .iter()
                .position(|&index| index != indices[0])
                .map(|second| (triangle * 3, triangle * 3 + second))
        })
        .expect("the authored mesh has a nondegenerate triangle");
    let indices = start + (u64::from(mesh.lods[level].vertices) * mesh.vertex_stride()) as usize;
    for byte in 0..4 {
        body.swap(indices + first * 4 + byte, indices + second * 4 + byte);
    }
    let after = mesh.decode_lod(level, &body[start..end]).unwrap();
    assert_ne!(before.indices, after.indices);

    pack_override(work, "model-mod", &mesh.key, &body)
}

fn placement_removal(source: &[PathBuf], work: &Path) -> PathBuf {
    let vfs = Vfs::new(
        source
            .iter()
            .map(|pack| Mount::packed(pack).unwrap())
            .collect(),
    );
    let key = PlacementPages::index_key("coastal-highlands", "coastal-highlands");
    let mut index: serde_json::Value = serde_json::from_slice(&vfs.read(&key).unwrap()).unwrap();
    let pages = index["pages"].as_array_mut().unwrap();
    // This test mod republishes the effective page index after removing the selected
    // authored owners. Lower pack bodies remain unreachable through that index.
    pages.retain(|page| page["id"]["cell"] != serde_json::json!([37, 19]));
    let remaining: u64 = pages
        .iter()
        .map(|page| page["placement_count"].as_u64().unwrap())
        .sum();
    assert!(remaining < index["placement_count"].as_u64().unwrap());
    index["placement_count"] = remaining.into();
    pack_override(
        work,
        "placement-removal",
        &key,
        &serde_json::to_vec(&index).unwrap(),
    )
}

fn pack_override(work: &Path, name: &str, key: &str, body: &[u8]) -> PathBuf {
    let loose = work.join(format!("{name}-loose"));
    let path = loose.join(key);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    let output = work.join(format!("{name}-pack"));
    publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &output).unwrap();
    output
}
