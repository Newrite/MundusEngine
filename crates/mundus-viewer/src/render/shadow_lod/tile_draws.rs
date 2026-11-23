//! Batches one tile's cooked caster ranges without walking its instance records.

use super::{
    tile_coverage::TileCoord,
    tile_payload::{CasterKey, ShadowPagePayloads},
};
use mundus_world::PlacementPageId;
use std::{mem::size_of, num::NonZeroU32, ops::Range};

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

#[derive(Clone, Copy)]
pub struct TileDraw {
    pub key: CasterKey,
    pub index_count: u32,
    pub first_output: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchCursor {
    span: usize,
    used: u32,
}

#[derive(Clone, Copy)]
pub struct DispatchCapacity {
    pub work: u64,
    pub scratch: u64,
    pub span_count: usize,
    pub storage_buffer: u64,
    pub indirect_buffer: u64,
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
            let index_count = NonZeroU32::new(mesh_indices(key)?)?.get();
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

    pub fn complete(&self, cursor: DispatchCursor) -> bool {
        cursor.span == self.spans.len()
    }

    pub fn minimum_work(&self, cursor: DispatchCursor) -> Option<u64> {
        let draw = self.spans.get(cursor.span)?[2] as usize;
        Some(u64::from(self.draws.get(draw)?.index_count))
    }

    /// Take the next contiguous range of source poses fitting the measured
    /// frame time and the GPU buffer limits. A span can cross frame boundaries.
    pub fn chunk(
        &self,
        mut cursor: DispatchCursor,
        capacity: &DispatchCapacity,
    ) -> Option<(Self, DispatchCursor)> {
        let mut chunk = Self {
            spans: Vec::new(),
            draws: Vec::new(),
            candidate_count: 0,
            index_work: 0,
        };
        let mut last_source_draw = None;
        while let Some(&[first, count, draw, _]) = self.spans.get(cursor.span) {
            let draw_index = draw as usize;
            let source = *self.draws.get(draw_index)?;
            let new_draw = last_source_draw != Some(draw);
            let draws = chunk.draws.len() as u64 + u64::from(new_draw);
            let spans = chunk.spans.len() + 1;
            if spans > capacity.span_count
                || 16 * spans as u64 > capacity.storage_buffer
                || 4 * draws > capacity.storage_buffer
                || 20 * draws > capacity.indirect_buffer
            {
                break;
            }
            let fixed_bytes = chunk.scratch_bytes() + 16 + 24 * u64::from(new_draw);
            let limit = (capacity.scratch.saturating_sub(fixed_bytes) / 4)
                .min((capacity.storage_buffer / 4).saturating_sub(u64::from(chunk.candidate_count)))
                .min(
                    capacity.work.saturating_sub(chunk.index_work) / u64::from(source.index_count),
                );
            let available = count - cursor.used;
            let part = u64::from(available).min(limit) as u32;
            if part == 0 {
                break;
            }
            if new_draw {
                chunk.draws.push(TileDraw {
                    first_output: chunk.candidate_count,
                    ..source
                });
                last_source_draw = Some(draw);
            }
            let index = chunk.draws.len() - 1;
            chunk.spans.push([
                first + cursor.used,
                part,
                u32::try_from(index).ok()?,
                chunk.draws[index].first_output,
            ]);
            chunk.candidate_count += part;
            chunk.index_work += u64::from(part) * u64::from(source.index_count);
            if part != available {
                cursor.used += part;
                break;
            }
            cursor.span += 1;
            cursor.used = 0;
        }
        (!chunk.spans.is_empty()).then_some((chunk, cursor))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tile_payload::{CasterAlpha, CasterGeometry};
    use super::*;

    #[test]
    fn chunks_rebase_draws_and_partition_absolute_pose_ranges() {
        let key = |mesh| CasterKey {
            geometry: CasterGeometry::Mesh(mesh),
            alpha: CasterAlpha::Opaque,
        };
        let full = TileDispatch {
            spans: vec![[18, 3, 0, 0], [50, 6, 0, 0], [234, 4, 1, 9]],
            draws: vec![
                TileDraw {
                    key: key(0),
                    index_count: 3,
                    first_output: 0,
                },
                TileDraw {
                    key: key(1),
                    index_count: 5,
                    first_output: 9,
                },
            ],
            candidate_count: 13,
            index_work: 47,
        };
        let capacity = DispatchCapacity {
            work: 20,
            scratch: 295,
            span_count: 2,
            storage_buffer: 256,
            indirect_buffer: 256,
        };
        assert_eq!(full.minimum_work(DispatchCursor::default()), Some(3));
        let (first, cursor) = full.chunk(DispatchCursor::default(), &capacity).unwrap();
        assert_eq!(first.spans, [[18, 3, 0, 0], [50, 3, 0, 0]]);
        let (second, cursor) = full.chunk(cursor, &capacity).unwrap();
        assert_eq!(second.spans, [[53, 3, 0, 0], [234, 2, 1, 3]]);
        assert_eq!(second.draws[1].first_output, 3);
        assert_eq!(full.minimum_work(cursor), Some(5));
        let (third, cursor) = full.chunk(cursor, &capacity).unwrap();
        assert_eq!(third.spans, [[236, 2, 0, 0]]);
        assert_eq!(third.draws[0].key, key(1));
        assert_eq!(
            first.index_work + second.index_work + third.index_work,
            full.index_work
        );
        assert!(full.complete(cursor));
        assert!(full.minimum_work(cursor).is_none());
        assert!(full.chunk(cursor, &capacity).is_none());
        assert!(
            full.chunk(
                DispatchCursor::default(),
                &DispatchCapacity {
                    work: 2,
                    ..capacity
                }
            )
            .is_none()
        );
    }
}
