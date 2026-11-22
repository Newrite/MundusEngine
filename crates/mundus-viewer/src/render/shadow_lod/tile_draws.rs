//! Batches one tile's cooked caster ranges without walking its instance records.

use super::{
    tile_coverage::TileCoord,
    tile_payload::{CasterKey, ShadowPagePayloads},
};
use mundus_world::PlacementPageId;
use std::{mem::size_of, ops::Range};

pub struct TileCasterSpan {
    pub key: CasterKey,
    pub page: PlacementPageId,
    pub poses: Range<usize>,
}

/// The uploaded pose ranges for one key can share one geometrical draw and
/// one immutable alpha binding. The span order also fixes compaction ranges.
pub struct TileCasterBatches {
    spans: Box<[TileCasterSpan]>,
}

impl TileCasterBatches {
    /// The receiver still requires the catalog's physical draw/alpha receipts
    /// before admitting native work. This plan only describes valid CPU inputs.
    pub fn plan(
        payloads: &ShadowPagePayloads,
        tile: TileCoord,
        scratch_bytes: usize,
    ) -> Option<Self> {
        let column = payloads.column(tile)?;
        let groups = column.clone().try_fold(0usize, |total, (_, packet)| {
            if packet.unresolved != 0 {
                return None;
            }
            total.checked_add(packet.groups.len())
        })?;
        if groups.checked_mul(size_of::<TileCasterSpan>())? > scratch_bytes {
            return None;
        }
        let mut spans = Vec::new();
        spans.try_reserve_exact(groups).ok()?;
        for (page, packet) in column {
            spans.extend(packet.groups.iter().map(|group| TileCasterSpan {
                key: group.key,
                page,
                poses: group.instances.clone(),
            }));
        }
        spans.sort_unstable_by_key(|span| (span.key, span.page, span.poses.start));
        Some(Self {
            spans: spans.into_boxed_slice(),
        })
    }

    pub fn draws(&self) -> impl Iterator<Item = (CasterKey, &[TileCasterSpan])> {
        self.spans
            .chunk_by(|a, b| a.key == b.key)
            .map(|spans| (spans[0].key, spans))
    }
}
