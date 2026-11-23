use super::albedo::EVIDENCE_BYTES;
use super::{
    Dispatch, Job,
    scene::{Geometry, Product, linear, write_floats},
    timing::{Frame, Recording, Stage},
};
use crate::render::shared_updates::SharedUpdates;
use bevy::{
    prelude::*,
    render::{
        render_asset::RenderAssets,
        renderer::{RenderAdapter, RenderContext, RenderDevice, RenderQueue},
        texture::GpuImage,
    },
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Instant,
};
use wgpu::util::DeviceExt;
mod batches;

const COUNTER_BYTES: usize = 22 * 4;
const TIMED_BLAS: u32 = (wgpu::QUERY_SET_MAX_QUERIES - 2) / 2;

struct Build {
    serial: u64,
    next: usize,
    created: u32,
    timestamp: wgpu::QuerySet,
    upload_us: u64,
}

#[derive(Default)]
pub(super) struct Cache {
    meshes: HashMap<Product, wgpu::Blas>,
    build: Option<Build>,
    atlas_inventory: super::atlas::Inventory,
    trace: Option<batches::Trace>,
    trace_history: Arc<Mutex<batches::History<batches::Workload>>>,
    box_history: Arc<Mutex<batches::History<batches::Boxes>>>,
    submitted: u64,
}

fn buffer(
    device: &wgpu::Device,
    name: &str,
    bytes: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(name),
        contents: bytes,
        usage,
    })
}

fn build_mesh(
    raw: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    product: &Geometry,
    build: &mut Build,
) -> wgpu::Blas {
    let start = Instant::now();
    let vertices = buffer(
        raw,
        "room ray vertices",
        &product.vertices,
        wgpu::BufferUsages::BLAS_INPUT,
    );
    build.upload_us += start.elapsed().as_micros() as u64;
    let size = wgpu::BlasTriangleGeometrySizeDescriptor {
        vertex_format: wgpu::VertexFormat::Float32x3,
        vertex_count: (product.vertices.len() / 12) as u32,
        index_format: None,
        index_count: None,
        flags: if matches!(product.key, super::scene::Product::MaskedMesh(_)) {
            wgpu::AccelerationStructureGeometryFlags::empty()
        } else {
            wgpu::AccelerationStructureGeometryFlags::OPAQUE
        },
    };
    let blas = raw.create_blas(
        &wgpu::CreateBlasDescriptor {
            label: Some("mundus.lighting/rtgi_as/blas"),
            flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
            update_mode: wgpu::AccelerationStructureUpdateMode::Build,
        },
        wgpu::BlasGeometrySizeDescriptors::Triangles {
            descriptors: vec![size.clone()],
        },
    );
    if build.created < TIMED_BLAS {
        encoder.write_timestamp(&build.timestamp, 2 * build.created);
    }
    encoder.build_acceleration_structures(
        [wgpu::BlasBuildEntry {
            blas: &blas,
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &size,
                vertex_buffer: &vertices,
                first_vertex: 0,
                vertex_stride: 12,
                index_buffer: None,
                first_index: None,
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        }]
        .iter(),
        [],
    );
    if build.created < TIMED_BLAS {
        encoder.write_timestamp(&build.timestamp, 2 * build.created + 1);
    }
    build.created += 1;
    blas
}

#[derive(Resource, Default)]
pub(super) struct RayWorkgroups;

#[derive(Resource)]
pub(super) struct Pipeline {
    ray_workgroups: bool,
    zero_fill: super::atlas::Zero,
    plain: wgpu::ComputePipeline,
    textured: Option<wgpu::ComputePipeline>,
}

pub(super) fn init(
    mut commands: Commands,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    albedo: Option<Res<super::albedo::Enabled>>,
    requested: Option<Res<RayWorkgroups>>,
) {
    if !super::device_support(&device, &adapter) {
        return;
    }
    let raw = device.wgpu_device();
    let limits = device.limits();
    let ray_workgroups = requested.is_some()
        && limits.max_compute_workgroup_storage_size >= 2048
        && limits.max_compute_invocations_per_workgroup >= 64
        && limits.max_compute_workgroup_size_x >= 64;
    let pipeline = |source: &'static str| {
        let shader = raw.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("room ray irradiance"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        raw.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("trace room diffuse bounce"),
            layout: None,
            module: &shader,
            entry_point: Some(if ray_workgroups {
                "update_ray_group"
            } else {
                "update"
            }),
            compilation_options: default(),
            cache: None,
        })
    };
    let plain = pipeline(concat!(
        include_str!("trace.wgsl"),
        "\n",
        include_str!("rigid_constant.wgsl")
    ));
    let textured = (albedo.is_some() && device.limits().max_storage_buffers_per_shader_stage >= 8)
        .then(|| {
            pipeline(concat!(
                include_str!("trace.wgsl"),
                "\n",
                include_str!("rigid_texture.wgsl")
            ))
        });
    let zero_fill = super::atlas::Zero::new(&device);
    commands.insert_resource(Pipeline {
        ray_workgroups,
        zero_fill,
        plain,
        textured,
    });
}

fn begin(job: &Job, raw: &wgpu::Device, cache: &mut Cache) -> Result<Build, String> {
    let limits = raw.limits();
    if job.room.instances.len() > limits.max_tlas_instance_count as usize
        || job.room.products.iter().any(|g| {
            g.vertices.len() / 36 > limits.max_blas_primitive_count as usize
                || g.vertices.len() as u64 > limits.max_buffer_size
        })
        || [
            job.room.normals.len(),
            job.room.materials.len(),
            job.room.terrain_colors.len(),
            job.room.unknown.len(),
            job.room.horizon.len(),
            job.room.corners.len(),
        ]
        .into_iter()
        .any(|n| n as u64 > limits.max_storage_buffer_binding_size)
    {
        return Err("room exceeds enabled GPU ray limits".into());
    }
    let keys: HashSet<_> = job.room.products.iter().map(|g| g.key.clone()).collect();
    cache.meshes.retain(|key, _| keys.contains(key));
    let count = ((keys.len() - cache.meshes.len()) as u32).min(TIMED_BLAS) * 2 + 2;
    Ok(Build {
        serial: job.id,
        next: 0,
        created: 0,
        upload_us: 0,
        timestamp: raw.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("room ray build and trace"),
            ty: wgpu::QueryType::Timestamp,
            count,
        }),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "graph resources include the confirmed raster texture identity"
)]
pub(super) fn update(
    dispatch: Res<Dispatch>,
    publication: Res<super::view::Published>,
    device: Res<RenderDevice>,
    pipeline: Option<Res<Pipeline>>,
    queue: Res<RenderQueue>,
    images: Res<RenderAssets<GpuImage>>,
    raster: Option<Res<super::albedo::Raster>>,
    grass: Option<Res<super::grass::Gate>>,
    mut shared_sun: Option<ResMut<super::direct_sun::Scenes>>,
    mut cache: Local<Cache>,
    mut observation: Option<ResMut<Frame>>,
    shared_updates: Option<ResMut<SharedUpdates>>,
    mut ctx: RenderContext,
) {
    if let Some(shared) = shared_sun.as_deref_mut() {
        shared.retire(&publication);
    }
    if let Some(frame) = observation.as_deref_mut() {
        frame.update_seen = true;
        cache
            .atlas_inventory
            .observe(&images, &dispatch, frame);
    }
    let Some(job) = dispatch
        .0
        .as_ref()
        .filter(|j| j.owner.dispatch_current(&publication, j.id))
    else {
        cache.build = None;
        cache.trace = None;
        return;
    };
    if cache.submitted == job.id {
        return;
    }
    let clear_grass = if publication
        .grass
        .as_ref()
        .is_some_and(|p| p.generation == job.id)
    {
        let Some(clear) = grass.as_deref().and_then(|g| g.clear_for(job.id)) else {
            return;
        };
        clear
    } else {
        false
    };
    let Some(pipeline) = pipeline else {
        return;
    };
    let Some(image) = images.get(job.atlas.id()) else {
        return;
    };
    let Some(physical) = super::atlas::Physical::checked(image, job.settings.grid)
        .filter(|p| job.physical.get().is_none_or(|old| old == p))
    else {
        *job.receipt.lock().unwrap() = Some(Err("irradiance atlas allocation changed".into()));
        cache.build = None;
        cache.trace = None;
        cache.submitted = job.id;
        return;
    };
    let raw = device.wgpu_device();
    let selected = job.owner.albedo.filter(|_| !job.room.corners.is_empty());
    let zero_fill = &pipeline.zero_fill;
    let ray_workgroups = pipeline.ray_workgroups;
    let (pipeline, sampled) = if let Some(binding) = selected {
        if raster.as_deref().and_then(super::albedo::Raster::current) != Some(binding) {
            return;
        }
        let Some(image) = images.get(binding.candidate.image).filter(|im| {
            im.texture.id() == binding.candidate.gpu
                && im.texture_view.id() == binding.view
                && im.sampler.id() == binding.sampler
        }) else {
            return;
        };
        let Some(pipe) = pipeline.textured.as_ref() else {
            return;
        };
        (pipe, Some(image))
    } else {
        (&pipeline.plain, None)
    };
    let recorder = observation.as_ref().and_then(|_| ctx.diagnostic_recorder());
    let mut recording = Recording::new(observation.as_deref_mut(), recorder.as_deref());
    if let Some(mut trace) = cache.trace.take().filter(|t| t.serial() == job.id) {
        match trace.step(
            job,
            raw,
            &mut ctx,
            &queue,
            pipeline,
            &cache.trace_history,
            &mut recording,
            shared_updates.map(ResMut::into_inner),
        ) {
            Ok(false) => cache.trace = Some(trace),
            Ok(true) => {
                finish(
                    raw,
                    ctx.command_encoder(),
                    &queue,
                    job,
                    trace,
                    clear_grass,
                    &cache.trace_history,
                    &cache.box_history,
                    &mut recording,
                );
                cache.submitted = job.id;
            }
            Err(error) => {
                *job.receipt.lock().unwrap() = Some(Err(error));
                cache.submitted = job.id;
            }
        }
        return;
    }
    let mut build = match cache.build.take().filter(|b| b.serial == job.id) {
        Some(build) => build,
        None => match begin(job, raw, &mut cache) {
            Ok(build) => build,
            Err(reason) => {
                *job.receipt.lock().unwrap() = Some(Err(reason));
                cache.submitted = job.id;
                return;
            }
        },
    };
    let start = Instant::now();
    let encoder = ctx.command_encoder();
    let mut blas = None;
    let mut yield_build = false;
    while let Some(product) = job.room.products.get(build.next) {
        cache.meshes.entry(product.key.clone()).or_insert_with(|| {
            blas.get_or_insert_with(|| recording.begin(encoder, Stage::Blas, job.id));
            build_mesh(raw, encoder, product, &mut build)
        });
        build.next += 1;
        if start.elapsed().as_micros() >= u128::from(job.settings.build_budget_us) {
            yield_build = true;
            break;
        }
    }
    if let Some(Some(span)) = blas {
        span.end(encoder);
    }
    if yield_build {
        cache.build = Some(build);
        return;
    }
    // Initialize this exact generation and physical image on the existing RTGI encoder.
    // The receipt is mapped only after subsequent batches cover every cell of all six lobes.
    if job.physical.set(physical).is_ok() {
        let span = recording.begin(encoder, Stage::AtlasInit, job.id);
        let method = zero_fill.encode(&device, encoder, &image.texture, &image.texture_view);
        if let Some(span) = span {
            span.end(encoder);
        }
        recording.atlas_clear(job.id, physical, method);
    }
    let upload = Instant::now();
    let mut tlas = raw.create_tlas(&wgpu::CreateTlasDescriptor {
        label: Some("mundus.lighting/rtgi_as/tlas"),
        max_instances: job.room.instances.len() as u32,
        flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
        update_mode: wgpu::AccelerationStructureUpdateMode::Build,
    });
    for (i, instance) in job.room.instances.iter().enumerate() {
        let mesh = &cache.meshes[&job.room.products[instance.product].key];
        tlas[i] = Some(wgpu::TlasInstance::new(
            mesh,
            instance.transform,
            i as u32,
            0xff,
        ));
    }
    let room = &job.room;
    let lo = Vec3::from_array(room.bounds.min);
    let extent = Vec3::from_array(room.bounds.max) - lo;
    let mut params = Vec::with_capacity(64);
    write_floats(&mut params, lo.to_array());
    params.extend_from_slice(&job.settings.rays_per_probe.to_le_bytes());
    let world_extent = Vec3::from_array(room.world.max) - Vec3::from_array(room.world.min);
    write_floats(
        &mut params,
        extent.extend(world_extent.length() + 0.1).to_array(),
    );
    write_floats(
        &mut params,
        (-Vec3::from_array(room.sun.direction).normalize())
            .extend(0.)
            .to_array(),
    );
    write_floats(
        &mut params,
        (Vec3::from_array(linear(room.sun.color)) * room.sun.illuminance)
            .extend(0.)
            .to_array(),
    );
    params.extend_from_slice(&[0; 16]);
    for bounds in [room.domain, room.world] {
        write_floats(
            &mut params,
            Vec3::from_array(bounds.min).extend(0.).to_array(),
        );
        write_floats(
            &mut params,
            Vec3::from_array(bounds.max).extend(0.).to_array(),
        );
    }
    params.extend_from_slice(&(room.unknown_count(clear_grass) as u32).to_le_bytes());
    params.extend_from_slice(&((room.horizon.len() / 8) as u32).to_le_bytes());
    params.extend_from_slice(&[0; 8]);
    for values in job.owner.spot.map_or([[0.; 4]; 3], |s| s.params) {
        write_floats(&mut params, values);
    }
    let params = buffer(
        raw,
        "ray field grid and light sources",
        &params,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    let materials = buffer(
        raw,
        "ray instance surfaces",
        &room.materials,
        wgpu::BufferUsages::STORAGE,
    );
    let normals = buffer(
        raw,
        "ray triangle normals",
        &room.normals,
        wgpu::BufferUsages::STORAGE,
    );
    let counts = buffer(
        raw,
        "ray field coverage receipt",
        &[0; COUNTER_BYTES],
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    );
    let colors = buffer(
        raw,
        "terrain surface colors",
        if room.terrain_colors.is_empty() {
            &[0; 16]
        } else {
            &room.terrain_colors
        },
        wgpu::BufferUsages::STORAGE,
    );
    let unknown = buffer(
        raw,
        "unknown caster regions",
        if room.unknown.is_empty() {
            &[0; 32]
        } else {
            &room.unknown
        },
        wgpu::BufferUsages::STORAGE,
    );
    let horizon = buffer(
        raw,
        "remote sun exit heights",
        if room.horizon.is_empty() {
            &[0; 4]
        } else {
            &room.horizon
        },
        wgpu::BufferUsages::STORAGE,
    );
    let mut bindings = vec![
        tlas.as_binding(),
        wgpu::BindingResource::TextureView(&image.texture_view),
        params.as_entire_binding(),
        materials.as_entire_binding(),
        normals.as_entire_binding(),
        counts.as_entire_binding(),
        colors.as_entire_binding(),
        unknown.as_entire_binding(),
        horizon.as_entire_binding(),
    ];
    let texture_buffers = sampled.map(|image| {
        let corners = buffer(raw, "rigid ray UV0 and normals", &room.corners, wgpu::BufferUsages::STORAGE);
        let evidence = buffer(raw, "ray texture evidence", &[0;EVIDENCE_BYTES],
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        info!(
            "ray_irradiance albedo_probe generation={} texture={:?} view={:?} sampler={:?} corner_bytes={} duplicate_texture_bytes=0",
            job.id, image.texture.id(), image.texture_view.id(), image.sampler.id(), room.corners.len()
        );
        (corners, evidence, image)
    });
    if let Some((corners, evidence, image)) = &texture_buffers {
        bindings.extend([
            corners.as_entire_binding(),
            wgpu::BindingResource::TextureView(&image.texture_view),
            wgpu::BindingResource::Sampler(&image.sampler),
            evidence.as_entire_binding(),
        ]);
    }
    let entries = bindings
        .into_iter()
        .enumerate()
        .map(|(i, resource)| wgpu::BindGroupEntry {
            binding: i as u32,
            resource,
        })
        .collect::<Vec<_>>();
    let group = raw.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("room ray resources"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    build.upload_us += upload.elapsed().as_micros() as u64;
    let base = build.created.min(TIMED_BLAS) * 2;
    let tlas_span = recording.begin(encoder, Stage::Tlas, job.id);
    encoder.write_timestamp(&build.timestamp, base);
    encoder.build_acceleration_structures([], [&tlas]);
    encoder.write_timestamp(&build.timestamp, base + 1);
    if let Some(span) = tlas_span {
        span.end(encoder);
    }
    recording.shared_scene(|| super::timing::SharedSceneBuild {
        job: job.id,
        blas_built: build.created,
        blas_referenced: room.products.len(),
        tlas_instances: room.instances.len(),
        handles: super::timing::handles(&tlas, &materials, &normals, &unknown),
        surface_bytes: materials.size(),
        normal_bytes: normals.size(),
        unknown_bytes: unknown.size(),
    });
    if let Some(mut shared) = shared_sun {
        shared.stage(encoder, job, tlas, materials, normals, unknown);
    }
    let boxes = batches::Boxes::for_trace(job, ray_workgroups);
    let calibrated_us = boxes
        .as_ref()
        .and_then(|key| cache.box_history.lock().unwrap().full_field_us(key));
    cache.trace = Some(batches::Trace::new(
        raw,
        build,
        group,
        params,
        counts,
        texture_buffers.map(|(_, e, _)| e),
        ray_workgroups,
        if job.settings.adaptive_trace_batches {
            batches::Workload::for_trace(job, clear_grass, sampled.is_some())
        } else {
            None
        },
        boxes,
        calibrated_us,
    ));
}

fn finish(
    raw: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    queue: &RenderQueue,
    job: &Job,
    trace: batches::Trace,
    clear_grass: bool,
    history: &Arc<Mutex<batches::History<batches::Workload>>>,
    box_history: &Arc<Mutex<batches::History<batches::Boxes>>>,
    recording: &mut Recording,
) {
    let max_probes = trace.max_probes;
    let (build, trace_us, batches, peak_us, first_us) = (
        &trace.build,
        trace.total_us,
        trace.batches,
        trace.peak_us,
        trace.first_us,
    );
    let first_learned = trace.first_learned;
    let ray_workgroups = trace.ray_workgroups;
    let first_batch_probes = trace.first_batch_probes;
    let final_stamp = trace.final_stamp;
    let final_count = final_stamp.map_or(0, |stamp| stamp.probes);
    let merged = final_count != 0;
    let timing_maps = batches - u32::from(merged);
    let trace_started = trace.first_encode.expect("completed trace encoded a batch");
    let trace_submit_span_us = trace
        .last_encode
        .expect("completed trace encoded a batch")
        .duration_since(trace_started)
        .as_micros();
    let n = build.created.min(TIMED_BLAS);
    let times = u64::from(n * 2 + 2) * 8;
    let resolve = raw.create_buffer(&wgpu::BufferDescriptor {
        label: Some("room ray query resolve"),
        size: times,
        usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let has_albedo = trace.albedo.is_some();
    let timing_offset = times + COUNTER_BYTES as u64 + if has_albedo { EVIDENCE_BYTES as u64 } else { 0 };
    let read = raw.create_buffer(&wgpu::BufferDescriptor {
        label: Some("room ray receipt readback"),
        size: timing_offset + if merged { 16 } else { 0 },
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let transfer = recording.begin(encoder, Stage::ReceiptTransfer, job.id);
    encoder.resolve_query_set(&build.timestamp, 0..n * 2 + 2, &resolve, 0);
    encoder.copy_buffer_to_buffer(&resolve, 0, &read, 0, times);
    encoder.copy_buffer_to_buffer(&trace.counts, 0, &read, times, COUNTER_BYTES as u64);
    if let Some(evidence) = &trace.albedo {
        encoder.copy_buffer_to_buffer(evidence, 0, &read, times + COUNTER_BYTES as u64, EVIDENCE_BYTES as u64);
    }
    if merged {
        trace.copy_final_timestamp(encoder, &read, timing_offset);
    }
    if let Some(span) = transfer {
        span.end(encoder);
    }
    let calibrated_us = trace.calibrated_us;
    let boxes = trace.boxes.map(|key| (Arc::clone(box_history), key));
    let learned = trace
        .workload
        .map(|workload| (Arc::clone(history), workload));
    let mapped = read.clone();
    let receipt = Arc::clone(&job.receipt);
    let owner = job.owner.clone();
    let serial = job.id;
    let spot = job.owner.spot;
    let rays = job.settings.grid.into_iter().product::<u32>() * job.settings.rays_per_probe;
    let instance_count = job.room.instances.len();
    let unknown_boxes = job.room.unknown_count(clear_grass);
    let grass_boxes = job.room.grass_boxes;
    let created = build.created;
    let reused = job.room.products.len() - created as usize;
    let upload_us = build.upload_us;
    let ms = f64::from(queue.get_timestamp_period()) / 1e6;
    let gpu_budget_us = job.settings.gpu_budget_us;
    let trace_receipt_encode_us = trace_started.elapsed().as_micros();
    encoder.map_buffer_on_submit(&read, wgpu::MapMode::Read, .., move |result| {
        let outcome = result.map_err(|error| match final_stamp {
            Some(stamp) => stamp.timing_error(error),
            None => error.to_string(),
        }).and_then(|()| {
            let data = mapped.slice(..).get_mapped_range().map_err(|error| match final_stamp {
                Some(stamp) => stamp.timing_error(error),
                None => error.to_string(),
            })?;
            let tick = |i: usize| u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
            let n = n as usize;
            let blas_ticks = (0..n).map(|i| tick(2 * i + 1).wrapping_sub(tick(2 * i))).sum::<u64>();
            let blas_ms = blas_ticks as f64 * ms;
            let tlas_ms = tick(2 * n + 1).wrapping_sub(tick(2 * n)) as f64 * ms;
            let [hits, known, lit, occluded, covered_lobes, lit_lobes, peak, unknown,
                 terrain_hits,rigid_hits,boundary_unknown,region_unknown,
                 terrain_known,rigid_known,terrain_lit,rigid_lit,far_terrain_lit,far_rigid_lit,spot_rays,spot_visible,spot_blocked,spot_unknown] =
                std::array::from_fn(|i| {
                    let offset = times as usize + i * 4;
                    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
                });
            let albedo = if has_albedo {
                let bytes = &data[times as usize + COUNTER_BYTES..timing_offset as usize];
                super::albedo::report(bytes, serial, owner.albedo.unwrap(), rigid_hits, rigid_lit)
            } else {
                Ok(())
            };
            let last_us = if merged {
                final_stamp.expect("final batch timing receipt")
                    .report(&data[timing_offset as usize..], ms * 1000., gpu_budget_us)
            } else {
                Ok(0.)
            };
            drop(data);
            mapped.unmap();
            albedo?;
            let last_us = last_us?;
            let first_us = if merged && batches == 1 { last_us } else { first_us };
            let trace_us = trace_us + last_us;
            let peak_us = peak_us.max(last_us);
            let trace_result_us = trace_started.elapsed().as_micros();
            let max_radiance = f32::from_bits(peak);
            info!(
                "ray_irradiance gpu space={} room_revision={} generation={serial} crossing={} \
                 blas_new={created} blas_reused={reused} blas_timed={n} tlas_instances={instance_count} \
                 cpu_upload_us={upload_us} blas_ms={blas_ms:.4} tlas_ms={tlas_ms:.4} \
                 gpu_budget_us={gpu_budget_us} trace_us={trace_us:.2} batches={batches} \
                 peak_batch_us={peak_us:.2} first_probe_us={first_us:.2} max_batch_probes={max_probes} \
                 primary_rays={rays} hits={hits} known={known} unknown={unknown} sun_visible={lit} \
                 sun_occluded={occluded} covered_lobes={covered_lobes} lit_lobes={lit_lobes} \
                 max_radiance={max_radiance} terrain_hits={terrain_hits} rigid_hits={rigid_hits} \
                 terrain_known={terrain_known} rigid_known={rigid_known} terrain_lit={terrain_lit} rigid_lit={rigid_lit} \
                 boundary_unknown={boundary_unknown} region_unknown={region_unknown} unknown_boxes={unknown_boxes} \
                 far_terrain_lit={far_terrain_lit} far_rigid_lit={far_rigid_lit} grass_boxes={grass_boxes} grass_disjoint={clear_grass} \
                 ray_workgroups={ray_workgroups} first_learned={first_learned} calibrated_full_us={calibrated_us:?} first_batch_probes={first_batch_probes} \
                 trace_timing_maps={timing_maps} merged_final_timestamp={merged} \
                 trace_submit_span_us={trace_submit_span_us} trace_receipt_encode_us={trace_receipt_encode_us} \
                 trace_result_us={trace_result_us}",
                owner.space, owner.revision, owner.crossing
            );
            if let Some(source) = spot {
                info!(
                    "ray_irradiance spot_gpu generation={serial} light={:?} root={:?} params={:?} \
                     queries={spot_rays} visible={spot_visible} blocked={spot_blocked} unknown={spot_unknown}",
                    source.light, source.root, source.params
                );
            }
            if spot_visible + spot_blocked > spot_rays || spot_rays > hits || spot_unknown > hits
                || known + unknown != rays || terrain_known + rigid_known != known
                || terrain_lit + rigid_lit != lit || terrain_hits + rigid_hits != hits
                || far_terrain_lit > terrain_lit || far_rigid_lit > rigid_lit || !max_radiance.is_finite() {
                return Err("GPU ray count or radiance receipt is invalid".into());
            }
            if let Some((history, boxes)) = boxes {
                // Validate full coverage counters before admitting timing for a
                // new class. Retain slower measurements even on later dark jobs.
                if calibrated_us.is_some() || rigid_known > 0 && lit > 0 && occluded > 0 {
                    let probes = boxes.probe_count();
                    history.lock().unwrap().observe(boxes, probes, trace_us);
                }
            }
            if let Some((history, workload)) = learned {
                // Use the aggregate's final measured peak as well as any intermediates.
                history.lock().unwrap().observe(workload, final_count, peak_us);
            }
            Ok(if lit_lobes > 0 { super::Coverage::Lit } else if covered_lobes > 0 { super::Coverage::Black } else { super::Coverage::Empty })
        });
        *receipt.lock().unwrap() = Some(outcome);
    });
}
#[cfg(test)]
mod tests {
    use super::EVIDENCE_BYTES;
    use wgpu::naga::{
        self, AddressSpace, TypeInner,
        valid::{Capabilities, ValidationFlags, Validator},
    };

    #[test]
    fn opaque_and_masked_shaders_match_their_device_bindings_and_ray_capability() {
        for (shading, bindings, storage_buffers) in [
            (include_str!("rigid_constant.wgsl"), 9, 6),
            (include_str!("rigid_texture.wgsl"), 13, 8),
        ] {
            let code = format!("{}\n{shading}", include_str!("trace.wgsl"));
            let module = naga::front::wgsl::parse_str(&code).unwrap();
            let validate = |caps| Validator::new(ValidationFlags::all(), caps).validate(&module);
            assert!(validate(Capabilities::empty()).is_err());
            let info = validate(Capabilities::RAY_QUERY).unwrap();
            assert_eq!(module.entry_points.len(), 2);
            for (index, name) in ["update", "update_ray_group"].iter().enumerate() {
                let entry = &module.entry_points[index];
                assert_eq!(&entry.name, name);
                assert_eq!(entry.workgroup_size, [64, 1, 1]);
                let mut scratch_bytes = 0;
                for (handle, var) in module.global_variables.iter() {
                    if var.space == AddressSpace::WorkGroup
                        && !info.get_entry_point(index)[handle].is_empty()
                    {
                        let TypeInner::Array {
                            size: naga::ArraySize::Constant(count),
                            stride,
                            ..
                        } = module.types[var.ty].inner
                        else {
                            panic!("expected fixed scratch array")
                        };
                        scratch_bytes += count.get() * stride;
                    }
                }
                assert_eq!(scratch_bytes, if index == 1 { 2048 } else { 0 });
            }
            let mut slots: Vec<_> = module
                .global_variables
                .iter()
                .filter_map(|(_, var)| var.binding.map(|binding| (binding.group, binding.binding)))
                .collect();
            slots.sort_unstable();
            assert_eq!(slots, (0..bindings).map(|i| (0, i)).collect::<Vec<_>>());
            let count = module
                .global_variables
                .iter()
                .filter(|(_, var)| matches!(var.space, AddressSpace::Storage { .. }))
                .count();
            assert_eq!(count, storage_buffers);
            let layout = |name| {
                module
                    .types
                    .iter()
                    .find_map(|(_, ty)| {
                        if ty.name.as_deref() == Some(name)
                            && let TypeInner::Struct { members, span } = &ty.inner
                        {
                            return Some((members, *span));
                        }
                        None
                    })
                    .unwrap()
            };
            let (surface, span) = layout("Surface");
            assert_eq!((span, surface[3].offset), (32, 20));
            if bindings == 13 {
                let (counters, span) = layout("AlbedoEvidence");
                assert_eq!(span as usize, EVIDENCE_BYTES);
                assert_eq!(counters[counters.len() - 4].offset, 64);
            }
        }
    }
}
