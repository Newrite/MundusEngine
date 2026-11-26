use glam::{DVec2, DVec3};
use mundus_vfs::Vfs;
use mundus_world::hlod::node_packet::{
    NodePacketBucket,
    tier::{NodeTierPlan, NodeTierSlab},
};
use mundus_world::{BaseAlpha, Pose};

use super::Recipe;
use super::donors::{CornerKey, Donor, Vertex};

pub(super) fn working_bytes(
    plan: &NodeTierPlan,
    slabs: &[&NodeTierSlab],
    recipe: &Recipe,
) -> Option<u64> {
    let max_cells = recipe.max_cells.get() as u64;
    let mut occupied_bound = 0u64;
    let mut retained = 0u64;
    let mut donor_scratch = 0;
    let mut largest_donor_vertices = 0;
    let mut ordinary_triangles = 0u64;
    for draw in plan.draws() {
        let run = draw.runs.first()?;
        let packet = slabs.get(run.slab as usize)?.packet();
        let base = packet
            .bases()
            .get(packet.members().get(run.rows.start as usize)?.base as usize)?;
        let bucket = packet.buckets().get(base.bucket as usize)?;
        if matches!(bucket.alpha, BaseAlpha::Blend { .. }) {
            continue;
        }
        let rows = draw
            .runs
            .iter()
            .try_fold(0u64, |sum, run| sum.checked_add(run.rows.len() as u64))?;
        let (live, scratch, vertices) = donor_bytes(bucket, rows, recipe)?;
        retained = retained.checked_add(live)?;
        donor_scratch = donor_scratch.max(scratch);
        largest_donor_vertices = largest_donor_vertices.max(vertices);
        ordinary_triangles = ordinary_triangles
            .checked_add(rows.checked_mul(u64::from(draw.binding.indices.get() / 3))?)?;

        // A rotated source bounds or fitted crown fits inside a cube with sides
        // equal to its maximum diameter. Use the finest candidate's spacing.
        let bounds = bucket.mesh.bounds;
        let extent = DVec3::from_array(bounds.max.map(f64::from))
            - DVec3::from_array(bounds.min.map(f64::from));
        let diameter = extent.length() * recipe.crown_radius_scale.max(1.0);
        let per_pose = recipe
            .cell_meters
            .into_iter()
            .try_fold(1u64, |count, spacing| {
                let cells =
                    ((diameter.max(0.1) / (spacing * recipe.fine_cell_scale)).ceil() + 2.0) as u64;
                count
                    .checked_mul(cells.min(max_cells))
                    .map(|n| n.min(max_cells))
            })?;
        let extra = rows.checked_mul(per_pose)?.min(max_cells);
        occupied_bound = occupied_bound.checked_add(extra)?.min(max_cells);
    }

    let cells = occupied_bound.checked_add(u64::from(occupied_bound == max_cells))?;
    let faces = cells
        .checked_mul(6)?
        .min(recipe.mesh_triangle_limit(ordinary_triangles) / 2);
    let body = faces
        .checked_mul(72)?
        .min(recipe.max_mesh_bytes.get().checked_add(72)?);
    let vertices = faces.checked_mul(4)?.min(body / 12);

    // Meshing holds the occupied set, one sparse orientation of face layers,
    // the interning hash table and two growing output vectors. Include spare
    // node and bucket capacity and a transient hash-table growth.
    let surface = cells
        .checked_mul(352)?
        .checked_add(vertices.checked_mul(96)?)?
        .checked_add(body.checked_mul(8)?)?;
    // Projections run after dropping the occupied set, face layers and vertex
    // interning table. The largest vertex array is reused by all directions.
    let projection = (recipe.max_raster_pixels.get() as u64)
        // Two bool masks and their u32 prefix tables with a guard row and column.
        .checked_mul(18)?
        .checked_add(16)?
        .checked_add(
            vertices
                .max(largest_donor_vertices)
                .checked_mul(2 * size_of::<DVec2>() as u64)?,
        )?
        .checked_add(body.checked_mul(8)?)?;
    // Publication and readback own one compact body plus decoded arrays, with
    // another body-sized allowance for staging or an allocator growth.
    let publication = body.checked_mul(4)?;
    let fit = retained.checked_add(donor_scratch.max(surface).max(projection))?;
    fit.max(publication).checked_add(1 << 20)
}

fn donor_bytes(bucket: &NodePacketBucket, rows: u64, recipe: &Recipe) -> Option<(u64, u64, u64)> {
    let lod = bucket.mesh.lods.get(bucket.mesh_lod)?;
    let vertices = u64::from(lod.vertices);
    let triangles = u64::from(lod.indices) / 3;
    let range = bucket.mesh.range(bucket.mesh_lod)?;
    let mesh_read = Vfs::range_read_memory_bound(range, bucket.mesh_body.len)?;
    let (alpha_bytes, alpha_scratch) = match (&bucket.alpha, &bucket.texture) {
        (BaseAlpha::Mask { .. }, Some((texture, body))) => {
            let len = u64::from(texture.width)
                .checked_mul(u64::from(texture.height))?
                .checked_mul(4)?;
            let read = Vfs::range_read_memory_bound(0..len, body.len)?;
            (read.output_bytes, read.verification_scratch_bytes)
        }
        _ => (0, 0),
    };
    let bounds = bucket.mesh.bounds;
    let extent =
        DVec3::from_array(bounds.max.map(f64::from)) - DVec3::from_array(bounds.min.map(f64::from));
    let spacing = recipe.sample_cell_meters();
    let sample_cells = extent
        .to_array()
        .into_iter()
        .fold(1u64, |count, meters| {
            let cells = (meters / spacing).ceil() as u64;
            count.saturating_mul(cells.saturating_add(2))
        })
        .min(recipe.max_cell_tests.get());
    let retained = rows
        .checked_mul(size_of::<Pose>() as u64)?
        .checked_add(vertices.checked_mul(size_of::<Vertex>() as u64)?)?
        .checked_add(
            triangles
                .max(4)
                .checked_mul(2 * size_of::<[usize; 3]>() as u64)?,
        )?
        .checked_add(alpha_bytes)?
        .checked_add(sample_cells.checked_mul(2 * size_of::<DVec3>() as u64)?)?
        .checked_add(4 * size_of::<Donor>() as u64)?;
    // Decoded LOD arrays, the temporary face-key B-tree, and the growing
    // surface sample map are live together for at most one donor.
    let face_keys = triangles
        .max(5)
        .checked_mul(3 * (size_of::<[CornerKey; 3]>() + size_of::<usize>()) as u64)?;
    let samples = sample_cells.checked_mul(
        3 * (size_of::<[i32; 3]>() + size_of::<(DVec3, u64)>() + size_of::<usize>()) as u64,
    )?;
    let scratch = mesh_read
        .output_bytes
        .checked_mul(2)?
        .checked_add(mesh_read.verification_scratch_bytes.max(alpha_scratch))?
        .checked_add(face_keys)?
        .checked_add(samples)?;
    Some((retained, scratch, vertices))
}
