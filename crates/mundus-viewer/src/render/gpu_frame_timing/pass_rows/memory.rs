//! Opt-in post-submit allocator snapshots. A sample owns no GPU handle and requests no GPU wait.
use super::{Capture, PendingCommandBuffers, RenderGraph, RenderGraphSystems, RenderQueue, submit};
use bevy::{
    prelude::*,
    render::{RenderApp, renderer::RenderDevice},
};
use serde::Serialize;
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

#[derive(Serialize, Debug, PartialEq, Eq)]
struct Allocation {
    block: usize,
    offset: u64,
    bytes: u64,
    owner: String,
}

#[derive(Serialize)]
struct Census {
    device_allocated_bytes: u64,
    device_reserved_bytes: u64,
    device_allocation_count: usize,
    owned_bytes: u64,
    allocations: Vec<Allocation>,
}

/// Match only checked allocation descriptor sites. Backend-derived labels can append
/// suffixes to producer labels for scratch buffers with a separate lifetime.
fn owner(label: &str) -> Option<&str> {
    let name = label.strip_prefix("mundus.lighting/")?;
    match name {
        "gi/irradiance_atlas"
        | "rtgi_as/blas"
        | "rtgi_as/tlas"
        | "atmosphere/transmittance_lut"
        | "atmosphere/multiscattering_lut"
        | "atmosphere/sky_view_lut"
        | "atmosphere/aerial_view_lut"
        | "environment/atmosphere_source"
        | "environment/scene_source"
        | "environment/face_target"
        | "environment/diffuse"
        | "environment/specular"
        | "environment/filter_scratch"
        | "reflection/private_shadow_depth"
        | "reflection/planar_export"
        | "reflection/planar_camera_target"
        | "reflection/ssr_radiance"
        | "reflection/ssr_history_uniform"
        | "ao/depth_pyramid"
        | "ao/full_depth_differences"
        | "ao/full_noisy"
        | "ao/half_samples"
        | "ao/hilbert_lut"
        | "ao/settings"
        | "ao/visibility"
        | "shadow/arena_affines"
        | "shadow/arena_alpha"
        | "shadow/arena_bounds"
        | "shadow/arena_indices"
        | "shadow/arena_vertices"
        | "shadow/material_cutoff"
        | "shadow/optical_overlay"
        | "shadow/disabled_comparison"
        | "shadow/opaque_placeholder"
        | "shadow/receiver_table"
        | "shadow/stage_draw_counts"
        | "shadow/stage_indices"
        | "shadow/stage_indirect"
        | "shadow/stage_planes"
        | "shadow/stage_projection"
        | "shadow/stage_spans"
        | "shadow/stage_timestamp_readback"
        | "shadow/stage_timestamp_resolve"
        | "shadow/static_depth_atlas"
        | "shadow/stock_directional_spot_depth"
        | "shadow/stock_point_depth"
        | "fog/medium"
        | "fog/depth"
        | "fog/water_prefix" => Some(name),
        _ => None,
    }
}

fn census(report: wgpu::AllocatorReport) -> Result<Census, &'static str> {
    let mut owned = Vec::new();
    let mut owned_bytes = 0u64;
    let mut allocated = 0u64;
    let mut reserved = 0u64;
    let mut index = 0;
    for (block, desc) in report.blocks.iter().enumerate() {
        // The native allocator publishes contiguous slices into the allocation array.
        if desc.allocations.start != index {
            return Err("invalid_block_membership");
        }
        let allocations = report
            .allocations
            .get(desc.allocations.clone())
            .ok_or("invalid_block_membership")?;
        index = desc.allocations.end;
        reserved = reserved.checked_add(desc.size).ok_or("size_overflow")?;
        let mut ranges = Vec::with_capacity(allocations.len());
        for allocation in allocations {
            let end = allocation
                .offset
                .checked_add(allocation.size)
                .ok_or("size_overflow")?;
            if allocation.size == 0 || end > desc.size {
                return Err("invalid_physical_range");
            }
            ranges.push((allocation.offset, end));
            allocated = allocated
                .checked_add(allocation.size)
                .ok_or("size_overflow")?;
            if let Some(owner) = owner(&allocation.name) {
                owned_bytes = owned_bytes
                    .checked_add(allocation.size)
                    .ok_or("size_overflow")?;
                owned.push(Allocation {
                    block,
                    offset: allocation.offset,
                    bytes: allocation.size,
                    owner: owner.to_owned(),
                });
            }
        }
        ranges.sort_unstable();
        if ranges.windows(2).any(|p| p[0].1 > p[1].0) {
            return Err("aliased_physical_range");
        }
    }
    if index != report.allocations.len()
        || allocated != report.total_allocated_bytes
        || reserved != report.total_reserved_bytes
        || allocated > reserved
    {
        return Err("allocator_totals_mismatch");
    }
    Ok(Census {
        device_allocated_bytes: allocated,
        device_reserved_bytes: reserved,
        device_allocation_count: index,
        owned_bytes,
        allocations: owned,
    })
}

#[derive(Serialize)]
struct Sample {
    row: u64,
    serial: u64,
    queue: Option<u64>,
    submission: Option<u64>,
    status: &'static str,
    census: Option<Census>,
}

#[derive(Resource)]
struct Sink {
    tx: SyncSender<Sample>,
    offered: Arc<AtomicU64>,
}

pub(crate) fn install(app: &mut App, dir: &Path) -> io::Result<JoinHandle<io::Result<()>>> {
    let mut file = BufWriter::new(File::create(dir.join("lighting_allocator.jsonl"))?);
    let (tx, rx) = sync_channel::<Sample>(8);
    let offered = Arc::new(AtomicU64::new(0));
    let expected = offered.clone();
    let worker = thread::Builder::new()
        .name("lighting-memory".into())
        .spawn(move || {
            let mut written = 0u64;
            for sample in rx {
                serde_json::to_writer(&mut file, &sample)?;
                writeln!(file)?;
                written += 1;
            }
            let offered = expected.load(Relaxed);
            serde_json::to_writer(
                &mut file,
                &serde_json::json!({"offered":offered,"written":written,"dropped":offered-written}),
            )?;
            writeln!(file)?;
            file.flush()
        })?;
    app.sub_app_mut(RenderApp)
        .insert_resource(Sink { tx, offered })
        .add_systems(
            RenderGraph,
            observe.after(RenderGraphSystems::Submit).before(submit),
        );
    Ok(worker)
}

fn observe(
    capture: Res<Capture>,
    sink: Res<Sink>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    device: Res<RenderDevice>,
) {
    let Some(tag) = capture.extracted else { return };
    let submit = capture.submission(&queue, &pending);
    let result = submit.and_then(|_| {
        device
            .wgpu_device()
            .generate_allocator_report()
            .ok_or("allocator_report_unavailable")
            .and_then(census)
    });
    let status = match &result {
        Ok(snapshot) if snapshot.allocations.is_empty() => "no_owned_labels",
        Ok(_) => "observed",
        Err(reason) => *reason,
    };
    let sample = Sample {
        row: tag.row,
        serial: tag.serial,
        queue: submit.ok().map(|s| s.queue_id),
        submission: submit.ok().map(|s| s.submitted),
        status,
        census: result.ok(),
    };
    sink.offered.fetch_add(1, Relaxed);
    // A full writer produces an explicit footer drop and a missing physical row in the reducer.
    let _ = sink.tx.try_send(sample);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report(names: &[(&str, u64, u64)], second_block: bool) -> wgpu::AllocatorReport {
        let allocations: Vec<_> = names
            .iter()
            .map(|&(s, o, n)| wgpu::wgt::AllocationReport {
                name: s.into(),
                offset: o,
                size: n,
            })
            .collect();
        let split = if second_block {
            allocations.len() - 1
        } else {
            allocations.len()
        };
        let mut blocks = vec![wgpu::wgt::MemoryBlockReport {
            size: 256,
            allocations: 0..split,
        }];
        if second_block {
            blocks.push(wgpu::wgt::MemoryBlockReport {
                size: 256,
                allocations: split..allocations.len(),
            });
        }
        wgpu::AllocatorReport {
            total_allocated_bytes: allocations.iter().map(|a| a.size).sum(),
            total_reserved_bytes: blocks.len() as u64 * 256,
            allocations,
            blocks,
        }
    }
    #[test]
    fn physical_ranges_count_once_and_release_across_snapshots() {
        let name = "mundus.lighting/reflection/ssr_radiance";
        assert!(owner("mundus.lighting/rtgi_as/tlas params").is_none());
        let first = census(report(
            &[(name, 0, 32), ("main render target", 32, 64), (name, 0, 32)],
            true,
        ))
        .unwrap();
        assert_eq!(
            (
                first.owned_bytes,
                first.allocations.len(),
                first.device_allocated_bytes
            ),
            (64, 2, 128)
        );
        let next = census(report(&[(name, 0, 32)], false)).unwrap();
        assert_eq!(next.owned_bytes, 32);
        let other = census(report(&[("ssr_radiance", 0, 32)], false)).unwrap();
        assert!(other.allocations.is_empty());
        assert!(matches!(
            census(report(&[(name, 0, 32), (name, 0, 32)], false)),
            Err("aliased_physical_range")
        ));
    }
    #[test]
    fn shared_shadow_layers_and_ao_guide_readbacks_are_not_extra_runtime_allocations() {
        let sample = census(report(
            &[
                ("mundus.lighting/shadow/stock_directional_spot_depth", 0, 64),
                ("mundus.lighting/shadow/static_depth_atlas", 64, 32),
                ("mundus.lighting/shadow/stage_indices", 96, 16),
                ("mundus.lighting/ao/depth_pyramid", 112, 32),
                ("mundus.lighting/ao/half_samples", 144, 16),
                ("ssao_center_normals_probe", 160, 8),
                ("AO diagnostic readback", 168, 8),
            ],
            false,
        ))
        .unwrap();
        assert_eq!(sample.owned_bytes, 160);
        assert_eq!(sample.device_allocated_bytes, 176);
        assert_eq!(sample.allocations.len(), 5);
        assert!(owner("mundus_static_sun_staging_layer").is_none());
    }

    #[test]
    fn inconsistent_native_membership_ranges_or_totals_are_unusable() {
        let mut bad = report(&[("unrelated", 0, 32)], false);
        bad.blocks[0].allocations = 1..1;
        assert!(matches!(census(bad), Err("invalid_block_membership")));
        let mut bad = report(&[("unrelated", 0, 32)], false);
        bad.total_allocated_bytes += 1;
        assert!(matches!(census(bad), Err("allocator_totals_mismatch")));
        assert!(matches!(
            census(report(&[("unrelated", 250, 32)], false)),
            Err("invalid_physical_range")
        ));
    }
}
