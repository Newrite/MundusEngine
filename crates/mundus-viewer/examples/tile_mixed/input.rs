use super::{
    READ_LIMIT, TIER_COUNT,
    tile_payload::{CasterAlpha, CasterGeometry, ShadowPageSource},
};
use bevy::{
    asset::RenderAssetUsages, math::Affine3A, mesh::Indices, prelude::*,
    render::render_resource::PrimitiveTopology,
};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{Bounds, MeshGeometry, Placement, PlacementPageId};
use serde::Serialize;
use std::{error::Error, ops::Range, path::Path};

const FAMILY: &str = "highland-fir-trunk";

#[derive(Serialize)]
pub(super) struct Tier {
    level: usize,
    range: Range<u64>,
    digest: String,
    pub indices: u32,
}

pub(super) struct Case {
    pub pack: String,
    pub key: String,
    pub slot: usize,
    pub page: PlacementPageId,
    pub placements: [Placement; 2],
    pub affines: [Affine3A; 2],
    pub radius: f32,
    pub local_bounds: Bounds,
    pub rays: Vec3,
    pub tiers: [Tier; TIER_COUNT],
    pub geometry: [MeshGeometry; TIER_COUNT],
}

pub(super) fn open(pack: &Path, five_degrees: bool) -> Result<Case, Box<dyn Error>> {
    let source = ShadowPageSource::open(Vfs::new(vec![Mount::packed(pack)?]), "coastal-highlands")
        .map_err(|error| format!("{error:?}"))?;
    let (slot, asset) = source
        .world()
        .meshes
        .iter()
        .enumerate()
        .find(|(_, asset)| asset.id == FAMILY)
        .ok_or("missing fir trunk mesh")?;
    if !asset
        .lods
        .get(1)
        .zip(asset.lods.get(2))
        .is_some_and(|(source, target)| target.indices > 3 && target.indices < source.indices)
    {
        return Err("fir trunk tiers cannot discriminate the replacement and range control".into());
    }
    let input_rays = Vec3::new(0.76, -0.37, 0.53);
    let angle = 5_f32.to_radians();
    let low =
        Vec3::new(input_rays.x, 0., input_rays.z).normalize() * angle.cos() - Vec3::Y * angle.sin();
    let rays = if five_degrees {
        low
    } else {
        input_rays.normalize()
    };
    let radius = Vec3::from_array(asset.bounds.min)
        .abs()
        .max(Vec3::from_array(asset.bounds.max).abs())
        .length();
    let key = |base: &str| {
        source.caster_key(base).is_some_and(|key| {
            key.geometry == CasterGeometry::Mesh(slot) && key.alpha == CasterAlpha::Opaque
        })
    };
    let mut selected = None;
    'search: for page in source
        .placements()
        .pages()
        .iter()
        .filter(|page| page.bases.iter().any(|base| key(base)))
        .take(32)
    {
        let records = source.placements().read_page(page.id)?;
        let candidates = records
            .iter()
            .filter(|record| key(&record.base))
            .collect::<Vec<_>>();
        // Both angles have the same azimuth. Separate the two conservative
        // bounds horizontally so neither trunk can hide the other's control.
        let axis = input_rays.cross(Vec3::Y).normalize();
        let bounds = candidates
            .iter()
            .map(|record| {
                corners(asset.bounds, affine(record)).into_iter().fold(
                    (f32::INFINITY, f32::NEG_INFINITY),
                    |(lo, hi), point| {
                        let x = axis.dot(point);
                        (lo.min(x), hi.max(x))
                    },
                )
            })
            .collect::<Vec<_>>();
        for (i, &a) in candidates.iter().enumerate() {
            for (j, &b) in candidates.iter().enumerate().skip(i + 1) {
                let delta =
                    Vec3::from_array(a.pose.translation) - Vec3::from_array(b.pose.translation);
                let gap = (bounds[i].0 - bounds[j].1).max(bounds[j].0 - bounds[i].1);
                if gap > 0.5 && delta.length() <= 50. {
                    selected = Some((page.id, [a.clone(), b.clone()]));
                    break 'search;
                }
            }
        }
    }
    let (page, placements) =
        selected.ok_or("no separated opaque fir placements in the bounded fixture search")?;

    let mut geometries = Vec::with_capacity(TIER_COUNT);
    let mut tiers = Vec::with_capacity(TIER_COUNT);
    for level in 0..TIER_COUNT {
        let range = asset.range(level).ok_or("missing tier range")?;
        let geometry = source
            .read_mesh_level(slot, level, READ_LIMIT)
            .map_err(|error| format!("tier {level}: {error:?}"))?;
        let mut digest = blake3::Hasher::new();
        for vertex in &geometry.vertices {
            for f in vertex
                .position
                .into_iter()
                .chain(vertex.normal)
                .chain(vertex.uv)
            {
                digest.update(&f.to_le_bytes());
            }
        }
        for index in &geometry.indices {
            digest.update(&index.to_le_bytes());
        }
        tiers.push(Tier {
            level,
            range,
            digest: digest.finalize().to_hex().to_string(),
            indices: geometry.indices.len().try_into()?,
        });
        geometries.push(geometry);
    }
    let affines = placements.each_ref().map(affine);
    let pack = source
        .packed_digest()
        .into_iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Case {
        pack,
        key: asset.key.clone(),
        slot,
        page,
        placements,
        affines,
        radius,
        local_bounds: asset.bounds,
        rays,
        tiers: tiers.try_into().map_err(|_| "incomplete tier receipts")?,
        geometry: geometries
            .try_into()
            .map_err(|_| "incomplete tier geometry")?,
    })
}

fn affine(record: &Placement) -> Affine3A {
    Affine3A::from_rotation_translation(
        Quat::from_array(record.pose.rotation),
        Vec3::from_array(record.pose.translation),
    )
}

pub(super) fn corners(bounds: Bounds, pose: Affine3A) -> [Vec3; 8] {
    std::array::from_fn(|i| {
        let point = std::array::from_fn(|axis| {
            if i & (1 << axis) == 0 {
                bounds.min[axis]
            } else {
                bounds.max[axis]
            }
        });
        pose.transform_point3(Vec3::from_array(point))
    })
}

pub(super) fn stock_mesh(geometry: &MeshGeometry) -> Mesh {
    Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_POSITION,
        geometry
            .vertices
            .iter()
            .map(|v| v.position)
            .collect::<Vec<_>>(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_NORMAL,
        geometry
            .vertices
            .iter()
            .map(|v| v.normal)
            .collect::<Vec<_>>(),
    )
    .with_inserted_attribute(
        Mesh::ATTRIBUTE_UV_0,
        geometry.vertices.iter().map(|v| v.uv).collect::<Vec<_>>(),
    )
    .with_inserted_indices(Indices::U32(geometry.indices.clone()))
}
