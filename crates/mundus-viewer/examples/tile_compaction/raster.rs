//! Render compacted ranges directly from GPU counts and verify a full cooked-input raster.

use super::inputs::RasterInputs;
use crate::tile_payload::{CasterAlpha, CasterGeometry, ShadowPageSource};
use bevy::prelude::default;
use serde::Serialize;
use std::{collections::BTreeMap, error::Error, ops::Range, sync::mpsc, time::Duration};
use wgpu::util::DeviceExt;

const SIDE: u32 = 134;
const WORD_BYTES: u64 = SIDE as u64 * SIDE as u64 * 4;
const TIMING_BYTES: u64 = 96;
const STAGE_LIMIT: u64 = 32 << 20;
#[cfg(test)]
const RASTER_SHADER: &str = include_str!("../../src/render/shadow_lod/tile_raster.wgsl");
const COMPARE_SHADER: &str = include_str!("../../src/render/shadow_lod/tile_compare.wgsl");

#[derive(Serialize)]
pub(super) struct RasterReport {
    pub accepted: bool,
    side: u32,
    reference_words: usize,
    compacted_difference_words: usize,
    opaque_control_difference_words: usize,
    chunked_difference_words: usize,
    draw_commands: [usize; 3],
    resource_bytes: u64,
    raw_ticks: [u64; 6],
    gpu_duration_ns: [f64; 3],
    chunk_draw_commands: [usize; 2],
    chunk_raw_ticks: [u64; 4],
    chunk_gpu_duration_ns: [f64; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    alpha_tail: Option<TailReport>,
}

#[derive(Serialize)]
struct TailReport {
    first_mip: u32,
    raw_difference_words: usize,
    full_chain_nearer_words: usize,
    tail_nearer_words: usize,
    full_chain_fills_tail_clear_words: usize,
    tail_fills_full_chain_clear_words: usize,
    draw_commands: usize,
    raw_ticks: [u64; 2],
    gpu_duration_ns: f64,
}

struct Mesh {
    vertex: wgpu::Buffer,
    index: wgpu::Buffer,
    count: u32,
}

pub(super) struct RasterReadback {
    mapped: wgpu::Buffer,
    signal: mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    resource_bytes: u64,
    draw_commands: [usize; 3],
    chunk_draw_commands: [usize; 2],
    alpha_tail: Option<(u32, usize)>,
}

pub(super) fn encode(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
    source: &ShadowPageSource,
    inputs: &RasterInputs,
    ranges: &[Range<usize>],
    counts: &wgpu::Buffer,
    compacted: &wgpu::Buffer,
    alpha_tail: Option<u32>,
) -> Result<RasterReadback, Box<dyn Error>> {
    let pipeline = crate::tile_pipeline::depth_pipeline(device);

    let mut resource_bytes =
        (6 + u64::from(alpha_tail.is_some())) * WORD_BYTES + 2 * TIMING_BYTES + 64;
    charge(
        &mut resource_bytes,
        52 * inputs.affines.len() as u64 + 20 * inputs.keys.len() as u64,
    )?;
    let pose_bytes = floats(inputs.affines.iter().flatten().flatten().copied());
    let poses = initialized(
        device,
        "packed affine rows",
        &pose_bytes,
        wgpu::BufferUsages::STORAGE,
    );
    let full: Vec<u8> = (0..u32::try_from(inputs.affines.len())?)
        .flat_map(u32::to_le_bytes)
        .collect();
    let full = initialized(
        device,
        "identity cooked pose indices",
        &full,
        wgpu::BufferUsages::STORAGE,
    );
    let clip = initialized(
        device,
        "producing tile projection",
        &floats(inputs.clip),
        wgpu::BufferUsages::UNIFORM,
    );
    let instance_views = [&full, compacted].map(|buffer| {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("packed caster instance view"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: clip.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: poses.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffer.as_entire_binding(),
                },
            ],
        })
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("fixed cooked shadow alpha sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Linear,
        ..default()
    });
    let mut meshes = BTreeMap::new();
    let mut alpha_images = BTreeMap::new();
    let mut materials = BTreeMap::new();
    let mut commands = Vec::new();
    for (key, range) in inputs.keys.iter().zip(ranges) {
        let CasterGeometry::Mesh(slot) = key.geometry else {
            return Err(
                "packed mesh depth control requires the exact cooked triangle payload".into(),
            );
        };
        let mesh = match meshes.entry(slot) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(upload_mesh(device, source, slot, &mut resource_bytes)?)
            }
        };
        let (cutoff, texture) = match key.alpha {
            CasterAlpha::Opaque => (-1., None),
            CasterAlpha::Mask { cutoff, texture } => (f32::from_bits(cutoff), texture),
        };
        if let std::collections::btree_map::Entry::Vacant(entry) = materials.entry(key.alpha) {
            let view = match alpha_images.entry(texture) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(upload_image(
                    device,
                    queue,
                    source,
                    texture,
                    alpha_tail,
                    &mut resource_bytes,
                )?),
            };
            charge(&mut resource_bytes, 16)?;
            let params = initialized(
                device,
                "authored alpha cutoff",
                &floats([cutoff, 0., 0., 0.]),
                wgpu::BufferUsages::UNIFORM,
            );
            let bind = |view| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("fixed cooked shadow alpha bind group"),
                    layout: &pipeline.get_bind_group_layout(1),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: params.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&sampler),
                        },
                    ],
                })
            };
            let full = bind(&view[0]);
            let tail = if alpha_tail.is_some() && texture.is_some() {
                bind(&view[1])
            } else {
                full.clone()
            };
            entry.insert([full, tail]);
        }
        commands.extend(
            [mesh.count, 0, 0, 0, u32::try_from(range.start)?]
                .into_iter()
                .flat_map(u32::to_le_bytes),
        );
    }
    let indirect = initialized(
        device,
        "tile indexed indirect draw arguments",
        &commands,
        wgpu::BufferUsages::INDIRECT | wgpu::BufferUsages::COPY_DST,
    );
    // Keep the selected counts on the GPU. A future owner can write the native
    // argument stride directly from compaction to remove these small copies.
    for draw in 0..inputs.keys.len() as u64 {
        encoder.copy_buffer_to_buffer(counts, 4 * draw, &indirect, 20 * draw + 4, 4);
    }
    let make_depth = |label| {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: SIDE,
                    height: SIDE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&default())
    };
    let mut views = [
        "unculled packed reference",
        "GPU-compacted packed depth",
        "opaque-only negative control",
        "packed tile depth accumulated across passes",
    ]
    .map(make_depth)
    .to_vec();
    views.push(if alpha_tail.is_some() {
        make_depth("packed depth with a streamed alpha mip tail")
    } else {
        views[0].clone()
    });
    let query = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("packed depth raster ticks"),
        ty: wgpu::QueryType::Timestamp,
        count: if alpha_tail.is_some() { 12 } else { 10 },
    });
    let mut draw_commands = [0; 6];
    let pass_count = 5 + usize::from(alpha_tail.is_some());
    for (pass_index, count) in draw_commands.iter_mut().enumerate().take(pass_count) {
        let depth = &views[if pass_index == 5 {
            4
        } else {
            pass_index.min(3)
        }];
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("packed tile depth"),
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: Some(wgpu::Operations {
                    load: if pass_index == 4 {
                        wgpu::LoadOp::Load
                    } else {
                        wgpu::LoadOp::Clear(0.)
                    },
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                query_set: &query,
                beginning_of_pass_write_index: Some(2 * pass_index as u32),
                end_of_pass_write_index: Some(2 * pass_index as u32 + 1),
            }),
            ..default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &instance_views[usize::from(pass_index == 1)], &[]);
        for (index, (key, range)) in inputs.keys.iter().zip(ranges).enumerate() {
            if pass_index == 2 && key.alpha != CasterAlpha::Opaque {
                continue;
            }
            let middle = usize::midpoint(range.start, range.end);
            let range = match pass_index {
                3 => range.start..middle,
                4 => middle..range.end,
                _ => range.clone(),
            };
            if range.is_empty() {
                continue;
            }
            let CasterGeometry::Mesh(mesh) = key.geometry else {
                unreachable!()
            };
            let mesh = &meshes[&mesh];
            pass.set_bind_group(1, &materials[&key.alpha][usize::from(pass_index == 5)], &[]);
            pass.set_vertex_buffer(0, mesh.vertex.slice(..));
            pass.set_index_buffer(mesh.index.slice(..), wgpu::IndexFormat::Uint32);
            if pass_index == 1 {
                pass.draw_indexed_indirect(&indirect, 20 * index as u64);
            } else {
                pass.draw_indexed(
                    0..mesh.count,
                    0,
                    u32::try_from(range.start)?..u32::try_from(range.end)?,
                );
            }
            *count += 1;
        }
    }
    comparison(
        device,
        encoder,
        &views,
        &query,
        resource_bytes,
        draw_commands,
        alpha_tail,
    )
}

fn upload_mesh(
    device: &wgpu::Device,
    source: &ShadowPageSource,
    slot: usize,
    bytes: &mut u64,
) -> Result<Mesh, Box<dyn Error>> {
    let geometry = source
        .read_mesh(slot, 2 << 20)
        .map_err(|error| format!("mesh: {error:?}"))?;
    charge(
        bytes,
        20 * geometry.vertices.len() as u64 + 4 * geometry.indices.len() as u64,
    )?;
    let vertex = floats(
        geometry
            .vertices
            .iter()
            .flat_map(|v| v.position.into_iter().chain(v.uv)),
    );
    let index: Vec<_> = geometry
        .indices
        .iter()
        .copied()
        .flat_map(u32::to_le_bytes)
        .collect();
    Ok(Mesh {
        vertex: initialized(
            device,
            "packed caster vertices",
            &vertex,
            wgpu::BufferUsages::VERTEX,
        ),
        index: initialized(
            device,
            "packed caster triangles",
            &index,
            wgpu::BufferUsages::INDEX,
        ),
        count: u32::try_from(geometry.indices.len())?,
    })
}

fn upload_image(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    source: &ShadowPageSource,
    slot: Option<usize>,
    alpha_tail: Option<u32>,
    bytes: &mut u64,
) -> Result<[wgpu::TextureView; 2], Box<dyn Error>> {
    let (width, height, mip_count, data) = if let Some(slot) = slot {
        let mip = source.alpha_tail(slot).ok_or("missing cooked alpha tail")?;
        charge(bytes, mip.range.end)?;
        let data = source
            .read_alpha(slot, mip.range.end)
            .map_err(|error| format!("alpha: {error:?}"))?
            .bytes;
        (mip.width, mip.height, mip.mip_count, data)
    } else {
        charge(bytes, 4)?;
        (1, 1, 1, vec![255; 4])
    };
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some("immutable authored shadow alpha mips"),
            size,
            mip_level_count: mip_count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::MipMajor,
        &data,
    );
    let first_mip = if slot.is_some() {
        alpha_tail.unwrap_or(0)
    } else {
        0
    };
    if first_mip >= mip_count {
        return Err("requested streamed alpha tail starts beyond its cooked mip chain".into());
    }
    let full = texture.create_view(&default());
    let tail = if first_mip == 0 {
        full.clone()
    } else {
        texture.create_view(&wgpu::TextureViewDescriptor {
            base_mip_level: first_mip,
            ..default()
        })
    };
    Ok([full, tail])
}

fn charge(total: &mut u64, bytes: u64) -> Result<(), &'static str> {
    *total = total
        .checked_add(bytes)
        .filter(|&used| used <= STAGE_LIMIT)
        .ok_or("packed raster proof exceeds its staging budget")?;
    Ok(())
}

fn floats(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}

fn initialized(
    device: &wgpu::Device,
    label: &str,
    data: &[u8],
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: data,
        usage,
    })
}

fn comparison(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    views: &[wgpu::TextureView],
    query: &wgpu::QuerySet,
    resource_bytes: u64,
    commands: [usize; 6],
    alpha_tail: Option<u32>,
) -> Result<RasterReadback, Box<dyn Error>> {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("packed depth counterfactual comparison"),
        source: wgpu::ShaderSource::Wgsl(COMPARE_SHADER.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("packed depth comparison"),
        layout: None,
        module: &shader,
        entry_point: Some("compare"),
        compilation_options: default(),
        cache: None,
    });
    let buffer = |label, size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let result = buffer(
        "packed depth differences",
        WORD_BYTES,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    );
    let resolved = buffer(
        "packed raster ticks",
        TIMING_BYTES,
        wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
    );
    let mapped = buffer(
        "packed raster proof readback",
        WORD_BYTES + TIMING_BYTES,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    let mut entries: Vec<_> = views
        .iter()
        .enumerate()
        .map(|(binding, view)| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: wgpu::BindingResource::TextureView(view),
        })
        .collect();
    entries.push(wgpu::BindGroupEntry {
        binding: 5,
        resource: result.as_entire_binding(),
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("read exact packed shadow D32 words"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    });
    {
        let mut pass = encoder.begin_compute_pass(&default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(SIDE.div_ceil(8), SIDE.div_ceil(8), 1);
    }
    let count = if alpha_tail.is_some() { 12 } else { 10 };
    encoder.resolve_query_set(query, 0..count, &resolved, 0);
    encoder.copy_buffer_to_buffer(&result, 0, &mapped, 0, WORD_BYTES);
    encoder.copy_buffer_to_buffer(&resolved, 0, &mapped, WORD_BYTES, u64::from(count) * 8);
    let (send, signal) = mpsc::sync_channel(1);
    encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |result| {
        let _ = send.send(result);
    });
    Ok(RasterReadback {
        mapped,
        signal,
        resource_bytes,
        draw_commands: commands[..3].try_into()?,
        chunk_draw_commands: commands[3..5].try_into()?,
        alpha_tail: alpha_tail.map(|mip| (mip, commands[5])),
    })
}

impl RasterReadback {
    pub(super) fn finish(self, period: f32) -> Result<RasterReport, Box<dyn Error>> {
        self.signal.recv_timeout(Duration::from_secs(1))??;
        let mapped = self.mapped.slice(..).get_mapped_range()?;
        let (words, ticks) = mapped.split_at(WORD_BYTES as usize);
        let (raster_ticks, rest) = ticks.split_at(48);
        let (chunk_ticks, alpha_ticks) = rest.split_at(32);
        let decode_tick = |bytes: &[u8], i: usize| {
            u64::from_le_bytes(bytes[8 * i..8 * (i + 1)].try_into().unwrap())
        };
        let mut result = RasterReport {
            accepted: false,
            side: SIDE,
            reference_words: 0,
            compacted_difference_words: 0,
            opaque_control_difference_words: 0,
            chunked_difference_words: 0,
            draw_commands: self.draw_commands,
            resource_bytes: self.resource_bytes,
            raw_ticks: std::array::from_fn(|i| decode_tick(raster_ticks, i)),
            gpu_duration_ns: [0.; 3],
            chunk_draw_commands: self.chunk_draw_commands,
            chunk_raw_ticks: std::array::from_fn(|i| decode_tick(chunk_ticks, i)),
            chunk_gpu_duration_ns: [0.; 2],
            alpha_tail: self.alpha_tail.map(|(first_mip, draw_commands)| {
                let raw_ticks = [decode_tick(alpha_ticks, 0), decode_tick(alpha_ticks, 1)];
                TailReport {
                    first_mip,
                    raw_difference_words: 0,
                    full_chain_nearer_words: 0,
                    tail_nearer_words: 0,
                    full_chain_fills_tail_clear_words: 0,
                    tail_fills_full_chain_clear_words: 0,
                    draw_commands,
                    raw_ticks,
                    gpu_duration_ns: raw_ticks[1].saturating_sub(raw_ticks[0]) as f64
                        * f64::from(period),
                }
            }),
        };
        for word in words.chunks_exact(4) {
            let flags = u32::from_le_bytes(word.try_into().unwrap());
            result.compacted_difference_words += usize::from(flags & 1 != 0);
            result.opaque_control_difference_words += usize::from(flags & 2 != 0);
            result.reference_words += usize::from(flags & 4 != 0);
            result.chunked_difference_words += usize::from(flags & 8 != 0);
            if let Some(tail) = &mut result.alpha_tail {
                tail.full_chain_nearer_words += usize::from(flags & 16 != 0);
                tail.tail_nearer_words += usize::from(flags & 32 != 0);
                tail.full_chain_fills_tail_clear_words += usize::from(flags & 64 != 0);
                tail.tail_fills_full_chain_clear_words += usize::from(flags & 128 != 0);
                tail.raw_difference_words += usize::from(flags & 256 != 0);
            }
        }
        result.gpu_duration_ns = std::array::from_fn(|i| {
            result.raw_ticks[2 * i + 1].saturating_sub(result.raw_ticks[2 * i]) as f64
                * f64::from(period)
        });
        result.chunk_gpu_duration_ns = std::array::from_fn(|i| {
            result.chunk_raw_ticks[2 * i + 1].saturating_sub(result.chunk_raw_ticks[2 * i]) as f64
                * f64::from(period)
        });
        result.accepted = result.reference_words != 0
            && result.compacted_difference_words == 0
            && result.chunked_difference_words == 0
            && result.opaque_control_difference_words != 0
            && result.draw_commands[0] == result.draw_commands[1]
            && result
                .chunk_draw_commands
                .into_iter()
                .all(|count| count > 0)
            && result.alpha_tail.as_ref().is_none_or(|tail| {
                tail.draw_commands == result.draw_commands[0]
                    && tail.gpu_duration_ns.is_finite()
                    && tail.gpu_duration_ns > 0.
                    && (tail.first_mip != 0 || tail.raw_difference_words == 0)
            })
            && result
                .gpu_duration_ns
                .into_iter()
                .chain(result.chunk_gpu_duration_ns)
                .all(|ns| ns.is_finite() && ns > 0.);
        drop(mapped);
        self.mapped.unmap();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::{COMPARE_SHADER, RASTER_SHADER};
    use wgpu::naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    };

    #[test]
    fn packed_depth_and_comparison_shaders_validate() {
        for source in [RASTER_SHADER, COMPARE_SHADER] {
            let module = wgsl::parse_str(source).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::empty())
                .validate(&module)
                .unwrap();
        }
    }
}
