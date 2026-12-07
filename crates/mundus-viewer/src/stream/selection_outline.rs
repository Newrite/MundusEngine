//! Resolve the Editor's stable selection against the current draw publication.

use super::{PlacementDraws, PlacementPageId, StaticDraws, Stream, authoring::DrawLayout};
use bevy::{math::Vec3, pbr::SelectionDepthDraw};
use std::sync::Arc;

pub(crate) enum OutlinePlacement<'a> {
    Authored(usize),
    Published {
        id: &'a str,
        page: Option<PlacementPageId>,
    },
    Preview,
}

#[derive(Default)]
pub(super) struct OutlineParts {
    parts: Option<Vec<Part>>,
    authored_ordinals: Option<Arc<[usize]>>,
}

struct Part {
    draw: u32,
    // u32::MAX is reserved for ordinary draws. A static batch's row is
    // relative to its resident range and never persists outside this owner.
    row: u32,
}

impl OutlineParts {
    pub(super) fn new(
        enabled: bool,
        part_count: usize,
        authored_ordinals: Option<Arc<[usize]>>,
    ) -> Self {
        Self {
            parts: enabled.then(|| Vec::with_capacity(part_count)),
            authored_ordinals: authored_ordinals.filter(|_| enabled),
        }
    }

    pub(super) fn push(
        &mut self,
        draw: usize,
        subject: usize,
        layout: Option<&DrawLayout>,
        batches: &StaticDraws,
    ) {
        let Some(parts) = &mut self.parts else { return };
        debug_assert_eq!(parts.len(), subject);
        let row = draw
            .checked_sub(batches.start)
            .filter(|&batch| batch < batches.counts.len())
            .map(|batch| {
                layout
                    .expect("selection batch layout")
                    .batch_members(batch)
                    .binary_search(&subject)
                    .expect("selection batch member")
            });
        parts.push(Part {
            draw: u32::try_from(draw).expect("draw is addressable by an Editor tag"),
            row: row.map_or(u32::MAX, |row| {
                u32::try_from(row).expect("static batch row")
            }),
        });
    }

    fn authored_row(&self, ordinal: usize) -> Option<usize> {
        match &self.authored_ordinals {
            Some(ordinals) => ordinals.binary_search(&ordinal).ok(),
            None => Some(ordinal),
        }
    }
}

impl PlacementDraws {
    fn outline_parts(&self, row: usize, draws: &mut Vec<SelectionDepthDraw>) {
        let Some(parts) = &self.outline_parts.parts else {
            return;
        };
        if row >= self.index.placement_count() {
            return;
        }
        draws.extend(
            parts[self.index.draw_range(row)]
                .iter()
                .map(|part| SelectionDepthDraw {
                    entity: self.assets[part.draw as usize].0,
                    row: (part.row != u32::MAX).then_some(part.row),
                }),
        );
    }
}

impl Stream {
    pub(crate) fn outline_room_root(&self, space: &str) -> Option<bevy::prelude::Entity> {
        Some(self.resident.get(space)?.root)
    }

    pub(crate) fn outline_pick_page(&self, space: &str, tag: u32) -> Option<PlacementPageId> {
        self.resident
            .get(space)?
            .pages
            .as_ref()?
            .packed_pick_page(tag.checked_sub(1)?)
    }

    pub(crate) fn outline_draws(
        &self,
        space: &str,
        placement: OutlinePlacement<'_>,
        draws: &mut Vec<SelectionDepthDraw>,
    ) -> Option<()> {
        self.visit_outline_rows(space, placement, |owners, row| {
            owners.outline_parts(row, draws);
        })
    }

    pub(crate) fn selection_bounds(
        &self,
        space: &str,
        placement: OutlinePlacement<'_>,
    ) -> Option<[Vec3; 2]> {
        let mut result = None;
        self.visit_outline_rows(space, placement, |owners, row| {
            if row < owners.index.placement_count() {
                let [lo, hi] = owners.index.placement_bounds(row).world_bounds();
                result = Some(
                    result.map_or([lo, hi], |[min, max]: [Vec3; 2]| [min.min(lo), max.max(hi)]),
                );
            }
        })?;
        result
    }

    fn visit_outline_rows(
        &self,
        space: &str,
        placement: OutlinePlacement<'_>,
        mut visit: impl FnMut(&PlacementDraws, usize),
    ) -> Option<()> {
        let room = self.resident.get(space)?;
        match placement {
            OutlinePlacement::Preview => {
                self.placement_preview_root(space)?;
                visit(&room.placements, 0);
            }
            OutlinePlacement::Authored(ordinal) => {
                let owners = match &room.pages {
                    Some(pages) => &pages.authored_page(ordinal)?.draws,
                    None => &room.placements,
                };
                let row = owners.outline_parts.authored_row(ordinal)?;
                visit(owners, row);
            }
            OutlinePlacement::Published { id, page } => {
                let mut collect = |owners: &PlacementDraws| {
                    if let Some(row) = owners
                        .packed_pick_rows
                        .as_ref()
                        .and_then(|rows| rows.find(id))
                    {
                        visit(owners, row);
                    }
                };
                match &room.pages {
                    Some(pages) => {
                        for (owners, _) in pages.current_forest_page(page?)?.sections() {
                            collect(owners);
                        }
                    }
                    None => collect(&room.placements),
                }
            }
        }
        Some(())
    }
}
