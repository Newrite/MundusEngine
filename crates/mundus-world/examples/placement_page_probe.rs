use std::collections::HashMap;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use mundus_records::{Registry, storage::RecordStore};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    Bounds, NativeWorld, PlacementPages, Space, SpaceScene, WORLD_INDEX_KEY, WorldIndex,
    WorldRepresentation,
    records_native::{self, NativeCatalog},
};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [mount, root, mode] = args.as_slice() else {
        return Err("usage: placement_page_probe <packed|loose> <root> <near|full|verify>".into());
    };
    let start = Instant::now();
    let mount = match mount.as_str() {
        "packed" => Mount::packed(Path::new(root))?,
        "loose" => Mount::loose(Path::new(root))?,
        _ => return Err("expected a packed or loose mount".into()),
    };
    let vfs = Vfs::new(vec![mount]);
    println!("mount_ms={:.3}", start.elapsed().as_secs_f64() * 1000.0);
    let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
    let catalog = if header.record_bases.is_empty() {
        NativeCatalog::default()
    } else {
        let mut registry = Registry::new();
        let records = if header.representation == WorldRepresentation::Authoring {
            records_native::register(&mut registry).map_err(std::io::Error::other)?;
            RecordStore::open_for_cooking(&vfs, &registry)?
        } else {
            RecordStore::open(&vfs, &registry)?
        }
        .ok_or("bound world requires an active Records profile")?;
        NativeCatalog::build(&header, &records, &vfs, None).map_err(std::io::Error::other)?
    };
    let world = Arc::new(NativeWorld::new(header, Arc::new(catalog))?);
    let space = world
        .space(&world.spawn.space)
        .ok_or("unknown spawn space")?;
    match mode.as_str() {
        "near" => probe_near(&vfs, world.clone(), space),
        "full" => {
            let start = Instant::now();
            let bytes = vfs.read(&space.scene)?;
            let read_secs = start.elapsed().as_secs_f64();
            let start = Instant::now();
            let scene = SpaceScene::from_bytes(&bytes)?;
            let decode_secs = start.elapsed().as_secs_f64();
            let start = Instant::now();
            world.check_scene(space, &scene)?;
            println!(
                "bytes={} rows={} read_ms={:.3} decode_ms={:.3} validate_ms={:.3}",
                bytes.len(),
                scene.placements.len(),
                read_secs * 1000.0,
                decode_secs * 1000.0,
                start.elapsed().as_secs_f64() * 1000.0,
            );
            Ok(())
        }
        "verify" => verify_all(&vfs, world.clone(), space),
        _ => Err("expected near, full or verify".into()),
    }
}

fn probe_near(vfs: &Vfs, world: Arc<NativeWorld>, space: &Space) -> Result<(), Box<dyn Error>> {
    const RADIUS: f32 = 128.0;
    let [x, _, z] = world.spawn.pose.translation;
    let window = Bounds {
        min: [x - RADIUS, space.bounds.min[1], z - RADIUS],
        max: [x + RADIUS, space.bounds.max[1], z + RADIUS],
    };
    let index_key = PlacementPages::index_key(&world.id, &space.id);
    let index_bytes = vfs.resource_len(&index_key)?;
    let start = Instant::now();
    let pages = PlacementPages::read(vfs, world, &space.id)?;
    let index_secs = start.elapsed().as_secs_f64();

    let start = Instant::now();
    let (mut selected, mut page_bytes, mut rows) = (0, 0, 0);
    for page in pages.overlapping(window) {
        selected += 1;
        page_bytes += page.byte_len();
        rows += pages.read_page(page.id)?.len();
    }
    println!(
        "bounds={window:?} index_bytes={index_bytes} index_ms={:.3} pages={selected}/{} \
         page_bytes={page_bytes} rows={rows}/{} page_ms={:.3} all_page_bytes={}",
        index_secs * 1000.0,
        pages.pages().len(),
        pages.placement_count(),
        start.elapsed().as_secs_f64() * 1000.0,
        pages
            .pages()
            .iter()
            .map(|page| page.byte_len())
            .sum::<u64>(),
    );
    Ok(())
}

fn verify_all(vfs: &Vfs, world: Arc<NativeWorld>, space: &Space) -> Result<(), Box<dyn Error>> {
    let pages = PlacementPages::read(vfs, world, &space.id)?;
    let mut scene = SpaceScene::from_bytes(&vfs.read(&space.scene)?)?;
    let placements = std::mem::take(&mut scene.placements);
    if pages.read_metadata()? != scene {
        return Err("page index metadata differs from the cooked scene".into());
    }

    let mut remaining: HashMap<_, _> = placements
        .iter()
        .map(|row| (row.id.as_str(), row))
        .collect();
    for page in pages.pages() {
        for row in pages.read_page(page.id)? {
            if remaining.remove(row.id.as_str()) != Some(&row) {
                return Err(format!("missing, duplicated or changed placement {}", row.id).into());
            }
        }
    }
    if !remaining.is_empty() {
        return Err(format!("{} placements are missing from the pages", remaining.len()).into());
    }
    println!(
        "verified_placements={} verified_pages={}",
        placements.len(),
        pages.pages().len()
    );
    Ok(())
}
