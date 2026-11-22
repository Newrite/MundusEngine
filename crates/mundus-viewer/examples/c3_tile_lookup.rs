//! Exercise world-coordinate lookup of a submission-scoped depth array.

use bevy::{prelude::default, tasks::block_on};
use std::{
    error::Error,
    fs::OpenOptions,
    sync::{Arc, mpsc},
    time::Duration,
};
use wgpu::util::DeviceExt;

#[allow(
    dead_code,
    reason = "the lookup control uses only the receiver side of the atlas"
)]
#[path = "../src/render/shadow_lod/tile_atlas.rs"]
mod tile_atlas;
#[allow(
    dead_code,
    reason = "the lookup control uses exact fixed tile geometry"
)]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
#[allow(
    dead_code,
    reason = "the lookup control owns a complete two-page caster fixture"
)]
#[path = "../src/render/shadow_lod/tile_pages.rs"]
mod tile_pages;
#[path = "../src/render/shadow_lod/tile_receiver.rs"]
mod tile_receiver;

use tile_atlas::{AtlasLayout, LightDepthRange, TileAtlas};
use tile_coverage::{TileCoord, TileGrid, WorldBounds};
use tile_pages::{CalibratedTileCost, PageRevision, TilePages};
use tile_receiver::ReceiverTable;

const POINTS: [[f32; 4]; 7] = [
    [-8., 8., 0., 0.],
    [8., 8., 0., 0.],
    [24., 8., 100., 0.],
    [-24., 8., 0., 0.],
    [-8., 8., 100., 0.],
    [-0.0001, 8., 0., 0.],
    [0.0001, 8., 0., 0.],
];

const EXPECTED: [[f32; 4]; 7] = [
    [0., 1., 0., 1.],
    [1., 1., 0., 1.],
    [1., 1., 1., 1.],
    [1., 0., 1., 0.],
    [1., 0., 1., 0.],
    [0., 1., 0., 1.],
    [1., 1., 0., 1.],
];

fn shader() -> String {
    let receiver = include_str!("../../../vendor/bevy_pbr/src/render/static_sun_tiles.wesl");
    format!(
        "{receiver}\n{}",
        r#"
@group(0) @binding(45) var<storage, read> points: array<vec4<f32>>;
@group(0) @binding(46) var<storage, read_write> result: array<vec4<f32>>;

@compute @workgroup_size(8)
fn probe(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= arrayLength(&points) { return; }
    if !selected(0u, 2u) || selected(1u, 2u) || selected(0u, 1u) { return; }
    let hit = sample_static_sun(points[id.x].xyz);
    let overlay_layer = select(0, 1, id.x == 1u || id.x == 6u);
    let both = composed_tap(points[id.x].xyz, vec2(8), overlay_layer, 0.5);
    result[id.x] = vec4(hit.visible, f32(hit.valid), both.visible, f32(both.valid));
}
"#
    )
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = args.next().ok_or("expected a new lookup JSON path")?;
    if args.next().is_some() {
        return Err("expected only the new lookup report path".into());
    }
    let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 16, 64)?);
    let mut catalog = TilePages::with_grid(2, 32, grid.clone(), 2);
    for (id, x) in [-8., 8.].into_iter().enumerate() {
        catalog
            .set_bounded_page(
                id,
                WorldBounds::new([x - 1., 7., -1.], [x + 1., 9., 1.]).unwrap(),
                false,
            )
            .map_err(|error| format!("source: {error:?}"))?;
    }
    catalog
        .finish_catalog()
        .map_err(|error| format!("catalog: {error:?}"))?;
    let layout = AtlasLayout::new(16, 2, 2, 1 << 20).ok_or("lookup atlas layout")?;
    let mut atlas = TileAtlas::new(grid.clone(), layout, 1 << 20).ok_or("lookup atlas grid")?;
    let mut remaining = Duration::from_millis(1);
    let mut stages = Vec::new();
    for (id, x) in [-1, 0].into_iter().enumerate() {
        catalog
            .confirm_page(
                catalog.request_page(id).ok_or("missing page ticket")?,
                PageRevision {
                    draw_generation: 1,
                    alpha_generation: None,
                },
            )
            .map_err(|error| format!("draw acknowledgement: {error:?}"))?;
        let stage = atlas
            .reserve(
                TileCoord { x, y: 0 },
                LightDepthRange::new(-20., 20.).unwrap(),
                &catalog,
                Some(CalibratedTileCost {
                    gpu_upper_bound: Duration::from_micros(20),
                    staging_bytes: 1024,
                }),
                &mut remaining,
            )
            .map_err(|error| format!("staging: {error:?}"))?;
        stages.push(stage);
    }
    let footprint = grid.receiver_footprint(&[[-8., 8., 0.], [24., 8., 0.]], 1.)?;
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_none());

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..default()
    }))?;
    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
    let depth_array = |label| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: layout.side(),
                height: layout.side(),
                depth_or_array_layers: layout.layers(),
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    };
    let texture = depth_array("owned static depth lookup fixture array");
    let overlay = depth_array("same-tap dynamic and terrain fixture array");
    let mut encode = device.create_command_encoder(&default());
    for (stage, depth) in stages.iter().zip([0.75, 0.25]) {
        let (layer, _) = atlas
            .target(stage, &catalog)
            .ok_or("stale staged fixture")?;
        for (array, depth) in [(&texture, depth), (&overlay, 1. - depth)] {
            let view = array.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2),
                base_array_layer: layer,
                array_layer_count: Some(1),
                ..default()
            });
            drop(encode.begin_render_pass(&wgpu::RenderPassDescriptor {
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(depth),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..default()
            }));
        }
    }
    wait(&device, &queue, encode)?;
    for stage in stages {
        assert!(atlas.acknowledge(stage, &catalog, true));
    }
    let entries = atlas
        .receiver_table(&footprint, 2, &catalog, 1)
        .ok_or("missing certified depth lookup")?;
    let table = ReceiverTable::encode(&footprint, &entries, 1024)
        .and_then(|table| table.select_sun(0, 0b1100))
        .ok_or("receiver table exceeds its cap")?;
    let readback = lookup(&device, &queue, &texture, &overlay, &table)?;
    catalog.invalidate_source();
    let revoked = atlas.receiver_table(&footprint, 2, &catalog, 2).is_none();
    let accepted = readback == EXPECTED && revoked;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    serde_json::to_writer_pretty(
        file,
        &serde_json::json!({
            "accepted": accepted, "adapter": adapter.get_info().name, "points": POINTS,
            "static_and_composed_visibility_validity": readback, "expected": EXPECTED, "revoked": revoked,
            "atlas_bytes": layout.bytes(), "overlay_bytes": layout.bytes(), "table_bytes": table.bytes().len(),
        }),
    )?;
    if !accepted {
        return Err("receiver array did not match visibility and fallback controls".into());
    }
    Ok(())
}

fn lookup(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    overlay: &wgpu::Texture,
    table: &ReceiverTable,
) -> Result<Vec<[f32; 4]>, Box<dyn Error>> {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("static directional receiver lookup"),
        source: wgpu::ShaderSource::Wgsl(shader().into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("static tile visibility controls"),
        layout: None,
        module: &module,
        entry_point: Some("probe"),
        compilation_options: default(),
        cache: None,
    });
    let buffer = |label, contents| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents,
            usage: wgpu::BufferUsages::STORAGE,
        })
    };
    let points: Vec<_> = POINTS
        .into_iter()
        .flatten()
        .flat_map(f32::to_le_bytes)
        .collect();
    let points = buffer("known world-space receiver points", &points);
    let table = buffer("submission-scoped guard table", table.bytes());
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..default()
    });
    let overlay = overlay.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..default()
    });
    let size = (POINTS.len() * 16) as u64;
    let output = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("tile visibility and validity"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let mapped = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("tile lookup readback"),
        size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bindings = [
        (42, table.as_entire_binding()),
        (43, wgpu::BindingResource::TextureView(&view)),
        (44, wgpu::BindingResource::TextureView(&overlay)),
        (45, points.as_entire_binding()),
        (46, output.as_entire_binding()),
    ];
    let entries: Vec<_> = bindings
        .into_iter()
        .map(|(binding, resource)| wgpu::BindGroupEntry { binding, resource })
        .collect();
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("exact tile receiver bindings"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    let mut encode = device.create_command_encoder(&default());
    {
        let mut compute = encode.begin_compute_pass(&default());
        compute.set_pipeline(&pipeline);
        compute.set_bind_group(0, &group, &[]);
        compute.dispatch_workgroups(1, 1, 1);
    }
    encode.copy_buffer_to_buffer(&output, 0, &mapped, 0, size);
    let (send, recv) = mpsc::sync_channel(1);
    encode.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |result| {
        let _ = send.send(result);
    });
    wait(device, queue, encode)?;
    recv.recv_timeout(Duration::from_secs(1))??;
    let data = mapped.slice(..).get_mapped_range()?;
    let readback = data
        .chunks_exact(16)
        .map(|entry| {
            std::array::from_fn(|i| f32::from_le_bytes(entry[i * 4..i * 4 + 4].try_into().unwrap()))
        })
        .collect();
    drop(data);
    mapped.unmap();
    Ok(readback)
}

fn wait(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: wgpu::CommandEncoder,
) -> Result<(), wgpu::PollError> {
    let submission = queue.submit([encoder.finish()]);
    device.poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(Duration::from_secs(20)),
    })?;
    Ok(())
}

#[test]
fn visibility_lookup_shader_validates() {
    use wgpu::naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let module = wgsl::parse_str(&shader()).unwrap();
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap();
}
