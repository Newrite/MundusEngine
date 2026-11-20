//! One asynchronous opaque-depth sample from the editor camera after its main pass.
use super::MainEye;
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp,
        renderer::{RenderContext, RenderQueue, ViewQuery},
        view::{ExtractedView, RetainedViewEntity, ViewDepthStencilTexture, ViewTarget},
    },
};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy)]
struct Request {
    id: u64,
    camera: Entity,
    pixel: UVec2,
}

#[derive(Clone, Copy)]
pub(crate) struct DepthResult {
    pub id: u64,
    pub depth: Option<f32>,
}

#[derive(Resource, Default)]
pub(crate) struct ViewportDepth {
    sequence: u64,
    latest: Option<Request>,
    result: Option<DepthResult>,
}

impl ViewportDepth {
    pub(crate) fn submit(&mut self, camera: Entity, pixel: UVec2) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        let id = self.sequence;
        self.latest = Some(Request { id, camera, pixel });
        self.result = None;
        id
    }

    pub(crate) fn clear(&mut self) {
        self.latest = None;
        self.result = None;
    }

    pub(crate) fn take_result(&mut self) -> Option<DepthResult> {
        self.result.take()
    }

    fn finish(&mut self, result: DepthResult) {
        if self.latest.is_some_and(|request| request.id == result.id) {
            self.latest = None;
            self.result = Some(result);
        }
    }
}

#[derive(Resource, Default)]
struct RenderRequests {
    // Remains here until the matching view actually encodes its sample this frame.
    pending: Option<Request>,
    in_flight: Option<Arc<OnceLock<DepthResult>>>,
}

pub(crate) fn install(app: &mut App) {
    app.init_resource::<ViewportDepth>();
    app.sub_app_mut(RenderApp)
        .init_resource::<RenderRequests>()
        .add_systems(ExtractSchedule, exchange)
        .add_systems(
            Core3d,
            sample
                .after(Core3dSystems::MainPass)
                .before(Core3dSystems::EarlyPostProcess),
        );
}

fn exchange(mut main: ResMut<MainWorld>, mut requests: ResMut<RenderRequests>) {
    // A missing camera, skipped render pass or unusable attachment must complete the click.
    if let Some(missed) = requests.pending.take() {
        main.resource_mut::<ViewportDepth>().finish(DepthResult {
            id: missed.id,
            depth: None,
        });
    }
    if let Some(slot) = &requests.in_flight {
        let Some(result) = slot.get().copied() else {
            return;
        };
        requests.in_flight = None;
        main.resource_mut::<ViewportDepth>().finish(result);
    }
    if let Some(request) = main.resource::<ViewportDepth>().latest {
        if main.get::<MainEye>(request.camera).is_some() {
            requests.pending = Some(request);
        } else {
            main.resource_mut::<ViewportDepth>().finish(DepthResult {
                id: request.id,
                depth: None,
            });
        }
    }
}

// The vec2<u32> pixel starts at byte zero and the resulting f32 at byte eight.
// WGSL rounds this storage structure to 16 bytes for its eight-byte alignment.
const SHADER: &str = "
struct Sample { pixel: vec2<u32>, depth: f32 }
@group(0) @binding(0) var scene_depth: texture_depth_2d;
@group(0) @binding(1) var<storage, read_write> sample_data: Sample;
@compute @workgroup_size(1)
fn main() {
    sample_data.depth = textureLoad(scene_depth, vec2<i32>(sample_data.pixel), 0);
}
";

struct DepthSampler {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    sample: wgpu::Buffer,
    readback: wgpu::Buffer,
}

impl DepthSampler {
    fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("editor viewport depth"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("editor viewport depth"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        let sample = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("editor depth sample"),
            size: 16,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("editor depth readback"),
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            layout,
            sample,
            readback,
        }
    }
}

fn sample(
    view: ViewQuery<(&ExtractedView, &ViewDepthStencilTexture), With<ViewTarget>>,
    mut requests: ResMut<RenderRequests>,
    mut sampler: Local<Option<DepthSampler>>,
    queue: Res<RenderQueue>,
    mut context: RenderContext,
) {
    let Some(request) = requests.pending else {
        return;
    };
    let (view, depth) = view.into_inner();
    if view.retained_view_entity != RetainedViewEntity::new(request.camera.into(), None, 0) {
        return;
    }
    let pixel = request.pixel;
    let texture = depth.texture();
    let viewport_min = view.viewport.xy();
    if texture.format() != wgpu::TextureFormat::Depth32Float
        || texture.sample_count() != 1
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || pixel.x >= texture.width()
        || pixel.y >= texture.height()
        || !pixel.cmpge(viewport_min).all()
        || !(pixel - viewport_min).cmplt(view.viewport.zw()).all()
    {
        return;
    }
    let Some(depth_view) = depth.attachment.depth_stencil_views().depth_only_view() else {
        return;
    };
    let device = context.render_device().wgpu_device();
    let sampler = sampler.get_or_insert_with(|| DepthSampler::new(device));
    let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("editor depth sample bindings"),
        layout: &sampler.layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(depth_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: sampler.sample.as_entire_binding(),
            },
        ],
    });
    let mut coordinates = [0; 8];
    coordinates[..4].copy_from_slice(&pixel.x.to_le_bytes());
    coordinates[4..].copy_from_slice(&pixel.y.to_le_bytes());
    queue.write_buffer(&sampler.sample, 0, &coordinates);
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("editor viewport depth"),
            ..default()
        });
        pass.set_pipeline(&sampler.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&sampler.sample, 8, &sampler.readback, 0, 4);
    let slot = Arc::new(OnceLock::new());
    requests.in_flight = Some(slot.clone());
    requests.pending = None;
    debug!(
        "editor viewport depth encoded id={} pixel={},{}",
        request.id, pixel.x, pixel.y
    );
    let readback = sampler.readback.clone();
    encoder.map_buffer_on_submit(&sampler.readback, wgpu::MapMode::Read, .., move |mapped| {
        let depth = mapped.ok().and_then(|()| {
            let value = readback
                .slice(..)
                .get_mapped_range()
                .ok()
                .and_then(|bytes| {
                    let value = f32::from_le_bytes(bytes[..].try_into().ok()?);
                    (0.0..=1.0).contains(&value).then_some(value)
                });
            readback.unmap();
            value
        });
        debug!(
            "editor viewport depth completed id={} pixel={},{} depth={depth:?}",
            request.id, pixel.x, pixel.y
        );
        let _ = slot.set(DepthResult {
            id: request.id,
            depth,
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_and_superseded_depth_results_cannot_replace_the_latest_click() {
        let mut depth = ViewportDepth::default();
        let submit = |depth: &mut ViewportDepth| depth.submit(Entity::PLACEHOLDER, UVec2::ZERO);
        let first = submit(&mut depth);
        let second = submit(&mut depth);
        depth.finish(DepthResult {
            id: first,
            depth: Some(0.5),
        });
        assert!(depth.take_result().is_none());
        depth.clear();
        depth.finish(DepthResult {
            id: second,
            depth: Some(0.25),
        });
        assert!(depth.take_result().is_none());
        let last = submit(&mut depth);
        depth.finish(DepthResult {
            id: last,
            depth: None,
        });
        let unavailable = depth.take_result().unwrap();
        assert_eq!(unavailable.id, last);
        assert_eq!(unavailable.depth, None);
        assert!(depth.take_result().is_none());
    }
}
