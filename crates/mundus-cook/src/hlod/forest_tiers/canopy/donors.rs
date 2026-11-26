use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use glam::{DQuat, DVec2, DVec3};
use mundus_vfs::Vfs;
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::{
    NodePacketBucket,
    tier::{NodeTierPayload, NodeTierPlan, NodeTierSlab},
};
use mundus_world::{BaseAlpha, Pose, TextureFormat, WorldError};

use crate::mesh::FoliageTexture;

use super::{ForestCanopyDiagnostics, Recipe, invalid, io};

pub(super) type CornerKey = ([u64; 3], [u64; 2]);

pub(super) struct Donor {
    pub draw: u32,
    pub poses: Vec<Pose>,
    pub vertices: Vec<Vertex>,
    pub triangles: Vec<[usize; 3]>,
    pub alpha: Option<Alpha>,
    pub samples: Vec<DVec3>,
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
    width: u32,
    height: u32,
    cutoff: f64,
    bytes: Vec<u8>,
}

impl Alpha {
    pub(super) fn contains(&self, uv: DVec2) -> bool {
        FoliageTexture {
            width: self.width,
            height: self.height,
            rgba: &self.bytes,
        }
        .visible(uv, self.cutoff)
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
    let mut sample_work = recipe.max_cell_tests.get();
    let sample_spacing = recipe.sample_cell_meters();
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
        if matches!(asset.alpha, BaseAlpha::Blend { .. }) {
            continue;
        }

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
        let alpha = match asset.alpha {
            BaseAlpha::Mask { cutoff } => read_alpha(vfs, source, cutoff, &mut read_bytes)?,
            _ => None,
        };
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
                        alpha
                            .as_ref()
                            .map_or([0; 2], |_| v.uv.to_array().map(f64::to_bits)),
                    )
                });
                canonical.sort_unstable();
                seen.insert(canonical).then_some(corners)
            })
            .collect::<Vec<_>>();
        let Some(mut samples) = sample_surface(
            &vertices,
            &triangles,
            alpha.as_ref(),
            sample_spacing,
            &mut sample_work,
        ) else {
            return Ok(Vec::new());
        };
        if samples.is_empty() {
            continue;
        }
        let crown = fit_crown(&mut samples, recipe.crown_radius_scale);
        diagnostics.source_poses += rows;
        diagnostics.source_triangles += rows * triangles_before_dedup as u64;
        if alpha.is_some() {
            diagnostics.source_alpha_triangles += rows * triangles_before_dedup as u64;
        }
        diagnostics.covered_tier_triangles += tier_triangles;
        donors.push(Donor {
            draw: u32::try_from(ordinal).map_err(|_| invalid("canopy draw index overflow"))?,
            poses,
            vertices,
            triangles,
            alpha,
            samples,
            crown,
        });
    }
    Ok(donors)
}

fn sample_surface(
    vertices: &[Vertex],
    triangles: &[[usize; 3]],
    alpha: Option<&Alpha>,
    spacing: f64,
    work: &mut u64,
) -> Option<Vec<DVec3>> {
    // Keep one representative per subcell before transforming instances. The
    // grid bounds retained work even for overlapping leaves and tessellated wood.
    let mut samples = BTreeMap::<[i32; 3], (DVec3, u64)>::new();
    for &face in triangles {
        let [a, b, c] = face.map(|corner| vertices[corner]);
        let edge_u = b.position - a.position;
        let edge_v = c.position - a.position;
        let edge = edge_u
            .length()
            .max(edge_v.length())
            .max((edge_u - edge_v).length());
        let steps = (edge / spacing)
            .ceil()
            .max(if alpha.is_some() { 8. } else { 1. });
        if !steps.is_finite() || steps > f64::from(u32::MAX) {
            return None;
        }
        let steps = steps as u32;
        let tests = u64::from(steps) * (u64::from(steps) + 1) / 2;
        *work = work.checked_sub(tests)?;
        for row in 0..steps {
            for column in 0..(steps - row) {
                let u = (f64::from(row) + 0.33) / f64::from(steps);
                let v = (f64::from(column) + 0.33) / f64::from(steps);
                let uv = a.uv + u * (b.uv - a.uv) + v * (c.uv - a.uv);
                if alpha.is_none_or(|alpha| alpha.contains(uv)) {
                    let point = a.position + u * edge_u + v * edge_v;
                    let key = (point / spacing).floor();
                    if key.abs().max_element() >= f64::from(i32::MAX - 1) {
                        return None;
                    }
                    let (sum, count) = samples
                        .entry(key.to_array().map(|axis| axis as i32))
                        .or_default();
                    *sum += point;
                    *count += 1;
                }
            }
        }
    }
    Some(
        samples
            .into_values()
            .map(|(sum, count)| sum / count as f64)
            .collect(),
    )
}

fn fit_crown(samples: &mut [DVec3], scale: f64) -> Crown {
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
    Crown {
        center: DVec3::from_array(center),
        radii: DVec3::from_array(radii),
    }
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
    let [width, height] = [texture.width, texture.height];
    let len = u64::from(width)
        .checked_mul(u64::from(height))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_samples_follow_source_alpha() {
        let vertices = [DVec3::ZERO, DVec3::X, DVec3::Y].map(|position| Vertex {
            position,
            uv: position.truncate(),
        });
        let [below, above] = [127, 128].map(|opacity| Alpha {
            width: 1,
            height: 1,
            cutoff: 0.5,
            bytes: vec![0, 0, 0, opacity],
        });
        let triangles = [[0, 1, 2]];
        let sample = |alpha| {
            let mut work = 1024;
            sample_surface(&vertices, &triangles, alpha, 0.25, &mut work).unwrap()
        };
        assert!(!sample(None).is_empty());
        assert!(sample(Some(&below)).is_empty());
        assert!(!sample(Some(&above)).is_empty());
    }
}
