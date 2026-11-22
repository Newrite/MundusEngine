use super::*;
use bevy::{
    core_pipeline::prepass::ViewPrepassTextures,
    pbr::{
        PreparedMaterial, SpecializedPrepassMaterialPipelineCache,
        deferred::DeferredLightingPipeline,
    },
    render::{
        RenderApp,
        erased_render_asset::ErasedRenderAssets,
        material_bind_groups::MaterialBindGroupAllocators,
        render_asset::RenderAssets,
        render_resource::PipelineCache,
        renderer::{RenderDevice, RenderQueue},
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, RetainedViewEntity},
    },
};
use std::any::TypeId;

pub struct Reader(wgpu::ComputePipeline);
impl Reader {
    pub fn new(app: &App) -> Self {
        let dev = app
            .sub_app(RenderApp)
            .world()
            .resource::<RenderDevice>()
            .wgpu_device();
        let shader = dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("paired oak attachment loads"),
            source: wgpu::ShaderSource::Wgsl(include_str!("read.wgsl").into()),
        });
        Self(
            dev.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("paired oak attachment readback"),
                layout: None,
                module: &shader,
                entry_point: Some("capture"),
                compilation_options: Default::default(),
                cache: None,
            }),
        )
    }

    pub fn frame(
        &self,
        app: &mut App,
        scene: &Scene,
    ) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
        let world = app.sub_app_mut(RenderApp).world_mut();
        let mut views = world.query::<(
            &ExtractedView,
            &ViewPrepassTextures,
            &DeferredLightingPipeline,
        )>();
        let cache = world.resource::<PipelineCache>();
        let prepass = world.resource::<SpecializedPrepassMaterialPipelineCache>();
        for (i, eye) in scene.eyes.into_iter().enumerate() {
            let view = RetainedViewEntity::new(eye.into(), None, 0);
            let Some(&(_, pipeline, _)) = prepass
                .get(&view)
                .and_then(|entities| entities.get(&MainEntity::from(scene.models[i])))
            else {
                return Ok(None);
            };
            if cache.get_render_pipeline(pipeline).is_none() {
                return Ok(None);
            }
            let descriptor = cache.get_render_pipeline_descriptor(pipeline);
            let paired = descriptor
                .vertex
                .shader_defs
                .contains(&"PAIRED_DEFERRED_CARD".into());
            if paired != (i == 1)
                || descriptor.primitive.cull_mode
                    != if paired { None } else { Some(wgpu::Face::Back) }
            {
                return Err("unexpected stock/paired deferred specialization".into());
            }
        }
        let images = world.resource::<RenderAssets<GpuImage>>();
        let Some(mask) = images.get(scene.mask.id()) else {
            return Ok(None);
        };
        let prepared = world.resource::<ErasedRenderAssets<PreparedMaterial>>();
        let allocators = world.resource::<MaterialBindGroupAllocators>();
        for (ty, mat) in [
            (TypeId::of::<StandardMaterial>(), scene.stock.id().untyped()),
            (TypeId::of::<Candidate>(), scene.alt.id().untyped()),
        ] {
            let Some(binding) = prepared
                .get(mat)
                .and_then(|p| allocators.get(&ty)?.sampled_texture_2d(p.binding, 1, 2))
            else {
                return Ok(None);
            };
            if binding != (mask.texture_view.id(), mask.sampler.id()) {
                return Ok(None);
            }
        }
        let device = world.resource::<RenderDevice>().wgpu_device();
        let queue = world.resource::<RenderQueue>();
        let extent = u64::from(SIZE) * u64::from(SIZE) * 64;
        let layout = self.0.get_bind_group_layout(0);
        let mut encoder = device.create_command_encoder(&Default::default());
        let read = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("two oak attachment readbacks"),
            size: extent * 2,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        for (i, &eye) in scene.eyes.iter().enumerate() {
            let Some((_, v, lighting)) = views
                .iter(world)
                .find(|(v, _, _)| v.retained_view_entity.main_entity.id() == eye)
            else {
                return Ok(None);
            };
            if cache.get_render_pipeline(lighting.pipeline_id).is_none() {
                return Ok(None);
            }
            let (Some(depth), Some(normal), Some(motion), Some(deferred), Some(color), Some(light)) = (
                v.depth_only_view(),
                v.normal_view(),
                v.motion_vectors_view(),
                v.deferred_view(),
                images.get(scene.targets[i].id()),
                v.deferred_lighting_pass_id.as_ref(),
            ) else {
                return Ok(None);
            };
            let out = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("oak attachment bits"),
                size: extent,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let mut entries = Vec::new();
            for (n, tex) in [
                depth,
                normal,
                motion,
                deferred,
                &color.texture_view,
                &light.texture.default_view,
            ]
            .into_iter()
            .enumerate()
            {
                entries.push(wgpu::BindGroupEntry {
                    binding: n as u32,
                    resource: wgpu::BindingResource::TextureView(tex),
                });
            }
            entries.push(wgpu::BindGroupEntry {
                binding: 6,
                resource: out.as_entire_binding(),
            });
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &layout,
                entries: &entries,
            });
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.0);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(SIZE.div_ceil(8), SIZE.div_ceil(8), 1);
            }
            encoder.copy_buffer_to_buffer(&out, 0, &read, i as u64 * extent, extent);
        }
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        read.slice(..).map_async(wgpu::MapMode::Read, move |s| {
            let _ = tx.send(s);
        });
        device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(std::time::Duration::from_secs(12)),
        })?;
        rx.recv_timeout(std::time::Duration::from_secs(2))??;
        let contents = read.slice(..).get_mapped_range()?;
        let result = contents.to_vec();
        drop(contents);
        read.unmap();
        Ok(Some(result))
    }
}
