use super::{LayerDepth, Phase};
use bevy::{pbr::ShadowView, prelude::*, render::renderer::RenderContext};
use serde::Serialize;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use wgpu::util::DeviceExt;

const MAX_PENDING: usize = 8;
const WORDS: usize = 9;
const STRIDE: u64 = (WORDS * size_of::<u32>()) as u64;

const SAMPLE_SHADER: &str = r#"
struct Job {
    pixel: vec2<i32>,
    output_offset: u32,
    padding: u32,
}

@group(0) @binding(0) var shadow: texture_depth_2d;
@group(0) @binding(1) var<storage, read_write> values: array<u32>;
@group(0) @binding(2) var<uniform> job: Job;

@compute @workgroup_size(1)
fn sample() {
    let limit = vec2<i32>(textureDimensions(shadow)) - vec2(1);
    for (var i = 0; i < 9; i++) {
        let pixel = clamp(job.pixel + vec2(i % 3 - 1, i / 3 - 1), vec2(0), limit);
        values[job.output_offset + u32(i)] = bitcast<u32>(textureLoad(shadow, pixel, 0));
    }
}
"#;

#[derive(Serialize)]
pub(super) struct DepthTap {
    pub view: u64,
    pub texture: u32,
    pub layer: u32,
    pub point: Option<u8>,
    pub pixel: [u32; 2],
    pub projected_depth: Option<f32>,
    pub taps: [f32; WORDS],
}

impl DepthTap {
    pub(super) fn valid(&self, phase: &Phase, depth: &LayerDepth) -> bool {
        self.view == phase.view
            && self.texture == depth.texture
            && self.layer == depth.layer
            && self.pixel[0] < phase.viewport[2]
            && self.pixel[1] < phase.viewport[3]
            && self.taps.iter().all(|value| (0. ..=1.).contains(value))
            && match (self.point, self.projected_depth) {
                (None, None) => true,
                (Some(0 | 1), Some(ndc)) => (0. ..=1.).contains(&ndc),
                _ => false,
            }
    }
}

#[derive(Default)]
pub(super) struct Sampler {
    pipeline: Option<wgpu::ComputePipeline>,
    pending: Arc<AtomicUsize>,
}

pub(super) fn read(
    sampler: &mut Sampler,
    context: &mut RenderContext,
    phases: &[Phase],
    shadows: &Query<(&super::StockLocalDepth, &ShadowView)>,
    points: [[f32; 3]; 2],
    complete: impl FnOnce(Vec<DepthTap>) + Send + 'static,
) {
    // The request and frame can outlive either readback callback. An exhausted
    // sampler produces no depth witness for this frame, so the route retries.
    if sampler.pending.load(Ordering::Relaxed) >= MAX_PENDING {
        complete(Vec::new());
        return;
    }
    let mut jobs = Vec::new();
    let mut views = Vec::new();
    for phase in phases {
        let Some(depth) = &phase.depth else { continue };
        let Ok((_, shadow)) = shadows.get(Entity::from_bits(phase.view)) else {
            continue;
        };
        let Some(view) = shadow
            .depth_attachment
            .depth_stencil_views
            .depth_only_view()
        else {
            continue;
        };
        let [_, _, width, height] = phase.viewport;
        let mut push = |point, pixel, projected_depth| {
            jobs.push(DepthTap {
                view: phase.view,
                texture: depth.texture,
                layer: depth.layer,
                point,
                pixel,
                projected_depth,
                taps: [0.; WORDS],
            });
            views.push(view);
        };
        push(None, [width / 2, height / 2], None);
        for (index, point) in points.into_iter().enumerate() {
            if let Some((pixel, projection)) = project(phase, point) {
                push(Some(index as u8), pixel, Some(projection));
            }
        }
    }
    if jobs.is_empty() {
        complete(Vec::new());
        return;
    }
    let device = context.render_device().wgpu_device();
    let pipeline = sampler.pipeline.get_or_insert_with(|| {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("local shadow witness"),
            source: wgpu::ShaderSource::Wgsl(SAMPLE_SHADER.into()),
        });
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("local shadow witness"),
            layout: None,
            module: &module,
            entry_point: Some("sample"),
            compilation_options: Default::default(),
            cache: None,
        })
    });
    let align = device.limits().min_uniform_buffer_offset_alignment as usize;
    let uniform_stride = 16usize.next_multiple_of(align);
    let mut inputs = vec![0; jobs.len() * uniform_stride];
    for (index, job) in jobs.iter().enumerate() {
        let row = &mut inputs[index * uniform_stride..];
        let words = [job.pixel[0], job.pixel[1], (index * WORDS) as u32, 0];
        for (word, bytes) in words.into_iter().zip(row.chunks_exact_mut(4)) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
    }
    let inputs = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("local shadow witness inputs"),
        contents: &inputs,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let size = STRIDE * jobs.len() as u64;
    let output = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("local shadow witness output"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("local shadow witness readback"),
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let layout = pipeline.get_bind_group_layout(0);
    let groups: Vec<_> = views
        .into_iter()
        .enumerate()
        .map(|(index, view)| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("local shadow witness layer"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: output.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &inputs,
                            offset: (index * uniform_stride) as u64,
                            size: wgpu::BufferSize::new(16),
                        }),
                    },
                ],
            })
        })
        .collect();
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("local shadow witness"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        for group in &groups {
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, size);
    let mapped = readback.clone();
    let pending = sampler.pending.clone();
    pending.fetch_add(1, Ordering::Relaxed);
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |status| {
        pending.fetch_sub(1, Ordering::Relaxed);
        if status.is_err() {
            complete(Vec::new());
            return;
        }
        {
            let data = mapped
                .slice(..)
                .get_mapped_range()
                .expect("mapped shadow depth");
            for (job, words) in jobs.iter_mut().zip(data.chunks_exact(STRIDE as usize)) {
                for (tap, word) in job
                    .taps
                    .iter_mut()
                    .zip(words.chunks_exact(size_of::<f32>()))
                {
                    *tap = f32::from_le_bytes(word.try_into().unwrap());
                }
            }
        }
        mapped.unmap();
        complete(jobs);
    });
}

fn project(phase: &Phase, point: [f32; 3]) -> Option<([u32; 2], f32)> {
    let clip_from_view = Mat4::from_cols_array(&phase.clip_from_view);
    let view_from_world = Mat4::from_cols_array(&phase.world_from_view).inverse();
    let clip = clip_from_view * view_from_world * Vec3::from_array(point).extend(1.);
    if !clip.is_finite() || clip.w <= 0. {
        return None;
    }
    let ndc = clip.truncate() / clip.w;
    if ndc.x.abs() >= 1. || ndc.y.abs() >= 1. || !(0. ..=1.).contains(&ndc.z) {
        return None;
    }
    let [_, _, width, height] = phase.viewport;
    let x = ((0.5 + ndc.x * 0.5) * width as f32) as u32;
    let y = ((0.5 - ndc.y * 0.5) * height as f32) as u32;
    Some(([x.min(width - 1), y.min(height - 1)], ndc.z))
}
