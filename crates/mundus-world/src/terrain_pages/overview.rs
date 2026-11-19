use super::{TerrainLayout, TerrainTile};

impl TerrainLayout {
    /// Whether the cooked layout needs overview tiles beyond its local page window.
    pub fn requires_overview(&self) -> bool {
        const LOCAL_WINDOW_PAGES: u32 = 5;
        self.page_counts()
            .into_iter()
            .any(|count| count > LOCAL_WINDOW_PAGES)
    }

    /// All required overview products, in level order and then row order.
    pub fn overview_tiles(&self) -> impl Iterator<Item = TerrainTile> {
        let max_level = self
            .overview_root()
            .filter(|_| self.requires_overview())
            .map_or(0, |root| root.level);
        let counts = self.page_counts();
        (1..=max_level).flat_map(move |level| {
            let [columns, rows] = counts.map(|count| count.div_ceil(1 << level));
            (0..rows).flat_map(move |z| {
                (0..columns).map(move |x| TerrainTile {
                    level,
                    coord: [x, z],
                })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_is_required_only_beyond_the_local_page_window() {
        let layout = |dimensions| TerrainLayout {
            origin: [0.0; 2],
            spacing: 1.0,
            dimensions,
        };
        for dimensions in [[1, 82], [81, 81]] {
            let layout = layout(dimensions);
            assert!(!layout.requires_overview());
            assert_eq!(layout.overview_tiles().count(), 0);
        }
        for dimensions in [[82, 2], [2, 82]] {
            let layout = layout(dimensions);
            assert!(layout.requires_overview());
            assert_eq!(layout.overview_tiles().count(), 6);
            assert_eq!(layout.overview_tiles().last(), layout.overview_root());
        }
        let huge = layout([2, u32::MAX]);
        assert_eq!(
            huge.overview_tiles().nth(1),
            Some(TerrainTile {
                level: 1,
                coord: [0, 1],
            }),
        );
    }
}
