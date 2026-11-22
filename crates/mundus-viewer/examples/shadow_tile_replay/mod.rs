// Inputs recorded by c3-post-lod-turn/fixed-footprint.py and actual-footprint-witness.json.
// These describe the replay only. The coverage API accepts arbitrary sun, views and grids.
pub const SUN_DIRECTION: [f64; 3] = [0.76, -0.37, 0.53];
pub const TEXEL_METERS: f64 = 6.076171875;
pub const GUARD_METERS: f64 = 49.22881385815013;
const LAST_SPLIT: f64 = 5800.;
const FIRST_SPLIT: f64 = 40.;
const ASPECT: f64 = 3440. / 1440.;
pub const TILE_LIMIT: u64 = 1024;

type Point = [f64; 3];

fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub fn receiver_corners(position: Point, q: [f64; 4]) -> [Point; 8] {
    let near = FIRST_SPLIT * (LAST_SPLIT / FIRST_SPLIT).powf(2. / 3.) * 0.8;
    let half_fov = std::f64::consts::FRAC_PI_8.tan();
    let rotation = [q[0], q[1], q[2]];
    std::array::from_fn(|i| {
        let distance = if i < 4 { near } else { LAST_SPLIT };
        let scale = half_fov * distance;
        let horizontal = if i & 1 == 0 { scale } else { -scale };
        let vertical = if i & 2 == 0 { scale } else { -scale };
        let local = [horizontal * ASPECT, vertical, -distance];
        let doubled = cross(rotation, local).map(|value| 2. * value);
        let perpendicular = cross(rotation, doubled);
        std::array::from_fn(|i| local[i] + q[3] * doubled[i] + perpendicular[i] + position[i])
    })
}
