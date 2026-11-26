//! An optional opaque alternate, verified against the exact welded source.

use glam::DVec3;
use meshopt::{SimplifyOptions, VertexDataAdapter};
use mundus_world::{Bounds, MeshGeometry, MeshVertex, shadow_geometry::GeneratedShadowTier};

use super::CompileError;

mod surface;

// The cooker certifies at most this fraction of the largest source extent.
// Physical views independently decide whether the resulting bound fits.
const MAX_SURFACE_ERROR: f64 = 0.01;

pub(super) struct Generated {
    pub(super) tier: GeneratedShadowTier,
    pub(super) meshopt_error: f64,
    pub(super) positions: Vec<[f32; 3]>,
    pub(super) indices: Vec<u32>,
}

fn alternate_indices(source: u32) -> u32 {
    (source / 6).max(1) * 3
}

pub(super) fn working_bytes(vertices: u64, indices: u64) -> Option<u64> {
    // Pinned meshopt 0.6.2 ordinary simplify uses one vertex adjacency
    // table, one position weld table, per-vertex quadrics/locks, and up
    // to one edge collapse per index. Bound those and the Rust streams.
    let simplify = vertices
        .checked_mul(160)?
        .checked_add(indices.checked_mul(40)?)?;
    let certify = vertices
        .checked_mul(
            2 * size_of::<[f32; 3]>() as u64
                + size_of::<DVec3>() as u64
                + 2 * size_of::<MeshVertex>() as u64,
        )?
        .checked_add(indices.checked_mul(4)?)?
        .checked_add(surface::working_bytes(indices / 3)?)?;
    Some(simplify.max(certify))
}

pub(super) fn generate(
    bytes: &[u8],
    indices: &[u32],
    bounds: Bounds,
    far: bool,
    current: &impl Fn() -> bool,
) -> Result<Option<Generated>, CompileError> {
    let origin = DVec3::from_array(bounds.min.map(f64::from));
    let extent = (DVec3::from_array(bounds.max.map(f64::from)) - origin).max_element();
    if extent <= 0. {
        return Ok(None);
    }
    let positions: Vec<[f32; 3]> = bytes
        .chunks_exact(12)
        .map(|vertex| {
            std::array::from_fn(|axis| {
                let start = axis * 4;
                f32::from_le_bytes(vertex[start..start + 4].try_into().unwrap())
            })
        })
        .collect();
    // Certify with the original f32 positions represented in normalized f64.
    // The separately rounded f32 stream is used only to propose indices.
    let geometry: Vec<_> = positions
        .iter()
        .map(|position| (DVec3::from_array(position.map(f64::from)) - origin) / extent)
        .collect();
    let normalized: Vec<_> = geometry.iter().map(|p| p.as_vec3().to_array()).collect();
    super::check_current(current)?;
    let adapter = VertexDataAdapter::new(meshopt::typed_to_bytes(&normalized), 12, 0)?;
    let (mut alternate, metric, error) = if far {
        let Some(candidate) = far_candidate(&positions, indices, &adapter, extent, current)? else {
            return Ok(None);
        };
        candidate
    } else {
        let target = alternate_indices(u32::try_from(indices.len())?) as usize;
        let mut metric = 0.;
        let alternate = meshopt::simplify(
            indices,
            &adapter,
            target,
            MAX_SURFACE_ERROR as f32,
            SimplifyOptions::LockBorder | SimplifyOptions::ErrorAbsolute,
            Some(&mut metric),
        );
        super::check_current(current)?;
        if !saves_indices(indices.len(), alternate.len()) || !metric.is_finite() || metric < 0. {
            return Ok(None);
        }
        let Some(error) =
            surface::certify(&geometry, indices, &alternate, MAX_SURFACE_ERROR, current)
        else {
            super::check_current(current)?;
            return Ok(None);
        };
        (alternate, f64::from(metric) * extent, error * extent)
    };
    super::check_current(current)?;
    let mut surface_error = error as f32;
    if f64::from(surface_error) < error {
        surface_error = surface_error.next_up();
    }
    meshopt::optimize_vertex_cache_in_place(&mut alternate, positions.len());
    let positions = meshopt::optimize_vertex_fetch(&mut alternate, &positions);
    if positions.len() * 12 + alternate.len() * 4 >= bytes.len() + indices.len() * 4 {
        return Ok(None);
    }
    Ok(Some(Generated {
        tier: GeneratedShadowTier {
            vertices: u32::try_from(positions.len())?,
            indices: u32::try_from(alternate.len())?,
            surface_error,
        },
        meshopt_error: metric,
        positions,
        indices: alternate,
    }))
}

fn saves_indices(source: usize, alternate: usize) -> bool {
    alternate > 0 && alternate <= source - source.div_ceil(4)
}

fn far_candidate(
    positions: &[[f32; 3]],
    indices: &[u32],
    adapter: &VertexDataAdapter<'_>,
    extent: f64,
    current: &impl Fn() -> bool,
) -> Result<Option<(Vec<u32>, f64, f64)>, CompileError> {
    let geometry = |indices: Vec<u32>| MeshGeometry {
        vertices: positions
            .iter()
            .map(|&position| MeshVertex {
                position,
                normal: [0., 1., 0.],
                uv: [0.; 2],
            })
            .collect(),
        indices,
        tangents: Vec::new(),
        skin: None,
    };
    let footprint =
        super::super::vegetation_geometry::OpaqueShadowFootprint::new(&geometry(indices.to_vec()));
    let mut candidate = geometry(Vec::new());
    let mut best = None;
    for (sixths, sloppy) in [
        (2, false),
        (2, true),
        (3, false),
        (3, true),
        (4, false),
        (4, true),
    ] {
        super::check_current(current)?;
        let target = (indices.len() / 18 * sixths).max(1) * 3;
        let mut metric = 0.;
        let alternate = if sloppy {
            meshopt::simplify_sloppy(indices, adapter, target, 0.18, Some(&mut metric))
        } else {
            meshopt::simplify(
                indices,
                adapter,
                target,
                0.18,
                SimplifyOptions::Prune
                    | SimplifyOptions::Permissive
                    | SimplifyOptions::ErrorAbsolute,
                Some(&mut metric),
            )
        };
        if !saves_indices(indices.len(), alternate.len()) || !metric.is_finite() || metric < 0. {
            continue;
        }
        candidate.indices = alternate;
        let Some(error) = footprint
            .error(&candidate)
            .filter(|error| error.is_finite() && *error >= 0.)
        else {
            continue;
        };
        // A slightly heavier representation with appreciably less error can
        // be used across more projections and scales than the smallest mesh.
        let savings = 1. - candidate.indices.len() as f64 / indices.len() as f64;
        let value = savings / (1. + 4. * f64::from(error) / extent);
        if best.as_ref().is_none_or(|(previous, _)| value > *previous) {
            best = Some((
                value,
                (
                    std::mem::take(&mut candidate.indices),
                    f64::from(metric) * extent,
                    f64::from(error),
                ),
            ));
        }
    }
    Ok(best.map(|(_, candidate)| candidate))
}
