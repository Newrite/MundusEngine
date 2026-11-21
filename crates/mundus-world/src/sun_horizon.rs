//! Conservative remote solar visibility for one terrain cell in an immutable packed room.
mod bake;
mod project;
use crate::{Bounds, Record, Sun, TerrainLayout, WorldError, decode, encode, invalid};
pub use bake::{SunHorizonSource, bake};
use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "sun-horizon/";

/// Each side stores an upper height threshold for every point of its interval.
/// Side zero exits along X, side one along Z, with their signs selected by the sun.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SunHorizon {
    version: u32,
    input: [u8; 32],
    space: String,
    coord: [u32; 2],
    rect: [[f32; 2]; 2],
    sun_direction: [f32; 3],
    pub heights: [Vec<f32>; 2],
}

impl Record for SunHorizon {
    const NAME: &'static str = "sun horizon";
    const CURRENT_VERSION: u32 = 1;
    fn version(&self) -> u32 {
        self.version
    }
}
impl SunHorizon {
    pub fn key(space: &str, coord: [u32; 2]) -> String {
        format!(
            "{PREFIX}{}/{}-{}.json",
            blake3::hash(space.as_bytes()).to_hex(),
            coord[0],
            coord[1]
        )
    }
    pub fn to_bytes(&self) -> Result<Vec<u8>, WorldError> {
        encode(self)
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        let record: Self = decode(bytes)?;
        let n = record.heights[0].len();
        if n == 0
            || n > (1 << 24)
            || record.heights[1].len() != n
            || !record.heights.iter().flatten().all(|v| v.is_finite())
        {
            return Err(invalid("invalid sun horizon intervals"));
        }
        Ok(record)
    }
    pub fn matches(
        &self,
        input: &[u8; 32],
        space: &str,
        coord: [u32; 2],
        layout: TerrainLayout,
        domain: Bounds,
        sun: Sun,
    ) -> bool {
        self.input == *input
            && self.space == space
            && self.coord == coord
            && self.sun_direction == sun.direction
            && layout.page_bounds(coord) == Some(self.rect)
            && self.rect
                == [
                    [domain.min[0], domain.min[2]],
                    [domain.max[0], domain.max[2]],
                ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn different_page_world_stamp_sun_and_version_are_rejected() {
        let layout = TerrainLayout {
            origin: [0., 0.],
            spacing: 1.,
            dimensions: [33, 33],
        };
        let rect = layout.page_bounds([0, 0]).unwrap();
        let domain = Bounds {
            min: [0., -2., 0.],
            max: [16., 9., 16.],
        };
        let sun = Sun {
            direction: [0.5, -1., 0.2],
            color: [1.; 3],
            illuminance: 1.,
            shadows: true,
            shadow_distance: 100.,
        };
        let mut r = SunHorizon {
            version: 1,
            input: [1; 32],
            space: "ridge".into(),
            coord: [0, 0],
            rect,
            sun_direction: sun.direction,
            heights: [vec![1.], vec![2.]],
        };
        assert!(r.matches(&[1; 32], "ridge", [0, 0], layout, domain, sun));
        assert!(!r.matches(&[2; 32], "ridge", [0, 0], layout, domain, sun));
        assert!(!r.matches(&[1; 32], "ridge", [1, 0], layout, domain, sun));
        assert!(!r.matches(
            &[1; 32],
            "ridge",
            [0, 0],
            layout,
            domain,
            Sun {
                direction: [0.5, -0.5, 0.2],
                ..sun
            }
        ));
        r.version = 0;
        assert!(SunHorizon::from_bytes(&r.to_bytes().unwrap()).is_err());
    }
}
