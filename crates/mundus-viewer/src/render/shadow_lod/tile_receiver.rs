//! Serialize one certified receiver table for a submission-scoped GPU binding.

use super::{tile_atlas::ReceiverTile, tile_coverage::ReceiverFootprint};

const HEADER_BYTES: usize = 64;
const ENTRY_BYTES: usize = 80;
const EMPTY: i32 = -1;
pub(super) const SELECTION_OFFSET: u64 = 48;

/// Contains only the exact ordered entries produced by one receiver preflight.
/// Its GPU upload and reads belong to that same queue submission.
pub struct ReceiverTable {
    bytes: Vec<u8>,
}

impl ReceiverTable {
    pub fn byte_len(footprint: &ReceiverFootprint<'_>) -> Option<usize> {
        usize::try_from(u32::try_from(footprint.tiles().count()).ok()?)
            .ok()?
            .checked_mul(ENTRY_BYTES)?
            .checked_add(HEADER_BYTES)
    }

    pub fn encode(
        footprint: &ReceiverFootprint<'_>,
        entries: &[ReceiverTile],
        byte_limit: usize,
    ) -> Option<Self> {
        let tiles = footprint.tiles();
        if usize::try_from(tiles.count()).ok()? != entries.len() {
            return None;
        }
        let rect = tiles.grid_rect()?;
        let rows = footprint.grid().lookup_rows()?;
        let size = Self::byte_len(footprint)?;
        if size > byte_limit {
            return None;
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).ok()?;
        bytes.extend(rows.into_iter().flatten().flat_map(f32::to_le_bytes));
        bytes.extend(rect.into_iter().flat_map(i32::to_le_bytes));
        bytes.extend([u32::MAX, 0, 0, 0].into_iter().flat_map(u32::to_le_bytes));
        for (expected, entry) in tiles.iter().zip(entries) {
            let (tile, layer, projection) = match entry {
                ReceiverTile::Empty(tile) => (*tile, EMPTY, [0.; 16]),
                ReceiverTile::Resident(entry) => (
                    entry.tile,
                    i32::try_from(entry.layer).ok()?,
                    entry.projection.clip_from_world(),
                ),
            };
            if tile != expected {
                return None;
            }
            bytes.extend([layer, 0, 0, 0].into_iter().flat_map(i32::to_le_bytes));
            bytes.extend(projection.into_iter().flat_map(f32::to_le_bytes));
        }
        Some(Self { bytes })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Arm only the far cascades owned by the exact prepared overlay binding.
    pub fn select_sun(mut self, light_index: u32, cascades: u32) -> Option<Self> {
        if cascades == 0 || (cascades & !0b1100) != 0 {
            return None;
        }
        self.bytes[48..52].copy_from_slice(&light_index.to_le_bytes());
        self.bytes[52..56].copy_from_slice(&cascades.to_le_bytes());
        Some(self)
    }

    /// Keep the table on stock visibility until a same-submission encoder
    /// enables the two selection words after the private overlay pass.
    pub(super) fn dormant_selection(&mut self) -> [u8; 8] {
        let offset = SELECTION_OFFSET as usize;
        let selection = self.bytes[offset..offset + 8].try_into().unwrap();
        self.bytes[offset..offset + 8].fill(0);
        selection
    }

    pub(super) fn disabled_storage() -> [u8; HEADER_BYTES + ENTRY_BYTES] {
        [0; HEADER_BYTES + ENTRY_BYTES]
    }
}

#[cfg(test)]
mod tests {
    use super::super::tile_coverage::{TileCoord, TileGrid};
    use super::*;

    #[test]
    fn serializes_ordered_entries_and_bounds_storage() {
        let grid = TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap();
        let footprint = grid
            .receiver_footprint(&[[8., 8., 0.], [24., 8., 0.]], 1.)
            .unwrap();
        let entries = [
            ReceiverTile::Empty(TileCoord { x: 0, y: 0 }),
            ReceiverTile::Empty(TileCoord { x: 1, y: 0 }),
        ];
        let size = HEADER_BYTES + 2 * ENTRY_BYTES;
        let table = ReceiverTable::encode(&footprint, &entries, size).unwrap();
        assert_eq!(table.bytes().len(), size);
        let word =
            |offset| i32::from_le_bytes(table.bytes()[offset..offset + 4].try_into().unwrap());
        assert_eq!([word(32), word(36), word(40), word(44)], [0, 0, 2, 1]);
        assert_eq!(
            [word(HEADER_BYTES), word(HEADER_BYTES + ENTRY_BYTES)],
            [-1, -1]
        );
        let mut selected = table.select_sun(1, 0b1100).unwrap();
        assert_eq!(selected.dormant_selection(), [1, 0, 0, 0, 12, 0, 0, 0]);
        assert_eq!(selected.bytes()[48..56], [0; 8]);
        assert_eq!(ReceiverTable::disabled_storage()[48..56], [0; 8]);
        assert!(ReceiverTable::encode(&footprint, &entries, size - 1).is_none());
        assert!(ReceiverTable::encode(&footprint, &entries[..1], size).is_none());
        assert!(ReceiverTable::encode(&footprint, &[entries[1], entries[0]], size).is_none());
    }
}
