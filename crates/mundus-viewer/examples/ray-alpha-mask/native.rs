use super::resident_mask::MaskBinding;
use super::{Work, input::Result};
use std::{sync::mpsc, time::Duration};
use wgpu::{
    BufferUsages as Use,
    util::{BufferInitDescriptor, DeviceExt},
};

fn bytes(v: impl IntoIterator<Item = f32>) -> Vec<u8> {
    v.into_iter().flat_map(f32::to_le_bytes).collect()
}

pub(super) struct Fixture {
    positions: wgpu::Buffer,
    uvs: wgpu::Buffer,
    indices: wgpu::Buffer,
    tlas: wgpu::Tlas,
    rays: wgpu::Buffer,
    out: wgpu::Buffer,
    readback: wgpu::Buffer,
    pipeline: wgpu::ComputePipeline,
    _blases: [wgpu::Blas; 2],
}
impl Fixture {
    pub(super) fn new(w: &Work, d: &wgpu::Device, q: &wgpu::Queue) -> Result<Self> {
        if !d
            .features()
            .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
        {
            return Err("adapter lacks ray query".into());
        }
        let f = d.features();
        let limits = d.limits();
        println!(
            "device texture_binding_array={} nonuniform_sampled={} partially_bound={} sampled_textures={} samplers={} array_elements={} sampler_array_elements={}",
            f.contains(wgpu::Features::TEXTURE_BINDING_ARRAY),
            f.contains(
                wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING
            ),
            f.contains(wgpu::Features::PARTIALLY_BOUND_BINDING_ARRAY),
            limits.max_sampled_textures_per_shader_stage,
            limits.max_samplers_per_shader_stage,
            limits.max_binding_array_elements_per_shader_stage,
            limits.max_binding_array_sampler_elements_per_shader_stage
        );
        let buf = |label, bytes: &[u8], usage| {
            d.create_buffer_init(&BufferInitDescriptor {
                label: Some(label),
                contents: bytes,
                usage,
            })
        };
        let positions = buf(
            "mask proof LOD positions",
            &bytes(w.mesh.vertices.iter().flat_map(|v| v.position)),
            Use::BLAS_INPUT,
        );
        let uvs = buf(
            "mask proof LOD uv0",
            &bytes(w.mesh.vertices.iter().flat_map(|v| v.uv)),
            Use::STORAGE,
        );
        let indices = buf(
            "mask proof leaf indices",
            &w.faces
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
            Use::BLAS_INPUT | Use::STORAGE,
        );
        let sizes = [false, true].map(|opaque| wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count: w.mesh.vertices.len() as u32,
            index_format: Some(wgpu::IndexFormat::Uint32),
            index_count: Some(if opaque { 3 } else { 6 }),
            flags: if opaque {
                wgpu::AccelerationStructureGeometryFlags::OPAQUE
            } else {
                wgpu::AccelerationStructureGeometryFlags::empty()
            },
        });
        let blases = std::array::from_fn::<_, 2, _>(|i| {
            d.create_blas(
                &wgpu::CreateBlasDescriptor {
                    label: Some(["mask proof nonopaque BLAS", "mask proof blocker BLAS"][i]),
                    flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
                    update_mode: wgpu::AccelerationStructureUpdateMode::Build,
                },
                wgpu::BlasGeometrySizeDescriptors::Triangles {
                    descriptors: vec![sizes[i].clone()],
                },
            )
        });
        let entries = std::array::from_fn::<_, 2, _>(|i| wgpu::BlasBuildEntry {
            blas: &blases[i],
            geometry: wgpu::BlasGeometries::TriangleGeometries(vec![wgpu::BlasTriangleGeometry {
                size: &sizes[i],
                vertex_buffer: &positions,
                first_vertex: 0,
                vertex_stride: 12,
                index_buffer: Some(&indices),
                first_index: Some(if i == 1 { 3 } else { 0 }),
                transform_buffer: None,
                transform_buffer_offset: None,
            }]),
        });
        let mut tlas = d.create_tlas(&wgpu::CreateTlasDescriptor {
            label: Some("mask proof TLAS"),
            max_instances: 2,
            flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
            update_mode: wgpu::AccelerationStructureUpdateMode::Build,
        });
        for (i, blas) in blases.iter().enumerate() {
            let off = w.normal * (-0.02 * i as f32);
            tlas[i] = Some(wgpu::TlasInstance::new(
                blas,
                [1., 0., 0., off.x, 0., 1., 0., off.y, 0., 0., 1., off.z],
                i as u32 + 1,
                255,
            ));
        }
        let mut enc = d.create_command_encoder(&Default::default());
        enc.build_acceleration_structures(&entries, [&tlas]);
        q.submit([enc.finish()]);
        let mut rays = Vec::new();
        for witness in &w.witnesses {
            rays.extend((witness.point + w.normal * 0.01).extend(0.0).to_array());
            rays.extend((-w.normal).extend(0.0).to_array());
        }
        // From the reverse side the solid blocker comes first, even with an invalid mask.
        rays.extend(
            (w.witnesses[0].point - w.normal * 0.03)
                .extend(0.0)
                .to_array(),
        );
        rays.extend(w.normal.extend(0.0).to_array());
        let rays = buf("mask proof rays", &bytes(rays), Use::STORAGE);
        let count = w.witnesses.len() + 1;
        let make = |label, usage| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: count as u64 * 48,
                usage,
                mapped_at_creation: false,
            })
        };
        let out = make("mask proof output", Use::STORAGE | Use::COPY_SRC);
        let readback = make("mask proof readback", Use::MAP_READ | Use::COPY_DST);
        let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("actual indexed foliage alpha"),
            source: wgpu::ShaderSource::Wgsl(include_str!("mask.wgsl").into()),
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &shader,
            entry_point: Some("trace"),
            compilation_options: Default::default(),
            cache: None,
        });
        Ok(Self {
            positions,
            uvs,
            indices,
            tlas,
            rays,
            out,
            readback,
            pipeline,
            _blases: blases,
        })
    }
    pub(super) fn measure(
        &self,
        w: &Work,
        d: &wgpu::Device,
        q: &wgpu::Queue,
        name: &str,
        level: usize,
        mask: MaskBinding<'_>,
    ) -> Result<()> {
        let Self {
            uvs,
            indices,
            tlas,
            rays,
            out,
            readback,
            pipeline,
            ..
        } = self;
        let count = w.witnesses.len() + 1;
        let image = mask.image;
        println!(
            "raster_image state={name} bound={:?} requested={:?} id={:?} format={:?} extent={:?} mips={}",
            mask.bound,
            mask.requested,
            image.texture.id(),
            image.texture.format(),
            image.texture.size(),
            image.texture.mip_level_count()
        );
        if image.texture.format() != wgpu::TextureFormat::Rgba8UnormSrgb {
            return Err("unexpected raster format".into());
        }
        let known = matches!(name, "fine" | "coarse" | "fine_again");
        if mask.is_current() != known {
            return Err(format!("incorrect mask identity for {name}").into());
        }
        let mat = d.create_buffer_init(&BufferInitDescriptor {
            label: Some("mask proof material"),
            contents: &[
                w.cutoff.to_bits(),
                u32::from(mask.is_current()),
                0,
                1.0_f32.to_bits(),
            ]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
            usage: Use::UNIFORM,
        });
        let entries = [
            tlas.as_binding(),
            wgpu::BindingResource::TextureView(&mask.image.texture_view),
            wgpu::BindingResource::Sampler(&mask.image.sampler),
            indices.as_entire_binding(),
            uvs.as_entire_binding(),
            rays.as_entire_binding(),
            out.as_entire_binding(),
            mat.as_entire_binding(),
        ];
        let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("existing raster texture view and sampler"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &entries
                .into_iter()
                .enumerate()
                .map(|(i, resource)| wgpu::BindGroupEntry {
                    binding: i as u32,
                    resource,
                })
                .collect::<Vec<_>>(),
        });
        let mut enc = d.create_command_encoder(&Default::default());
        {
            let mut p = enc.begin_compute_pass(&Default::default());
            p.set_pipeline(pipeline);
            p.set_bind_group(0, &group, &[]);
            p.dispatch_workgroups((count as u32).div_ceil(32), 1, 1);
        }
        enc.copy_buffer_to_buffer(out, 0, readback, 0, out.size());
        let submission = q.submit([enc.finish()]);
        let slice = readback.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let timeout = Duration::from_secs(8);
        d.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(timeout),
        })?;
        rx.recv_timeout(timeout)??;
        let mapped = slice.get_mapped_range()?;
        for (i, row) in mapped.as_chunks::<48>().0.iter().enumerate() {
            let word = |j: usize| u32::from_le_bytes(row[j * 4..j * 4 + 4].try_into().unwrap());
            let f = |j| f32::from_bits(word(j));
            let reverse = i == w.witnesses.len();
            let witness = w.witnesses[if reverse { 0 } else { i }];
            let leaf = !reverse && (!known || witness.alpha[level] >= w.cutoff);
            let expected_id = if leaf { 1 } else { 2 };
            let valid = known || reverse;
            let t = if reverse || leaf { 0.01 } else { 0.03 };
            let label = if reverse {
                "opaque_first"
            } else {
                witness.label
            };
            println!(
                "state={name} ray={label} hit={} valid={} prim={} candidate={} uv=({:.6},{:.6}) alpha={:.6} edge={:.6} t={:.6}",
                word(0),
                word(1),
                word(2),
                word(3),
                f(4),
                f(5),
                f(6),
                f(7),
                f(8)
            );
            if word(0) != expected_id
                || word(1) != u32::from(valid)
                || (f(8) - t).abs() > 0.0001
                || !f(8).is_finite()
            {
                return Err(format!("nearest hit/validity mismatch {name} {label}").into());
            }
            if !reverse {
                if word(3) != 1 || (f(9) - 0.01).abs() > 0.0001 {
                    return Err(format!("wrong source primitive {name} {label}").into());
                }
                if known {
                    let vals = [
                        (f(4), witness.uv.x, 0.0001),
                        (f(5), witness.uv.y, 0.0001),
                        (f(6), witness.alpha[level], 0.009),
                        (f(7), witness.offset_alpha[level], 0.009),
                    ];
                    if vals
                        .into_iter()
                        .any(|(v, expected, tol)| !v.is_finite() || (v - expected).abs() > tol)
                    {
                        return Err(format!("UV/filtered alpha mismatch {name} {label}").into());
                    }
                }
            }
        }
        drop(mapped);
        readback.unmap();
        Ok(())
    }
    pub(super) fn report(&self, d: &wgpu::Device) {
        let Self {
            positions,
            uvs,
            indices,
            rays,
            out,
            readback,
            ..
        } = self;
        println!(
            "logical positions={} uv0={} subset_indices={} rays={} output={} readback={} RT_texture_copy_bytes=0",
            positions.size(),
            uvs.size(),
            indices.size(),
            rays.size(),
            out.size(),
            readback.size()
        );
        if let Some(report) = d.generate_allocator_report() {
            for a in report
                .allocations
                .iter()
                .filter(|a| a.name.to_string().contains("mask proof"))
            {
                println!("physical {:?} bytes={}", a.name, a.size);
            }
        }
        println!(
            "PASS indexed UV, raster alpha sampler, cutout continuation, nearest opaque blocker and stale generation"
        );
    }
}
