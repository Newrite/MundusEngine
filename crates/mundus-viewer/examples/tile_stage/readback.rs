use bevy::{prelude::*, render::renderer::RenderContext};
use std::sync::{Arc, Mutex};

use super::{TILE_BYTES, TILE_SIDE};

// Two private D32 attachments, three output planes, three mappable planes, and
// two timestamp buffers. The stock attachment belongs to the existing renderer.
pub(super) const STAGING_BYTES: u64 = 8 * TILE_BYTES + 64;

const SHADER: &str = "
@group(0) @binding(0) var stock: texture_depth_2d;
@group(0) @binding(1) var staged: texture_depth_2d;
@group(0) @binding(2) var opaque_only: texture_depth_2d;
@group(0) @binding(3) var<storage,read_write> result: array<u32>;
@compute @workgroup_size(8,8)
fn read_depth(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(staged);
    if any(id.xy >= size) { return; }
    let origin = (textureDimensions(stock) - size) / 2u;
    let area = size.x * size.y;
    let i = id.y * size.x + id.x;
    let p = vec2<i32>(id.xy);
    result[i] = bitcast<u32>(textureLoad(stock, p + vec2<i32>(origin), 0));
    result[area + i] = bitcast<u32>(textureLoad(staged, p, 0));
    result[2u * area + i] = bitcast<u32>(textureLoad(opaque_only, p, 0));
}";

pub(super) struct Snapshot {
    pub words: Vec<u32>,
    pub ticks: [u64; 4],
}

pub(super) type PendingMap = Arc<Mutex<Option<Result<Snapshot, String>>>>;

pub(super) fn encode(
    ctx: &mut RenderContext,
    views: [&wgpu::TextureView; 3],
    queries: &wgpu::QuerySet,
) -> PendingMap {
    let device = ctx.render_device().wgpu_device();
    let code = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("far shadow tile readback"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("far shadow tile readback"),
        layout: None,
        module: &code,
        entry_point: Some("read_depth"),
        compilation_options: default(),
        cache: None,
    });
    let buffer = |label, size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let plane_bytes = 3 * TILE_BYTES;
    let words = buffer(
        "far shadow tile comparison words",
        plane_bytes,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    );
    let resolved = buffer(
        "far shadow tile timestamp resolve",
        32,
        wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
    );
    let mapped = buffer(
        "far shadow tile comparison map",
        plane_bytes + 32,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    let entries = [
        wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(views[0]),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: wgpu::BindingResource::TextureView(views[1]),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(views[2]),
        },
        wgpu::BindGroupEntry {
            binding: 3,
            resource: words.as_entire_binding(),
        },
    ];
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("far shadow tile comparison inputs"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    let encoder = ctx.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("far shadow tile comparison"),
            ..default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(TILE_SIDE.div_ceil(8), TILE_SIDE.div_ceil(8), 1);
    }
    encoder.resolve_query_set(queries, 0..4, &resolved, 0);
    encoder.copy_buffer_to_buffer(&words, 0, &mapped, 0, plane_bytes);
    encoder.copy_buffer_to_buffer(&resolved, 0, &mapped, plane_bytes, 32);
    let slot: PendingMap = Arc::default();
    let callback = slot.clone();
    let source = mapped.clone();
    encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |result| {
        let read = || {
            result.map_err(|error| error.to_string())?;
            let mapped = source
                .slice(..)
                .get_mapped_range()
                .map_err(|error| error.to_string())?;
            let (planes, timestamps) = mapped.split_at(plane_bytes as usize);
            let words = planes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect();
            let ticks = std::array::from_fn(|i| {
                u64::from_le_bytes(timestamps[i * 8..i * 8 + 8].try_into().unwrap())
            });
            drop(mapped);
            source.unmap();
            Ok(Snapshot { words, ticks })
        };
        *callback.lock().expect("tile map slot") = Some(read());
    });
    slot
}

#[test]
fn validates_depth_readback_shader() {
    use wgpu::naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let shader = wgsl::parse_str(SHADER).unwrap();
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&shader)
        .unwrap();
}
