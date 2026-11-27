//! Reconstruct opaque regional geometry from a sparse field of effective donor shapes.

use std::collections::HashMap;

use glam::{DQuat, DVec3, Vec3};

use crate::{Bounds, MeshGeometry, MeshVertex, Pose, WorldError, invalid};

use super::super::{HlodLevel, HlodNode};

type Cell = [i32; 3];

/// Changes to the reconstruction rule participate in derived-product identity.
pub const VISUAL_FOREST_GEOMETRY_VERSION: u32 = 1;

// Conservative allowance for the sparse density map, ordered samples, dual
// vertex map, and output mesh while all are alive. Neighbouring samples share
// vertices, so dense regions normally use considerably less.
const SAMPLE_BYTES: u64 = 1536;
const ISO: f32 = 0.32;
const CORNERS: [Cell; 8] = [
    [0, 0, 0],
    [1, 0, 0],
    [0, 1, 0],
    [1, 1, 0],
    [0, 0, 1],
    [1, 0, 1],
    [0, 1, 1],
    [1, 1, 1],
];

pub struct VisualForestDonor<'a> {
    pub mesh: &'a MeshGeometry,
    /// Representative linear albedo of the effective far surface.
    pub color: [f32; 3],
    pub poses: &'a [Pose],
}

pub struct VisualForestMesh {
    pub origin: [f32; 3],
    pub geometry: MeshGeometry,
    pub bounds: Bounds,
    pub color: [f32; 3],
}

/// A scheduling estimate before opening geometry. Construction enforces the
/// actual sparse-workspace grant independently of this estimate.
pub fn visual_forest_working_bytes(node: HlodNode, rows: u64) -> u64 {
    let samples_per_row = match node.level() {
        HlodLevel::Cell128 | HlodLevel::Cell256 => 16,
        HlodLevel::Cell512 => 8,
        HlodLevel::Cell1024 => 4,
    };
    rows.saturating_mul(samples_per_row)
        .saturating_mul(SAMPLE_BYTES)
}

/// The close per-tree tier remains available. Coarser levels increase the
/// world-space sampling pitch with the intended viewing distance.
pub fn visual_forest_spacing(level: HlodLevel) -> f64 {
    match level {
        HlodLevel::Cell128 | HlodLevel::Cell256 => 4.0,
        HlodLevel::Cell512 => 8.0,
        HlodLevel::Cell1024 => 12.0,
    }
}

pub fn build_visual_forest(
    node: HlodNode,
    donors: &[VisualForestDonor<'_>],
    working_bytes: u64,
    current: impl Fn() -> bool,
) -> Result<Option<VisualForestMesh>, WorldError> {
    build_with_spacing(
        node,
        donors,
        visual_forest_spacing(node.level()),
        working_bytes,
        current,
    )
}

fn build_with_spacing(
    node: HlodNode,
    donors: &[VisualForestDonor<'_>],
    spacing: f64,
    working_bytes: u64,
    current: impl Fn() -> bool,
) -> Result<Option<VisualForestMesh>, WorldError> {
    let width = f64::from(node.level().width_meters());
    let [x, z] = node.xz().map(|coordinate| coordinate as f64 * width);
    let min_y = donors
        .iter()
        .flat_map(|donor| donor.poses)
        .map(|pose| pose.translation[1]);
    let Some(min_y) = min_y.min_by(f32::total_cmp) else {
        return Ok(None);
    };
    // Use one lattice in world space. Moving a tree across a home-region
    // boundary does not give it a differently phased reconstruction.
    let origin = (DVec3::new(x, f64::from(min_y), z) / spacing).floor() * spacing;
    let origin = origin.as_vec3();
    if !origin.is_finite() {
        return Err(invalid("visual forest origin exceeds world coordinates"));
    }

    let mut field = Density {
        values: HashMap::new(),
        sample_grant: working_bytes / SAMPLE_BYTES,
    };
    let mut color = DVec3::ZERO;
    let mut area = 0.0;
    let mut source_indices = 0usize;
    for donor in donors.iter().filter(|donor| !donor.poses.is_empty()) {
        if !donor
            .color
            .into_iter()
            .all(|channel| (0.0..=1.0).contains(&channel))
        {
            return Err(invalid(
                "visual forest donor albedo must be finite and normalized",
            ));
        }
        let shape = Shape::from_mesh(donor.mesh)?;
        let weight = shape.radii.x * shape.radii.z * donor.poses.len() as f64;
        area += weight;
        color += DVec3::from_array(donor.color.map(f64::from)) * weight;
        source_indices = source_indices
            .saturating_add(donor.mesh.indices.len().saturating_mul(donor.poses.len()));
        for pose in donor.poses {
            if !current() {
                return Ok(None);
            }
            field.stamp(shape, *pose, origin.as_dvec3(), spacing, &current)?;
        }
    }
    let Some((geometry, bounds)) =
        surface(&field.values, spacing as f32, source_indices, &current)?
    else {
        return Ok(None);
    };
    Ok(Some(VisualForestMesh {
        origin: origin.to_array(),
        geometry,
        bounds,
        color: (color / area).as_vec3().to_array(),
    }))
}

#[derive(Clone, Copy)]
struct Shape {
    center: DVec3,
    radii: DVec3,
}

impl Shape {
    fn from_mesh(mesh: &MeshGeometry) -> Result<Self, WorldError> {
        let (min, max) = mesh.vertices.iter().fold(
            (DVec3::splat(f64::INFINITY), DVec3::splat(f64::NEG_INFINITY)),
            |(min, max), vertex| {
                let point = DVec3::from_array(vertex.position.map(f64::from));
                (min.min(point), max.max(point))
            },
        );
        if !min.is_finite() || !max.is_finite() || mesh.skin.is_some() {
            return Err(invalid(
                "visual forest donor must be nonempty rigid geometry",
            ));
        }
        Ok(Self {
            center: (min + max) * 0.5,
            radii: ((max - min) * 0.5).max(DVec3::splat(0.01)),
        })
    }
}

struct Density {
    values: HashMap<Cell, f32>,
    sample_grant: u64,
}

impl Density {
    fn stamp(
        &mut self,
        shape: Shape,
        pose: Pose,
        origin: DVec3,
        spacing: f64,
        current: &impl Fn() -> bool,
    ) -> Result<(), WorldError> {
        if !pose.is_valid() {
            return Err(invalid("invalid visual forest placement pose"));
        }
        let rotation = DQuat::from_array(pose.rotation.map(f64::from)).normalize();
        let translation = DVec3::from_array(pose.translation.map(f64::from)) - origin;
        let center = (translation + rotation * shape.center) / spacing;
        let radii = shape.radii / spacing;

        // Subpixel stems add little to a distant canopy. A low-density tip
        // still represents a standalone pole or leafless tree.
        if radii.x.max(radii.z) < 0.25 && radii.y > radii.x.max(radii.z) * 3.0 {
            let tip = center + rotation * (DVec3::Y * radii.y * 0.6);
            return self.put(grid(tip.round())?, ISO + 0.06);
        }

        let extent = ((rotation * (DVec3::X * radii.x)).powf(2.0)
            + (rotation * (DVec3::Y * radii.y)).powf(2.0)
            + (rotation * (DVec3::Z * radii.z)).powf(2.0))
        .sqrt();
        let min = grid((center - extent).ceil())?;
        let max = grid((center + extent).floor())?;
        let candidate_samples = (0..3).fold(1u64, |volume, axis| {
            volume.saturating_mul((i64::from(max[axis]) - i64::from(min[axis]) + 1).max(0) as u64)
        });
        // An unusual donor can cover a vast lattice AABB even if its true
        // support is thin and rotated. Keep that work within the same
        // admission envelope as the field; the fine tier can still draw it.
        if candidate_samples > self.sample_grant.saturating_mul(64) {
            return Err(sparse_grant_error(
                self.sample_grant,
                candidate_samples.div_ceil(64),
            ));
        }
        let inverse = rotation.conjugate();
        let mut represented = false;
        for x in min[0]..=max[0] {
            if !current() {
                return Ok(());
            }
            for y in min[1]..=max[1] {
                for z in min[2]..=max[2] {
                    let point = DVec3::new(f64::from(x), f64::from(y), f64::from(z));
                    let relative = inverse * (point - center) / radii;
                    let value = (1.0 - relative.length_squared()) as f32;
                    if value > ISO {
                        self.put([x, y, z], value)?;
                        represented = true;
                    }
                }
            }
        }
        if !represented {
            // Preserve a small, isolated stand even when its support fits
            // between lattice samples. Larger crowns make larger lobes.
            let strength = (radii.x.max(radii.z) as f32 * 0.5).clamp(0.06, 0.33);
            self.put(grid(center.round())?, ISO + strength)?;
        }
        Ok(())
    }

    fn put(&mut self, cell: Cell, value: f32) -> Result<(), WorldError> {
        let len = self.values.len() as u64;
        match self.values.entry(cell) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                *entry.get_mut() = value.max(*entry.get());
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                if len >= self.sample_grant {
                    return Err(sparse_grant_error(self.sample_grant, len + 1));
                }
                entry.insert(value);
            }
        }
        Ok(())
    }
}

fn sparse_grant_error(available: u64, required: u64) -> WorldError {
    WorldError::ReadGrant {
        key: "visual forest sparse field workspace".to_owned(),
        required_bytes: required.saturating_mul(SAMPLE_BYTES),
        available_bytes: available.saturating_mul(SAMPLE_BYTES),
    }
}

fn grid(point: DVec3) -> Result<Cell, WorldError> {
    if !point.is_finite() || point.abs().max_element() >= f64::from(i32::MAX - 2) {
        return Err(invalid("visual forest support exceeds its local lattice"));
    }
    Ok(point.to_array().map(|axis| axis as i32))
}

fn surface(
    field: &HashMap<Cell, f32>,
    spacing: f32,
    source_indices: usize,
    current: &impl Fn() -> bool,
) -> Result<Option<(MeshGeometry, Bounds)>, WorldError> {
    let mut samples: Vec<_> = field.keys().copied().collect();
    samples.sort_unstable();
    let mut surface = Surface {
        field,
        vertices: HashMap::new(),
        points: Vec::new(),
        indices: Vec::new(),
    };
    for sample in samples {
        if !current() {
            return Ok(None);
        }
        for axis in 0..3 {
            let u = (axis + 1) % 3;
            let v = (axis + 2) % 3;
            for step in [-1, 1] {
                let mut adjacent = sample;
                adjacent[axis] += step;
                if field.contains_key(&adjacent) {
                    continue;
                }
                let mut start = sample;
                start[axis] += step.min(0);
                let mut side_u = start;
                let mut side_v = start;
                side_u[u] -= 1;
                side_v[v] -= 1;
                let mut diagonal = side_u;
                diagonal[v] -= 1;
                let [a, b, c, d] = [start, side_u, diagonal, side_v];
                let face = if step > 0 { [a, b, c, d] } else { [a, d, c, b] };
                surface.quad(face)?;
                if surface.indices.len() >= source_indices {
                    return Ok(None);
                }
            }
        }
    }
    if surface.indices.is_empty() {
        return Ok(None);
    }
    Ok(Some(surface.finish(spacing)))
}

struct Surface<'a> {
    field: &'a HashMap<Cell, f32>,
    vertices: HashMap<Cell, u32>,
    points: Vec<(Vec3, Vec3)>,
    indices: Vec<u32>,
}

impl Surface<'_> {
    fn quad(&mut self, face: [Cell; 4]) -> Result<(), WorldError> {
        let mut indices = [0; 4];
        for (index, cell) in indices.iter_mut().zip(face) {
            *index = match self.vertices.entry(cell) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let index = u32::try_from(self.points.len())
                        .map_err(|_| invalid("visual forest vertex count exceeds mesh format"))?;
                    self.points.push((dual_point(cell, self.field), Vec3::ZERO));
                    *entry.insert(index)
                }
            };
        }
        let [a, b, c, d] = indices;
        self.triangle([a, b, c]);
        self.triangle([a, c, d]);
        Ok(())
    }

    fn triangle(&mut self, indices: [u32; 3]) {
        let [a, b, c] = indices.map(|index| self.points[index as usize].0);
        let normal = (b - a).cross(c - a);
        if normal.length_squared() == 0.0 {
            return;
        }
        self.indices.extend(indices);
        for index in indices {
            self.points[index as usize].1 += normal;
        }
    }

    fn finish(self, spacing: f32) -> (MeshGeometry, Bounds) {
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        let vertices = self
            .points
            .into_iter()
            .map(|(point, normal)| {
                let position = point * spacing;
                min = min.min(position);
                max = max.max(position);
                MeshVertex {
                    position: position.to_array(),
                    normal: normal.try_normalize().unwrap_or(Vec3::Y).to_array(),
                    uv: [0.0; 2],
                }
            })
            .collect();
        (
            MeshGeometry {
                vertices,
                indices: self.indices,
                tangents: Vec::new(),
                skin: None,
            },
            Bounds {
                min: min.to_array(),
                max: max.to_array(),
            },
        )
    }
}

// Dual vertex at the average of the interpolated crossings in this cube.
// One indexed quad spans each sign-changing lattice edge, leaving empty
// ground neither bridged with long triangles nor filled by a region hull.
fn dual_point(cell: Cell, field: &HashMap<Cell, f32>) -> Vec3 {
    let values = CORNERS.map(|corner| {
        let point = std::array::from_fn(|axis| cell[axis] + corner[axis]);
        field.get(&point).copied().unwrap_or_default()
    });
    let mut sum = Vec3::ZERO;
    let mut crossings = 0;
    for (index, corner) in CORNERS.into_iter().enumerate() {
        let a = values[index];
        for axis in 0..3 {
            if corner[axis] != 0 {
                continue;
            }
            let b = values[index | (1 << axis)];
            if (a > ISO) != (b > ISO) {
                let mut edge = Vec3::from_array(corner.map(|value| value as f32));
                edge[axis] = (ISO - a) / (b - a);
                sum += edge;
                crossings += 1;
            }
        }
    }
    Vec3::from_array(cell.map(|axis| axis as f32)) + sum / crossings as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn donor_mesh(min: Vec3, max: Vec3) -> MeshGeometry {
        MeshGeometry {
            vertices: CORNERS
                .into_iter()
                .map(|corner| MeshVertex {
                    position: std::array::from_fn(|axis| {
                        if corner[axis] == 0 {
                            min[axis]
                        } else {
                            max[axis]
                        }
                    }),
                    normal: Vec3::Y.to_array(),
                    uv: [0.; 2],
                })
                .collect(),
            // Repeated faces simulate a costly donor without coupling the
            // test to tessellation. Construction samples the donor's shape.
            indices: [0, 1, 2, 2, 1, 3].repeat(384),
            tangents: Vec::new(),
            skin: None,
        }
    }

    #[test]
    fn sloped_stands_keep_a_major_clearing_and_stable_mesh_order() {
        let node = HlodNode::new(HlodLevel::Cell512, [-1, 0]).unwrap();
        let donor = donor_mesh(Vec3::new(-5., 3., -5.), Vec3::new(5., 15., 5.));
        let poses = [
            Pose {
                translation: [-490., 53., 20.],
                ..Pose::IDENTITY
            },
            Pose {
                translation: [-486., 54., 22.],
                ..Pose::IDENTITY
            },
            Pose {
                translation: [-385., 91., 20.],
                ..Pose::IDENTITY
            },
        ];
        let build = |poses| {
            build_visual_forest(
                node,
                &[VisualForestDonor {
                    mesh: &donor,
                    color: [0.1, 0.2, 0.05],
                    poses,
                }],
                2 << 20,
                || true,
            )
            .unwrap()
            .unwrap()
        };
        let output = build(&poses);
        output.geometry.validate(&output.bounds).unwrap();
        let reverse = [poses[2], poses[1], poses[0]];
        assert_eq!(output.geometry, build(&reverse).geometry);
        assert_eq!(output.color, [0.1, 0.2, 0.05]);
        assert!(output.geometry.indices.len() < donor.indices.len() / 4);
        let world = |index| {
            let point = output.geometry.vertices[index as usize].position;
            std::array::from_fn::<_, 3, _>(|axis| point[axis] + output.origin[axis])
        };
        assert!(
            output
                .geometry
                .indices
                .iter()
                .any(|&i| world(i)[0] < -475.0 && world(i)[1] < 80.0)
        );
        assert!(
            output
                .geometry
                .indices
                .iter()
                .any(|&i| world(i)[0] > -400.0 && world(i)[1] > 90.0)
        );
        assert!(output.geometry.indices.chunks_exact(3).all(|tri| {
            tri.iter().all(|&i| world(i)[0] < -475.0) || tri.iter().all(|&i| world(i)[0] > -400.0)
        }));
    }

    #[test]
    fn missing_workspace_or_cancelled_request_cannot_publish_partial_geometry() {
        let node = HlodNode::new(HlodLevel::Cell256, [0; 2]).unwrap();
        let mesh = donor_mesh(Vec3::splat(-5.0), Vec3::splat(5.0));
        let donors = [VisualForestDonor {
            mesh: &mesh,
            color: [0.2; 3],
            poses: &[Pose::IDENTITY],
        }];
        assert!(matches!(
            build_visual_forest(node, &donors, 0, || true),
            Err(WorldError::ReadGrant { .. })
        ));
        assert!(
            build_visual_forest(node, &donors, 1 << 20, || false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn adjacent_field_samples_remove_internal_faces_and_wind_outward() {
        let field = HashMap::from([([0, 0, 0], 1.0), ([1, 0, 0], 1.0)]);
        let (mesh, bounds) = surface(&field, 1.0, usize::MAX, &|| true).unwrap().unwrap();
        assert_eq!(mesh.indices.len() / 3, 20);
        mesh.validate(&bounds).unwrap();
        for face in mesh.indices.chunks_exact(3) {
            let [a, b, c] = std::array::from_fn(|index| {
                Vec3::from_array(mesh.vertices[face[index] as usize].position)
            });
            let normal = (b - a).cross(c - a);
            assert!(normal.dot((a + b + c) / 3.0 - Vec3::new(0.5, 0., 0.)) > 0.0);
        }
    }
}
