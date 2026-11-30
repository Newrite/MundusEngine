//! Alpha-aware rigid vegetation representations from checked mesh and texture payloads.

use std::error::Error;
use std::sync::LazyLock;

use glam::{DVec2, DVec3, Vec3};
use image::RgbaImage;
use mundus_world::{MeshGeometry, MeshVertex};

mod coverage;
mod crown;
pub(super) use crown::far::OpaqueFarLods;
#[cfg(test)]
mod tests;
mod trim;

pub(crate) struct FoliageTexture<'a> {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: &'a [u8],
}

pub(crate) struct FoliageMask {
    width: u32,
    height: u32,
    cutoff: f32,
    bytes: Vec<u8>,
}

impl FoliageMask {
    pub(crate) fn new([width, height]: [u32; 2], cutoff: f32, bytes: Vec<u8>) -> Self {
        Self {
            width,
            height,
            cutoff,
            bytes,
        }
    }

    pub(crate) fn byte_len(&self) -> u64 {
        self.bytes.len() as u64
    }

    pub(crate) fn contains(&self, uv: DVec2) -> bool {
        let texture = FoliageTexture {
            width: self.width,
            height: self.height,
            rgba: &self.bytes,
        };
        texture.visible(uv, f64::from(self.cutoff))
    }
}

pub(super) struct OpaqueCrown {
    pub(super) geometry: MeshGeometry,
    pub(super) color: RgbaImage,
    /// Maximum bidirectional raster silhouette displacement across the
    /// calibration views, including one pixel of sampling uncertainty.
    pub(super) error_m: f32,
}

pub(super) fn trim(
    detail: &MeshGeometry,
    texture: &FoliageTexture<'_>,
    cutoff: f32,
    tangents: bool,
) -> Result<Option<MeshGeometry>, Box<dyn Error>> {
    texture.validate(cutoff)?;
    trim::generate(detail, texture, f64::from(cutoff), tangents)
}

pub(super) fn opaque(
    detail: &MeshGeometry,
    reference: &MeshGeometry,
    texture: &FoliageTexture<'_>,
    cutoff: f32,
    tangents: bool,
) -> Result<Option<OpaqueCrown>, Box<dyn Error>> {
    texture.validate(cutoff)?;
    crown::generate(detail, reference, texture, f64::from(cutoff), tangents)
}

/// Qualify an opaque caster against the current opaque source in sampled views.
/// The local-space error is a raster estimate for projected-error consumers.
pub(super) struct OpaqueShadowFootprint {
    projection: coverage::Projection<{ coverage::SHADOW_VIEWS }>,
    source: coverage::Footprints<{ coverage::SHADOW_VIEWS }>,
}

impl OpaqueShadowFootprint {
    pub(super) fn new(reference: &MeshGeometry) -> Self {
        let projection = coverage::Projection::directional(reference);
        let source = projection.measure(reference, None);
        Self { projection, source }
    }

    pub(super) fn error(&self, caster: &MeshGeometry) -> Option<f32> {
        let candidate = self.projection.measure(caster, None);
        let coverage = self.source.compare(&candidate);
        let area = coverage.candidate_pixels as f64 / coverage.reference_pixels.max(1) as f64;
        (coverage.mean_iou >= 0.76 && coverage.worst_iou >= 0.56 && (0.82..=1.18).contains(&area))
            .then(|| self.projection.silhouette_error_m(&self.source, &candidate))
    }
}

impl FoliageTexture<'_> {
    fn validate(&self, cutoff: f32) -> Result<(), Box<dyn Error>> {
        let bytes = u64::from(self.width)
            .checked_mul(u64::from(self.height))
            .and_then(|pixels| pixels.checked_mul(4));
        if self.width == 0
            || self.height == 0
            || bytes != u64::try_from(self.rgba.len()).ok()
            || !(0.0..=1.0).contains(&cutoff)
        {
            return Err("invalid vegetation base-color mip or alpha cutoff".into());
        }
        Ok(())
    }

    fn pixel(&self, x: u32, y: u32) -> &[u8] {
        let start = (y as usize * self.width as usize + x as usize) * 4;
        &self.rgba[start..start + 4]
    }

    fn taps(&self, uv: DVec2) -> ([&[u8]; 4], f64, f64) {
        // World textures use the ordinary clamped linear sampler. Alpha is linear.
        let axis = |uv: f64, length: u32| {
            let texel = (uv * f64::from(length) - 0.5).clamp(0.0, f64::from(length - 1));
            let floor = texel.floor() as u32;
            (
                floor,
                floor.saturating_add(1).min(length - 1),
                texel.fract(),
            )
        };
        let (x, next_x, fx) = axis(uv.x, self.width);
        let (y, next_y, fy) = axis(uv.y, self.height);
        (
            [
                self.pixel(x, y),
                self.pixel(next_x, y),
                self.pixel(x, next_y),
                self.pixel(next_x, next_y),
            ],
            fx,
            fy,
        )
    }

    fn visible_color(&self, uv: DVec2, cutoff: f64) -> Option<([f64; 3], f64)> {
        static LINEAR: LazyLock<[f64; 256]> = LazyLock::new(|| {
            std::array::from_fn(|byte| {
                let value = byte as f64 / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            })
        });
        let (pixels, x, y) = self.taps(uv);
        let opacity = pixels.map(|pixel| f64::from(pixel[3]) / 255.0);
        let alpha = bilinear(opacity, x, y);
        (alpha >= cutoff).then(|| {
            // Bake only the contributing color. Transparent texels can have
            // arbitrary RGB, even on an otherwise visible filtered sample.
            let rgb = std::array::from_fn(|channel| {
                let colors = pixels.map(|pixel| LINEAR[usize::from(pixel[channel])]);
                if alpha == 0.0 {
                    bilinear(colors, x, y)
                } else {
                    bilinear(std::array::from_fn(|i| colors[i] * opacity[i]), x, y) / alpha
                }
            });
            (rgb, alpha)
        })
    }

    pub(crate) fn visible(&self, uv: DVec2, cutoff: f64) -> bool {
        let (pixels, x, y) = self.taps(uv);
        bilinear(pixels.map(|pixel| f64::from(pixel[3])), x, y) >= cutoff * 255.0
    }
}

fn bilinear([a, b, c, d]: [f64; 4], x: f64, y: f64) -> f64 {
    let top = a + (b - a) * x;
    let bottom = c + (d - c) * x;
    top + (bottom - top) * y
}

fn triangles(mesh: &MeshGeometry) -> impl Iterator<Item = [MeshVertex; 3]> {
    mesh.indices
        .chunks_exact(3)
        .map(|triangle| [triangle[0], triangle[1], triangle[2]].map(|i| mesh.vertices[i as usize]))
}

fn positions(vertices: [MeshVertex; 3]) -> [DVec3; 3] {
    vertices.map(|vertex| Vec3::from_array(vertex.position).as_dvec3())
}

fn uvs(vertices: [MeshVertex; 3]) -> [DVec2; 3] {
    vertices.map(|vertex| DVec2::new(f64::from(vertex.uv[0]), f64::from(vertex.uv[1])))
}

fn interpolate(value: [DVec3; 3], weights: DVec3) -> DVec3 {
    value[0] * weights.x + value[1] * weights.y + value[2] * weights.z
}

fn interpolate_uv(value: [DVec2; 3], weights: DVec3) -> DVec2 {
    value[0] * weights.x + value[1] * weights.y + value[2] * weights.z
}
