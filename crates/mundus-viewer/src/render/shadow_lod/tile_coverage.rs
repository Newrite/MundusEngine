//! Conservative receiver demand and caster invalidation for a fixed directional tile grid.
//! A footprint is a geometric bound. It carries no proof of resident or current depth.

use bevy::math::{DVec3, Mat4};
use std::{error::Error, fmt};

type Point = [f64; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TileCoord {
    pub y: i32,
    pub x: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRect {
    min: TileCoord,
    max: TileCoord,
    count: u64,
}

impl TileRect {
    pub fn count(self) -> u64 {
        self.count
    }

    pub fn iter(self) -> impl Iterator<Item = TileCoord> {
        (self.min.y..=self.max.y)
            .flat_map(move |y| (self.min.x..=self.max.x).map(move |x| TileCoord { x, y }))
    }

    pub(crate) fn grid_rect(self) -> Option<[i32; 4]> {
        let width = self.max.x.checked_sub(self.min.x)?.checked_add(1)?;
        let height = self.max.y.checked_sub(self.min.y)?.checked_add(1)?;
        Some([self.min.x, self.min.y, width, height])
    }

    pub fn overlap_count(self, other: Self) -> u64 {
        fn overlap(a: (i32, i32), b: (i32, i32)) -> u64 {
            (i64::from(a.1.min(b.1)) - i64::from(a.0.max(b.0)) + 1).max(0) as u64
        }
        overlap((self.min.x, self.max.x), (other.min.x, other.max.x))
            * overlap((self.min.y, self.max.y), (other.min.y, other.max.y))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageError {
    InvalidInput,
    OutsideGrid,
    TileLimitExceeded { required: u64, limit: u64 },
}

impl fmt::Display for CoverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput => f.write_str("invalid directional shadow footprint input"),
            Self::OutsideGrid => {
                f.write_str("directional shadow footprint is outside the tile grid")
            }
            Self::TileLimitExceeded { required, limit } => {
                write!(
                    f,
                    "directional shadow footprint requires {required} tiles, limit {limit}"
                )
            }
        }
    }
}

impl Error for CoverageError {}

#[derive(Clone, Copy, Debug)]
pub struct WorldBounds {
    min: Point,
    max: Point,
}

impl WorldBounds {
    pub fn new(min: Point, max: Point) -> Option<Self> {
        min.into_iter()
            .zip(max)
            .all(|(a, b)| a.is_finite() && b.is_finite() && a <= b)
            .then_some(Self { min, max })
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            min: std::array::from_fn(|i| self.min[i].min(other.min[i])),
            max: std::array::from_fn(|i| self.max[i].max(other.max[i])),
        }
    }

    fn corners(self) -> [Point; 8] {
        std::array::from_fn(|corner| {
            std::array::from_fn(|axis| {
                if corner & (1 << axis) == 0 {
                    self.min[axis]
                } else {
                    self.max[axis]
                }
            })
        })
    }
}

#[derive(Debug)]
struct LightBounds {
    min: Point,
    max: Point,
}

#[derive(Debug)]
pub struct TileGrid {
    // Positive Z points toward the sun. The grid has a fixed world origin.
    axes: [Point; 3],
    tile_meters: f64,
    tile_texels: u32,
    tile_limit: u64,
}

impl TileGrid {
    /// `ray_direction` points from the light toward the world.
    pub fn new(
        ray_direction: Point,
        texel_meters: f64,
        tile_texels: u32,
        tile_limit: u64,
    ) -> Result<Self, CoverageError> {
        let tile_meters = texel_meters * f64::from(tile_texels);
        if !tile_meters.is_finite() || tile_meters <= 0. || tile_limit == 0 {
            return Err(CoverageError::InvalidInput);
        }
        let up_sun = unit(ray_direction.map(|axis| -axis))?;
        let reference_up = if up_sun[1].abs() > 0.999 {
            [1., 0., 0.]
        } else {
            [0., 1., 0.]
        };
        let right = unit(cross(reference_up, up_sun))?;
        Ok(Self {
            axes: [right, cross(up_sun, right), up_sun],
            tile_meters,
            tile_texels,
            tile_limit,
        })
    }

    /// The caller supplies the receiver volume, with cascade overlap, and a guard
    /// for filtering, bias, jitter and upstream world-coordinate error.
    pub fn receiver_footprint(
        &self,
        corners: &[Point],
        guard_meters: f64,
    ) -> Result<ReceiverFootprint<'_>, CoverageError> {
        let bounds = self.project(corners, guard_meters)?;
        Ok(ReceiverFootprint {
            grid: self,
            tiles: self.cover(&bounds)?,
            bounds,
        })
    }

    /// Intersect a guarded view with the producer's authored world domain.
    /// The optical pilot retains full stock visibility beyond this footprint.
    pub(crate) fn bounded_receiver_footprint(
        &self,
        corners: &[Point],
        guard_meters: f64,
        world: WorldBounds,
    ) -> Option<ReceiverFootprint<'_>> {
        let mut receiver = self.project(corners, guard_meters).ok()?;
        let authored = self.project(&world.corners(), 0.).ok()?;
        for axis in 0..3 {
            receiver.min[axis] = receiver.min[axis].max(authored.min[axis]);
            receiver.max[axis] = receiver.max[axis].min(authored.max[axis]);
            if receiver.min[axis] >= receiver.max[axis] {
                return None;
            }
        }
        Some(ReceiverFootprint {
            grid: self,
            tiles: self.cover(&receiver).ok()?,
            bounds: receiver,
        })
    }

    /// Match the physical C3 light-grid sample centers. Cached blocker depth
    /// spans the authored world, so differences in stock clip planes, raster LOD,
    /// and alpha mip selection remain part of the approximate profile.
    pub(super) fn stock_layer_footprint(
        &self,
        clip_from_world: Mat4,
        size: [u32; 2],
        world: WorldBounds,
    ) -> Option<(ReceiverFootprint<'_>, Mat4)> {
        let [width, height] = size.map(f64::from);
        let w = [
            clip_from_world.x_axis.w,
            clip_from_world.y_axis.w,
            clip_from_world.z_axis.w,
            clip_from_world.w_axis.w,
        ];
        if width == 0. || height == 0. || !clip_from_world.is_finite() || w != [0., 0., 0., 1.] {
            return None;
        }
        let inverse = clip_from_world.as_dmat4().inverse();
        let world_from_clip = inverse.as_mat4();
        if !world_from_clip.is_finite() {
            return None;
        }
        let texel = self.texel_meters();
        let axes = self.axes.map(DVec3::from_array);
        let grid = |point: DVec3| axes.map(|axis| axis.dot(point) / texel);
        let x = grid(inverse.x_axis.truncate() * (2. / width));
        let y = grid(inverse.y_axis.truncate() * (-2. / height));
        let z = grid(inverse.z_axis.truncate());
        let world_scale = [
            inverse.x_axis,
            inverse.y_axis,
            inverse.z_axis,
            inverse.w_axis,
        ]
        .into_iter()
        .map(|column| column.truncate().abs().max_element())
        .sum::<f64>();
        let shader_roundoff = world_scale * (16. * f64::from(f32::EPSILON)) / texel;
        let first =
            grid(inverse.transform_point3(DVec3::new(-1. + 1. / width, 1. - 1. / height, 0.5)));
        let step = |vector: [f64; 3]| [vector[0].round(), vector[1].round()];
        let x_step = step(x);
        let y_step = step(y);
        if x_step[0].abs() + x_step[1].abs() != 1.
            || y_step[0].abs() + y_step[1].abs() != 1.
            || x_step[0] * y_step[0] + x_step[1] * y_step[1] != 0.
            || z[2] <= 0.
        {
            return None;
        }
        for axis in 0..2 {
            let offset = first[axis] - 0.5;
            let error = (offset - offset.round()).abs()
                + (x[axis] - x_step[axis]).abs() * width
                + (y[axis] - y_step[axis]).abs() * height
                + z[axis].abs()
                + shader_roundoff;
            if error >= 0.125 {
                return None;
            }
        }
        if x[2].abs() * width + y[2].abs() * height >= 0.125 {
            return None;
        }
        let corners: [Point; 8] = std::array::from_fn(|i| {
            let clip = DVec3::new(
                if i & 1 == 0 { -1. } else { 1. },
                if i & 2 == 0 { -1. } else { 1. },
                (i >> 2) as f64,
            );
            inverse.transform_point3(clip).to_array()
        });
        Some((
            self.bounded_receiver_footprint(&corners, texel, world)?,
            world_from_clip,
        ))
    }

    /// Tiles a caster publication can change. Invalidate both the previous and
    /// new footprints on moves, silhouette replacements or bounds changes.
    pub fn caster_tiles(
        &self,
        bounds: WorldBounds,
        apron_meters: f64,
    ) -> Result<TileRect, CoverageError> {
        Ok(self.caster_coverage(bounds, apron_meters)?.0)
    }

    pub(crate) fn caster_coverage(
        &self,
        bounds: WorldBounds,
        apron_meters: f64,
    ) -> Result<(TileRect, [f64; 2]), CoverageError> {
        let bounds = self.project(&bounds.corners(), apron_meters)?;
        Ok((self.cover(&bounds)?, [bounds.min[2], bounds.max[2]]))
    }

    pub(crate) fn texel_meters(&self) -> f64 {
        self.tile_meters / f64::from(self.tile_texels)
    }

    pub(crate) fn tile_texels(&self) -> u32 {
        self.tile_texels
    }

    pub(super) fn export_grid(
        &self,
        apron_texels: u32,
    ) -> Option<mundus_world::shadow_atlas::AtlasGrid> {
        // The native packed producer uses a power-of-two core, so the effective
        // pitch reconstructs the original light-space width without rounding.
        self.tile_texels
            .is_power_of_two()
            .then(|| mundus_world::shadow_atlas::AtlasGrid {
                basis_bits: self.axes.map(|axis| axis.map(f64::to_bits)),
                texel_meters_bits: self.texel_meters().to_bits(),
                core_texels: self.tile_texels,
                apron_texels,
            })
    }

    pub(crate) fn lookup_rows(&self) -> Option<[[f32; 4]; 2]> {
        let rows = std::array::from_fn(|axis| {
            let [x, y, z] = self.axes[axis].map(|component| (component / self.tile_meters) as f32);
            [x, y, z, 0.]
        });
        rows.into_iter()
            .all(|row| row.into_iter().all(f32::is_finite) && row != [0.; 4])
            .then_some(rows)
    }

    pub(crate) fn projected_depth(&self, bounds: WorldBounds) -> Result<[f64; 2], CoverageError> {
        let projected = self.project(&bounds.corners(), 0.)?;
        Ok([projected.min[2], projected.max[2]])
    }

    pub(crate) fn tile_projection(
        &self,
        tile: TileCoord,
        apron: u32,
        [low, high]: [f64; 2],
    ) -> Option<[f32; 16]> {
        let [x, y, z] = self.axes;
        let apron_meters = f64::from(apron) * self.texel_meters();
        let xy = 2. / (self.tile_meters + 2. * apron_meters);
        let depth = 1. / (high - low);
        let center_x = (f64::from(tile.x) + 0.5) * self.tile_meters;
        let center_y = (f64::from(tile.y) + 0.5) * self.tile_meters;
        let matrix = [
            x[0] * xy,
            y[0] * xy,
            z[0] * depth,
            0.,
            x[1] * xy,
            y[1] * xy,
            z[1] * depth,
            0.,
            x[2] * xy,
            y[2] * xy,
            z[2] * depth,
            0.,
            -center_x * xy,
            -center_y * xy,
            -low * depth,
            1.,
        ]
        .map(|entry| entry as f32);
        (low < high
            && xy > 0.
            && depth > 0.
            && (0..3).all(|row| (0..3).any(|col| matrix[4 * col + row] != 0.))
            && matrix.into_iter().all(f32::is_finite))
        .then_some(matrix)
    }

    fn project(&self, points: &[Point], guard: f64) -> Result<LightBounds, CoverageError> {
        if points.is_empty() || !guard.is_finite() || guard < 0. {
            return Err(CoverageError::InvalidInput);
        }
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for &point in points {
            if !point.into_iter().all(f64::is_finite) {
                return Err(CoverageError::InvalidInput);
            }
            for (index, axis) in self.axes.iter().enumerate() {
                let terms = std::array::from_fn::<_, 3, _>(|i| axis[i] * point[i]);
                let dot = terms.iter().sum::<f64>();
                let roundoff = terms.map(f64::abs).iter().sum::<f64>() * (8. * f64::EPSILON);
                let low = (dot - roundoff - guard).next_down();
                let high = (dot + roundoff + guard).next_up();
                if !low.is_finite() || !high.is_finite() {
                    return Err(CoverageError::OutsideGrid);
                }
                min[index] = min[index].min(low);
                max[index] = max[index].max(high);
            }
        }
        Ok(LightBounds { min, max })
    }

    fn cover(&self, bounds: &LightBounds) -> Result<TileRect, CoverageError> {
        fn tile(value: f64) -> Result<i32, CoverageError> {
            let index = value.floor();
            if (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&index) {
                Ok(index as i32)
            } else {
                Err(CoverageError::OutsideGrid)
            }
        }

        let min = TileCoord {
            x: tile((bounds.min[0] / self.tile_meters).next_down())?,
            y: tile((bounds.min[1] / self.tile_meters).next_down())?,
        };
        let max = TileCoord {
            x: tile((bounds.max[0] / self.tile_meters).next_up())?,
            y: tile((bounds.max[1] / self.tile_meters).next_up())?,
        };
        let width = u64::from(max.x.abs_diff(min.x)) + 1;
        let height = u64::from(max.y.abs_diff(min.y)) + 1;
        let count = width
            .checked_mul(height)
            .ok_or(CoverageError::OutsideGrid)?;
        if count > self.tile_limit {
            return Err(CoverageError::TileLimitExceeded {
                required: count,
                limit: self.tile_limit,
            });
        }
        Ok(TileRect { min, max, count })
    }
}

#[derive(Debug)]
pub struct ReceiverFootprint<'a> {
    grid: &'a TileGrid,
    tiles: TileRect,
    bounds: LightBounds,
}

impl ReceiverFootprint<'_> {
    pub fn tiles(&self) -> TileRect {
        self.tiles
    }

    pub(crate) fn grid(&self) -> &TileGrid {
        self.grid
    }

    pub(crate) fn depth(&self) -> [f64; 2] {
        [self.bounds.min[2], self.bounds.max[2]]
    }

    /// Reject only complete projected separations or wholly down-sun casters.
    /// Up-sun distance is deliberately unbounded here. Source demand has to
    /// certify coverage of that column from the world's spatial ownership data.
    pub fn caster_may_reach(&self, bounds: WorldBounds) -> Result<bool, CoverageError> {
        let caster = self.grid.project(&bounds.corners(), 0.)?;
        Ok(caster.max[2] >= self.bounds.min[2]
            && (0..2).all(|i| {
                caster.max[i] >= self.bounds.min[i] && caster.min[i] <= self.bounds.max[i]
            }))
    }
}

fn unit(vector: Point) -> Result<Point, CoverageError> {
    let scale = vector.map(f64::abs).into_iter().fold(0., f64::max);
    if scale == 0. || !vector.into_iter().all(f64::is_finite) {
        return Err(CoverageError::InvalidInput);
    }
    let scaled = vector.map(|axis| axis / scale);
    let length = scaled[0].hypot(scaled[1]).hypot(scaled[2]);
    Ok(scaled.map(|axis| axis / length))
}

fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[cfg(test)]
#[path = "tile_coverage/tests.rs"]
mod tests;

#[cfg(test)]
#[test]
fn complete_stock_footprint_requires_current_texel_lattice() {
    use bevy::math::Vec3;
    let grid = TileGrid::new([0., 0., -1.], 1., 128, 64).unwrap();
    let world = WorldBounds::new([-128., -128., -1.], [128., 128., 256.]).unwrap();
    let size = [128, 128];
    let clip = Mat4::from_scale(Vec3::new(2. / 128., 2. / 128., 1. / 200.));
    assert!(grid.stock_layer_footprint(clip, size, world).is_some());
    let snapped = Mat4::from_translation(Vec3::new(2. / 128., 0., 0.)) * clip;
    let between = Mat4::from_translation(Vec3::new(1. / 128., 0., 0.)) * clip;
    assert!(grid.stock_layer_footprint(snapped, size, world).is_some());
    assert!(grid.stock_layer_footprint(between, size, world).is_none());
}
