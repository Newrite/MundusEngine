//! Ordered reads of the existing main depth, source depth and placement ID.
use std::num::NonZeroU64;

use super::*;

pub(crate) const BATCH: usize = 128;
const SAMPLE_BYTES: u64 = 16;

#[derive(Clone)]
struct Request {
    id: u64,
    camera: Entity,
    world_from_view: Mat4,
    viewport: URect,
    pixels: Vec<UVec2>,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadbackError {
    Unavailable,
    OutsideTerrain,
}

type Result = std::result::Result<Vec<Vec3>, ReadbackError>;

#[derive(Resource, Default)]
pub(crate) struct TerrainStrokeDepth {
    sequence: u64,
    request: Option<Request>,
    result: Option<(u64, Result)>,
}

impl TerrainStrokeDepth {
    pub(crate) fn submit(
        &mut self,
        camera: Entity,
        world_from_view: Mat4,
        viewport: URect,
        pixels: Vec<UVec2>,
    ) -> u64 {
        debug_assert!((1..=BATCH).contains(&pixels.len()));
        self.sequence = self.sequence.wrapping_add(1);
        let id = self.sequence;
        self.request = Some(Request {
            id,
            camera,
            world_from_view,
            viewport,
            pixels,
        });
        id
    }

    pub(crate) fn discard(&mut self, id: u64) {
        self.request.take_if(|request| request.id == id);
        self.result.take_if(|result| result.0 == id);
    }

    pub(crate) fn take(&mut self, id: u64) -> Option<Result> {
        self.result
            .take_if(|result| result.0 == id)
            .map(|(_, result)| result)
    }

    #[cfg(test)]
    pub(crate) fn finish_for_test(&mut self, id: u64, result: Result) {
        self.finish(id, result);
    }

    fn finish(&mut self, id: u64, result: Result) {
        if self.request.take_if(|request| request.id == id).is_some() {
            self.result = Some((id, result));
        }
    }
}

#[derive(Resource, Default)]
struct TerrainRenderRequests {
    pending: Option<Request>,
    in_flight: Option<(u64, Arc<OnceLock<Result>>)>,
}

pub(super) fn install(app: &mut App) {
    app.init_resource::<TerrainStrokeDepth>();
    app.sub_app_mut(RenderApp)
        .init_resource::<TerrainRenderRequests>()
        .add_systems(ExtractSchedule, exchange)
        .add_systems(
            Core3d,
            sample
                .after(Core3dSystems::MainPass)
                .before(Core3dSystems::EarlyPostProcess),
        );
}

fn exchange(mut main: ResMut<MainWorld>, mut render: ResMut<TerrainRenderRequests>) {
    let mut depth = main.resource_mut::<TerrainStrokeDepth>();
    if let Some(missed) = render.pending.take() {
        depth.finish(missed.id, Err(ReadbackError::Unavailable));
    }
    if let Some((id, slot)) = &render.in_flight {
        let Some(result) = slot.get() else { return };
        depth.finish(*id, result.clone());
        render.in_flight = None;
    }
    render.pending.clone_from(&depth.request);
}

const SHADER: &str = "
struct Probe { pixel: vec2<u32>, depth: f32, tag: u32 }
@group(0) @binding(0) var main_depth: texture_depth_2d;
@group(0) @binding(1) var source_depth: texture_depth_2d;
@group(0) @binding(2) var ids: texture_2d<u32>;
@group(0) @binding(3) var<storage, read_write> probes: array<Probe>;
@compute @workgroup_size(64)
fn sample(@builtin(global_invocation_id) index: vec3<u32>) {
    let i = index.x;
    if i >= arrayLength(&probes) { return; }
    let pixel = vec2<i32>(probes[i].pixel);
    let z = textureLoad(main_depth, pixel, 0);
    probes[i].depth = select(0.0, z, z == textureLoad(source_depth, pixel, 0));
    probes[i].tag = textureLoad(ids, pixel, 0).x;
}
";

struct Sampler {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    samples: wgpu::Buffer,
    readback: wgpu::Buffer,
}

impl Sampler {
    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("editor terrain stroke sampler"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("editor terrain stroke sampler"),
            layout: None,
            module: &shader,
            entry_point: Some("sample"),
            compilation_options: default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: SAMPLE_BYTES * BATCH as u64,
                usage,
                mapped_at_creation: false,
            })
        };
        let samples = buffer(
            "terrain stroke samples",
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
        );
        let readback = buffer(
            "terrain stroke readback",
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        Self {
            pipeline,
            layout,
            samples,
            readback,
        }
    }
}

fn sample(
    view: ViewQuery<SampleView>,
    mut render: ResMut<TerrainRenderRequests>,
    mut sampler: Local<Option<Sampler>>,
    queue: Res<RenderQueue>,
    mut context: RenderContext,
) {
    let Some(request) = render.pending.as_ref() else {
        return;
    };
    let (_, view, depth, _, jitter, resolution, prepass) = view.into_inner();
    if view.retained_view_entity != RetainedViewEntity::new(request.camera.into(), None, 0) {
        return;
    }
    let viewport_min = view.viewport.xy();
    let viewport = URect::from_corners(viewport_min, viewport_min + view.viewport.zw());
    if request.viewport != viewport
        || !request
            .world_from_view
            .abs_diff_eq(view.world_from_view.to_matrix(), 1e-5)
    {
        return;
    }
    let size = resolution.map_or(view.viewport.zw(), |r| r.0);
    let texture = depth.texture();
    let Some(main_depth) = depth
        .attachment
        .depth_stencil_views()
        .depth_only_view()
        .filter(|_| {
            texture.format() == wgpu::TextureFormat::Depth32Float
                && texture.sample_count() == 1
                && texture
                    .usage()
                    .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        })
    else {
        return;
    };
    let Some(prepass) = prepass.filter(|p| p.size == texture.size()) else {
        return;
    };
    let (Some(source_depth), Some(ids)) = (prepass.depth_only_view(), prepass.placement_id_view())
    else {
        return;
    };
    let pixels = request
        .pixels
        .iter()
        .map(|&pixel| {
            placement_pixel(pixel, viewport_min, view.viewport.zw(), size)
                .filter(|pixel| pixel.x < texture.width() && pixel.y < texture.height())
        })
        .collect::<Option<Vec<_>>>();
    let Some(pixels) = pixels else { return };
    let bytes = SAMPLE_BYTES * pixels.len() as u64;
    let coords: Vec<_> = pixels
        .iter()
        .flat_map(|pixel| {
            [pixel.x, pixel.y, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
        })
        .collect();

    let device = context.render_device().wgpu_device();
    let sampler = sampler.get_or_insert_with(|| Sampler::new(device));
    queue.write_buffer(&sampler.samples, 0, &coords);
    let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("editor terrain stroke bindings"),
        layout: &sampler.layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(main_depth),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(source_depth),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(ids),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &sampler.samples,
                    offset: 0,
                    size: NonZeroU64::new(bytes),
                }),
            },
        ],
    });
    let mut projection = view.clip_from_view;
    if let Some(jitter) = jitter {
        jitter.jitter_projection(&mut projection, size.as_vec2());
    }
    let world_from_clip = view.world_from_view.to_matrix() * projection.inverse();

    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("editor terrain stroke samples"),
            ..default()
        });
        pass.set_pipeline(&sampler.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups((pixels.len() as u32).div_ceil(64), 1, 1);
    }
    encoder.copy_buffer_to_buffer(&sampler.samples, 0, &sampler.readback, 0, bytes);
    let slot = Arc::new(OnceLock::new());
    render.in_flight = Some((request.id, slot.clone()));
    render.pending = None;
    let readback = sampler.readback.clone();
    encoder.map_buffer_on_submit(
        &sampler.readback,
        wgpu::MapMode::Read,
        0..bytes,
        move |mapped| {
            let result = mapped
                .map_err(|_| ReadbackError::Unavailable)
                .and_then(|()| {
                    let buffer = readback
                        .slice(0..bytes)
                        .get_mapped_range()
                        .map_err(|_| ReadbackError::Unavailable)?;
                    pixels
                        .iter()
                        .zip(buffer.chunks_exact(SAMPLE_BYTES as usize))
                        .map(|(&pixel, probe)| {
                            let depth = f32::from_le_bytes(
                                probe[8..12].try_into().expect("fixed probe stride"),
                            );
                            let tag = u32::from_le_bytes(
                                probe[12..16].try_into().expect("fixed probe stride"),
                            );
                            if tag == crate::stream::TERRAIN_PICK_TAG
                                && (0.0..=1.0).contains(&depth)
                                && let Some(point) =
                                    opaque_world(world_from_clip, viewport_min, size, pixel, depth)
                            {
                                Ok(point)
                            } else {
                                debug!(?pixel, depth, tag, "terrain stroke sample outside terrain");
                                Err(ReadbackError::OutsideTerrain)
                            }
                        })
                        .collect::<Result>()
                });
            readback.unmap();
            let _ = slot.set(result);
        },
    );
}
