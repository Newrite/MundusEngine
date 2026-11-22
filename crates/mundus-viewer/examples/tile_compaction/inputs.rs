use crate::{
    SCRATCH_LIMIT,
    shadow_tile_replay::{GUARD_METERS, SUN_DIRECTION, TEXEL_METERS, TILE_LIMIT, receiver_corners},
    tile_coverage::{CoverageError, TileCoord, TileGrid, WorldBounds},
    tile_draws::TileCasterBatches,
    tile_payload::{CasterGeometry, CasterKey, ShadowPageSource},
};
use bevy::math::{Affine3A, DVec3, Quat, Vec3};
use mundus_world::{BaseGeometry, Bounds, Primitive, WorldIndex};
use std::{error::Error, ops::Range, sync::Arc};

const APRON: u32 = 3;
const EYE: [f64; 3] = [10013.977, 250.00008, 5152.];
const ROTATION: [f64; 4] = [-0.024828957, 0.7060107, 0.024782583, 0.7073318];

pub(super) struct Case {
    pub kind: &'static str,
    pub tile: TileCoord,
    pub projection: [[f32; 4]; 2],
    pub bounds: Vec<Aabb>,
    pub spans: Vec<[u32; 4]>,
    pub ranges: Vec<Range<usize>>,
    pub expected: Vec<Witness>,
    pub off_camera: Vec<bool>,
    pub raster: Option<RasterInputs>,
}

pub(super) struct RasterInputs {
    pub clip: [f32; 16],
    pub keys: Vec<CasterKey>,
    pub affines: Vec<[[f32; 4]; 3]>,
}

#[derive(Clone, Copy)]
pub(super) struct Aabb {
    pub low: [f32; 3],
    pub high: [f32; 3],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Witness {
    Covered,
    Uncertain,
    Disjoint,
}

pub(super) fn grid(low_sun: bool) -> Result<TileGrid, CoverageError> {
    let mut sun = SUN_DIRECTION;
    if low_sun {
        sun[1] = -sun[0].hypot(sun[2]) * 5_f64.to_radians().tan();
    }
    TileGrid::new(sun, TEXEL_METERS, 128, TILE_LIMIT)
}

pub(super) fn cases(
    source: &ShadowPageSource,
    grid: Arc<TileGrid>,
    low_sun: bool,
    depth_proof: bool,
) -> Result<Vec<Case>, Box<dyn Error>> {
    let mut payloads = source
        .catalog(grid.clone(), APRON, 65_536, 32 << 20)
        .map_err(|error| format!("catalog: {error:?}"))?;
    let corners = receiver_corners(EYE, ROTATION);
    let footprint = grid.receiver_footprint(&corners, GUARD_METERS)?;
    let mut demand = Vec::new();
    for tile in footprint.tiles().iter() {
        let pages = payloads
            .coverage()
            .required_pages(tile)
            .map_err(|error| format!("demand: {error:?}"))?;
        let count = pages
            .map(|page| {
                source
                    .placement_count(page)
                    .ok_or("missing packed page descriptor")
            })
            .try_fold(0usize, |total, count| {
                total.checked_add(count?).ok_or("placement count overflow")
            })?;
        demand.push((count, tile));
    }
    demand.sort_unstable();
    let empty = demand
        .first()
        .filter(|(count, _)| *count == 0)
        .ok_or("no authoritative empty column")?
        .1;
    let (dense_count, dense) = *demand
        .last()
        .filter(|(count, _)| *count > 0)
        .ok_or("no dense cooked column")?;
    if (dense_count as u64)
        .checked_mul(40)
        .is_none_or(|bytes| bytes > SCRATCH_LIMIT)
    {
        return Err("dense cooked bounds cannot fit the staging budget".into());
    }
    let mut cases = Vec::new();
    for (tile, kind) in [(empty, "empty"), (dense, "dense")] {
        let pages: Vec<_> = payloads
            .coverage()
            .required_pages(tile)
            .map_err(|error| format!("demand: {error:?}"))?
            .collect();
        for id in pages {
            if let Some(request) = payloads.request(id) {
                let packet = source
                    .prepare(request, 2 << 20, 1 << 20)
                    .map_err(|error| format!("prepare: {error:?}"))?;
                payloads
                    .publish(packet)
                    .map_err(|error| format!("publish: {error:?}"))?;
            }
        }
        let draws = TileCasterBatches::plan(&payloads, tile, 256 << 10)
            .ok_or("incomplete cooked caster spans")?;
        let page_packets: std::collections::BTreeMap<_, _> = payloads
            .column(tile)
            .ok_or("incomplete cooked column")?
            .collect();
        let matrix = grid
            .tile_projection(tile, APRON, [-1., 1.])
            .ok_or("invalid tile projection")?;
        let projection =
            std::array::from_fn(|axis| std::array::from_fn(|column| matrix[axis + 4 * column]));
        let mut case = Case {
            kind,
            tile,
            projection,
            bounds: Vec::new(),
            spans: Vec::new(),
            ranges: Vec::new(),
            expected: Vec::new(),
            off_camera: Vec::new(),
            raster: None,
        };
        let mut depth = footprint.depth();
        let mut affines = Vec::new();
        let mut keys = Vec::new();
        for (key, spans) in draws.draws() {
            if depth_proof {
                keys.push(key);
            }
            let local = local_bounds(source.world(), key.geometry)?;
            let first = case.bounds.len();
            let draw = u32::try_from(case.ranges.len())?;
            for span in spans {
                let poses = &page_packets[&span.page].poses[span.poses.clone()];
                case.spans.push([
                    u32::try_from(case.bounds.len())?,
                    u32::try_from(poses.len())?,
                    draw,
                    u32::try_from(first)?,
                ]);
                for &pose in poses {
                    let rigid = Affine3A::from_rotation_translation(
                        Quat::from_array(pose.rotation),
                        Vec3::from_array(pose.translation),
                    );
                    let world =
                        world_bounds(local, rigid).ok_or("unrepresentable cooked caster bounds")?;
                    if depth_proof {
                        let bound =
                            WorldBounds::new(world.low.map(f64::from), world.high.map(f64::from))
                                .ok_or("invalid projected caster bounds")?;
                        let caster_depth = grid.projected_depth(bound)?;
                        depth = [depth[0].min(caster_depth[0]), depth[1].max(caster_depth[1])];
                        let [x, y, z] = [
                            rigid.matrix3.x_axis,
                            rigid.matrix3.y_axis,
                            rigid.matrix3.z_axis,
                        ];
                        let t = rigid.translation;
                        affines.push(std::array::from_fn(|row| [x[row], y[row], z[row], t[row]]));
                    }
                    case.expected.push(witness(world, projection));
                    let off_camera = low_sun && outside_eye(world);
                    let can_reach = off_camera
                        && footprint.caster_may_reach(
                            WorldBounds::new(world.low.map(f64::from), world.high.map(f64::from))
                                .ok_or("invalid projected caster bounds")?,
                        )?;
                    case.off_camera.push(can_reach);
                    case.bounds.push(world);
                }
            }
            case.ranges.push(first..case.bounds.len());
        }
        if depth_proof && !case.bounds.is_empty() {
            // Reserve a depth-apron margin for the f32 vertex transformation.
            let clip = grid
                .tile_projection(tile, APRON, [depth[0] - 1., depth[1] + 1.])
                .ok_or("invalid producing clip depth")?;
            case.raster = Some(RasterInputs {
                clip,
                keys,
                affines,
            });
        }
        cases.push(case);
    }
    Ok(cases)
}

fn local_bounds(world: &WorldIndex, geometry: CasterGeometry) -> Result<Bounds, &'static str> {
    let extent = match geometry {
        CasterGeometry::Mesh(slot) => {
            return Ok(world.meshes.get(slot).ok_or("unknown rigid mesh")?.bounds);
        }
        CasterGeometry::Primitive(slot) => {
            let BaseGeometry::Primitive { primitive } = world
                .base_objects
                .get(slot)
                .ok_or("unknown primitive")?
                .geometry
            else {
                return Err("expected a primitive");
            };
            match primitive {
                Primitive::Box { size } => Vec3::from_array(size) * 0.5,
                Primitive::Sphere { radius } => Vec3::splat(radius),
                Primitive::Cylinder { radius, height } => Vec3::new(radius, height * 0.5, radius),
            }
        }
    };
    Ok(Bounds {
        min: (-extent).to_array(),
        max: extent.to_array(),
    })
}

fn world_bounds(local: Bounds, rigid: Affine3A) -> Option<Aabb> {
    let t = rigid.translation.as_dvec3();
    let mut low = t;
    let mut high = t;
    let mut magnitude = t.abs();
    for (column, (a, b)) in [
        rigid.matrix3.x_axis,
        rigid.matrix3.y_axis,
        rigid.matrix3.z_axis,
    ]
    .into_iter()
    .zip(local.min.into_iter().zip(local.max))
    {
        let a = column.as_dvec3() * f64::from(a);
        let b = column.as_dvec3() * f64::from(b);
        low += a.min(b);
        high += a.max(b);
        magnitude += a.abs().max(b.abs());
    }
    let roundoff = magnitude * (8. * f64::from(f32::EPSILON))
        + DVec3::splat(8. * f64::from(f32::MIN_POSITIVE));
    let low = (low - roundoff).as_vec3().to_array().map(f32::next_down);
    let high = (high + roundoff).as_vec3().to_array().map(f32::next_up);
    low.into_iter()
        .chain(high)
        .all(f32::is_finite)
        .then_some(Aabb { low, high })
}

fn corners(aabb: Aabb) -> impl Iterator<Item = [f64; 3]> {
    (0u8..8).map(move |index| {
        std::array::from_fn(|axis| {
            f64::from(if index & (1 << axis) == 0 {
                aabb.low[axis]
            } else {
                aabb.high[axis]
            })
        })
    })
}

fn witness(aabb: Aabb, projection: [[f32; 4]; 2]) -> Witness {
    let mut uncertain = false;
    for axis in projection {
        // Independent f64 corner projection. A thin tolerance only permits
        // conservative keeps outside the exact interval.
        let [a, b, c, d] = axis.map(f64::from);
        let mut min = f64::INFINITY;
        let mut max = -f64::INFINITY;
        let mut magnitude = 1.0_f64;
        for [x, y, z] in corners(aabb) {
            let value = a * x + b * y + c * z + d;
            min = min.min(value);
            max = max.max(value);
            magnitude = magnitude.max((a * x).abs() + (b * y).abs() + (c * z).abs() + d.abs());
        }
        let outside = (min - 1.).max(-1. - max);
        if outside > magnitude * (64. * f64::from(f32::EPSILON)) {
            return Witness::Disjoint;
        }
        uncertain |= outside > 0.;
    }
    if uncertain {
        Witness::Uncertain
    } else {
        Witness::Covered
    }
}

fn outside_eye(aabb: Aabb) -> bool {
    let eye = DVec3::from_array(EYE);
    let inverse = bevy::math::DQuat::from_array(ROTATION)
        .normalize()
        .conjugate();
    let vertical = std::f64::consts::FRAC_PI_8.tan();
    let horizontal = vertical * (3440. / 1440.);
    let mut entirely_outside = [true; 6];
    for corner in corners(aabb) {
        let view = inverse * (DVec3::from_array(corner) - eye);
        let depth = -view.z;
        for (outside, inside) in entirely_outside.iter_mut().zip([
            depth,
            5800. - depth,
            horizontal * depth - view.x,
            horizontal * depth + view.x,
            vertical * depth - view.y,
            vertical * depth + view.y,
        ]) {
            *outside &= inside < -0.001;
        }
    }
    entirely_outside.into_iter().any(|outside| outside)
}
