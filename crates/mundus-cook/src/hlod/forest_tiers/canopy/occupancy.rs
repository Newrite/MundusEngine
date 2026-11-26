use std::collections::{BTreeMap, BTreeSet, HashMap};

use glam::DVec3;
use mundus_world::WorldError;
use mundus_world::hlod::forest_canopy::ForestCanopyMeshData;

use super::donors::{Donor, transform};
use super::{ForestCanopyDiagnostics, Recipe, invalid};

type Cell = [i32; 3];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Representation {
    CrownVolumes,
    HeightIntervals,
    SparseVoxels,
    FineSparseVoxels,
}

pub(super) struct Candidate {
    pub(super) representation: Representation,
    pub(super) occupied_cells: usize,
    pub(super) mesh: ForestCanopyMeshData,
}

pub(super) fn build(
    donors: &[Donor],
    anchor: DVec3,
    recipe: &Recipe,
    diagnostics: &mut ForestCanopyDiagnostics,
    current: &impl Fn() -> bool,
) -> Result<Vec<Candidate>, WorldError> {
    let spacing = DVec3::from_array(recipe.cell_meters);
    let max_triangles = recipe.mesh_triangle_limit(diagnostics.covered_tier_triangles);
    let mut candidates = Vec::with_capacity(4);
    let mut add = |representation, spacing, cells: &BTreeSet<Cell>| {
        if let Some(mesh) = surface(
            cells,
            spacing,
            recipe.max_mesh_bytes.get(),
            max_triangles,
            current,
        ) {
            candidates.push(Candidate {
                representation,
                occupied_cells: cells.len(),
                mesh,
            });
        }
    };
    if let Some(cells) = crowns(donors, anchor, spacing, recipe, current)? {
        add(Representation::CrownVolumes, spacing, &cells);
    }
    if let Some(mut cells) = sampled(donors, anchor, spacing, recipe, current)? {
        add(Representation::SparseVoxels, spacing, &cells);
        if close_vertical_gaps(&mut cells, recipe.max_cells.get()) {
            add(Representation::HeightIntervals, spacing, &cells);
        }
    }
    let fine = spacing * recipe.fine_cell_scale;
    if let Some(cells) = sampled(donors, anchor, fine, recipe, current)? {
        add(Representation::FineSparseVoxels, fine, &cells);
    }
    candidates.sort_by_key(|candidate| candidate.mesh.indices.len());
    Ok(candidates)
}

fn sampled(
    donors: &[Donor],
    anchor: DVec3,
    spacing: DVec3,
    recipe: &Recipe,
    current: &impl Fn() -> bool,
) -> Result<Option<BTreeSet<Cell>>, WorldError> {
    let mut cells = BTreeSet::new();
    let mut tests = recipe.max_cell_tests.get();
    for donor in donors {
        for &pose in &donor.poses {
            let Some(remaining) = tests.checked_sub(donor.samples.len() as u64) else {
                return Ok(None);
            };
            tests = remaining;
            if !current() {
                return Ok(None);
            }
            let (rotation, translation) = transform(pose, anchor);
            for &sample in &donor.samples {
                let grid = cell((translation + rotation * sample) / spacing)?;
                cells.insert(grid);
                if cells.len() > recipe.max_cells.get() {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(cells))
}

// A paired heightfield can remove two internal surfaces across a short vertical
// discontinuity. Empty columns and larger separations stay disconnected.
fn close_vertical_gaps(cells: &mut BTreeSet<Cell>, max_cells: usize) -> bool {
    let mut gaps = Vec::new();
    for &[x, y, z] in cells.iter() {
        if cells.contains(&[x, y + 2, z]) && !cells.contains(&[x, y + 1, z]) {
            if gaps.len() + cells.len() == max_cells {
                return false;
            }
            gaps.push([x, y + 1, z]);
        }
    }
    let changed = !gaps.is_empty();
    cells.extend(gaps);
    changed
}

fn crowns(
    donors: &[Donor],
    anchor: DVec3,
    spacing: DVec3,
    recipe: &Recipe,
    current: &impl Fn() -> bool,
) -> Result<Option<BTreeSet<Cell>>, WorldError> {
    let mut cells = BTreeSet::new();
    let max_cells = recipe.max_cells.get();
    let mut tests = recipe.max_cell_tests.get();
    for donor in donors {
        for pose in &donor.poses {
            if !current() {
                return Ok(None);
            }
            let (rotation, translation) = transform(*pose, anchor);
            let center = translation + rotation * donor.crown.center;
            let radii = donor.crown.radii;
            let extent_squared = (rotation * (DVec3::X * radii.x)).powf(2.0)
                + (rotation * (DVec3::Y * radii.y)).powf(2.0)
                + (rotation * (DVec3::Z * radii.z)).powf(2.0);
            let extent = extent_squared.sqrt();
            let min = cell((center - extent) / spacing)?;
            let max = cell((center + extent) / spacing)?;
            let count = (0..3).try_fold(1u64, |count, axis| {
                count.checked_mul((i64::from(max[axis]) - i64::from(min[axis]) + 1) as u64)
            });
            let Some(remaining) = count.and_then(|count| tests.checked_sub(count)) else {
                return Ok(None);
            };
            tests = remaining;
            let inverse = rotation.conjugate();
            let mut represented = false;
            for x in min[0]..=max[0] {
                for y in min[1]..=max[1] {
                    for z in min[2]..=max[2] {
                        let grid = [x, y, z];
                        let point = (DVec3::from_array(grid.map(f64::from)) + 0.5) * spacing;
                        let relative = inverse * (point - center) / radii;
                        if relative.length_squared() <= 1.0 {
                            represented = true;
                            cells.insert(grid);
                            if cells.len() > max_cells {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
            if !represented {
                cells.insert(cell(center / spacing)?);
                if cells.len() > max_cells {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(cells))
}

fn cell(value: DVec3) -> Result<Cell, WorldError> {
    if !value.is_finite() || value.abs().max_element() >= f64::from(i32::MAX - 2) {
        return Err(invalid(
            "canopy occupancy lies outside its local coordinate lattice",
        ));
    }
    Ok(value.floor().to_array().map(|axis| axis as i32))
}

fn surface(
    cells: &BTreeSet<Cell>,
    spacing: DVec3,
    max_bytes: u64,
    max_triangles: u64,
    current: &impl Fn() -> bool,
) -> Option<ForestCanopyMeshData> {
    let mut mesh = Surface {
        vertices: HashMap::new(),
        positions: Vec::new(),
        indices: Vec::new(),
        spacing,
        max_bytes,
        max_triangles,
    };
    // Visit one orientation at a time. Each sparse face layer contains only
    // occupied cells that actually face an empty neighbour.
    for axis in 0..3 {
        let u = (axis + 1) % 3;
        let v = (axis + 2) % 3;
        for side in [-1, 1] {
            if !current() {
                return None;
            }
            let mut layers = BTreeMap::<i32, BTreeSet<[i32; 2]>>::new();
            for &occupied in cells {
                let mut adjacent = occupied;
                adjacent[axis] += side;
                if !cells.contains(&adjacent) {
                    let plane = occupied[axis] + i32::from(side > 0);
                    layers
                        .entry(plane)
                        .or_default()
                        .insert([occupied[u], occupied[v]]);
                }
            }
            for (plane, mut faces) in layers {
                if !current() {
                    return None;
                }
                while let Some([start_u, start_v]) = faces.pop_first() {
                    // Merge a solid rectangle, preserving all empty cells and
                    // reducing co-planar internal edges only.
                    let mut end_v = start_v + 1;
                    while faces.remove(&[start_u, end_v]) {
                        end_v += 1;
                    }
                    let mut end_u = start_u + 1;
                    while (start_v..end_v).all(|v| faces.contains(&[end_u, v])) {
                        for v in start_v..end_v {
                            faces.remove(&[end_u, v]);
                        }
                        end_u += 1;
                    }
                    let corners = [
                        [start_u, start_v],
                        [end_u, start_v],
                        [end_u, end_v],
                        [start_u, end_v],
                    ]
                    .map(|[first, second]| {
                        let mut point = [0; 3];
                        point[axis] = plane;
                        point[u] = first;
                        point[v] = second;
                        point
                    });
                    mesh.push(corners, side > 0)?;
                }
            }
        }
    }
    (!mesh.indices.is_empty()).then_some(ForestCanopyMeshData {
        positions: mesh.positions,
        indices: mesh.indices,
    })
}

struct Surface {
    vertices: HashMap<Cell, u32>,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    spacing: DVec3,
    max_bytes: u64,
    max_triangles: u64,
}

impl Surface {
    fn push(&mut self, corners: [Cell; 4], positive: bool) -> Option<()> {
        if self.indices.len() as u64 / 3 + 2 > self.max_triangles {
            return None;
        }
        let mut face = [0; 4];
        for (index, corner) in face.iter_mut().zip(corners) {
            let count = u32::try_from(self.positions.len()).ok()?;
            *index = *self.vertices.entry(corner).or_insert_with(|| {
                self.positions.push(
                    (DVec3::from_array(corner.map(f64::from)) * self.spacing)
                        .as_vec3()
                        .to_array(),
                );
                count
            });
        }
        let [a, b, c, d] = face;
        let indices = if positive {
            [a, b, c, a, c, d]
        } else {
            [a, c, b, a, d, c]
        };
        self.indices.extend(indices);
        let bytes = self.positions.len() as u64 * 12 + self.indices.len() as u64 * 4;
        (bytes <= self.max_bytes).then_some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_cells_merge_and_detached_cells_leave_the_gap_open() {
        let cells = BTreeSet::from([[0, 0, 0], [1, 0, 0], [4, 0, 0]]);
        let mesh = surface(&cells, DVec3::ONE, 1 << 20, 24, &|| true).unwrap();
        assert_eq!(mesh.indices.len() / 3, 24);
        assert_eq!(mesh.positions.len(), 16);
        for face in mesh.indices.chunks_exact(3) {
            let corners = [face[0], face[1], face[2]].map(|i| mesh.positions[i as usize]);
            assert!(corners.iter().all(|p| p[0] <= 2.0) || corners.iter().all(|p| p[0] >= 4.0));
        }
        assert!(surface(&cells, DVec3::ONE, 1 << 20, 23, &|| true).is_none());
    }

    #[test]
    fn height_intervals_join_small_vertical_gaps_only() {
        let holes = BTreeSet::from([[0, 0, 0], [0, 2, 0], [0, 5, 0], [2, 1, 0]]);
        let mut cells = holes.clone();
        assert!(!close_vertical_gaps(&mut cells, holes.len()));
        assert_eq!(cells, holes);
        assert!(close_vertical_gaps(&mut cells, holes.len() + 1));
        assert_eq!(
            cells.difference(&holes).copied().collect::<Vec<_>>(),
            [[0, 1, 0]]
        );
        assert!(!close_vertical_gaps(&mut cells, holes.len() + 1));
    }
}
