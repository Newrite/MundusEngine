//! Native compute and depth recipes shared by the packed proof and viewer.

pub fn compact_pipeline(device: &wgpu::Device) -> wgpu::ComputePipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("static sun caster span compaction"),
        source: wgpu::ShaderSource::Wgsl(include_str!("tile_compact.wgsl").into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("static sun caster span compaction"),
        layout: None,
        module: &shader,
        entry_point: Some("compact"),
        compilation_options: Default::default(),
        cache: None,
    })
}

pub fn depth_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    depth_pipeline_with_primitive(
        device,
        wgpu::PrimitiveState {
            cull_mode: Some(wgpu::Face::Back),
            ..Default::default()
        },
    )
}

pub(super) fn depth_pipeline_with_primitive(
    device: &wgpu::Device,
    primitive: wgpu::PrimitiveState,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("packed shadow depth raster"),
        source: wgpu::ShaderSource::Wgsl(include_str!("tile_raster.wgsl").into()),
    });
    let attributes = wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x2];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("packed static sun tile depth"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: 20,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &attributes,
            })],
        },
        primitive,
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("masked"),
            compilation_options: Default::default(),
            targets: &[],
        }),
        multiview_mask: None,
        cache: None,
    })
}
