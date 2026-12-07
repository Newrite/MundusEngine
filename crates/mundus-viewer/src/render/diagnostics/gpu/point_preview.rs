use super::*;

const PROBE_BYTES: u64 = 6 * 4;

pub(super) struct Pipelines {
    layout: wgpu::BindGroupLayout,
    gather: wgpu::ComputePipeline,
    display: wgpu::ComputePipeline,
}

impl Pipelines {
    fn new(device: &wgpu::Device, shader: &wgpu::ShaderModule) -> Self {
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty,
            count: None,
        };
        let buffer = |binding, ty| {
            entry(
                binding,
                wgpu::BindingType::Buffer {
                    ty,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            )
        };
        let storage = wgpu::BufferBindingType::Storage { read_only: false };
        let uniform = wgpu::BufferBindingType::Uniform;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("selected vertex preview inputs"),
            entries: &[
                buffer(0, uniform),
                buffer(1, storage),
                entry(
                    2,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                buffer(9, uniform),
                entry(
                    10,
                    wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                ),
                buffer(11, storage),
                buffer(12, storage),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("selected vertex preview layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = |entry| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("selected vertex preview"),
                layout: Some(&pipeline_layout),
                module: shader,
                entry_point: Some(entry),
                compilation_options: default(),
                cache: None,
            })
        };
        Self {
            layout,
            gather: pipeline("gather_points"),
            display: pipeline("display_points"),
        }
    }
}

pub(super) fn encode(
    ctx: &mut RenderContext,
    pipelines: &mut super::Pipelines,
    params: &Params,
    uniforms: &mut Uniforms,
    mode: Mode,
    source: &Source,
    image: &wgpu::Texture,
    pixel: Option<UVec2>,
) -> Result<Option<Mapping>, Availability> {
    let device = ctx.render_device().wgpu_device();
    let size = params.viewport.zw();
    let bytes = geometry::point_owner_bytes(size);
    let groups = UVec2::new(size.x.div_ceil(8), size.y.div_ceil(8));
    let output = UVec2::new(image.width(), image.height());
    let limits = device.limits();
    if bytes > limits.max_buffer_size
        || bytes > u64::from(limits.max_storage_buffer_binding_size)
        || groups.max_element() > limits.max_compute_workgroups_per_dimension
    {
        return Err(Availability::unsupported(
            "selected vertex tile exceeds this device's scratch buffer limits",
        ));
    }
    let shader = super::Pipelines::shader(&mut pipelines.shader, device);
    let pipeline = pipelines
        .points
        .get_or_insert_with(|| Pipelines::new(device, &shader));
    let uniform = frame_uniform(
        device,
        if pixel.is_some() {
            &mut uniforms.probe
        } else {
            &mut uniforms.full
        },
        params,
        pixel,
    );
    let display = display_parameters(device, mode, 0., DisplayRanges::default(), false);
    let texture = image.create_view(&wgpu::TextureViewDescriptor {
        usage: Some(wgpu::TextureUsages::STORAGE_BINDING),
        ..default()
    });
    let storage = |label, size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: wgpu::BufferUsages::STORAGE | usage,
            mapped_at_creation: false,
        })
    };
    let owners = storage(
        "selected vertex marker owners",
        bytes,
        wgpu::BufferUsages::COPY_DST,
    );
    let count = storage(
        "selected vertex coverage count",
        4,
        wgpu::BufferUsages::COPY_DST,
    );
    let probe = storage(
        "selected vertex probe words",
        PROBE_BYTES,
        wgpu::BufferUsages::COPY_SRC,
    );
    fn buffer_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
        wgpu::BindGroupEntry {
            binding,
            resource: buffer.as_entire_binding(),
        }
    }
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("selected vertex preview attachments"),
        layout: &pipeline.layout,
        entries: &[
            buffer_entry(0, uniform),
            buffer_entry(1, &probe),
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(source.textures[0].1),
            },
            buffer_entry(9, &display),
            wgpu::BindGroupEntry {
                binding: 10,
                resource: wgpu::BindingResource::TextureView(&texture),
            },
            buffer_entry(11, &owners),
            buffer_entry(12, &count),
        ],
    });
    let staging = pixel.map(|_| staging_buffer(device, PROBE_BYTES));
    let diagnostics = ctx.diagnostic_recorder();
    let encoder = ctx.command_encoder();
    let diagnostics = diagnostics.as_deref();
    let span = diagnostics.time_span(encoder, "render_debug_selected_marker_display");
    encoder.clear_buffer(&owners, 0, None);
    encoder.clear_buffer(&count, 0, None);
    for (pipeline, dispatch) in [
        (&pipeline.gather, groups),
        (
            &pipeline.display,
            UVec2::new(output.x.div_ceil(8), output.y.div_ceil(8)),
        ),
    ] {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("selected vertex preview"),
            ..default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(dispatch.x, dispatch.y, 1);
    }
    span.end(encoder);
    debug!(
        mode = mode.code(),
        source_frame = source.frame,
        ?size,
        ?output,
        gpu_scratch_bytes = bytes + 4 + PROBE_BYTES,
        readback_bytes = if staging.is_some() { PROBE_BYTES } else { 0 },
        "encoded Editor vertex preview"
    );
    Ok(staging.map(|staging| {
        encoder.copy_buffer_to_buffer(&probe, 0, &staging, 0, PROBE_BYTES);
        map_staging(encoder, staging)
    }))
}
