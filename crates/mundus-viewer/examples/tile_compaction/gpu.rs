use super::inputs::{Case, Witness};
use super::raster::{self, RasterReport};
use crate::SCRATCH_LIMIT;
use crate::tile_payload::ShadowPageSource;
use bevy::{prelude::default, tasks::block_on};
use serde::Serialize;
use std::{error::Error, sync::mpsc, time::Duration};
use wgpu::util::DeviceExt;

const SHADER: &str = include_str!("../../src/render/shadow_lod/tile_compact.wgsl");

#[derive(Serialize)]
pub(super) struct Report {
    pub accepted: bool,
    kind: &'static str,
    tile: [i32; 2],
    adapter: String,
    five_degrees: bool,
    candidate_spans: usize,
    candidate_poses: usize,
    draw_groups: usize,
    retained_poses: usize,
    discarded_poses: usize,
    required_poses: usize,
    false_discards: usize,
    false_keeps: usize,
    optional_keeps: usize,
    invalid_compact_indices: usize,
    off_camera_retained: usize,
    bytes: u64,
    timestamp_period_ns: f32,
    raw_ticks: [u64; 2],
    gpu_duration_ns: f64,
    raster: Option<RasterReport>,
}

pub(super) fn run(
    cases: Vec<Case>,
    source: &ShadowPageSource,
    low_sun: bool,
) -> Result<Vec<Report>, Box<dyn Error>> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..default()
    }))?;
    let mut features = wgpu::Features::TIMESTAMP_QUERY;
    if cases.iter().any(|case| case.raster.is_some()) {
        features |= wgpu::Features::INDIRECT_FIRST_INSTANCE;
    }
    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("cooked caster compaction proof"),
        required_features: features,
        ..default()
    }))?;
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("static sun caster span compaction"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("static sun caster span compaction"),
        layout: None,
        module: &shader,
        entry_point: Some("compact"),
        compilation_options: default(),
        cache: None,
    });
    let name = adapter.get_info().name;
    cases
        .into_iter()
        .map(|case| dispatch(&device, &queue, &pipeline, case, source, low_sun, &name))
        .collect()
}

fn dispatch(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipeline: &wgpu::ComputePipeline,
    case: Case,
    source: &ShadowPageSource,
    low_sun: bool,
    adapter: &str,
) -> Result<Report, Box<dyn Error>> {
    let poses = case.bounds.len().max(1) as u64;
    let spans = case.spans.len().max(1) as u64;
    let draws = case.ranges.len().max(1) as u64;
    let count_bytes = 4 * draws;
    let compact_bytes = 4 * poses;
    let map_size = count_bytes + compact_bytes + 16;
    let bytes = 32 * poses + 16 * spans + count_bytes + compact_bytes + 32 + 16 + map_size;
    let limits = device.limits();
    if bytes > SCRATCH_LIMIT
        || 32 * poses > u64::from(limits.max_storage_buffer_binding_size)
        || 16 * spans > u64::from(limits.max_storage_buffer_binding_size)
        || spans > u64::from(limits.max_compute_workgroups_per_dimension)
    {
        return Err("cooked caster compaction exceeds scratch or device limits".into());
    }

    let mut world_bounds = Vec::with_capacity((32 * poses) as usize);
    for b in &case.bounds {
        for row in [b.low, b.high] {
            for value in [row[0], row[1], row[2], 0.] {
                world_bounds.extend(value.to_le_bytes());
            }
        }
    }
    world_bounds.resize((32 * poses) as usize, 0);
    let mut span_bytes = Vec::with_capacity((16 * spans) as usize);
    for span in &case.spans {
        for word in span {
            span_bytes.extend(word.to_le_bytes());
        }
    }
    span_bytes.resize((16 * spans) as usize, 0);
    let projection: Vec<u8> = case
        .projection
        .into_iter()
        .flatten()
        .flat_map(f32::to_le_bytes)
        .collect();
    let initialized = |label, contents, usage| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents,
            usage,
        })
    };
    let buffer = |label, size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let bounds = initialized(
        "cooked rigid caster bounds",
        &world_bounds,
        wgpu::BufferUsages::STORAGE,
    );
    let caster_spans = initialized(
        "cooked tile spans",
        &span_bytes,
        wgpu::BufferUsages::STORAGE,
    );
    let clip = initialized(
        "tile x/y clip rows",
        &projection,
        wgpu::BufferUsages::UNIFORM,
    );
    let counts = buffer(
        "tile compact draw counts",
        count_bytes,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
    );
    let compact = buffer(
        "tile compact pose index lists",
        compact_bytes,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    );
    let resolved = buffer(
        "tile compaction timestamp resolve",
        16,
        wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
    );
    let mapped = buffer(
        "tile compaction proof readback",
        map_size,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    let bindings: Vec<_> = [&bounds, &caster_spans, &counts, &compact, &clip]
        .into_iter()
        .enumerate()
        .map(|(binding, buffer)| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: buffer.as_entire_binding(),
        })
        .collect();
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("static sun caster inputs"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &bindings,
    });
    let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("raw caster compaction ticks"),
        ty: wgpu::QueryType::Timestamp,
        count: 2,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("cooked tile span compaction"),
    });
    encoder.clear_buffer(&counts, 0, None);
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(case.kind),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set: &queries,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }),
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(spans as u32, 1, 1);
    }
    let raster = case
        .raster
        .as_ref()
        .map(|inputs| {
            raster::encode(
                device,
                queue,
                &mut encoder,
                source,
                inputs,
                &case.ranges,
                &counts,
                &compact,
            )
        })
        .transpose()?;
    encoder.resolve_query_set(&queries, 0..2, &resolved, 0);
    encoder.copy_buffer_to_buffer(&counts, 0, &mapped, 0, count_bytes);
    encoder.copy_buffer_to_buffer(&compact, 0, &mapped, count_bytes, compact_bytes);
    encoder.copy_buffer_to_buffer(&resolved, 0, &mapped, count_bytes + compact_bytes, 16);
    let (send, receive) = mpsc::sync_channel(1);
    encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |result| {
        let _ = send.send(result);
    });
    let submission = queue.submit([encoder.finish()]);
    device.poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(Duration::from_secs(20)),
    })?;
    receive.recv_timeout(Duration::from_secs(1))??;
    let raw = mapped.slice(..).get_mapped_range()?;
    let (words, ticks) = raw.split_at((count_bytes + compact_bytes) as usize);
    let words: Vec<_> = words
        .chunks_exact(4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        .collect();
    let (count_data, indices) = words.split_at(draws as usize);
    let raw_ticks = std::array::from_fn(|index| {
        u64::from_le_bytes(ticks[8 * index..8 * (index + 1)].try_into().unwrap())
    });
    let timestamp_period_ns = queue.get_timestamp_period();
    drop(raw);
    mapped.unmap();
    let raster = raster
        .map(|stage| stage.finish(timestamp_period_ns))
        .transpose()?;

    let mut retained = vec![false; case.bounds.len()];
    let mut invalid_compact_indices = 0;
    for (range, &actual) in case.ranges.iter().zip(count_data) {
        let actual = actual as usize;
        if actual > range.len() {
            invalid_compact_indices += actual - range.len();
            continue;
        }
        for &id in &indices[range.start..range.start + actual] {
            let id = id as usize;
            if !range.contains(&id) || std::mem::replace(&mut retained[id], true) {
                invalid_compact_indices += 1;
            }
        }
    }
    if case.ranges.is_empty() {
        invalid_compact_indices += count_data[0] as usize;
    }
    let retained_poses = retained.iter().filter(|&&keep| keep).count();
    let discarded_poses = case.bounds.len() - retained_poses;
    let required_poses = case
        .expected
        .iter()
        .filter(|&&value| value == Witness::Covered)
        .count();
    let outcomes = retained.iter().copied().zip(case.expected);
    let false_discards = outcomes
        .clone()
        .filter(|(keep, witness)| !keep && *witness == Witness::Covered)
        .count();
    let false_keeps = outcomes
        .clone()
        .filter(|(keep, witness)| *keep && *witness == Witness::Disjoint)
        .count();
    let optional_keeps = outcomes
        .filter(|(keep, witness)| *keep && *witness == Witness::Uncertain)
        .count();
    let off_camera_retained = retained
        .into_iter()
        .zip(case.off_camera)
        .filter(|(keep, off_camera)| *keep && *off_camera)
        .count();
    let gpu_duration_ns =
        raw_ticks[1].saturating_sub(raw_ticks[0]) as f64 * f64::from(timestamp_period_ns);
    let control = if case.kind == "dense" {
        retained_poses != 0 && discarded_poses != 0 && (!low_sun || off_camera_retained != 0)
    } else {
        retained_poses == 0
    };
    Ok(Report {
        accepted: control
            && raster.as_ref().is_none_or(|result| result.accepted)
            && false_discards == 0
            && false_keeps == 0
            && invalid_compact_indices == 0
            && raw_ticks[0] != 0
            && raw_ticks[1] > raw_ticks[0]
            && timestamp_period_ns.is_finite()
            && timestamp_period_ns > 0.,
        kind: case.kind,
        tile: [case.tile.x, case.tile.y],
        adapter: adapter.into(),
        five_degrees: low_sun,
        candidate_spans: case.spans.len(),
        candidate_poses: case.bounds.len(),
        draw_groups: case.ranges.len(),
        retained_poses,
        discarded_poses,
        required_poses,
        false_discards,
        false_keeps,
        optional_keeps,
        invalid_compact_indices,
        off_camera_retained,
        bytes,
        timestamp_period_ns,
        raw_ticks,
        gpu_duration_ns,
        raster,
    })
}

#[cfg(test)]
mod tests {
    use super::SHADER;
    use wgpu::naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    };

    #[test]
    fn conservative_caster_compaction_shader_validates() {
        let module = wgsl::parse_str(SHADER).unwrap();
        Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap();
    }
}
