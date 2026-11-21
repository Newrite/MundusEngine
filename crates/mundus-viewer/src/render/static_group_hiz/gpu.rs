use bevy::prelude::*;
use bevy::render::{
    render_resource::Buffer,
    renderer::{RenderContext, RenderDevice, RenderQueue},
};
use wgpu::{BufferDescriptor, BufferUsages as U};

struct Kernel {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}
impl Kernel {
    fn new(device: &wgpu::Device, label: &str, shader: &str) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(shader.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Self { pipeline, layout }
    }
    fn dispatch(
        &self,
        ctx: &mut RenderContext,
        label: &str,
        entries: &[wgpu::BindingResource],
        work: UVec2,
        times: Option<(&wgpu::QuerySet, u32)>,
    ) {
        let entries: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(i, r)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: r.clone(),
            })
            .collect();
        let bindings =
            ctx.render_device()
                .wgpu_device()
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(label),
                    layout: &self.layout,
                    entries: &entries,
                });
        let mut pass = ctx
            .command_encoder()
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(label),
                timestamp_writes: times.map(|(query_set, start)| {
                    wgpu::ComputePassTimestampWrites {
                        query_set,
                        beginning_of_pass_write_index: Some(start),
                        end_of_pass_write_index: Some(start + 1),
                    }
                }),
            });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(work.x, work.y, 1);
    }
}

pub(super) struct Device {
    tiles: Kernel,
    groups: Kernel,
    view: Buffer,
    candidates: Buffer,
    minima: Buffer,
    args: Buffer,
    times: Option<(wgpu::QuerySet, Buffer)>,
}
fn buffer(device: &RenderDevice, label: &str, n: u64, usage: U) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some(label),
        size: n,
        usage,
        mapped_at_creation: false,
    })
}
impl Device {
    pub fn new(device: &RenderDevice) -> Self {
        Self {
            times: device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY)
                .then(|| {
                    (
                        device
                            .wgpu_device()
                            .create_query_set(&wgpu::QuerySetDescriptor {
                                label: Some("static group GPU duration"),
                                ty: wgpu::QueryType::Timestamp,
                                count: 4,
                            }),
                        buffer(
                            device,
                            "static group GPU duration",
                            32,
                            U::QUERY_RESOLVE | U::COPY_SRC,
                        ),
                    )
                }),
            tiles: Kernel::new(
                device.wgpu_device(),
                "static group depth minima",
                include_str!("tiles.wgsl"),
            ),
            groups: Kernel::new(
                device.wgpu_device(),
                "static group visibility",
                include_str!("groups.wgsl"),
            ),
            view: buffer(
                device,
                "static group current view",
                80,
                U::UNIFORM | U::COPY_DST,
            ),
            candidates: buffer(
                device,
                "static group bounds and ranges",
                48,
                U::STORAGE | U::COPY_DST,
            ),
            minima: buffer(device, "static group tile minima", 4, U::STORAGE),
            args: buffer(
                device,
                "static group indexed arguments",
                20,
                U::STORAGE | U::INDIRECT | U::COPY_SRC,
            ),
        }
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "The current depth pass and its ready rows are a single dispatch"
    )]
    pub fn encode(
        &mut self,
        ctx: &mut RenderContext,
        queue: &RenderQueue,
        depth: &wgpu::TextureView,
        p: Mat4,
        size: UVec2,
        candidates: &[u8],
        sample: bool,
    ) -> Option<(Buffer, Option<Buffer>)> {
        let device = ctx.render_device();
        let limits = device.limits();
        let count = u32::try_from(candidates.len() / 48).ok()?;
        let tiles = UVec2::new(size.x.div_ceil(8), size.y.div_ceil(8));
        let groups = UVec2::new(count.div_ceil(64), 1);
        if count == 0
            || tiles.max_element().max(groups.x) > limits.max_compute_workgroups_per_dimension
        {
            return None;
        }
        for (buf, n) in [
            (&mut self.candidates, candidates.len() as u64),
            (
                &mut self.minima,
                u64::from(tiles.x) * u64::from(tiles.y) * 4,
            ),
            (&mut self.args, u64::from(count) * 20),
        ] {
            if n > limits.max_storage_buffer_binding_size || n > limits.max_buffer_size {
                return None;
            }
            if buf.size() < n {
                *buf = buffer(
                    device,
                    "static group work buffer",
                    n.next_power_of_two()
                        .min(limits.max_storage_buffer_binding_size)
                        .min(limits.max_buffer_size),
                    buf.usage(),
                );
            }
        }
        let mut uniform = [0u8; 80];
        for (dst, value) in uniform[..64]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(p.to_cols_array())
        {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        for (dst, value) in uniform[64..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip([size.x, size.y, count, 0])
        {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        queue.write_buffer(&self.view, 0, &uniform);
        queue.write_buffer(&self.candidates, 0, candidates);
        let times = self.times.as_ref().filter(|_| sample);
        self.tiles.dispatch(
            ctx,
            "reduce current static group depth",
            &[
                wgpu::BindingResource::TextureView(depth),
                self.minima.as_entire_binding(),
            ],
            tiles,
            times.map(|(q, _)| (q, 0)),
        );
        self.groups.dispatch(
            ctx,
            "write current static group arguments",
            &[
                self.view.as_entire_binding(),
                self.candidates.as_entire_binding(),
                self.minima.as_entire_binding(),
                self.args.as_entire_binding(),
            ],
            groups,
            times.map(|(q, _)| (q, 2)),
        );
        if let Some((q, buf)) = times {
            ctx.command_encoder().resolve_query_set(q, 0..4, buf, 0);
        }
        Some((self.args.clone(), times.map(|(_, buf)| buf.clone())))
    }
}
