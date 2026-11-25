use std::collections::BTreeSet;
use std::ops::Range;

use glam::{DQuat, DVec2, DVec3};
use mundus_vfs::Vfs;
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::{
    NodePacketBucket,
    tier::{NodeTierPayload, NodeTierPlan, NodeTierSlab},
};
use mundus_world::{BaseAlpha, Pose, TextureFormat, WorldError};

use super::{ForestCanopyDiagnostics, Recipe, invalid, io};

const CROWN_SAMPLE_STEPS: u32 = 8;
pub(super) const CROWN_SAMPLES_PER_TRIANGLE: u32 =
    CROWN_SAMPLE_STEPS * (CROWN_SAMPLE_STEPS + 1) / 2;
pub(super) type CornerKey = ([u64; 3], [u64; 2]);

pub(super) struct Donor {
    pub draw: u32,
    pub poses: Vec<Pose>,
    pub vertices: Vec<Vertex>,
    pub triangles: Vec<[usize; 3]>,
    pub alpha: Option<Alpha>,
    pub crown: Crown,
}

#[derive(Clone, Copy)]
pub(super) struct Vertex {
    pub position: DVec3,
    pub uv: DVec2,
}

#[derive(Clone, Copy)]
pub(super) struct Crown {
    pub center: DVec3,
    pub radii: DVec3,
}

pub(super) struct Alpha {
    width: usize,
    height: usize,
    cutoff: f64,
    bytes: Vec<u8>,
}

impl Alpha {
    pub(super) fn contains(&self, uv: DVec2) -> bool {
        let axis = |coord: f64, length: usize| {
            let texel = (coord * length as f64 - 0.5).clamp(0.0, (length - 1) as f64);
            let low = texel as usize;
            (low, (low + 1).min(length - 1), texel - low as f64)
        };
        let (left, right, x) = axis(uv.x, self.width);
        let (top, bottom, y) = axis(uv.y, self.height);
        let alpha = |column, row| f64::from(self.bytes[(row * self.width + column) * 4 + 3]);
        let top = alpha(left, top) * (1.0 - x) + alpha(right, top) * x;
        let bottom = alpha(left, bottom) * (1.0 - x) + alpha(right, bottom) * x;
        (top * (1.0 - y) + bottom * y) / 255.0 >= self.cutoff
    }
}

pub(super) fn transform(pose: Pose, anchor: DVec3) -> (DQuat, DVec3) {
    (
        DQuat::from_array(pose.rotation.map(f64::from)).normalize(),
        DVec3::from_array(pose.translation.map(f64::from)) - anchor,
    )
}

pub(super) fn load(
    vfs: &Vfs,
    plan: &NodeTierPlan,
    slabs: &[&NodeTierSlab],
    geometry: &ForestGeometry,
    recipe: &Recipe,
    diagnostics: &mut ForestCanopyDiagnostics,
    current: &impl Fn() -> bool,
) -> Result<Vec<Donor>, WorldError> {
    let mut donors = Vec::new();
    let mut read_bytes = recipe.donor_read_bytes.get();
    for (ordinal, draw) in plan.draws().iter().enumerate() {
        if !current() {
            return Ok(Vec::new());
        }
        let rows = draw
            .runs
            .iter()
            .map(|run| run.rows.len() as u64)
            .sum::<u64>();
        let tier_triangles = rows * u64::from(draw.binding.indices.get() / 3);
        diagnostics.tier_total_triangles += tier_triangles;
        let asset = geometry
            .assets()
            .iter()
            .find(|asset| {
                asset.mesh.id == draw.binding.mesh
                    && asset.source_material == draw.binding.material
                    && NodeTierPayload::from(asset.mesh_body.resource()) == draw.binding.mesh_body
            })
            .ok_or_else(|| invalid("canopy tier draw is missing its current geometry asset"))?;
        let BaseAlpha::Mask { cutoff } = asset.alpha else {
            continue;
        };

        let mut source = None;
        let mut poses = Vec::with_capacity(rows as usize);
        for run in &draw.runs {
            let packet = slabs[run.slab as usize].packet();
            let base = &packet.bases()[packet.members()[run.rows.start as usize].base as usize];
            let bucket = &packet.buckets()[base.bucket as usize];
            if !asset.matches_bucket(bucket) {
                return Err(invalid(
                    "canopy draw disagrees with the selected source donor",
                ));
            }
            source.get_or_insert(bucket);
            poses
                .extend_from_slice(&packet.poses()[run.rows.start as usize..run.rows.end as usize]);
        }
        let source = source.ok_or_else(|| invalid("canopy draw has no authenticated rows"))?;
        let alpha = read_alpha(vfs, source, cutoff, &mut read_bytes)?;
        let level = source.mesh_lod;
        let range = source
            .mesh
            .range(level)
            .ok_or_else(|| invalid("canopy source lacks its canonical tier"))?;
        let bytes = read_range(
            vfs,
            &source.mesh.key,
            range,
            source.mesh_body.len,
            &mut read_bytes,
        )?;
        let mesh = source.mesh.decode_lod(level, &bytes)?;
        let triangles_before_dedup = mesh.indices.len() / 3;
        let vertices = mesh
            .vertices
            .iter()
            .map(|v| Vertex {
                position: DVec3::from_array(v.position.map(f64::from)),
                uv: DVec2::from_array(v.uv.map(f64::from)),
            })
            .collect::<Vec<_>>();
        let mut seen: BTreeSet<[CornerKey; 3]> = BTreeSet::new();
        let triangles = mesh
            .indices
            .chunks_exact(3)
            .filter_map(|corners| {
                let corners = [
                    corners[0] as usize,
                    corners[1] as usize,
                    corners[2] as usize,
                ];
                let mut canonical = corners.map(|i| {
                    let v = &vertices[i];
                    (
                        v.position.to_array().map(f64::to_bits),
                        v.uv.to_array().map(f64::to_bits),
                    )
                });
                canonical.sort_unstable();
                seen.insert(canonical).then_some(corners)
            })
            .collect::<Vec<_>>();
        let Some(crown) = fit_crown(
            &vertices,
            &triangles,
            alpha.as_ref(),
            recipe.crown_radius_scale,
        ) else {
            return Ok(Vec::new());
        };
        diagnostics.source_poses += rows;
        diagnostics.source_alpha_triangles += rows * triangles_before_dedup as u64;
        diagnostics.tier_alpha_triangles += tier_triangles;
        donors.push(Donor {
            draw: u32::try_from(ordinal).map_err(|_| invalid("canopy draw index overflow"))?,
            poses,
            vertices,
            triangles,
            alpha,
            crown,
        });
    }
    Ok(donors)
}

fn fit_crown(
    vertices: &[Vertex],
    triangles: &[[usize; 3]],
    alpha: Option<&Alpha>,
    scale: f64,
) -> Option<Crown> {
    // Sample the silhouette through the actual cutoff in donor space. The fit
    // does not observe any of the regional held-out sun directions.
    let mut samples = Vec::new();
    for &face in triangles {
        let [a, b, c] = face.map(|corner| vertices[corner]);
        for row in 0..CROWN_SAMPLE_STEPS {
            for column in 0..(CROWN_SAMPLE_STEPS - row) {
                let u = (f64::from(row) + 0.25) / f64::from(CROWN_SAMPLE_STEPS);
                let v = (f64::from(column) + 0.25) / f64::from(CROWN_SAMPLE_STEPS);
                let uv = a.uv + u * (b.uv - a.uv) + v * (c.uv - a.uv);
                if alpha.is_none_or(|alpha| alpha.contains(uv)) {
                    samples.push(
                        a.position + u * (b.position - a.position) + v * (c.position - a.position),
                    );
                }
            }
        }
    }
    if samples.is_empty() {
        return None;
    }
    let mut center = [0.0; 3];
    let mut radii = [0.0; 3];
    for axis in 0..3 {
        samples.sort_unstable_by(|a, b| a[axis].total_cmp(&b[axis]));
        let trim = samples.len() / 50;
        let low = samples[trim][axis];
        let high = samples[samples.len() - trim - 1][axis];
        center[axis] = (low + high) * 0.5;
        radii[axis] = ((high - low) * scale * 0.5).max(0.05);
    }
    Some(Crown {
        center: DVec3::from_array(center),
        radii: DVec3::from_array(radii),
    })
}

fn read_alpha(
    vfs: &Vfs,
    bucket: &NodePacketBucket,
    cutoff: f32,
    remaining: &mut u64,
) -> Result<Option<Alpha>, WorldError> {
    let Some((texture, receipt)) = &bucket.texture else {
        return Ok(None);
    };
    let [width, height] = [texture.width as usize, texture.height as usize];
    let len = (width as u64)
        .checked_mul(height as u64)
        .and_then(|n| n.checked_mul(4));
    let len = len
        .filter(|_| width > 0 && height > 0 && texture.format == TextureFormat::BaseColorSrgb)
        .ok_or_else(|| invalid("canopy source alpha texture has an unsupported layout"))?;
    let bytes = read_range(vfs, &texture.key, 0..len, receipt.len, remaining)?;
    Ok(Some(Alpha {
        width,
        height,
        cutoff: f64::from(cutoff),
        bytes,
    }))
}

fn read_range(
    vfs: &Vfs,
    key: &str,
    range: Range<u64>,
    len: u64,
    remaining: &mut u64,
) -> Result<Vec<u8>, WorldError> {
    let charge = Vfs::range_read_bound(range.clone(), len)
        .ok_or_else(|| invalid("canopy donor range exceeds its authenticated body"))?;
    if charge > *remaining {
        return Err(WorldError::ReadGrant {
            key: key.into(),
            required_bytes: charge,
            available_bytes: *remaining,
        });
    }
    let read = vfs
        .read_range_exact_measured(key, range, len)
        .map_err(|error| io(key, error))?;
    *remaining -= charge;
    Ok(read.bytes)
}
