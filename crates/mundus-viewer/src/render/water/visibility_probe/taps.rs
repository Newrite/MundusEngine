//! One private, depth-tested receipt for the stock authored water shader's two loads.
use super::*;
use bevy::render::{
    render_resource::{CachedRenderPipelineId, TextureView},
    renderer::RenderAdapter,
};
use std::path::Path;

pub(super) const MAX_RECORDS: u64 = 65_536;
const HEADER: u64 = 16;
const RECORD: u64 = 48;
const BYTES: u64 = HEADER + MAX_RECORDS * RECORD;

#[derive(Default)]
pub(super) struct Pipeline(Option<(CachedRenderPipelineId, CachedRenderPipelineId)>);

#[derive(serde::Serialize)]
pub(super) struct Source {
    pub frame: u32,
    pub eye: u64,
    pub mirror: u64,
    pub generation: u64,
    pub screen: [u32; 2],
    pub roi: Option<[u32; 4]>,
    pub export: [u32; 2],
    pub depth_texture: String,
    pub export_texture: String,
    pub order: u64,
    pub world_from_view: [f32; 16],
    pub clip_from_view: [f32; 16],
    pub jitter: Option<[f32; 2]>,
}

pub(super) fn record(
    world: &World,
    view: Entity,
    stock: &Transparent3d,
    depth: &TextureView,
    viewport: Option<&Viewport>,
    mut source: Source,
    path: &Path,
    state: &mut Pipeline,
    ctx: &mut RenderContext,
) -> Result<(), &'static str> {
    if !path.extension().is_some_and(|ext| ext == "bin")
        || path.exists()
        || path.with_extension("json").exists()
    {
        return Err("tap receipt requires fresh .bin and .json evidence paths");
    }
    let device = ctx.render_device().clone();
    let raw = device.wgpu_device();
    let limits = raw.limits();
    let declared_usage = TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING;
    if limits.max_color_attachments < 2
        || limits.max_color_attachment_bytes_per_sample < 32
        || u64::from(limits.max_storage_buffer_binding_size) < BYTES
        || !world
            .resource::<RenderAdapter>()
            .get_texture_format_features(TextureFormat::Rgba32Uint)
            .allowed_usages
            .contains(declared_usage)
    {
        return Err("tap receipt attachment or bounded buffer limit");
    }
    let cache = world.resource::<PipelineCache>();
    let stock_pipeline = cache
        .get_render_pipeline(stock.pipeline)
        .ok_or("water pipeline pending")?;
    if state.0.is_none_or(|(id, _)| id != stock.pipeline) {
        let mut desc = cache.get_render_pipeline_descriptor(stock.pipeline).clone();
        let fragment = desc.fragment.as_mut().ok_or("water fragment pending")?;
        fragment.shader_defs.push("PLANAR_TAP_RECEIPT".into());
        fragment.targets = vec![
            Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba32Uint,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            });
            2
        ];
        state.0 = Some((stock.pipeline, cache.queue_render_pipeline(desc)));
    }
    let (_, id) = state.0.expect("requested tap pipeline");
    let pipeline = cache
        .get_render_pipeline(id)
        .ok_or("tap receipt pipeline pending")?;
    let extent = Extent3d {
        width: source.screen[0],
        height: source.screen[1],
        depth_or_array_layers: 1,
    };
    let targets = [0, 1].map(|_| {
        raw.create_texture(&wgpu::TextureDescriptor {
            label: Some("planar water tap integer target"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba32Uint,
            usage: declared_usage,
            view_formats: &[],
        })
        .create_view(&default())
    });
    let queries = raw.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("planar water tap raster sample count"),
        ty: wgpu::QueryType::Occlusion,
        count: 1,
    });
    let buffer = |size, usage| {
        device.create_buffer(&BufferDescriptor {
            label: Some("planar water tap receipt data"),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let count = buffer(8, BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC);
    let output = buffer(
        BYTES,
        BufferUsages::STORAGE | BufferUsages::COPY_DST | BufferUsages::COPY_SRC,
    );
    let readback = buffer(BYTES, BufferUsages::COPY_DST | BufferUsages::MAP_READ);
    let colors = targets.each_ref().map(|view| {
        Some(RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(default()),
                store: StoreOp::Store,
            },
        })
    });
    {
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("planar water tap receipt"),
            color_attachments: &colors,
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: depth,
                stencil_ops: None,
                depth_ops: Some(Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                }),
            }),
            occlusion_query_set: Some(&queries),
            ..default()
        });
        if let Some(viewport) = viewport {
            pass.set_camera_viewport(viewport);
        }
        if let Some([x, y, w, h]) = source.roi {
            pass.set_scissor_rect(x, y, w, h);
        }
        pass.override_render_pipeline(stock_pipeline.id(), pipeline);
        let mut functions = world.resource::<DrawFunctions<Transparent3d>>().write();
        functions.prepare(world);
        let draw = functions
            .get_mut(stock.draw_function())
            .ok_or("stock water draw missing")?;
        pass.start_draw_census();
        pass.begin_occlusion_query(0);
        let issued = draw.draw_observed(world, &mut pass, view, stock);
        pass.end_occlusion_query();
        let census = pass.end_draw_census().expect("active tap census");
        if !matches!(issued, Ok(DrawOutcome::Success))
            || census.draws != 1
            || census.direct_draws != 1
            || census.raw_accesses != 0
            || !pass.is_render_pipeline_set(pipeline.id())
        {
            return Err("water tap replay did not issue exactly one verified direct draw");
        }
        source.order = census.direct_order;
    }
    let shader = raw.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("planar tap compaction"),
        source: wgpu::ShaderSource::Wgsl(include_str!("compact_taps.wgsl").into()),
    });
    let compact = raw.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("planar tap compaction"),
        layout: None,
        module: &shader,
        entry_point: Some("compact"),
        compilation_options: default(),
        cache: None,
    });
    let group = raw.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("planar tap compaction"),
        layout: &compact.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&targets[0]),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&targets[1]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let encoder = ctx.command_encoder();
    encoder.clear_buffer(&output, 0, Some(HEADER));
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("planar tap compaction"),
            ..default()
        });
        pass.set_pipeline(&compact);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(extent.width.div_ceil(8), extent.height.div_ceil(8), 1);
    }
    encoder.resolve_query_set(&queries, 0..1, &count, 0);
    encoder.copy_buffer_to_buffer(&count, 0, &output, 4, 8);
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, BYTES);
    let mapped = readback.clone();
    let output_path = path.to_owned();
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |result| {
        if let Err(error) = result {
            warn!(%error, "planar tap receipt map failed");
            return;
        }
        let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
            warn!("planar tap receipt mapped range missing");
            return;
        };
        let records = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64;
        let samples = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
        if records > MAX_RECORDS || samples != records {
            warn!(
                records,
                samples,
                frame = source.frame,
                "planar tap receipt failed coverage qualification"
            );
        } else {
            let data_end = (HEADER + records * RECORD) as usize;
            let result = std::fs::write(&output_path, &bytes[..data_end]).and_then(|()| {
                std::fs::write(
                    output_path.with_extension("json"),
                    serde_json::to_vec_pretty(&source).map_err(std::io::Error::other)?,
                )
            });
            match result {
                Ok(()) => info!(
                    records,
                    samples,
                    frame = source.frame,
                    ?output_path,
                    "planar tap receipt submitted"
                ),
                Err(error) => warn!(%error, ?output_path, "planar tap receipt write failed"),
            }
        }
        drop(bytes);
        mapped.unmap();
    });
    Ok(())
}
