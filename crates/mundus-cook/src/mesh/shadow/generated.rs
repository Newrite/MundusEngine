//! An optional opaque alternate, verified against the exact welded source.

use glam::DVec3;
use meshopt::{SimplifyOptions, VertexDataAdapter};
use mundus_world::{
    Bounds,
    shadow_geometry::{CoarseOpaqueShadowPolicy, GeneratedShadowTier},
};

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
        .checked_mul(2 * size_of::<[f32; 3]>() as u64 + size_of::<DVec3>() as u64)?
        .checked_add(indices.checked_mul(4)?)?
        .checked_add(surface::working_bytes(indices / 3)?)?;
    Some(simplify.max(certify))
}

pub(super) fn generate(
    bytes: &[u8],
    indices: &[u32],
    bounds: Bounds,
    coarse: Option<CoarseOpaqueShadowPolicy>,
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
    let target = alternate_indices(u32::try_from(indices.len())?) as usize;
    let mut metric = 0.;
    super::check_current(current)?;
    let mut alternate = {
        let (proposal_positions, error) = match coarse {
            Some(policy) => (&positions, policy.proposal_error_meters),
            None => (&normalized, MAX_SURFACE_ERROR as f32),
        };
        let adapter = VertexDataAdapter::new(meshopt::typed_to_bytes(proposal_positions), 12, 0)?;
        meshopt::simplify(
            indices,
            &adapter,
            target,
            error,
            SimplifyOptions::LockBorder | SimplifyOptions::ErrorAbsolute,
            Some(&mut metric),
        )
    };
    super::check_current(current)?;
    drop(normalized);
    if alternate.is_empty()
        || alternate.len() >= indices.len()
        || !metric.is_finite()
        || metric < 0.
    {
        return Ok(None);
    }
    // Requiring a substantial reduction avoids an allocation per marginal
    // alternate. Preserve candidates that could not attain the half target.
    let min_removed = match coarse {
        Some(policy) => (indices.len() as f64 * policy.min_triangle_saving).ceil() as usize,
        None => indices.len().div_ceil(4),
    };
    if alternate.len() > indices.len() - min_removed {
        return Ok(None);
    }
    if let Some(policy) = coarse
        && !super::coarse_projection::qualifies(
            bounds,
            (&positions, indices),
            (&positions, &alternate),
            policy,
            current,
        )
    {
        super::check_current(current)?;
        return Ok(None);
    }
    let Some(error) = surface::certify(&geometry, indices, &alternate, MAX_SURFACE_ERROR, current)
    else {
        super::check_current(current)?;
        return Ok(None);
    };
    super::check_current(current)?;
    let metres = error * extent;
    let mut surface_error = metres as f32;
    if f64::from(surface_error) < metres {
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
        meshopt_error: f64::from(metric) * if coarse.is_some() { 1.0 } else { extent },
        positions,
        indices: alternate,
    }))
}
