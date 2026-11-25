//! Replay reusable rigid caster packets for the fixed Coastal turn footprint.

use mundus_vfs::{Mount, Vfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

mod shadow_tile_replay;
use shadow_tile_replay::{GUARD_METERS, SUN_DIRECTION, TEXEL_METERS, TILE_LIMIT, receiver_corners};
#[allow(
    dead_code,
    reason = "the packed replay exercises the CPU activation gates"
)]
#[path = "../src/render/shadow_lod/tile_atlas.rs"]
mod tile_atlas;
#[cfg(test)]
#[allow(
    dead_code,
    reason = "native atlas allocation needs the render-device fixture"
)]
#[path = "../src/render/shadow_lod/tile_atlas_gpu.rs"]
mod tile_atlas_gpu;
#[allow(
    dead_code,
    reason = "the packed replay exercises the CPU activation gates"
)]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
#[path = "../src/render/shadow_lod/tile_draws.rs"]
mod tile_draws;
#[allow(
    dead_code,
    reason = "the packed replay exercises the CPU activation gates"
)]
#[path = "../src/render/shadow_lod/tile_pages.rs"]
mod tile_pages;
#[allow(
    dead_code,
    reason = "the packed replay does not submit GPU caster draws"
)]
#[path = "../src/render/shadow_lod/tile_payload.rs"]
mod tile_payload;
#[cfg(test)]
#[allow(dead_code, reason = "the packed replay tests the CPU activation gates")]
#[path = "../src/render/shadow_lod/tile_receiver.rs"]
mod tile_receiver;
use tile_atlas::{AtlasLayout, TileAtlas};
use tile_coverage::TileGrid;
use tile_draws::{DispatchCapacity, DispatchCursor, TileCasterBatches, TileDispatch};
use tile_payload::{CasterAlpha, CasterGeometry, PayloadError, ShadowPageSource};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let pack = args.next().ok_or("expected canonical cooked pack")?;
    let chunk_work = args
        .next()
        .map(|arg| {
            arg.to_str()
                .ok_or("invalid chunk index work")?
                .parse::<u64>()
                .map_err(|_| "invalid chunk index work")
        })
        .transpose()?;
    if args.next().is_some() {
        return Err("expected canonical cooked pack and optional chunk index work".into());
    }
    let start = Instant::now();
    let grid = Arc::new(TileGrid::new(SUN_DIRECTION, TEXEL_METERS, 128, TILE_LIMIT)?);
    let vfs = Vfs::new(vec![Mount::packed(Path::new(&pack))?]);
    let source = ShadowPageSource::open(vfs, "coastal-highlands").map_err(fail)?;
    let mut payloads = source
        .catalog(grid.clone(), 3, 65_536, 32 << 20)
        .map_err(fail)?;
    let index_time = start.elapsed();
    let corners = receiver_corners(
        [10013.977, 250.00008, 5152.],
        [-0.024828957, 0.7060107, 0.024782583, 0.7073318],
    );
    let footprint = grid.receiver_footprint(&corners, GUARD_METERS)?;
    let layout = AtlasLayout::new(128, 3, 160, 16 << 20).ok_or("invalid atlas layout")?;
    let mut atlas = TileAtlas::new(grid.clone(), layout, 16 << 20).ok_or("invalid atlas grid")?;
    assert!(
        atlas
            .receiver_table(&footprint, 3, payloads.coverage(), 1)
            .is_none()
    );

    let mut unique = BTreeSet::new();
    let mut touches = 0;
    let mut empty_columns = 0;
    for tile in footprint.tiles().iter() {
        let pages = payloads
            .coverage()
            .required_pages(tile)
            .map_err(|e| fail(PayloadError::Catalog(e)))?;
        if payloads.coverage().known_empty(tile) {
            empty_columns += 1;
        }
        for page in pages {
            unique.insert(page);
            touches += 1;
        }
    }
    let mut alpha = BTreeSet::new();
    let mut meshes = BTreeSet::new();
    let mut instances = 0;
    let mut groups = 0;
    let mut unresolved = 0;
    let mut max_page_duration = Duration::ZERO;
    let mut arena_ranges = BTreeMap::new();
    let mut arena_end = 0_u32;
    let started_prepare = Instant::now();
    for &id in &unique {
        let started = Instant::now();
        let request = payloads.request(id).ok_or("missing packed page request")?;
        let packet = source.prepare(request, 2 << 20, 1 << 20).map_err(fail)?;
        max_page_duration = max_page_duration.max(started.elapsed());
        assert_eq!(packet.digest.len(), 64);
        assert_eq!(
            (0..source.placement_count(id).ok_or("missing page count")?)
                .filter(|&ordinal| packet.caster(ordinal).is_some())
                .count(),
            packet.poses.len()
        );
        let end = arena_end
            .checked_add(u32::try_from(packet.poses.len())?)
            .ok_or("pose arena size overflow")?;
        arena_ranges.insert(id, arena_end..end);
        arena_end = end;
        instances += packet.poses.len();
        groups += packet.groups.len();
        unresolved += packet.unresolved;
        for group in &packet.groups {
            if let CasterGeometry::Mesh(slot) = group.key.geometry {
                meshes.insert(slot);
            }
            if let CasterAlpha::Mask {
                texture: Some(slot),
                ..
            } = group.key.alpha
            {
                alpha.insert(slot);
            }
        }
        payloads.publish(packet).map_err(fail)?;
    }
    let prepare_time = started_prepare.elapsed();
    let mut covered = 0;
    let mut repeated = 0;
    let mut unresolved_columns = 0;
    let mut instances_per_tile = Vec::new();
    let mut groups_per_tile = Vec::new();
    let mut merged_per_tile = Vec::new();
    let mut index_work_per_tile = Vec::new();
    let mut max_gpu_scratch = 0;
    let mut chunk_counts = Vec::new();
    for tile in footprint.tiles().iter() {
        let packets = payloads
            .column(tile)
            .ok_or("column omitted a prepared page")?;
        covered += 1;
        let mut has_unresolved = false;
        let mut tile_instances = 0;
        let mut tile_groups = 0;
        for (_, packet) in packets {
            repeated += 1;
            has_unresolved |= packet.unresolved > 0;
            tile_instances += packet.poses.len();
            tile_groups += packet.groups.len();
        }
        unresolved_columns += u64::from(has_unresolved);
        instances_per_tile.push(tile_instances);
        groups_per_tile.push(tile_groups);
        let merged = TileCasterBatches::plan(&payloads, tile, 256 << 10)
            .ok_or("tile draw spans exceeded scratch or source coverage")?;
        let mut merged_groups = 0;
        let mut recovered_poses = 0;
        let mut recovered_groups = 0;
        for (_, spans) in merged.draws() {
            merged_groups += 1;
            recovered_groups += spans.len();
            recovered_poses += spans.iter().map(|span| span.poses.len()).sum::<usize>();
        }
        assert_eq!(
            (recovered_groups, recovered_poses),
            (tile_groups, tile_instances)
        );
        let dispatch = merged
            .dispatch(
                |page| arena_ranges.get(&page).cloned(),
                |key| match key.geometry {
                    CasterGeometry::Mesh(slot) => source
                        .world()
                        .meshes
                        .get(slot)?
                        .lods
                        .first()
                        .map(|lod| lod.indices),
                    CasterGeometry::Primitive(_) => None,
                },
            )
            .ok_or("missing or malformed absolute cooked arena span")?;
        assert_eq!(dispatch.candidate_count as usize, tile_instances);
        assert_eq!(dispatch.draws.len(), merged_groups);
        assert_eq!(dispatch.spans.len(), tile_groups);
        for (draw, (key, _)) in dispatch.draws.iter().zip(merged.draws()) {
            assert_eq!(draw.key, key);
            assert!(draw.index_count != 0 && draw.first_output < dispatch.candidate_count);
        }
        index_work_per_tile.push(usize::try_from(dispatch.index_work)?);
        max_gpu_scratch = max_gpu_scratch.max(dispatch.scratch_bytes());
        if let Some(work) = chunk_work
            && dispatch.candidate_count != 0
        {
            chunk_counts.push(check_chunks(&dispatch, work)?);
        }
        assert_eq!(
            TileCasterBatches::plan(&payloads, tile, 0).is_some(),
            tile_groups == 0
        );
        merged_per_tile.push(merged_groups);
    }
    assert_eq!(repeated, touches);
    assert!(
        atlas
            .receiver_table(&footprint, 3, payloads.coverage(), 1)
            .is_none()
    );

    let alpha_bytes = alpha.iter().try_fold(0u64, |sum, &asset| {
        let tail = source
            .alpha_tail(asset)
            .ok_or("invalid packed alpha layout")?;
        sum.checked_add(tail.range.end - tail.range.start)
            .ok_or("alpha working set overflow")
    })?;
    let mut mesh_bytes = 0u64;
    let mut smallest = None;
    for &slot in &meshes {
        let asset = &source.world().meshes[slot];
        let bytes = asset
            .geometry_bytes(0)
            .ok_or("invalid rigid mesh byte layout")?;
        mesh_bytes = mesh_bytes
            .checked_add(bytes)
            .ok_or("mesh working set overflow")?;
        let read = Vfs::range_read_bound(
            asset.range(0).ok_or("invalid rigid mesh range")?,
            asset.byte_len().ok_or("invalid rigid mesh length")?,
        )
        .ok_or("invalid rigid mesh read bound")?;
        if smallest.is_none_or(|(_, bound)| read < bound) {
            smallest = Some((slot, read));
        }
    }
    let mut mesh_indices = 0;
    if let Some((slot, bytes)) = smallest {
        let geometry = source.read_mesh(slot, bytes).map_err(fail)?;
        mesh_indices = geometry.indices.len();
    }
    let mut alpha_read = 0;
    let mut alpha_has_holes = false;
    // Read the smallest authored chain to exercise verified range I/O while
    // keeping replay traffic independent of the large working-set estimate.
    if let Some((texture, tail)) = alpha
        .iter()
        .filter_map(|&slot| Some((slot, source.alpha_tail(slot)?)))
        .min_by_key(|(_, tail)| tail.range.end - tail.range.start)
    {
        let bytes = source.read_alpha(texture, tail.range.end).map_err(fail)?;
        alpha_has_holes = bytes
            .bytes
            .iter()
            .skip(3)
            .step_by(4)
            .any(|&value| value < 255);
        alpha_read = bytes.payload_bytes_read;
    }

    println!(
        "index_us={} packet_prepare_us={} max_page_us={} atlas_bytes={}",
        index_time.as_micros(),
        prepare_time.as_micros(),
        max_page_duration.as_micros(),
        layout.bytes()
    );
    let source_digest = source
        .packed_digest()
        .into_iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    println!("packed_source_digest={source_digest}");
    println!(
        "tiles={covered} page_visits={touches} unique_pages={} packet_bytes={} groups={groups} rigid_instances={instances} unresolved_instances={unresolved} unresolved_columns={unresolved_columns}",
        unique.len(),
        payloads.bytes()
    );
    let whole_space = payloads
        .coverage()
        .nonempty_columns()
        .ok_or("incomplete published catalog")?
        .len();
    println!("known_empty_turn={empty_columns} world_nonempty_columns={whole_space}");
    println!(
        "fixed_alpha_textures={} fixed_alpha_bytes={alpha_bytes} sample_alpha_payload_read={alpha_read} sample_has_cutout={alpha_has_holes} gpu_tiles_published=0",
        alpha.len()
    );
    println!(
        "rigid_meshes={} full_detail_mesh_bytes={mesh_bytes} sample_mesh_indices={mesh_indices}",
        meshes.len()
    );
    println!(
        "possible_rigid_instances_per_tile_p50_p95={:?} local_draws_per_tile_p50_p95={:?} merged_draws_per_tile_p50_p95={:?}",
        percentiles(&mut instances_per_tile),
        percentiles(&mut groups_per_tile),
        percentiles(&mut merged_per_tile)
    );
    let [p50, p95] = percentiles(&mut index_work_per_tile);
    let max = *index_work_per_tile.last().ok_or("empty caster work")?;
    println!(
        "candidate_index_work_p50_p95_max={:?} max_gpu_scratch_bytes={max_gpu_scratch}",
        [p50, p95, max]
    );
    if let Some(work) = chunk_work {
        let [p50, p95] = percentiles(&mut chunk_counts);
        println!(
            "chunk_index_capacity={work} chunks_per_nonempty_tile_p50_p95_max={:?}",
            [p50, p95, *chunk_counts.last().ok_or("empty chunk replay")?]
        );
    }
    payloads.invalidate_source();
    assert_eq!(payloads.bytes(), 0);
    assert!(
        footprint
            .tiles()
            .iter()
            .all(|tile| payloads.column(tile).is_none())
    );
    assert!(
        atlas
            .receiver_table(&footprint, 3, payloads.coverage(), 1)
            .is_none()
    );
    Ok(())
}

fn check_chunks(full: &TileDispatch, work: u64) -> Result<usize, Box<dyn Error>> {
    let capacity = DispatchCapacity {
        work,
        scratch: full.scratch_bytes(),
        span_count: full.spans.len(),
        storage_buffer: full.scratch_bytes(),
        indirect_buffer: full.scratch_bytes(),
    };
    let mut source = full.spans.iter().copied();
    let mut next = source.next();
    let mut cursor = DispatchCursor::default();
    let mut chunk_count = 0;
    let mut total_work = 0;
    while !full.complete(cursor) {
        let (chunk, end) = full
            .chunk(cursor, &capacity)
            .ok_or("indivisible candidate exceeds demonstration capacity")?;
        assert!(end != cursor && chunk.index_work <= work);
        for [first, count, draw, output] in chunk.spans {
            let [expected, left, expected_draw, _] = next.ok_or("extra chunk span")?;
            let draw = chunk.draws.get(draw as usize).ok_or("unbound chunk draw")?;
            assert_eq!(draw.key, full.draws[expected_draw as usize].key);
            assert_eq!((first, output), (expected, draw.first_output));
            assert!(count > 0 && count <= left);
            next = if count != left {
                Some([first + count, left - count, expected_draw, 0])
            } else {
                source.next()
            };
        }
        total_work += chunk.index_work;
        cursor = end;
        chunk_count += 1;
    }
    assert!(next.is_none());
    assert_eq!(total_work, full.index_work);
    Ok(chunk_count)
}

fn percentiles(values: &mut [usize]) -> [usize; 2] {
    values.sort_unstable();
    [50, 95].map(|rank| values[(values.len() * rank).div_ceil(100) - 1])
}

fn fail(error: PayloadError) -> Box<dyn Error> {
    format!("{error:?}").into()
}
