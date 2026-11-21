use bevy::{
    asset::RenderAssetUsages,
    core_pipeline::schedule::camera_driver,
    image::ImageSampler,
    prelude::*,
    render::{
        RenderApp,
        diagnostic::RecordDiagnostics,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        render_asset::RenderAssets,
        renderer::{RenderAdapter, RenderContext, RenderDevice, RenderGraph},
        texture::GpuImage,
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
use wgpu::util::DeviceExt;

#[derive(Resource, Clone, ExtractResource)]
#[extract_app(RenderApp)]
pub(super) struct Field {
    pub atlas: Handle<Image>,
    pub generation: u32,
    pub emitter_present: bool,
    encoded_generation: Arc<AtomicU32>,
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
            encoded_generation: Arc::default(),
        }
    }

    pub fn ready(&self) -> bool {
        self.generation == self.encoded_generation.load(Ordering::Acquire)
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

fn update(
    field: Option<Res<Field>>,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    images: Res<RenderAssets<GpuImage>>,
    mut geometry: Local<Option<Geometry>>,
    mut ctx: RenderContext,
) {
    let Some(field) = field else { return };
    if field.ready() {
        return;
    }
    let Some(image) = images.get(field.atlas.id()) else {
        return;
    };
    let raw = device.wgpu_device();
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let encoder = ctx.command_encoder();
    let structures = diagnostics.time_span(encoder, "probe_scene_build");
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
    structures.end(encoder);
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
        ],
    });
    let update = diagnostics.time_span(
        encoder,
        if field.emitter_present {
            "probe_atlas_lit"
        } else {
            "probe_atlas_empty"
        },
    );
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some("update eight probes from hardware ray queries"),
        timestamp_writes: None,
    });
    pass.set_pipeline(&g.pipeline);
    pass.set_bind_group(0, &group, &[]);
    pass.dispatch_workgroups(1, 1, 1);
    drop(pass);
    update.end(encoder);
    // The camera pass follows this encoder on the same queue. No CPU readback or
    // upload of the atlas lies between the ray query and forward material shading.
    field
        .encoded_generation
        .store(field.generation, Ordering::Release);
    info!(
        "encoded directional atlas generation={} emitter={}",
        field.generation, field.emitter_present
    );
}
