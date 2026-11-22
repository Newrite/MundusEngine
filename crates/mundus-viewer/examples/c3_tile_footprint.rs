//! Replay the archived Coastal Highlands camera sweep with fixed directional tiles.
//! The measured counts describe geometric demand and exclude cache validity and GPU work.

use std::{error::Error, fs, path::PathBuf};

#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the replay uses the receiver side of the footprint API"
    )
)]
#[path = "../src/render/shadow_lod/tile_coverage.rs"]
mod tile_coverage;
use tile_coverage::{TileGrid, TileRect};

// Inputs recorded by c3-post-lod-turn/fixed-footprint.py and actual-footprint-witness.json.
// These describe the replay only. The coverage API accepts arbitrary sun, views and grids.
const SUN_DIRECTION: [f64; 3] = [0.76, -0.37, 0.53];
const TEXEL_METERS: f64 = 6.076171875;
const GUARD_METERS: f64 = 49.22881385815013;
const LAST_SPLIT: f64 = 5800.;
const FIRST_SPLIT: f64 = 40.;
const ASPECT: f64 = 3440. / 1440.;
const TILE_LIMIT: u64 = 1024;

type Point = [f64; 3];

fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn receiver_corners(position: Point, q: [f64; 4]) -> [Point; 8] {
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

#[derive(Default)]
struct Counts {
    previous: Option<TileRect>,
    demand: Vec<u64>,
    new_demand: Vec<u64>,
    first_return: Option<(usize, u64, u64)>,
}

impl Counts {
    fn observe(&mut self, row: usize, leg: &str, rect: TileRect) {
        let demand = rect.count();
        let overlap = self.previous.map_or(0, |last| rect.overlap_count(last));
        self.demand.push(demand);
        if self.previous.is_some() {
            self.new_demand.push(demand - overlap);
        }
        if leg == "2" && self.first_return.is_none() {
            self.first_return = Some((row, demand, demand - overlap));
        }
        self.previous = Some(rect);
    }
}

fn quantiles(samples: &mut [u64]) -> [u64; 3] {
    samples.sort_unstable();
    [50, 95, 99].map(|rank| samples[(samples.len() * rank).div_ceil(100) - 1])
}

fn main() -> Result<(), Box<dyn Error>> {
    let flight = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("expected a flight.csv path")?;
    let csv = fs::read_to_string(flight)?;
    let mut lines = csv.trim_start_matches('\u{feff}').lines();
    let headers = lines
        .next()
        .ok_or("empty flight CSV")?
        .split(',')
        .collect::<Vec<_>>();
    let column = |name: &str| -> Result<usize, Box<dyn Error>> {
        headers
            .iter()
            .position(|&header| header == name)
            .ok_or_else(|| format!("missing {name}").into())
    };
    let [guard, speed, leg] = [column("guard")?, column("speed")?, column("leg")?];
    let position = [
        column("actual_x")?,
        column("actual_y")?,
        column("actual_z")?,
    ];
    let rotation = [
        column("actual_qx")?,
        column("actual_qy")?,
        column("actual_qz")?,
        column("actual_qw")?,
    ];
    let tile_sizes = [64, 128, 256];
    let grids = tile_sizes.map(|size| TileGrid::new(SUN_DIRECTION, TEXEL_METERS, size, TILE_LIMIT));
    let [small, medium, large] = grids;
    let grids = [small?, medium?, large?];
    let mut counts = [Counts::default(), Counts::default(), Counts::default()];
    for (index, line) in lines.enumerate() {
        let fields = line.split(',').collect::<Vec<_>>();
        if line.contains('"') || fields.len() != headers.len() {
            return Err(
                format!("unsupported flight CSV record at flight row {}", index + 1).into(),
            );
        }
        if fields[guard] != "accepted" || fields[speed].parse::<f64>()? == 0. {
            continue;
        }
        let [x, y, z] = position.map(|i| fields[i].parse());
        let [qx, qy, qz, qw] = rotation.map(|i| fields[i].parse());
        let corners = receiver_corners([x?, y?, z?], [qx?, qy?, qz?, qw?]);
        for (grid, count) in grids.iter().zip(&mut counts) {
            let footprint = grid.receiver_footprint(&corners, GUARD_METERS)?;
            count.observe(index + 1, fields[leg], footprint.tiles());
        }
    }
    if counts[0].new_demand.is_empty() {
        return Err("expected at least two accepted moving rows".into());
    }
    println!(
        "tile_texels,moving_rows,demand_p50,p95,p99,max,new_from_previous_p50,p95,p99,max,return_row,return_demand,return_new,peak_nominal_d32_bytes"
    );
    for (size, mut count) in tile_sizes.into_iter().zip(counts) {
        let [d50, d95, d99] = quantiles(&mut count.demand);
        let [n50, n95, n99] = quantiles(&mut count.new_demand);
        let peak = *count.demand.last().ok_or("missing demand")?;
        let peak_new = count.new_demand.last().ok_or("missing new demand")?;
        let (turn, turn_demand, turn_new) =
            count.first_return.ok_or("missing accepted return leg")?;
        let bytes = peak * u64::from(size).pow(2) * 4;
        let rows = count.demand.len();
        println!(
            "{size},{rows},{d50},{d95},{d99},{peak},{n50},{n95},{n99},{peak_new},{turn},{turn_demand},{turn_new},{bytes}"
        );
    }
    Ok(())
}
