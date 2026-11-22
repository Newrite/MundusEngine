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

/// Compact dispatch input using absolute indices in the persistent pose arena.
pub struct TileDispatch {
    pub spans: Vec<[u32; 4]>,
    pub draws: Vec<TileDraw>,
    pub candidate_count: u32,
    pub index_work: u64,
}

pub struct TileDraw {
    pub key: CasterKey,
    pub index_count: u32,
    pub first_output: u32,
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

    pub fn dispatch(
        &self,
        pose_range: impl Fn(PlacementPageId) -> Option<Range<u32>>,
        mesh_indices: impl Fn(CasterKey) -> Option<u32>,
    ) -> Option<TileDispatch> {
        let mut out = TileDispatch {
            spans: Vec::with_capacity(self.spans.len()),
            draws: Vec::new(),
            candidate_count: 0,
            index_work: 0,
        };
        for (key, spans) in self.draws() {
            let index_count = mesh_indices(key)?;
            let draw = u32::try_from(out.draws.len()).ok()?;
            let first_output = out.candidate_count;
            for span in spans {
                let arena = pose_range(span.page)?;
                let start = arena
                    .start
                    .checked_add(u32::try_from(span.poses.start).ok()?)?;
                let end = arena
                    .start
                    .checked_add(u32::try_from(span.poses.end).ok()?)?;
                if end > arena.end || start >= end {
                    return None;
                }
                let count = end - start;
                out.spans.push([start, count, draw, first_output]);
                out.candidate_count = out.candidate_count.checked_add(count)?;
            }
            let candidates = out.candidate_count - first_output;
            out.index_work = out
                .index_work
                .checked_add(u64::from(candidates) * u64::from(index_count))?;
            out.draws.push(TileDraw {
                key,
                index_count,
                first_output,
            });
        }
        Some(out)
    }
}

impl TileDispatch {
    /// Logical bytes for private compacted indices, spans, counted indirect
    /// arguments, projection inputs and the raw timing readback.
    pub fn scratch_bytes(&self) -> u64 {
        4 * u64::from(self.candidate_count)
            + 16 * self.spans.len() as u64
            + 24 * self.draws.len() as u64
            + 160
    }
}
