use bevy::{
    asset::{RenderAssetUsages, embedded_asset},
    image::{ImageAddressMode, ImageSampler, ImageSamplerDescriptor},
    material::OpaqueRendererMethod,
    mesh::MeshVertexBufferLayoutRef,
    pbr::{
        ExtendedMaterial, MaterialExtension, MaterialExtensionKey, MaterialExtensionPipeline,
        PreparedMaterial,
    },
    prelude::*,
    render::{
        erased_render_asset::ErasedRenderAssets,
        render_asset::RenderAssets,
        render_resource::{
            AsBindGroup, Extent3d, RenderPipelineDescriptor, SpecializedMeshPipelineError,
            TextureDimension, TextureFormat,
        },
        texture::GpuImage,
    },
    shader::ShaderRef,
};

use crate::config::TerrainGrass;

pub(crate) type GrassMaterial = ExtendedMaterial<StandardMaterial, GrassExtension>;
pub(crate) type FadingBladeMaterial = ExtendedMaterial<StandardMaterial, BladeFade>;

#[derive(Asset, TypePath, AsBindGroup, Clone)]
pub(crate) struct BladeFade {
    #[uniform(100)]
    pub limits: Vec4,
}

impl MaterialExtension for BladeFade {
    fn specialize(
        _: &MaterialExtensionPipeline,
        descriptor: &mut RenderPipelineDescriptor,
        _: &MeshVertexBufferLayoutRef,
        _: MaterialExtensionKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        descriptor
            .vertex
            .shader_defs
            .push("MUNDUS_GRASS_BLADE_FADE".into());
        Ok(())
    }
}

#[derive(Asset, TypePath, AsBindGroup, Clone)]
pub(crate) struct GrassExtension {
    #[texture(100)]
    #[sampler(101)]
    tufts: Handle<Image>,
    #[uniform(102)]
    tile_meters: Vec4,
}

impl MaterialExtension for GrassExtension {
    fn fragment_shader() -> ShaderRef {
        "embedded://mundus_viewer/terrain/grass.wesl".into()
    }
}

pub(super) struct Surface {
    mask: Option<AssetId<Image>>,
    image: Handle<Image>,
    pub material: Handle<GrassMaterial>,
    confirmed: bool,
}

impl Surface {
    pub fn install(app: &mut App, style: TerrainGrass, mask: Option<AssetId<Image>>) -> Self {
        embedded_asset!(app, "grass.wesl");
        app.add_plugins(MaterialPlugin::<GrassMaterial>::default());
        if style.blade_fade_meters.is_some() {
            app.add_plugins(MaterialPlugin::<FadingBladeMaterial>::default());
        }
        let texture = app.world_mut().resource_mut::<Assets<Image>>().add(atlas());
        let [start, end] = style
            .blade_fade_meters
            .filter(|_| style.surface_grass_coverage)
            .unwrap_or_default();
        let material =
            app.world_mut()
                .resource_mut::<Assets<GrassMaterial>>()
                .add(ExtendedMaterial {
                    base: StandardMaterial {
                        alpha_mode: AlphaMode::Opaque,
                        opaque_render_method: OpaqueRendererMethod::Forward,
                        perceptual_roughness: 0.85,
                        ..default()
                    },
                    extension: GrassExtension {
                        tufts: texture.clone(),
                        // Default middle and fine tiles are 48 m and 8 m. The
                        // shader also resolves a broader 192 m stand pattern.
                        tile_meters: Vec4::new(
                            (style.patch_size_meters * 0.5).max(1.0),
                            (style.patch_size_meters / 12.0).max(0.125),
                            start,
                            end,
                        ),
                    },
                });
        Self {
            mask,
            image: texture,
            material,
            confirmed: false,
        }
    }

    pub fn confirm(
        &mut self,
        images: &RenderAssets<GpuImage>,
        materials: &ErasedRenderAssets<PreparedMaterial>,
    ) -> bool {
        if self.confirmed {
            return true;
        }
        let Some(image) = images.get(self.image.id()) else {
            return false;
        };
        if materials.get(self.material.id()).is_none() {
            return false;
        }
        if let Some(id) = self.mask {
            let Some(mask) = images.get(id) else {
                return false;
            };
            let desc = &mask.texture_descriptor;
            if desc.size.width != super::compact::cards::SIDE
                || desc.size.height != super::compact::cards::SIDE
                || desc.mip_level_count != super::compact::cards::LEVELS
            {
                return false;
            }
            info!(target: "mundus_grass_compact", event="mask_ready", mask=?id, width=desc.size.width, height=desc.size.height, mip_levels=desc.mip_level_count);
        }
        let size = image.texture_descriptor.size;
        let levels = image.texture_descriptor.mip_level_count;
        info!(
            "terrain grass texture GPU ready width={} height={} mip_levels={levels} bytes={}",
            size.width,
            size.height,
            texel_count(size.width, levels) * 4,
        );
        self.confirmed = true;
        true
    }
}

const SIDE: i32 = 256;
const TUFTS_PER_SIDE: i32 = 7;

fn atlas() -> Image {
    let mut field = vec![[0.0_f32; 2]; (SIDE * SIDE) as usize];
    let mut state = 0x865D_3C97_u32;
    let mut unit = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as f32 / 16_777_216.0
    };
    let cell = SIDE as f32 / TUFTS_PER_SIDE as f32;
    for z in 0..TUFTS_PER_SIDE {
        for x in 0..TUFTS_PER_SIDE {
            let center = Vec2::new(x as f32 + unit(), z as f32 + unit()) * cell;
            let radius = cell * (0.30 + 0.22 * unit());
            let (sin, cos) = (unit() * std::f32::consts::TAU).sin_cos();
            let forward = Vec2::new(cos, sin);
            stamp(&mut field, center, radius * 1.6, 0, |offset| {
                let az = Vec2::new(offset.dot(forward) * 0.68, offset.perp_dot(forward));
                let falloff = (1.0 - az.length_squared() / radius.powi(2)).max(0.0);
                falloff * falloff
            });

            // Narrow, curved taper strokes fan away from one tuft, with a
            // larger dark footprint under the stems for the aerial view.
            for _ in 0..(10 + (unit() * 10.0) as usize) {
                let angle = (unit() - 0.5) * 3.4;
                let direction = Vec2::from_angle(angle).rotate(forward);
                let length = radius * (0.65 + unit() * 0.78);
                let half_width = 0.72 + unit() * 1.02;
                let curvature = (unit() - 0.5) * 3.0;
                stamp(&mut field, center, length + 2.0, 1, |offset| {
                    let t = offset.dot(direction) / length;
                    if !(0.0..=1.0).contains(&t) {
                        return 0.0;
                    }
                    let cross = offset.perp_dot(direction) - curvature * t * t;
                    let taper = half_width * (1.0 - t * 0.72);
                    (taper + 0.5 - cross.abs()).clamp(0.0, 1.0) * (0.45 + 0.55 * t)
                });
            }
        }
    }
    let height = |x, z| {
        let [clump, blade] = field[texel_index(x, z)];
        0.45 * clump + 0.55 * blade
    };
    let mut level = Vec::with_capacity(field.len());
    for z in 0..SIDE {
        for x in 0..SIDE {
            let [shade, blades] = field[texel_index(x, z)];
            let dx = (height(x + 1, z) - height(x - 1, z)).clamp(-1.0, 1.0);
            let dz = (height(x, z + 1) - height(x, z - 1)).clamp(-1.0, 1.0);
            level.push(Vec4::new(shade, blades, 0.5 + dx * 0.5, 0.5 + dz * 0.5));
        }
    }
    let side = SIDE as u32;
    let levels = side.ilog2() + 1;
    let mut data = Vec::with_capacity(texel_count(side, levels) * 4);
    let mut width = side as usize;
    for _ in 0..levels {
        for value in &level {
            data.extend(value.to_array().map(|c| (c * 255.0).round() as u8));
        }
        if width > 1 {
            let mut next = Vec::with_capacity((width / 2).pow(2));
            for z in (0..width).step_by(2) {
                for x in (0..width).step_by(2) {
                    let i = z * width + x;
                    next.push(
                        (level[i] + level[i + 1] + level[i + width] + level[i + width + 1]) * 0.25,
                    );
                }
            }
            level = next;
            width /= 2;
        }
    }
    let mut image = Image::new_uninit(
        Extent3d {
            width: side,
            height: side,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.mip_level_count = levels;
    image.data = Some(data);
    image.sampler = ImageSampler::Descriptor(ImageSamplerDescriptor {
        address_mode_u: ImageAddressMode::Repeat,
        address_mode_v: ImageAddressMode::Repeat,
        anisotropy_clamp: 4,
        ..ImageSamplerDescriptor::linear()
    });
    image
}

fn stamp(
    field: &mut [[f32; 2]],
    center: Vec2,
    radius: f32,
    channel: usize,
    shape: impl Fn(Vec2) -> f32,
) {
    let min = (center - Vec2::splat(radius)).floor().as_ivec2();
    let max = (center + Vec2::splat(radius)).ceil().as_ivec2();
    for z in min.y..=max.y {
        for x in min.x..=max.x {
            let value = shape(Vec2::new(x as f32 + 0.5, z as f32 + 0.5) - center);
            let texel = &mut field[texel_index(x, z)][channel];
            *texel = texel.max(value);
        }
    }
}

fn texel_index(x: i32, z: i32) -> usize {
    (z.rem_euclid(SIDE) * SIDE + x.rem_euclid(SIDE)) as usize
}

fn texel_count(side: u32, levels: u32) -> usize {
    (0..levels).map(|i| ((side >> i) as usize).pow(2)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::image::ImageFilterMode;

    #[test]
    fn tuft_atlas_has_repeat_filtering_blade_and_shadow_detail_and_all_mips() {
        let image = atlas();
        assert_eq!(image.texture_descriptor.size.width, 256);
        assert_eq!(image.texture_descriptor.size.height, 256);
        assert_eq!(image.texture_descriptor.mip_level_count, 9);
        let ImageSampler::Descriptor(sampler) = image.sampler else {
            panic!("tuft atlas must use a repeat sampler");
        };
        assert_eq!(sampler.address_mode_u, ImageAddressMode::Repeat);
        assert_eq!(sampler.address_mode_v, ImageAddressMode::Repeat);
        assert_eq!(sampler.mipmap_filter, ImageFilterMode::Linear);
        let bytes = image.data.unwrap();
        assert_eq!(bytes.len(), 349_524);
        let (base, _) = bytes[..256 * 256 * 4].as_chunks::<4>();
        let coarse_start = texel_count(256, 4) * 4;
        let (coarse, _) = bytes[coarse_start..coarse_start + 16 * 16 * 4].as_chunks::<4>();
        for channel in [0, 1] {
            let min = base.iter().map(|pixel| pixel[channel]).min();
            let max = base.iter().map(|pixel| pixel[channel]).max();
            assert!(min.unwrap() < 8 && max.unwrap() > 180);
            let mean = base
                .iter()
                .map(|pixel| u32::from(pixel[channel]))
                .sum::<u32>() as f64
                / f64::from(256 * 256);
            assert!((f64::from(bytes[bytes.len() - 4 + channel]) - mean).abs() < 1.0);
            let lo = coarse.iter().map(|pixel| pixel[channel]).min().unwrap();
            let hi = coarse.iter().map(|pixel| pixel[channel]).max().unwrap();
            assert!(
                hi - lo >= 48,
                "channel {channel} lost canopy contrast at mip 4"
            );
        }
        assert!(
            bytes[bytes.len() - 2..]
                .iter()
                .all(|slope| (127..=128).contains(slope))
        );
    }
}
