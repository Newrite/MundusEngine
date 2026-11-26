use glam::Vec3;
use meshopt::SimplifyOptions;
use mundus_world::hlod::forest_geometry::{ForestGeometryCoverage, ForestVisualQuality};
use mundus_world::{Bounds, MeshGeometry, MeshVertex};

use super::{Position, atlas, coverage, shade};

pub(in crate::mesh) struct OpaqueFarLods {
    positions: Vec<Position>,
    indices: Vec<u32>,
    source_vertices: usize,
    atlas: atlas::Projection,
    projection: coverage::Projection,
    reference: coverage::Footprints,
}

impl OpaqueFarLods {
    pub(in crate::mesh) fn new(
        source: &MeshGeometry,
        bounds: Bounds,
        texture_dimensions: [u32; 2],
    ) -> Option<Self> {
        let atlas = atlas::Projection::recognize(source, bounds, texture_dimensions)?;
        let keys: Vec<_> = source
            .vertices
            .iter()
            .map(|vertex| vertex.position.map(|p| if p == 0.0 { 0.0 } else { p }))
            .collect();
        let (count, remap) = meshopt::generate_vertex_remap(&keys, None);
        let mut positions = vec![Position(Vec3::ZERO); count];
        for (p, index) in keys.into_iter().zip(&remap) {
            positions[*index as usize] = Position(Vec3::from_array(p));
        }
        let indices = source.indices.iter().map(|&i| remap[i as usize]).collect();
        let projection = coverage::Projection::new(source);
        let reference = projection.measure(source, None);
        Some(Self {
            positions,
            indices,
            source_vertices: source.vertices.len(),
            atlas,
            projection,
            reference,
        })
    }

    pub(in crate::mesh) fn candidate(
        &self,
        distance: f64,
        quality: ForestVisualQuality,
        previous_indices: usize,
        tangents: bool,
    ) -> Option<(MeshGeometry, ForestGeometryCoverage)> {
        if distance <= 0.0 {
            return None;
        }
        let vertices: Vec<_> = self
            .positions
            .iter()
            .map(|p| MeshVertex {
                position: p.0.to_array(),
                ..Default::default()
            })
            .collect();
        let max_indices = previous_indices - (previous_indices / 20).max(3);
        let mut best = None::<(MeshGeometry, ForestGeometryCoverage)>;
        // Evaluate actual reductions because a constrained simplification can
        // stop above its target and neighboring targets may return the same mesh.
        let mut previous = Vec::new();
        for (percent, error) in [(35, 0.12), (45, 0.08), (55, 0.04), (72, 0.02)] {
            let target = (self.indices.len() / 3 * percent / 100).max(1) * 3;
            let indices = meshopt::simplify_decoder(
                &self.indices,
                &self.positions,
                target,
                error,
                SimplifyOptions::Prune,
                None,
            );
            if indices == previous
                || indices.is_empty()
                || indices.len() > max_indices
                || best
                    .as_ref()
                    .is_some_and(|(best, _)| indices.len() >= best.indices.len())
            {
                continue;
            }
            previous.clone_from(&indices);
            let geometry = MeshGeometry {
                vertices: vertices.clone(),
                indices,
                tangents: Vec::new(),
                skin: None,
            };
            let silhouette = self.projection.measure(&geometry, None);
            let measured = self.reference.compare(&silhouette);
            if measured.mean_iou < 0.8
                || measured.worst_iou < 0.55
                || measured.candidate_area > 1.05 * measured.reference_area
                || f64::from(
                    self.projection
                        .silhouette_error_m(&self.reference, &silhouette),
                ) * quality.focal_pixels
                    / distance
                    > quality.max_silhouette_pixels
            {
                continue;
            }
            let Ok(geometry) = shade(geometry, self.atlas, tangents) else {
                continue;
            };
            if geometry.vertices.len() > self.source_vertices {
                continue;
            }
            best = Some((
                geometry,
                ForestGeometryCoverage {
                    worst_iou_with_source_lod2: measured.worst_iou,
                    mean_iou_with_source_lod2: measured.mean_iou,
                    // Report the actual signed raster sample layout.
                    views: coverage::VIEWS,
                    pixels_per_axis: coverage::PIXELS,
                },
            ));
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use glam::DVec3;

    use super::super::{Grid, Sample};
    use super::*;

    #[test]
    fn far_artifact_reprojects_each_triangle_into_one_atlas_chart() {
        let mut geometry = MeshGeometry {
            vertices: Vec::new(),
            indices: Vec::new(),
            tangents: Vec::new(),
            skin: None,
        };
        for axis in 0..3 {
            for sign in [-1.0, 1.0] {
                let first = geometry.vertices.len() as u32;
                for y in 0..3 {
                    for x in 0..3 {
                        let mut position = [0.0; 3];
                        position[axis] = sign;
                        position[(axis + 1) % 3] = x as f32 - 1.0;
                        position[(axis + 2) % 3] = y as f32 - 1.0;
                        geometry.vertices.push(MeshVertex {
                            position,
                            ..Default::default()
                        });
                    }
                }
                for [a, b, c, d] in [[0, 1, 4, 3], [1, 2, 5, 4], [3, 4, 7, 6], [4, 5, 8, 7]] {
                    let patch = if sign > 0.0 {
                        [a, b, c, a, c, d]
                    } else {
                        [a, c, b, a, d, c]
                    };
                    geometry.indices.extend(patch.map(|i| first + i));
                }
            }
        }
        let atlas = atlas::Atlas::bake(&Grid {
            size: [2; 3],
            min: -DVec3::ONE,
            extent: DVec3::splat(2.0),
            samples: vec![
                Sample {
                    color: [0.1, 0.5, 0.2],
                    weight: 1.0
                };
                8
            ],
        });
        let mut source = shade(geometry, atlas.projection, true).unwrap();
        let bounds = Bounds {
            min: [-1.0; 3],
            max: [1.0; 3],
        };
        let dimensions = [atlas.image.width(), atlas.image.height()];
        let far = OpaqueFarLods::new(&source, bounds, dimensions).expect("derived axis atlas");
        let quality = ForestVisualQuality::default();
        assert!(
            far.candidate(0.5, quality, source.indices.len(), true)
                .is_none()
        );
        let (candidate, _) = far
            .candidate(3700.0, quality, source.indices.len(), true)
            .unwrap();
        assert!(candidate.indices.len() < source.indices.len());
        assert_eq!(candidate.tangents.len(), candidate.vertices.len());
        assert!(atlas::Projection::recognize(&candidate, bounds, dimensions).is_some());
        candidate.validate(&bounds).unwrap();
        source.vertices[0].uv[0] = 0.99;
        assert!(OpaqueFarLods::new(&source, bounds, dimensions).is_none());
    }
}
