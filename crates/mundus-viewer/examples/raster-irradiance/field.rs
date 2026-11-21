use bevy::{
    asset::RenderAssetUsages,
    core_pipeline::schedule::camera_driver,
    image::ImageSampler,
    prelude::*,
    render::{
        RenderApp,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        render_asset::RenderAssets,
        renderer::{RenderAdapter, RenderContext, RenderDevice, RenderGraph, RenderQueue},
        texture::GpuImage,
    },
};
use std::sync::{Arc, Mutex};
use wgpu::util::DeviceExt;

#[derive(Resource, Clone, ExtractResource)]
#[extract_app(RenderApp)]
pub(super) struct Field {
    pub atlas: Handle<Image>,
    pub generation: u32,
    pub emitter_present: bool,
    /// Number of valid X columns in the two-column probe field.
    pub ready_columns: u32,
    completed: Arc<Mutex<Result<u32, String>>>,
}

impl Field {
    pub fn new(images: &mut Assets<Image>) -> Self {
        let mut image = Image::new_fill(
            wgpu::Extent3d {
                width: 2,
                height: 4,
                depth_or_array_layers: 6,
            },
            wgpu::TextureDimension::D3,
            &[0; 8],
            wgpu::TextureFormat::Rgba16Float,
            RenderAssetUsages::RENDER_WORLD,
        );
        image.texture_descriptor.usage |= wgpu::TextureUsages::STORAGE_BINDING;
        image.sampler = ImageSampler::linear();
        Self {
            atlas: images.add(image),
            generation: 1,
            emitter_present: true,
            ready_columns: 2,
            completed: Arc::new(Mutex::new(Ok(0))),
        }
    }

    pub fn ready(&self) -> Result<bool, String> {
        self.completed
            .lock()
            .unwrap()
            .clone()
            .map(|completed| self.generation == completed)
    }
}

pub(super) fn install(app: &mut App) {
    app.add_plugins(ExtractResourcePlugin::<Field>::default())
        .sub_app_mut(RenderApp)
        .add_systems(RenderGraph, update.before(camera_driver));
}

struct Geometry {
    vertices: wgpu::Buffer,
    blas: wgpu::Blas,
    tlas: wgpu::Tlas,
    size: wgpu::BlasTriangleGeometrySizeDescriptor,
    pipeline: wgpu::ComputePipeline,
}

impl Geometry {
    fn new(device: &wgpu::Device) -> Self {
        let triangle = [[4.0_f32, -6., -3.], [4., -6., 8.], [4., 8., 2.5]];
        let bytes: Vec<_> = triangle
            .into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect();
        let vertices = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("offscreen emitter vertices"),
            contents: &bytes,
            usage: wgpu::BufferUsages::BLAS_INPUT,
        });
        let size = wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count: 3,
            index_format: None,
            index_count: None,
            flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
        };
        let blas = device.create_blas(
            &wgpu::CreateBlasDescriptor {
                label: Some("offscreen emitter"),
                flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
            },
            wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: vec![size.clone()],
            },
        );
        let tlas = device.create_tlas(&wgpu::CreateTlasDescriptor {
            label: Some("probe ray scene"),
            max_instances: 1,
            flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
            update_mode: wgpu::AccelerationStructureUpdateMode::Build,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("directional irradiance atlas"),
            source: wgpu::ShaderSource::Wgsl(include_str!("update.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("trace probe irradiance"),
            layout: None,
            module: &module,
            entry_point: Some("update"),
            compilation_options: Default::default(),
            cache: None,
        });
        Self {
            vertices,
            blas,
            tlas,
            size,
            pipeline,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bevy injects the GPU resources and per-system state independently"
)]
fn update(
    field: Option<Res<Field>>,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    queue: Res<RenderQueue>,
    images: Res<RenderAssets<GpuImage>>,
    mut geometry: Local<Option<Geometry>>,
    mut submitted: Local<u32>,
    mut ctx: RenderContext,
) {
    let Some(field) = field else { return };
    if field.generation == *submitted {
        return;
    }
    let Some(image) = images.get(field.atlas.id()) else {
        return;
    };
    let raw = device.wgpu_device();
    let encoder = ctx.command_encoder();
    let times = raw.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("probe generation build and trace timestamps"),
        ty: wgpu::QueryType::Timestamp,
        count: 3,
    });
    encoder.write_timestamp(&times, 0);
    let g =
        geometry.get_or_insert_with(|| {
            let format = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float);
            assert!(format.allowed_usages.contains(
                wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING
            ));
            assert!(
                format
                    .flags
                    .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
            );
            let g = Geometry::new(raw);
            encoder.build_acceleration_structures(
                [wgpu::BlasBuildEntry {
                    blas: &g.blas,
                    geometry: wgpu::BlasGeometries::TriangleGeometries(vec![
                        wgpu::BlasTriangleGeometry {
                            size: &g.size,
                            vertex_buffer: &g.vertices,
                            first_vertex: 0,
                            vertex_stride: 12,
                            index_buffer: None,
                            first_index: None,
                            transform_buffer: None,
                            transform_buffer_offset: None,
                        },
                    ]),
                }]
                .iter(),
                [],
            );
            g
        });
    g.tlas[0] = field.emitter_present.then(|| {
        wgpu::TlasInstance::new(
            &g.blas,
            [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0.],
            1,
            0xff,
        )
    });
    encoder.build_acceleration_structures([], [&g.tlas]);
    encoder.write_timestamp(&times, 1);
    let ready_columns = raw.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("published probe columns"),
        contents: &field.ready_columns.to_le_bytes(),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let group = raw.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("probe scene and raster atlas"),
        layout: &g.pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: g.tlas.as_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&image.texture_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: ready_columns.as_entire_binding(),
            },
        ],
    });
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some("update eight probes from hardware ray queries"),
        timestamp_writes: None,
    });
    pass.set_pipeline(&g.pipeline);
    pass.set_bind_group(0, &group, &[]);
    pass.dispatch_workgroups(1, 1, 1);
    drop(pass);
    encoder.write_timestamp(&times, 2);
    // A per-generation receipt cannot be overwritten by a newer frame's
    // diagnostics. Only timestamp words cross to the CPU; PBR samples the GPU atlas.
    let buffer = |label, usage| {
        raw.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: 24,
            usage,
            mapped_at_creation: false,
        })
    };
    let resolve = buffer(
        "probe timestamp resolve",
        wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
    );
    let read = buffer(
        "probe timestamp readback",
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    encoder.resolve_query_set(&times, 0..3, &resolve, 0);
    encoder.copy_buffer_to_buffer(&resolve, 0, &read, 0, 24);
    let mapped_buffer = read.clone();
    let period_ms = f64::from(queue.get_timestamp_period()) / 1_000_000.;
    let generation = field.generation;
    let emitter = field.emitter_present;
    let completed = Arc::clone(&field.completed);
    encoder.map_buffer_on_submit(&read, wgpu::MapMode::Read, .., move |result| {
        let result = result.map_err(|e| e.to_string()).and_then(|()| {
            let data = mapped_buffer.slice(..).get_mapped_range().map_err(|e| e.to_string())?;
            let [start, built, traced] = std::array::from_fn(|i| {
                u64::from_ne_bytes(data[i * 8..i * 8 + 8].try_into().unwrap())
            });
            info!("completed probe generation={generation} emitter={emitter} scene_build_ms={} trace_ms={}",
                built.wrapping_sub(start) as f64 * period_ms, traced.wrapping_sub(built) as f64 * period_ms);
            drop(data);
            mapped_buffer.unmap();
            Ok(generation)
        });
        *completed.lock().unwrap() = result;
    });
    *submitted = generation;
}
