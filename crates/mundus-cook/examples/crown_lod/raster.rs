//! Orthographic alpha-mask coverage oracle. The 4x4 subpixel samples improve the
//! coverage estimate; derivatives select mips at the requested display resolution.
use super::Result;
use glam::{DVec2, DVec3};
use mundus_world::{MeshGeometry, TextureAsset, TextureLayout};
use serde::Serialize;

pub struct Alpha<'a> {
    mips: Vec<(usize, usize, &'a [u8])>,
    cutoff: f64,
}
impl<'a> Alpha<'a> {
    pub fn new(t: &TextureAsset, data: &'a [u8], cutoff: f32) -> Result<Self> {
        let l = TextureLayout::new(t.width, t.height).ok_or("empty texture")?;
        if data.len() as u64 != l.byte_len() {
            return Err("invalid RGBA8 mip chain length".into());
        }
        let mut mips = Vec::new();
        for i in 0..l.mip_count() {
            let tail = l.tail(i).unwrap();
            let offset = tail.range.start as usize;
            let n = tail.width as usize * tail.height as usize;
            mips.push((
                tail.width as usize,
                tail.height as usize,
                &data[offset..offset + 4 * n],
            ));
        }
        Ok(Self {
            mips,
            cutoff: f64::from(cutoff) * 255.0,
        })
    }
    pub fn flat_occupancy(&self) -> Vec<f64> {
        self.mips
            .iter()
            .map(|(_, _, rgba)| {
                rgba.chunks_exact(4)
                    .filter(|p| f64::from(p[3]) >= self.cutoff)
                    .count() as f64
                    / (rgba.len() / 4) as f64
            })
            .collect()
    }
    fn mip(&self, level: usize, uv: DVec2) -> f64 {
        let (w, h, data) = self.mips[level];
        let p = uv * DVec2::new(w as f64, h as f64) - 0.5;
        let f = p - p.floor();
        let x = p.x.floor() as isize;
        let y = p.y.floor() as isize;
        let texel = |dx: isize, dy: isize| {
            let xx = (x + dx).clamp(0, w as isize - 1) as usize;
            let yy = (y + dy).clamp(0, h as isize - 1) as usize;
            f64::from(data[(yy * w + xx) * 4 + 3])
        };
        (1.0 - f.y) * ((1.0 - f.x) * texel(0, 0) + f.x * texel(1, 0))
            + f.y * ((1.0 - f.x) * texel(0, 1) + f.x * texel(1, 1))
    }
    fn accepts(&self, uv: DVec2, lod: f64) -> bool {
        let level = lod.clamp(0.0, (self.mips.len() - 1) as f64);
        let i = level.floor() as usize;
        let a = self.mip(i, uv);
        let b = self.mip((i + 1).min(self.mips.len() - 1), uv);
        a + (b - a) * (level - i as f64) >= self.cutoff
    }
}

pub const SS: usize = 4;
struct View {
    right: DVec3,
    up: DVec3,
    eye: DVec3,
    center: DVec2,
    scale: f64,
    px: usize,
}
impl View {
    fn new(
        crowns: [&MeshGeometry; 3],
        stems: [&MeshGeometry; 2],
        yaw: f64,
        el: f64,
        px: usize,
    ) -> Self {
        let (s, c) = yaw.to_radians().sin_cos();
        let (se, ce) = el.to_radians().sin_cos();
        let right = DVec3::new(c, 0.0, -s);
        let eye = DVec3::new(s * ce, se, c * ce);
        let up = eye.cross(right);
        let mut lo = DVec2::splat(f64::INFINITY);
        let mut hi = -lo;
        for v in crowns[0].vertices.iter().chain(&stems[0].vertices) {
            let p = DVec3::from(v.position.map(f64::from));
            let xy = DVec2::new(p.dot(right), p.dot(up));
            lo = lo.min(xy);
            hi = hi.max(xy);
        }
        // The complete tree occupies exactly px screen pixels along its longer axis.
        let scale = px as f64 / (hi - lo).max_element();
        let center = (lo + hi) * 0.5;
        // Keep the LOD0 pixel scale while allowing coarser silhouettes to extend beyond it.
        let radius = crowns
            .iter()
            .chain(&stems)
            .flat_map(|g| &g.vertices)
            .map(|v| {
                let p = DVec3::from(v.position.map(f64::from));
                (DVec2::new(p.dot(right), p.dot(up)) - center)
                    .abs()
                    .max_element()
                    * scale
            })
            .fold(0.0, f64::max);
        let canvas = 2 * (radius.ceil() as usize + 1);
        Self {
            right,
            up,
            eye,
            center,
            scale,
            px: canvas,
        }
    }
    fn render(&self, g: &MeshGeometry, alpha: Option<&Alpha>, mip0: bool) -> Vec<f64> {
        let width = self.px * SS;
        let mut depth = vec![f64::NEG_INFINITY; width * width];
        let projected: Vec<_> = g
            .vertices
            .iter()
            .map(|v| {
                let p = DVec3::from(v.position.map(f64::from));
                let p2 = (DVec2::new(p.dot(self.right), p.dot(self.up)) - self.center) * self.scale
                    + self.px as f64 * 0.5;
                (p2, p.dot(self.eye), DVec2::from(v.uv.map(f64::from)))
            })
            .collect();
        for tri in g.indices.as_chunks::<3>().0 {
            let [(a, za, ua), (b, zb, ub), (c, zc, uc)] = tri.map(|i| projected[i as usize]);
            let e = b - a;
            let f = c - a;
            let det = e.perp_dot(f);
            if det <= 1e-12 {
                continue;
            } // Backface culling; crowns explicitly contain both windings.
            let ds = DVec2::new(f.y, -e.y) / det;
            let dt = DVec2::new(-f.x, e.x) / det;
            let du = ub - ua;
            let dv = uc - ua;
            let lod = alpha.filter(|_| !mip0).map_or(0.0, |tex| {
                let (w, h, _) = tex.mips[0];
                let size = DVec2::new(w as f64, h as f64);
                ((du * ds.x + dv * ds.y) * size)
                    .length()
                    .max(((du * dt.x + dv * dt.y) * size).length())
                    .log2()
            });
            let lo = (a.min(b).min(c) * SS as f64)
                .floor()
                .max(DVec2::ZERO)
                .as_usizevec2();
            let hi = (a.max(b).max(c) * SS as f64)
                .ceil()
                .clamp(DVec2::ZERO, DVec2::splat(width as f64))
                .as_usizevec2();
            for y in lo.y..hi.y {
                for x in lo.x..hi.x {
                    let p = (DVec2::new(x as f64, y as f64) + 0.5) / SS as f64 - a;
                    let u = p.perp_dot(f) / det;
                    let v = e.perp_dot(p) / det;
                    if u < 0.0 || v < 0.0 || u + v > 1.0 {
                        continue;
                    }
                    let z = za + (zb - za) * u + (zc - za) * v;
                    let sample = &mut depth[y * width + x];
                    if z > *sample && alpha.is_none_or(|tex| tex.accepts(ua + du * u + dv * v, lod))
                    {
                        *sample = z;
                    }
                }
            }
        }
        depth
    }
}

#[derive(Serialize, Default, Clone, Copy)]
pub struct Mask {
    pub reference_samples: u64,
    pub compared_samples: u64,
    pub intersection: u64,
    pub union: u64,
}
impl Mask {
    fn add(&mut self, a: bool, b: bool) {
        self.reference_samples += u64::from(a);
        self.compared_samples += u64::from(b);
        self.intersection += u64::from(a && b);
        self.union += u64::from(a || b);
    }
    pub fn iou(self) -> Option<f64> {
        (self.union > 0).then(|| self.intersection as f64 / self.union as f64)
    }
}
#[derive(Serialize)]
pub struct Observation {
    pub yaw_deg: i32,
    pub elevation_deg: i32,
    pub pixels: usize,
    pub sampling: &'static str,
    pub lod: &'static str,
    pub crown: Mask,
    pub solid_reference_samples: usize,
    pub solid_compared_samples: usize,
    pub tree_lod0_stem: Mask,
    pub tree_lod1_stem: Mask,
    pub visible_lod0_stem: Mask,
    pub visible_lod1_stem: Mask,
}
pub fn audit(
    crowns: [&MeshGeometry; 3],
    stems: [&MeshGeometry; 2],
    alpha: &Alpha,
) -> Vec<Observation> {
    let mut out = Vec::new();
    for yaw in (0..360).step_by(45) {
        for el in [-10, 25] {
            for px in [4, 8, 16, 32] {
                let view = View::new(crowns, stems, yaw as f64, el as f64, px);
                let trunks = stems.map(|s| view.render(s, None, false));
                let solid = crowns.map(|g| {
                    view.render(g, None, false)
                        .into_iter()
                        .filter(|z| z.is_finite())
                        .count()
                });
                for (sampling, base) in [("mip0", true), ("trilinear", false)] {
                    let reference = view.render(crowns[0], Some(alpha), base);
                    for (tier, lod) in [(1, "old_lod1"), (2, "new_lod1")] {
                        let g = crowns[tier];
                        let candidate = view.render(g, Some(alpha), base);
                        let mut m = [Mask::default(); 5];
                        for (i, (&a, &b)) in reference.iter().zip(&candidate).enumerate() {
                            m[0].add(a.is_finite(), b.is_finite());
                            for (j, t) in trunks.iter().enumerate() {
                                m[1 + j].add(a.max(t[i]).is_finite(), b.max(t[i]).is_finite());
                                m[3 + j].add(t[i] > a, t[i] > b);
                            }
                        }
                        let [
                            crown,
                            tree_lod0_stem,
                            tree_lod1_stem,
                            visible_lod0_stem,
                            visible_lod1_stem,
                        ] = m;
                        out.push(Observation {
                            yaw_deg: yaw,
                            elevation_deg: el,
                            pixels: px,
                            sampling,
                            lod,
                            crown,
                            solid_reference_samples: solid[0],
                            solid_compared_samples: solid[tier],
                            tree_lod0_stem,
                            tree_lod1_stem,
                            visible_lod0_stem,
                            visible_lod1_stem,
                        });
                    }
                }
            }
        }
    }
    out
}

/// 32-pixel silhouettes, enlarged for inspection. Columns are 45-degree yaw
/// steps. Rows within each elevation are LOD0, proposed intermediate, former LOD1.
pub fn gallery(
    crowns: [&MeshGeometry; 3],
    stems: [&MeshGeometry; 2],
    alpha: &Alpha,
    path: &std::path::Path,
) -> Result<()> {
    use image::{Rgb, RgbImage};
    let tile = 44u32;
    let bg = Rgb([242u8, 244, 237]);
    let mut sheet = RgbImage::from_pixel(8 * tile, 6 * tile, bg);
    for (column, yaw) in (0..360).step_by(45).enumerate() {
        for (band, elevation) in [-10., 25.].into_iter().enumerate() {
            let view = View::new(crowns, stems, f64::from(yaw), elevation, 32);
            let stem = view.render(stems[0], None, false);
            let pad = (i64::from(tile) - view.px as i64) / 2;
            for (row, crown) in [crowns[0], crowns[2], crowns[1]].into_iter().enumerate() {
                let z = view.render(crown, Some(alpha), false);
                for y in 0..view.px {
                    for x in 0..view.px {
                        let mut rgb = [0u32; 3];
                        for iy in 0..SS {
                            for ix in 0..SS {
                                let i = (y * SS + iy) * view.px * SS + x * SS + ix;
                                let c = if stem[i] > z[i] {
                                    [111, 80, 55]
                                } else if z[i].is_finite() {
                                    [63, 96, 58]
                                } else {
                                    bg.0
                                };
                                for j in 0..3 {
                                    rgb[j] += u32::from(c[j]);
                                }
                            }
                        }
                        let dx = pad + x as i64;
                        let dy = pad + (view.px - y - 1) as i64;
                        if (0..i64::from(tile)).contains(&dx) && (0..i64::from(tile)).contains(&dy)
                        {
                            sheet.put_pixel(
                                column as u32 * tile + dx as u32,
                                (band * 3 + row) as u32 * tile + dy as u32,
                                Rgb(rgb.map(|c| (c / (SS * SS) as u32) as u8)),
                            );
                        }
                    }
                }
            }
        }
    }
    image::imageops::resize(
        &sheet,
        sheet.width() * 3,
        sheet.height() * 3,
        image::imageops::FilterType::Nearest,
    )
    .save(path)?;
    Ok(())
}

/// Each column is a measured view where the proposed tier scored below the
/// former LOD1. Show the individual alpha-test samples because even a whole
/// pixel of coverage can conceal the discrepancy at these projected sizes.
pub fn regressions(
    crowns: [&MeshGeometry; 3],
    stems: [&MeshGeometry; 2],
    alpha: &Alpha,
    observations: &[Observation],
    path: &std::path::Path,
) -> Result<()> {
    use image::{Rgb, RgbImage};
    let weaker: Vec<_> = observations
        .chunks_exact(2)
        .filter_map(|pair| {
            let (old, new) = (&pair[0], &pair[1]);
            (new.crown.iou()? < old.crown.iou()?).then_some(new)
        })
        .collect();
    if weaker.is_empty() {
        return Ok(());
    }
    let views: Vec<_> = weaker
        .iter()
        .map(|r| {
            View::new(
                crowns,
                stems,
                r.yaw_deg.into(),
                r.elevation_deg.into(),
                r.pixels,
            )
        })
        .collect();
    let tile = (views.iter().map(|v| v.px).max().unwrap() + 2) * SS;
    let mut sheet = RgbImage::from_pixel(
        (tile * views.len()) as u32,
        (tile * 3) as u32,
        Rgb([241, 244, 237]),
    );
    for (col, (r, view)) in weaker.iter().zip(&views).enumerate() {
        let width = view.px * SS;
        let pad = (tile - width) / 2;
        for (row, crown) in [crowns[0], crowns[2], crowns[1]].into_iter().enumerate() {
            for (i, z) in view
                .render(crown, Some(alpha), r.sampling == "mip0")
                .into_iter()
                .enumerate()
            {
                if z.is_finite() {
                    sheet.put_pixel(
                        (col * tile + pad + i % width) as u32,
                        (row * tile + pad + width - 1 - i / width) as u32,
                        Rgb([52, 88, 46]),
                    );
                }
            }
        }
    }
    image::imageops::resize(
        &sheet,
        sheet.width() * 4,
        sheet.height() * 4,
        image::imageops::FilterType::Nearest,
    )
    .save(path)?;
    Ok(())
}
