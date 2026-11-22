//! Invalidate the original physical coverage atlas before any raster consumer.
use bevy::{prelude::*, render::renderer::RenderDevice};

#[derive(Resource)]
pub(crate) struct AtlasFill(wgpu::ComputePipeline, &'static str);

pub(crate) fn init(mut commands: Commands, device: Res<RenderDevice>) {
    commands.insert_resource(AtlasFill::new(&device, "retire"));
}
impl AtlasFill {
    pub(super) fn new(device: &RenderDevice, entry: &'static str) -> Self {
        let raw = device.wgpu_device();
        let shader = raw.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("irradiance atlas fill"),
            source: wgpu::ShaderSource::Wgsl(include_str!("retire_atlas.wgsl").into()),
        });
        Self(
            raw.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: None,
                module: &shader,
                entry_point: Some(entry),
                compilation_options: default(),
                cache: None,
            }),
            entry,
        )
    }
    pub(crate) fn bind(&self, device: &RenderDevice, view: &wgpu::TextureView) -> wgpu::BindGroup {
        device
            .wgpu_device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(self.1),
                layout: &self.0.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                }],
            })
    }
    pub(crate) fn encode(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        group: &wgpu::BindGroup,
        size: wgpu::Extent3d,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(self.1),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.0);
        pass.set_bind_group(0, group, &[]);
        pass.dispatch_workgroups(
            size.width.div_ceil(4),
            size.height.div_ceil(4),
            size.depth_or_array_layers.div_ceil(4),
        );
    }
}
