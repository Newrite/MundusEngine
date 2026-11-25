//! Replay cooked page coverage and observed stream events for the fixed Coastal C3 turn.

use mundus_vfs::{Mount, Vfs};
use mundus_world::{BaseAlpha, PlacementPageId, PlacementPages, WORLD_INDEX_KEY, WorldIndex};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

mod shadow_tile_replay;
use shadow_tile_replay::{GUARD_METERS, SUN_DIRECTION, TEXEL_METERS, TILE_LIMIT, receiver_corners};
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the replay inputs lack physical completion receipts"
    )
)]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the replay inputs lack physical completion receipts"
    )
)]
#[path = "../src/render/shadow_lod/tile_pages.rs"]
mod tile_pages;
use tile_coverage::{TileGrid, WorldBounds};
use tile_pages::{Pending, TileAdmission, TilePages};

fn visit_csv(
    path: &Path,
    expected_prefix: &str,
    mut visit: impl FnMut(&[&str]) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let mut lines = BufReader::new(File::open(path)?).lines();
    let header = lines.next().ok_or("empty CSV")??;
    let header = header.trim_start_matches('\u{feff}');
    if !header.starts_with(expected_prefix) {
        return Err(format!("unexpected CSV header: {}", path.display()).into());
    }
    let columns = header.split(',').count();
    for line in lines {
        let line = line?;
        let fields: Vec<_> = line.split(',').collect();
        if line.contains('"') || fields.len() != columns {
            return Err(format!("unexpected CSV record: {}", path.display()).into());
        }
        visit(&fields)?;
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let pack = args.next().ok_or("expected canonical cooked pack")?;
    let page_trace = args.next().ok_or("expected archived placement-pages.csv")?;
    let texture_trace = args.next().ok_or("expected archived textures.csv")?;
    let vfs = Vfs::new(vec![Mount::packed(Path::new(&pack))?]);
    let world = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
    let source = PlacementPages::read(&vfs, world.clone(), "coastal-highlands")?;
    // The replay's bound applies to index entries independently of GPU work.
    let grid = TileGrid::new(SUN_DIRECTION, TEXEL_METERS, 128, TILE_LIMIT)?;
    let started = Instant::now();
    let index_limit = 65_536;
    let mut catalog = TilePages::new(source.pages().len(), index_limit);
    let bases: BTreeMap<_, _> = world
        .base_objects
        .iter()
        .map(|base| (base.id.as_str(), base))
        .collect();
    let mut texture_pages = BTreeMap::<&str, BTreeSet<PlacementPageId>>::new();
    let mut alpha_pages = 0;
    let mut alpha_links = 0;
    for page in source.pages() {
        let mut needs_alpha = false;
        for base in &page.bases {
            let base = bases
                .get(base.as_str())
                .ok_or("catalog page has unknown base")?;
            if matches!(base.alpha, BaseAlpha::Mask { .. }) {
                needs_alpha = true;
                if let Some(texture) = base.base_color_texture.as_deref()
                    && texture_pages.entry(texture).or_default().insert(page.id)
                {
                    alpha_links += 1;
                    if alpha_links > index_limit {
                        return Err("texture-to-page index capacity exceeded".into());
                    }
                }
            }
        }
        alpha_pages += usize::from(needs_alpha);
        let bound = WorldBounds::new(
            page.bounds.min.map(f64::from),
            page.bounds.max.map(f64::from),
        )
        .ok_or("invalid cooked page bound")?;
        let tiles = grid.caster_tiles(bound, TEXEL_METERS * 3.)?;
        catalog
            .set_page(page.id, tiles, needs_alpha)
            .map_err(|e| format!("catalog: {e:?}"))?;
    }
    catalog
        .finish_catalog()
        .map_err(|e| format!("catalog: {e:?}"))?;
    let catalog_time = started.elapsed();

    let mut observed_pages = BTreeSet::new();
    let mut discarded_events = 0;
    visit_csv(
        Path::new(&page_trace),
        "cell_x,cell_z,shard,requested,prepared,published,applied,GPU ready,discarded",
        |fields| {
            let id = PlacementPageId {
                cell: [fields[0].parse()?, fields[1].parse()?],
                shard: fields[2].parse()?,
            };
            if !fields[7].is_empty() {
                observed_pages.insert(id);
            }
            if !fields[8].is_empty() {
                discarded_events += 1;
                catalog
                    .withdraw_page(id)
                    .map_err(|e| format!("page discard: {e:?}"))?;
            }
            Ok(())
        },
    )?;

    // Stream publications carry the actual image allocation and its first physical mip.
    // It can revoke dependent work. Exact draw/material preparation is required to confirm it.
    let mut tails = BTreeMap::<String, (String, u32)>::new();
    let mut tail_changes = 0;
    let mut affected_pages = 0;
    visit_csv(
        Path::new(&texture_trace),
        "frame,event,texture,main_mip,portal_mip,mip,width,height,mip_count,start,end,logical_bytes,read_bound,payload_bytes_read,gpu_texture,",
        |fields| {
            let texture = fields[2];
            let Some(pages) = texture_pages.get(texture) else {
                return Ok(());
            };
            let changed = match fields[1] {
                "bind" | "upgrade" | "downgrade" if !fields[14].is_empty() => {
                    let mip = fields[5].parse()?;
                    let changed = tails
                        .get(texture)
                        .is_none_or(|(id, tier)| id != fields[14] || *tier != mip);
                    if changed {
                        tails.insert(texture.to_owned(), (fields[14].to_owned(), mip));
                    }
                    changed
                }
                "evict" => tails.remove(texture).is_some(),
                _ => false,
            };
            if changed {
                tail_changes += 1;
                affected_pages += pages.len();
                for &id in pages {
                    catalog
                        .withdraw_page(id)
                        .map_err(|e| format!("alpha withdrawal: {e:?}"))?;
                }
            }
            Ok(())
        },
    )?;

    // Replay a fixed receiver pose. The independent page and texture traces
    // supply observations at their own frames.
    let corners = receiver_corners(
        [10013.977, 250.00008, 5152.],
        [-0.024828957, 0.7060107, 0.024782583, 0.7073318],
    );
    let footprint = grid.receiver_footprint(&corners, GUARD_METERS)?;
    let mut required = BTreeSet::new();
    let mut awaiting_coverage = 0;
    let mut awaiting_calibration = 0;
    let mut admission = TileAdmission::new(16 * 1024 * 1024);
    let mut remaining = Duration::from_micros(250);
    for tile in footprint.tiles().iter() {
        required.extend(
            catalog
                .required_pages(tile)
                .map_err(|e| format!("demand: {e:?}"))?,
        );
        match admission.reserve(tile, &catalog, None, &mut remaining) {
            Err(Pending::CasterCoverage) => awaiting_coverage += 1,
            Err(Pending::Calibration) => awaiting_calibration += 1,
            _ => return Err("archive unexpectedly admitted uncalibrated work".into()),
        }
    }
    println!(
        "pages={} alpha_pages={alpha_pages} alpha_page_links={alpha_links} tile_page_links={} index_build_us={}",
        source.pages().len(),
        catalog.page_links(),
        catalog_time.as_micros()
    );
    println!(
        "observed_ready_pages={} discarded_events={discarded_events} alpha_tail_changes={tail_changes} alpha_page_withdrawals={affected_pages}",
        observed_pages.len()
    );
    println!(
        "return_tiles={} required_pages={} never_observed_ready={} awaiting_coverage={awaiting_coverage} awaiting_calibration={awaiting_calibration} submitted=0",
        footprint.tiles().count(),
        required.len(),
        required.difference(&observed_pages).count()
    );
    Ok(())
}
