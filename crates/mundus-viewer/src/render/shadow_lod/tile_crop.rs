//! Integer-aligned crop of an existing orthographic depth projection.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_the_same_texel_centers_and_retains_depth() {
        let crop = TileCrop::new(256, 32, 64, 128).unwrap();
        let [scale, offset_x, offset_y] = crop.clip_remap();
        let x = 2. * 32.5 / 256. - 1.;
        let y = 1. - 2. * 64.5 / 256.;
        assert_eq!(scale * x + offset_x, 2. * 0.5 / 128. - 1.);
        assert_eq!(scale * y + offset_y, 1. - 2. * 0.5 / 128.);
        assert_eq!(crop.origin(), [32, 64]);
        assert_eq!(crop.side(), 128);
    }

    #[test]
    fn rejects_out_of_coverage_or_inexact_scale() {
        assert!(TileCrop::new(256, 129, 64, 128).is_none());
        assert!(TileCrop::new(256, 0, u32::MAX, 128).is_none());
        assert!(TileCrop::new(256, 0, 0, 0).is_none());
        assert!(TileCrop::new(256, 8, 8, 100).is_none());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TileCrop {
    origin: [u32; 2],
    source: u32,
    side: u32,
}

impl TileCrop {
    pub fn new(source: u32, left: u32, top: u32, side: u32) -> Option<Self> {
        // Powers of two preserve the scale exactly. Device limits keep pixel
        // coordinates exactly representable in the shader's f32 projection.
        if !source.is_power_of_two()
            || !side.is_power_of_two()
            || source > (1 << 23)
            || left.checked_add(side)? > source
            || top.checked_add(side)? > source
        {
            return None;
        }
        Some(Self {
            origin: [left, top],
            source,
            side,
        })
    }

    pub fn origin(self) -> [u32; 2] {
        self.origin
    }

    pub fn side(self) -> u32 {
        self.side
    }

    /// Scale both clip XY coordinates and add the offsets multiplied by clip W.
    /// Leave clip Z and W intact. The source and destination use reverse-Z.
    pub fn clip_remap(self) -> [f32; 3] {
        let source = self.source as f32;
        let side = self.side as f32;
        let [left, top] = self.origin.map(|value| value as f32);
        [
            source / side,
            (source - side - 2. * left) / side,
            (side - source + 2. * top) / side,
        ]
    }
}
