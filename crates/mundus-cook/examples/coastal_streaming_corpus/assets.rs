use std::fs::{self, File};
use std::path::Path;

use glam::Vec3;
use image::{Rgb, RgbImage, Rgba, RgbaImage};
use mundus_cook::{mesh::convert_mesh, texture::convert_png};
use mundus_world::{BaseAlpha, MeshAsset, MeshGeometry, MeshVertex, TextureAsset, TextureFormat};
use serde::Serialize;

use super::{Error, read_json, write_json};

pub const PREFIX: &str = "streaming-prop-";
pub const ASSETS: &str = "assets/coastal-highlands/streaming";

#[derive(Serialize)]
struct MeshSource<'a> {
    id: &'a str,
    key: &'a str,
    geometry: MeshGeometry,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tangents: bool,
    authored_lods: Vec<AuthoredLod>,
}

#[derive(Serialize)]
struct AuthoredLod {
    geometry: MeshGeometry,
    error: f32,
}

pub struct Product {
    pub number: u32,
    pub mesh: MeshAsset,
    pub base_color: TextureProduct,
    pub normal: Option<TextureProduct>,
    pub metallic_roughness: Option<TextureProduct>,
    pub mesh_source: blake3::Hash,
}

pub struct TextureProduct {
    pub asset: TextureAsset,
    pub source: blake3::Hash,
}

impl Product {
    pub fn textures(&self) -> impl Iterator<Item = &TextureProduct> {
        std::iter::once(&self.base_color)
            .chain(self.normal.iter())
            .chain(self.metallic_roughness.iter())
    }
}

pub fn build(number: u32, seed: u64, scratch: &Path, authoring: &Path) -> Result<Product, Error> {
    let id = format!("{PREFIX}{number:06}");
    let key = format!("{ASSETS}/{id}.mesh");
    let mesh_output = scratch.join("mesh");
    let mesh_json = scratch.join("mesh.json");
    let png = scratch.join("texture.png");

    let seed = mix(seed ^ u64::from(number));
    let normal = matches!(number % 8, 2 | 5);
    let metallic_roughness = matches!(number % 8, 2 | 6);
    write_json(&mesh_json, &mesh_source(number, seed, &id, &key, normal))?;
    let mesh_source = fingerprint(&mesh_json)?;
    convert_mesh(&mesh_json, &mesh_output)?;
    let mesh: MeshAsset = read_json(&mesh_output.join("mesh.json"))?;
    fs::rename(mesh_output.join("payload").join(&key), authoring.join(key))?;
    fs::remove_dir_all(mesh_output)?;
    fs::remove_file(mesh_json)?;

    let [width, height] = texture_size(number);
    write_base_color(&png, number, seed, width, height)?;
    let base_color = cook_texture(
        &png,
        authoring,
        &id,
        [width, height],
        TextureFormat::BaseColorSrgb,
    )?;
    let normal = normal
        .then(|| {
            let size = material_map_size(mix(seed ^ 11));
            write_surface_map(&png, size, seed, TextureFormat::NormalXy)?;
            cook_texture(
                &png,
                authoring,
                &format!("{id}-normal"),
                size,
                TextureFormat::NormalXy,
            )
        })
        .transpose()?;
    let metallic_roughness = metallic_roughness
        .then(|| {
            let size = material_map_size(mix(seed ^ 13));
            write_surface_map(&png, size, seed, TextureFormat::MetallicRoughness)?;
            cook_texture(
                &png,
                authoring,
                &format!("{id}-metallic-roughness"),
                size,
                TextureFormat::MetallicRoughness,
            )
        })
        .transpose()?;
    Ok(Product {
        number,
        mesh,
        base_color,
        normal,
        metallic_roughness,
        mesh_source,
    })
}

fn cook_texture(
    png: &Path,
    authoring: &Path,
    id: &str,
    [width, height]: [u32; 2],
    format: TextureFormat,
) -> Result<TextureProduct, Error> {
    let asset = TextureAsset {
        key: format!("{ASSETS}/{id}{}", format.extension()),
        id: id.to_owned(),
        width,
        height,
        format,
    };
    let source = fingerprint(png)?;
    convert_png(png, &authoring.join(&asset.key), format)?;
    fs::remove_file(png)?;
    Ok(TextureProduct { asset, source })
}

pub fn prepare(authoring: &Path) -> std::io::Result<()> {
    fs::create_dir_all(authoring.join(ASSETS))
}

pub fn alpha(number: u32) -> BaseAlpha {
    match number % 64 {
        7 | 21 | 39 | 53 => BaseAlpha::Mask { cutoff: 0.5 },
        46 => BaseAlpha::Blend { opacity: 0.75 },
        _ => BaseAlpha::default(),
    }
}

fn texture_size(number: u32) -> [u32; 2] {
    match number % 64 {
        0 => [2048, 1024],
        1..=4 => [1024, 1024],
        5..=8 => [1024, 512],
        9..=20 => [512, 512],
        21..=26 => [512, 257],
        27..=42 => [256, 256],
        43..=50 => [256, 128],
        51..=58 => [128, 128],
        _ => [96, 63],
    }
}

fn write_base_color(
    path: &Path,
    number: u32,
    seed: u64,
    width: u32,
    height: u32,
) -> Result<(), Error> {
    let palette = [77, 86, 74].map(|base| base + ((seed >> (base % 53)) & 31) as i32);
    let angle = 2 + (seed >> 23 & 7) as u32;
    let phase = (seed >> 32) as u32 % 1024;
    let pattern = |x: u32, y: u32| {
        let [u, v] = [x * 1024 / width, y * 1024 / height];
        let [block_x, block_y] = [u / 128, v / 128];
        let vein = (u * angle + v * 13 + phase + v * v / 256) % 171;
        let mineral = mix(seed ^ (u64::from(block_x) << 32) ^ u64::from(block_y));
        let grain = mix(seed ^ (u64::from(x) << 32) ^ u64::from(y));
        let brightness = (mineral & 15) as i32 + (grain & 7) as i32 - 12;
        let weathering = if vein < 13 { 20 } else { 0 };
        let rgb = palette.map(|value| (value + brightness + weathering) as u8);
        (rgb, vein, grain)
    };
    match alpha(number) {
        BaseAlpha::Opaque {} => {
            RgbImage::from_fn(width, height, |x, y| Rgb(pattern(x, y).0)).save(path)?;
        }
        mode => {
            RgbaImage::from_fn(width, height, |x, y| {
                let ([r, g, b], vein, grain) = pattern(x, y);
                let a = match mode {
                    BaseAlpha::Mask { .. } if vein > 153 => 0,
                    BaseAlpha::Blend { .. } => (128 + (grain & 63)) as u8,
                    _ => 255,
                };
                Rgba([r, g, b, a])
            })
            .save(path)?;
        }
    }
    Ok(())
}

fn material_map_size(seed: u64) -> [u32; 2] {
    match seed % 12 {
        0 => [512, 512],
        1..=2 => [512, 255],
        3..=5 => [256, 256],
        6..=8 => [256, 129],
        9..=10 => [128, 128],
        _ => [96, 127],
    }
}

fn write_surface_map(
    path: &Path,
    [width, height]: [u32; 2],
    seed: u64,
    format: TextureFormat,
) -> Result<(), Error> {
    let frequency = 2.0 + unit(mix(seed ^ 14)) * 4.0;
    let phase = unit(mix(seed ^ 15));
    let encode = |component: f32| (component * 127.5 + 127.5).round() as u8;
    RgbImage::from_fn(width, height, |x, y| {
        let u = x as f32 / width as f32;
        let v = y as f32 / height as f32;
        let vein = std::f32::consts::TAU * (frequency * u + 9.0 * v + phase);
        Rgb(match format {
            TextureFormat::NormalXy => {
                let slope = vein.cos();
                let normal = Vec3::new(-0.05 * frequency * slope, -0.45 * slope, 1.0).normalize();
                normal.to_array().map(encode)
            }
            TextureFormat::MetallicRoughness => {
                let deposit = ((vein.sin() - 0.65) * 2.8).clamp(0.0, 1.0);
                let grain = mix(seed ^ (u64::from(x) << 32) ^ u64::from(y));
                let roughness = 216 - (113.0 * deposit) as u8 - (grain & 15) as u8;
                let metallic = (225.0 * deposit) as u8;
                [255, roughness, metallic]
            }
            TextureFormat::BaseColorSrgb => {
                unreachable!("base color has a separate authoring pattern")
            }
        })
    })
    .save(path)?;
    Ok(())
}

fn mesh_source<'a>(
    number: u32,
    seed: u64,
    id: &'a str,
    key: &'a str,
    tangents: bool,
) -> MeshSource<'a> {
    let subdivisions: &[u32] = match number % 32 {
        0 => &[48, 24, 12, 4],
        1..=3 => &[32, 16, 8, 2],
        4..=7 => &[24, 12, 4],
        8..=13 => &[16, 8, 2],
        14..=19 => &[12, 6, 2],
        20..=25 => &[8, 4],
        26..=29 => &[6, 2],
        _ => &[2],
    };
    let scale = 1.0 + unit(seed) * 2.5;
    let radii = Vec3::new(
        scale * (1.2 + unit(mix(seed ^ 1)) * 1.8),
        scale * (0.6 + unit(mix(seed ^ 2)) * 2.0),
        scale * (0.9 + unit(mix(seed ^ 3)) * 1.6),
    );
    let [fine, coarse @ ..] = subdivisions else {
        unreachable!("every mesh has detail geometry");
    };
    let geometry = stone(*fine, seed, radii);
    let authored_lods = coarse
        .iter()
        .map(|&segments| AuthoredLod {
            geometry: stone(segments, seed, radii),
            error: radii.max_element() * 4.0 / segments as f32,
        })
        .collect();
    MeshSource {
        id,
        key,
        geometry,
        tangents,
        authored_lods,
    }
}

fn stone(segments: u32, seed: u64, radii: Vec3) -> MeshGeometry {
    const FACES: [(Vec3, Vec3, Vec3); 6] = [
        (Vec3::X, Vec3::NEG_Z, Vec3::Y),
        (Vec3::NEG_X, Vec3::Z, Vec3::Y),
        (Vec3::Y, Vec3::X, Vec3::NEG_Z),
        (Vec3::NEG_Y, Vec3::X, Vec3::Z),
        (Vec3::Z, Vec3::X, Vec3::Y),
        (Vec3::NEG_Z, Vec3::NEG_X, Vec3::Y),
    ];
    let stride = segments + 1;
    let mut vertices = Vec::with_capacity((6 * stride * stride) as usize);
    let mut indices = Vec::with_capacity((36 * segments * segments) as usize);
    let frequency = Vec3::new(3.0 + unit(mix(seed ^ 4)), 5.0, 8.0 + unit(mix(seed ^ 5)));
    let phase = unit(mix(seed ^ 6)) * std::f32::consts::TAU;
    for (axis, horizontal, vertical) in FACES {
        let start = vertices.len() as u32;
        for y in 0..stride {
            for x in 0..stride {
                let [u, v] = [x, y].map(|n| n as f32 / segments as f32);
                let direction =
                    (axis + horizontal * (2.0 * u - 1.0) + vertical * (2.0 * v - 1.0)).normalize();
                let stratum = (direction.dot(frequency) + phase).sin();
                // Every resolution samples all six axes exactly. The deformation moves inward,
                // so every authored LOD fits the highest-detail bounds.
                let radial = 1.0 - (1.0 - direction.abs().max_element()) * (0.20 + 0.16 * stratum);
                let position = direction * radii * radial + Vec3::Y * radii.y;
                vertices.push(MeshVertex {
                    position: position.to_array(),
                    normal: (direction / radii).normalize().to_array(),
                    uv: [u, 1.0 - v],
                });
            }
        }
        for y in 0..segments {
            for x in 0..segments {
                let a = start + y * stride + x;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                indices.extend([a, b, d, a, d, c]);
            }
        }
    }
    MeshGeometry {
        vertices,
        tangents: Vec::new(),
        indices,
        skin: None,
    }
}

fn fingerprint(path: &Path) -> std::io::Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    hash.update_reader(File::open(path)?)?;
    Ok(hash.finalize())
}

pub fn mix(mut bits: u64) -> u64 {
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^ (bits >> 31)
}

pub fn unit(bits: u64) -> f32 {
    (bits >> 40) as f32 / (1 << 24) as f32
}
