use std::{collections::BTreeMap, mem::size_of, ops::Range, time::Instant};

use bevy::{pbr::CompactPlanarDraw, prelude::*, render::texture::GpuImage};
use mundus_world::{BaseAlpha, GrassPatchIndex, hlod::donors::geometry::GeometryProduct};

use super::super::{DonorSun, cache::CachedDonor};
use super::DonorSource;

pub(super) const INSTANCE_BYTES: usize = size_of::<[f32; 16]>();

pub(super) struct Cooked {
    pub vertices: Vec<u8>,
    pub indices: Vec<u8>,
    pub textures: Vec<Texture>,
    pub draws: Box<[Draw]>,
    pub instances: Box<[Instance]>,
    pub gpu_bytes: u64,
    pub static_gpu_bytes: u64,
    pub cpu_retained_bytes: u64,
}

pub(super) struct Texture {
    pub width: u32,
    pub height: u32,
    pub mip_count: u32,
    pub rgba: Vec<u8>,
}

pub(super) struct Draw {
    pub indices: Range<u32>,
    pub base_vertex: i32,
    pub instances: Range<u32>,
    pub texture: Option<usize>,
    pub alpha: Option<f32>,
}

pub(super) struct Instance {
    world_from_local: Mat4,
    normal: Vec3,
}

fn rgb(color: [f32; 3]) -> Vec3 {
    let c = Color::srgb(color[0], color[1], color[2]).to_linear();
    Vec3::new(c.red, c.green, c.blue)
}

fn bytes(count: usize, stride: u64) -> Result<u64, String> {
    (count as u64)
        .checked_mul(stride)
        .ok_or_else(|| "compact geometry byte size overflow".into())
}

fn add(total: u64, next: u64) -> Result<u64, String> {
    total
        .checked_add(next)
        .ok_or_else(|| "compact geometry byte count overflow".into())
}

struct Sizes {
    vertices: u64,
    indices: u64,
    draws: usize,
    instances: usize,
    base: u64,
    gpu: u64,
    retained: u64,
}

fn sizes(product: &GeometryProduct) -> Result<Sizes, String> {
    let mut vertices = 0;
    let mut indices = 0;
    let mut textures = 0;
    let mut instances = product.terrain().len();
    let mut draws = instances;
    for donor in product.donors() {
        vertices = add(vertices, bytes(donor.data.geometry.vertices.len(), 32)?)?;
        indices = add(indices, bytes(donor.data.geometry.indices.len(), 4)?)?;
        if let Some(data) = &donor.data.texture_tail_rgba8 {
            textures = add(textures, data.len() as u64)?;
        }
    }
    for tile in product.terrain() {
        vertices = add(vertices, bytes(tile.page.vertices.len(), 32)?)?;
        indices = add(indices, bytes(tile.page.indices.len(), 4)?)?;
    }
    for page in product.pages() {
        instances = instances
            .checked_add(page.source_placements)
            .ok_or("compact instance count overflow")?;
        draws = draws
            .checked_add(page.batches.len())
            .ok_or("compact draw count overflow")?;
    }
    let base = add(add(vertices, indices)?, textures)?;
    let gpu = add(base, bytes(instances, INSTANCE_BYTES as u64)?)?;
    let draw_bytes = size_of::<Draw>() + size_of::<CompactPlanarDraw>();
    let retained = add(
        add(
            bytes(instances, size_of::<Instance>() as u64)?,
            bytes(draws, draw_bytes as u64)?,
        )?,
        bytes(product.donors().len(), size_of::<GpuImage>() as u64)?,
    )?;
    Ok(Sizes {
        vertices,
        indices,
        draws,
        instances,
        base,
        gpu,
        retained,
    })
}

pub(super) fn reopen(source: DonorSource, cache: &CachedDonor) -> Result<Cooked, String> {
    let start = Instant::now();
    let reopened = cache.materialize(&source.pages.0)?;
    let product = reopened.geometry;
    let current = source.appearance.0.linear_palette();
    let appearance = product
        .terrain_appearance()
        .ok_or("missing current compact terrain appearance")?;
    if !product.coverage_gaps().is_empty()
        || product.terrain().is_empty()
        || appearance.colors_linear.iter().any(|(material, rgb)| {
            current.get(material).is_none_or(|color| {
                color[..3]
                    .iter()
                    .zip(rgb)
                    .any(|(&live, &baked)| live.to_bits() != baked.to_bits())
            })
        })
    {
        return Err("compact HLOD reference lacks current terrain coverage or palette".into());
    }
    let (cooked, work_peak) = pack(
        &product,
        cache.policy.work_bytes.get(),
        cache.policy.gpu_bytes.get(),
    )?;
    info!(
        group = ?cache.policy.group,
        scope = ?product.scope(),
        reference_payload_bytes = reopened.reference_payload_bytes,
        read = ?product.reads(),
        work_peak,
        gpu_bytes = cooked.gpu_bytes,
        cpu_retained_bytes = cooked.cpu_retained_bytes,
        pages = product.pages().len(),
        terrain = product.terrain().len(),
        draws = cooked.draws.len(),
        instances = cooked.instances.len(),
        materialize_elapsed_us = start.elapsed().as_micros(),
        "compact donor reopened current HLOD references"
    );
    Ok(cooked)
}

fn pack(
    product: &GeometryProduct,
    work_bytes: u64,
    gpu_limit: u64,
) -> Result<(Cooked, u64), String> {
    let read = product.reads();
    let sizes = sizes(product)?;
    let gpu_bound = sizes.gpu;
    let work_peak = add(add(read.buffer_bound_bytes, sizes.base)?, sizes.retained)?;
    let shade_peak = add(sizes.retained, gpu_bound - sizes.base)?;
    let work_peak = work_peak.max(shade_peak);
    if work_peak > work_bytes || gpu_bound > gpu_limit || gpu_bound > isize::MAX as u64 {
        return Err(format!(
            "compact donor exceeds typed grants: work_bound={work_peak} gpu_bound={gpu_bound}"
        ));
    }
    let mut cooked = Packed {
        vertices: Vec::with_capacity(sizes.vertices as usize),
        indices: Vec::with_capacity(sizes.indices as usize),
        textures: Vec::with_capacity(product.donors().len()),
        draws: Vec::with_capacity(sizes.draws),
        instances: Vec::with_capacity(sizes.instances),
    };
    let mut parts = Vec::with_capacity(product.donors().len());
    let mut texture_slots = BTreeMap::new();
    for donor in product.donors() {
        let alpha = match donor.base.alpha {
            BaseAlpha::Opaque {} => None,
            BaseAlpha::Mask { cutoff } => Some(cutoff),
            BaseAlpha::Blend { .. } => return Err("blended compact donor".into()),
        };
        let texture = match (&donor.texture, &donor.data.texture_tail_rgba8) {
            (None, None) if alpha.is_none() => None,
            (Some((asset, first)), Some(rgba)) => {
                let key = (&asset.id, *first);
                let slot = if let Some(&slot) = texture_slots.get(&key) {
                    slot
                } else {
                    if asset.format != mundus_world::TextureFormat::BaseColorSrgb {
                        return Err("compact donor requires an sRGB albedo tail".into());
                    }
                    let tail = asset
                        .layout()
                        .and_then(|layout| layout.tail(*first))
                        .ok_or("invalid compact RGBA tail")?;
                    if rgba.len() as u64 != tail.range.end - tail.range.start {
                        return Err("short compact RGBA tail".into());
                    }
                    let slot = cooked.textures.len();
                    texture_slots.insert(key, slot);
                    cooked.textures.push(Texture {
                        width: tail.width,
                        height: tail.height,
                        mip_count: tail.mip_count,
                        rgba: rgba.clone(),
                    });
                    slot
                };
                Some(slot)
            }
            _ => return Err("compact donor material readiness mismatch".into()),
        };
        let tint = rgb(donor.base.color);
        let mesh = &donor.data.geometry;
        let normal = mesh
            .vertices
            .iter()
            .map(|v| Vec3::from_array(v.normal))
            .sum::<Vec3>();
        let part = cooked.part(
            mesh.vertices.iter().map(|v| (v.position, tint, v.uv)),
            &mesh.indices,
            texture,
            alpha,
            normal,
        )?;
        parts.push(part);
    }
    for page in product.pages() {
        for batch in &page.batches {
            let part = parts.get(batch.donor).ok_or("wrong compact source batch")?;
            cooked.draw(
                part,
                batch
                    .placements
                    .iter()
                    .map(|entry| crate::transform(entry.pose)),
            )?;
        }
    }
    drop(parts);
    let appearance = product
        .terrain_appearance()
        .ok_or("missing compact terrain appearance")?;
    let patches = GrassPatchIndex::new(appearance.grass_patches.clone());
    for tile in product.terrain() {
        let normal = tile
            .page
            .vertices
            .iter()
            .map(|v| Vec3::from_array(v.normal))
            .sum::<Vec3>();
        let samples = tile.page.vertices.iter().map(|v| {
            let [x, _, z] = v.position;
            let rgba = crate::grass::far_cover(&patches, [x, z], v.material);
            let [r, g, b] = appearance.colors_linear[&v.material];
            let tint = Vec3::new(r, g, b) * (1.0 - rgba[3]) + Vec3::new(rgba[0], rgba[1], rgba[2]);
            (v.position, tint, [0.0; 2])
        });
        let part = cooked.part(samples, &tile.page.indices, None, None, normal)?;
        cooked.draw(&part, std::iter::once(Transform::IDENTITY))?;
    }
    let static_gpu_bytes = cooked.vertices.len() as u64
        + cooked.indices.len() as u64
        + cooked
            .textures
            .iter()
            .map(|t| t.rgba.len() as u64)
            .sum::<u64>();
    let gpu_bytes = add(
        static_gpu_bytes,
        bytes(cooked.instances.len(), INSTANCE_BYTES as u64)?,
    )?;
    let cpu_retained_bytes = add(
        add(
            bytes(cooked.instances.len(), size_of::<Instance>() as u64)?,
            bytes(
                cooked.draws.len(),
                (size_of::<Draw>() + size_of::<CompactPlanarDraw>()) as u64,
            )?,
        )?,
        bytes(cooked.textures.len(), size_of::<GpuImage>() as u64)?,
    )?;
    if gpu_bytes > gpu_bound || cpu_retained_bytes > sizes.retained {
        return Err("compact geometry exceeded its precomputed logical bound".into());
    }
    Ok((
        Cooked {
            vertices: cooked.vertices,
            indices: cooked.indices,
            textures: cooked.textures,
            draws: cooked.draws.into_boxed_slice(),
            instances: cooked.instances.into_boxed_slice(),
            gpu_bytes,
            static_gpu_bytes,
            cpu_retained_bytes,
        },
        work_peak,
    ))
}

struct Part {
    indices: Range<u32>,
    base_vertex: i32,
    texture: Option<usize>,
    alpha: Option<f32>,
    normal: Vec3,
}

struct Packed {
    vertices: Vec<u8>,
    indices: Vec<u8>,
    textures: Vec<Texture>,
    draws: Vec<Draw>,
    instances: Vec<Instance>,
}

impl Packed {
    fn part(
        &mut self,
        data: impl IntoIterator<Item = ([f32; 3], Vec3, [f32; 2])>,
        indices: &[u32],
        texture: Option<usize>,
        alpha: Option<f32>,
        normal: Vec3,
    ) -> Result<Part, String> {
        let base_vertex =
            i32::try_from(self.vertices.len() / 32).map_err(|_| "compact vertex range")?;
        let start = u32::try_from(self.indices.len() / 4).map_err(|_| "compact index range")?;
        for (pos, tint, uv) in data {
            append(
                &mut self.vertices,
                pos.into_iter().chain(tint.to_array()).chain(uv),
            );
        }
        let count = self.vertices.len() / 32 - base_vertex as usize;
        if count == 0
            || indices.is_empty()
            || indices.len() % 3 != 0
            || indices.iter().any(|&index| index as usize >= count)
        {
            return Err("invalid compact triangle range".into());
        }
        self.indices
            .extend(indices.iter().flat_map(|index| index.to_le_bytes()));
        let end = u32::try_from(self.indices.len() / 4).map_err(|_| "compact index range")?;
        let normal = normal.try_normalize().unwrap_or(Vec3::Y);
        Ok(Part {
            indices: start..end,
            base_vertex,
            texture,
            alpha,
            normal,
        })
    }

    fn draw(
        &mut self,
        part: &Part,
        transforms: impl IntoIterator<Item = Transform>,
    ) -> Result<(), String> {
        let start = u32::try_from(self.instances.len()).map_err(|_| "compact instance range")?;
        for transform in transforms {
            let world_from_local = transform.to_matrix();
            if !world_from_local.is_finite() {
                return Err("invalid compact instance affine".into());
            }
            self.instances.push(Instance {
                world_from_local,
                normal: transform.rotation * part.normal,
            });
        }
        let end = u32::try_from(self.instances.len()).map_err(|_| "compact instance range")?;
        if end == start {
            return Err("empty compact instance range".into());
        }
        self.draws.push(Draw {
            indices: part.indices.clone(),
            base_vertex: part.base_vertex,
            instances: start..end,
            texture: part.texture,
            alpha: part.alpha,
        });
        Ok(())
    }
}

fn append(output: &mut Vec<u8>, floats: impl IntoIterator<Item = f32>) {
    output.extend(floats.into_iter().flat_map(f32::to_le_bytes));
}

/// Diffuse-only pilot using the current sun and a representative cooked normal
/// per instance or terrain tile. Meshes, terrain color and texture leases survive
/// a lighting update. No live direct shadowing or specular shading is estimated.
pub(super) fn shade(instances: &[Instance], sun: DonorSun) -> Result<Vec<u8>, String> {
    let start = Instant::now();
    let mut data = Vec::with_capacity(instances.len() * INSTANCE_BYTES);
    for instance in instances {
        for row in 0..3 {
            append(&mut data, instance.world_from_local.row(row).to_array());
        }
        let direct = instance.normal.dot(sun.direction_to_light).max(0.0) * sun.illuminance
            / std::f32::consts::PI;
        let scale = sun.ambient_rgb + sun.linear_rgb * direct;
        if !scale.is_finite() {
            return Err("compact diffuse instance shade is nonfinite".into());
        }
        append(&mut data, scale.extend(0.0).to_array());
    }
    info!(sun = ?sun.entity, revision = sun.revision, bytes = data.len(),
        shade_elapsed_us = start.elapsed().as_micros(), "compact donor shaded instance stream");
    Ok(data)
}
