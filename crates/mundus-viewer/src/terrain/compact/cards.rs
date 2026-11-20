use bevy::{
    asset::RenderAssetUsages,
    image::{ImageSampler, ImageSamplerDescriptor},
    prelude::*,
    render::render_resource::{Extent3d, PrimitiveTopology, TextureDimension, TextureFormat},
};

pub(in crate::terrain) const SIDE: u32 = 256;
pub(in crate::terrain) const LEVELS: u32 = SIDE.ilog2() + 1;
pub(super) const IMAGE_BYTES: u64 = (4 * SIDE as u64 * SIDE as u64 - 1) / 3 * 4;
pub(super) const SLOT_BYTES: u64 = 3 * 6 * (40 + 8);

pub(super) fn template(slots: usize) -> Mesh {
    let vertices = slots * 18;
    let mut positions = Vec::with_capacity(vertices);
    let mut normals = Vec::with_capacity(vertices);
    let mut colors = Vec::with_capacity(vertices);
    let mut uvs = Vec::with_capacity(vertices);
    for slot in 0..slots {
        for card in 0..3 {
            let direction = Vec2::from_angle(card as f32 * std::f32::consts::FRAC_PI_3);
            for corner in [0, 1, 2, 2, 1, 3] {
                let upper = corner >= 2;
                let right = corner & 1 != 0;
                let shade = if upper { 1.0 } else { 0.64 };
                positions.push([
                    (slot * 32 + card * 4 + corner) as f32,
                    direction.x,
                    direction.y,
                ]);
                normals.push([-direction.x, 0.35, -direction.y]);
                colors.push([shade, shade, shade, 1.0]);
                uvs.push([f32::from(right ^ (card == 1)), f32::from(!upper)]);
            }
        }
    }
    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
    .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals)
    .with_inserted_attribute(Mesh::ATTRIBUTE_COLOR, colors)
    .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, uvs)
}

pub(super) fn image() -> Image {
    let mut alpha = vec![0; (SIDE * SIDE) as usize];
    let mut seed = 0xb40d_017d_u32;
    let mut random = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / 16_777_216.0
    };
    let side = SIDE as f32;
    for blade in 0..42 {
        let root = 0.055 + 0.89 * (blade as f32 + random()) / 42.0;
        let height = (0.44 + 0.53 * random()) * (1.0 - 0.16 * (2.0 * root - 1.0).abs());
        let tip = (root + (random() - 0.5) * 0.40).clamp(0.03, 0.97);
        let bow = (random() - 0.5) * 0.08;
        let half_width = 0.017 + 0.016 * random();
        for row in 0..SIDE {
            let t = (1.0 - (row as f32 + 0.5) / side) / height;
            if t >= 1.0 {
                continue;
            }
            let center = (root + (tip - root) * t + bow * t * (1.0 - t)) * side;
            let radius = half_width * (1.0 - t * t) * side;
            let start = ((center - radius - 0.5).floor() as u32).min(SIDE);
            let end = ((center + radius + 0.5).ceil() as u32).min(SIDE);
            for col in start..end {
                let distance = (col as f32 + 0.5 - center).abs();
                let opacity = ((radius + 0.5 - distance).clamp(0.0, 1.0) * 255.0).round() as u8;
                let pixel = &mut alpha[(row * SIDE + col) as usize];
                *pixel = (*pixel).max(opacity);
            }
        }
    }
    let data = mask_mips(alpha, SIDE as usize);
    let mut image = Image::new_uninit(
        Extent3d {
            width: SIDE,
            height: SIDE,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = LEVELS;
    image.data = Some(data);
    image.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor {
        anisotropy_clamp: 4,
        ..ImageSamplerDescriptor::linear()
    });
    image
}

fn mask_mips(mut alpha: Vec<u8>, mut side: usize) -> Vec<u8> {
    let covered = alpha.iter().filter(|&&v| v >= 128).count();
    let base_len = alpha.len();
    let mut data = Vec::with_capacity((4 * base_len - 1) / 3 * 4);
    loop {
        let target = (covered * alpha.len() + base_len / 2) / base_len;
        let cutoff = if alpha.len() == base_len {
            128
        } else {
            coverage_cutoff(&alpha, target)
        };
        for &value in &alpha {
            // At the material's fixed 0.5 threshold, value >= cutoff survives.
            let adjusted = (usize::from(value) * 128 / cutoff).min(255) as u8;
            data.extend_from_slice(&[255, 255, 255, adjusted]);
        }
        if side == 1 {
            return data;
        }
        // Filter the original area estimates, independent of each mip's cutoff.
        let mut next = Vec::with_capacity(alpha.len() / 4);
        for row in (0..side).step_by(2) {
            for col in (0..side).step_by(2) {
                let i = row * side + col;
                let sum = [alpha[i], alpha[i + 1], alpha[i + side], alpha[i + side + 1]]
                    .into_iter()
                    .map(u16::from)
                    .sum::<u16>();
                next.push(((sum + 2) / 4) as u8);
            }
        }
        alpha = next;
        side /= 2;
    }
}

fn coverage_cutoff(alpha: &[u8], target: usize) -> usize {
    let mut histogram = [0; 256];
    for &value in alpha {
        histogram[usize::from(value)] += 1;
    }
    let mut count: usize = 0;
    let mut best = (target, 128, 256);
    for cutoff in (1usize..=255).rev() {
        count += histogram[cutoff];
        best = best.min((count.abs_diff(target), cutoff.abs_diff(128), cutoff));
    }
    best.2
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::mesh::VertexAttributeValues;

    #[test]
    fn masked_mips_retain_resolvable_area_and_open_gaps() {
        // Three of eight rows cover the sheet. The first 4x4
        // downsample contains a half-covered boundary row.
        let mask = (0..64).map(|i| if i / 8 < 3 { 255 } else { 0 }).collect();
        let data = mask_mips(mask, 8);
        let mut mips = data.as_chunks::<4>().0.iter().map(|rgba| rgba[3] >= 128);
        for (texels, target, tolerance) in [(64, 24, 0), (16, 6, 2), (4, 2, 0), (1, 0, 0)] {
            assert!(
                mips.by_ref()
                    .take(texels)
                    .filter(|hit| *hit)
                    .count()
                    .abs_diff(target)
                    <= tolerance
            );
        }
        assert_eq!(mips.next(), None);
        let image = image();
        let data = image.data.unwrap();
        assert_eq!(data.len() as u64, IMAGE_BYTES);
        let mut offset = 0;
        let mut fractions = Vec::new();
        for level in 0..LEVELS {
            let n = ((SIDE >> level) as usize).pow(2);
            let alpha = &data[offset..offset + 4 * n];
            let hits = alpha
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|rgba| rgba[3] >= 128)
                .count();
            fractions.push(hits as f32 / n as f32);
            offset += 4 * n;
        }
        assert!((0.32..0.65).contains(&fractions[0]));
        for &fraction in &fractions[..6] {
            assert!((fraction - fractions[0]).abs() < 0.04);
        }
        let border = SIDE as usize * 4;
        assert!(
            data[..border]
                .as_chunks::<4>()
                .0
                .iter()
                .all(|rgba| rgba[3] == 0)
        );
        eprintln!("card mask covered fractions, 256x256 through 1x1: {fractions:?}");
    }

    #[test]
    fn crossed_quads_have_two_distinct_top_corners_and_fit_sloping_root_bounds() {
        let mesh = template(2);
        let positions = mesh
            .attribute(Mesh::ATTRIBUTE_POSITION)
            .unwrap()
            .as_float3()
            .unwrap();
        let Some(VertexAttributeValues::Float32x2(uvs)) = mesh.attribute(Mesh::ATTRIBUTE_UV_0)
        else {
            panic!("mask UVs");
        };
        assert_eq!(positions.len(), 36);
        assert_eq!(super::super::shared_bytes(true), 7_426_548);
        let slope = Vec2::new(-1.8, 0.7);
        for (triangle, vertices) in positions.as_chunks::<3>().0.iter().enumerate() {
            let mut world = [Vec3::ZERO; 3];
            for (i, &[encoded, x, z]) in vertices.iter().enumerate() {
                let id = encoded as usize;
                assert_eq!(id / 32, triangle / 6);
                assert_eq!((id % 32) / 4, (triangle / 2) % 3);
                let corner = id % 4;
                let uv = uvs[triangle * 3 + i];
                assert_eq!(uv[1] == 0., corner >= 2);
                let normal = Vec2::new(x, z);
                let side = Vec2::new(-z, x);
                let height = if corner >= 2 { 0.67 } else { 0.0 };
                let ground =
                    side * if corner % 2 == 1 { 0.42 } else { -0.42 } + normal * (0.41 * height);
                let radius = 0.43 + 0.5 * 0.10 + 0.42 * 0.67;
                assert!(ground.length() <= radius);
                let y = slope.dot(ground) + height;
                assert!((-radius * slope.length()..=radius * slope.length() + 0.67).contains(&y));
                world[i] = Vec3::new(ground.x, y, ground.y);
            }
            assert!((world[1] - world[0]).cross(world[2] - world[0]).length() > 0.20);
        }
    }
}
