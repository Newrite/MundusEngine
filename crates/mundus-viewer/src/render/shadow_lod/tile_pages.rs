//! Caster page coverage and work admission for one directional tile generation.

use super::tile_coverage::{TileCoord, TileGrid, TileRect, WorldBounds};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRevision {
    pub draw_generation: u64,
    pub alpha_generation: Option<u64>,
}

#[derive(Debug)]
struct Page {
    tiles: TileRect,
    needs_alpha: bool,
    revision: u64,
    descriptor_revision: u64,
    ready: Option<PageRevision>,
    depth: Option<[f64; 2]>,
}

#[derive(Debug)]
struct Column<Id> {
    pages: BTreeSet<Id>,
    pending: usize,
    revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogError {
    CoverageLimit,
    IncompleteCatalog,
    UnknownPage,
    MissingAlpha,
    StalePage,
    InvalidGridCoverage,
}

enum CatalogState {
    Building(usize),
    Complete,
    CapacityExceeded,
    Invalidated,
}

#[derive(Clone, Copy)]
enum CoverageAuthority {
    Draws,
    PackedDepth { staging_bytes: u64 },
}

#[derive(Clone, Debug)]
pub struct PageRequest<Id> {
    id: Id,
    generation: Arc<()>,
    revision: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct PageDescriptor<Id>(PageRequest<Id>);

/// The streamer supplies the geometry bounds of all cooked descriptors,
/// including pages whose data or draws have yet to become resident.
pub struct TilePages<Id> {
    generation: Arc<()>,
    state: CatalogState,
    page_links: u64,
    link_limit: u64,
    revision: u64,
    descriptor_revision: u64,
    grid: Option<(Arc<TileGrid>, u32)>,
    authority: CoverageAuthority,
    pages: BTreeMap<Id, Page>,
    columns: BTreeMap<TileCoord, Column<Id>>,
}

impl<Id: Copy + Ord> TilePages<Id> {
    pub fn new(expected: usize, link_limit: u64) -> Self {
        Self {
            generation: Arc::new(()),
            state: CatalogState::Building(expected),
            page_links: 0,
            link_limit,
            revision: 0,
            descriptor_revision: 0,
            grid: None,
            authority: CoverageAuthority::Draws,
            pages: BTreeMap::new(),
            columns: BTreeMap::new(),
        }
    }

    pub(crate) fn with_grid(
        expected: usize,
        link_limit: u64,
        grid: Arc<TileGrid>,
        apron: u32,
    ) -> Self {
        Self {
            grid: Some((grid, apron)),
            ..Self::new(expected, link_limit)
        }
    }

    /// The caller owns the exact immutable packed-source and derived catalog
    /// comparison. Depth restore reserves staging without claiming live draws.
    pub(super) fn for_packed_depth(
        expected: usize,
        link_limit: u64,
        grid: Arc<TileGrid>,
        apron: u32,
        staging_bytes: u64,
    ) -> Self {
        Self {
            authority: CoverageAuthority::PackedDepth { staging_bytes },
            ..Self::with_grid(expected, link_limit, grid, apron)
        }
    }

    pub(crate) fn covers_grid(&self, grid: &TileGrid, apron: u32) -> bool {
        self.grid
            .as_ref()
            .is_some_and(|(owned, guard)| std::ptr::eq(&**owned, grid) && *guard == apron)
    }

    pub(crate) fn owns_grid(&self, grid: &TileGrid) -> bool {
        self.grid
            .as_ref()
            .is_some_and(|(owned, _)| std::ptr::eq(&**owned, grid))
    }

    pub(crate) fn grid(&self) -> Option<&Arc<TileGrid>> {
        self.grid.as_ref().map(|(grid, _)| grid)
    }

    pub(crate) fn set_bounded_page(
        &mut self,
        id: Id,
        bounds: WorldBounds,
        needs_alpha: bool,
    ) -> Result<(), CatalogError> {
        let (grid, apron) = self
            .grid
            .as_ref()
            .ok_or(CatalogError::InvalidGridCoverage)?;
        let (tiles, depth) = grid
            .caster_coverage(bounds, f64::from(*apron) * grid.texel_meters())
            .map_err(|_| CatalogError::InvalidGridCoverage)?;
        self.set_descriptor(id, tiles, needs_alpha, Some(depth))
    }

    /// Install an authoritative page descriptor or update both sides of a cell edit.
    /// On capacity failure the prior graph stays intact and coverage becomes unknown.
    pub fn set_page(
        &mut self,
        id: Id,
        tiles: TileRect,
        needs_alpha: bool,
    ) -> Result<(), CatalogError> {
        if self.grid.is_some() {
            return Err(CatalogError::InvalidGridCoverage);
        }
        self.set_descriptor(id, tiles, needs_alpha, None)
    }

    fn set_descriptor(
        &mut self,
        id: Id,
        tiles: TileRect,
        needs_alpha: bool,
        depth: Option<[f64; 2]>,
    ) -> Result<(), CatalogError> {
        let old = self.pages.get(&id).map_or(0, |page| page.tiles.count());
        let count = (self.page_links - old).checked_add(tiles.count());
        let Some(count) = count.filter(|&count| count <= self.link_limit) else {
            self.state = CatalogState::CapacityExceeded;
            self.generation = Arc::new(());
            return Err(CatalogError::CoverageLimit);
        };
        self.remove_page(id);
        let revision = self.next_revision();
        self.descriptor_revision = revision;
        for tile in tiles.iter() {
            let column = self.columns.entry(tile).or_insert_with(|| Column {
                pages: BTreeSet::new(),
                pending: 0,
                revision,
            });
            column.pages.insert(id);
            column.pending += 1;
            column.revision = revision;
        }
        self.pages.insert(
            id,
            Page {
                tiles,
                needs_alpha,
                revision,
                descriptor_revision: revision,
                ready: None,
                depth,
            },
        );
        self.page_links = count;
        Ok(())
    }

    /// Catalog deletion removes the old influence. Eviction uses `withdraw_page`.
    pub fn remove_page(&mut self, id: Id) {
        let Some(page) = self.pages.remove(&id) else {
            return;
        };
        self.page_links -= page.tiles.count();
        let revision = self.next_revision();
        self.descriptor_revision = revision;
        // An empty column retains no allocation. Its old ticket is distinguished
        // from implicit empty coverage by the changed column revision.
        for tile in page.tiles.iter() {
            let Some(column) = self.columns.get_mut(&tile) else {
                continue;
            };
            column.pages.remove(&id);
            column.pending -= usize::from(page.ready.is_none());
            column.revision = revision;
            if column.pages.is_empty() {
                self.columns.remove(&tile);
            }
        }
    }

    /// Closes coverage only after the validated source has supplied every page.
    pub fn finish_catalog(&mut self) -> Result<(), CatalogError> {
        match self.state {
            CatalogState::Complete => Ok(()),
            CatalogState::Building(count) if count == self.pages.len() => {
                self.state = CatalogState::Complete;
                Ok(())
            }
            CatalogState::Building(_) => Err(CatalogError::IncompleteCatalog),
            CatalogState::CapacityExceeded => Err(CatalogError::CoverageLimit),
            CatalogState::Invalidated => Err(CatalogError::IncompleteCatalog),
        }
    }

    pub fn page_links(&self) -> u64 {
        self.page_links
    }

    pub(crate) fn nonempty_columns(&self) -> Option<impl ExactSizeIterator<Item = TileCoord> + '_> {
        matches!(self.state, CatalogState::Complete).then(|| self.columns.keys().copied())
    }

    pub(crate) fn known_empty(&self, tile: TileCoord) -> bool {
        matches!(self.state, CatalogState::Complete) && !self.columns.contains_key(&tile)
    }

    /// An edit without complete replacement bounds may influence even an empty
    /// column. Its prior catalog and every outstanding job become unusable.
    pub(crate) fn invalidate_source(&mut self) {
        self.state = CatalogState::Invalidated;
        self.generation = Arc::new(());
    }
    pub fn required_pages(
        &self,
        tile: TileCoord,
    ) -> Result<impl Iterator<Item = Id> + Clone + '_, CatalogError> {
        if !matches!(self.state, CatalogState::Complete) {
            return Err(CatalogError::IncompleteCatalog);
        }
        Ok(self
            .columns
            .get(&tile)
            .into_iter()
            .flat_map(|column| column.pages.iter().copied()))
    }

    /// Available only from the complete grid-indexed catalog. Each depth range
    /// includes an outward error bound for the full authored page geometry.
    pub(crate) fn producing_depth(&self, tile: TileCoord, required: [f64; 2]) -> Option<[f64; 2]> {
        self.grid.as_ref()?;
        self.stamp(tile)?;
        self.required_pages(tile)
            .ok()?
            .try_fold(required, |range, id| {
                let [low, high] = self.pages.get(&id)?.depth?;
                Some([range[0].min(low), range[1].max(high)])
            })
    }

    /// Capture a ticket for preparing the current source and material inputs.
    pub fn request_page(&self, id: Id) -> Option<PageRequest<Id>> {
        if !matches!(self.authority, CoverageAuthority::Draws) {
            return None;
        }
        Some(PageRequest {
            id,
            generation: Arc::clone(&self.generation),
            revision: self.pages.get(&id)?.revision,
        })
    }

    pub(crate) fn page_needs_draws(&self, id: Id) -> bool {
        self.pages.get(&id).is_some_and(|page| page.ready.is_none())
    }

    pub(crate) fn request_descriptor(&self, id: Id) -> Option<PageDescriptor<Id>> {
        if !matches!(self.state, CatalogState::Complete) {
            return None;
        }
        Some(PageDescriptor(PageRequest {
            id,
            generation: Arc::clone(&self.generation),
            revision: self.pages.get(&id)?.descriptor_revision,
        }))
    }

    pub(crate) fn descriptor_current(&self, PageDescriptor(request): &PageDescriptor<Id>) -> bool {
        matches!(self.state, CatalogState::Complete)
            && Arc::ptr_eq(&self.generation, &request.generation)
            && self
                .pages
                .get(&request.id)
                .is_some_and(|page| page.descriptor_revision == request.revision)
    }

    /// Confirm this exact prepared draw and alpha coverage publication. Until all
    /// confirmations are present a column remains pending even on an atlas hit.
    pub fn confirm_page(
        &mut self,
        request: PageRequest<Id>,
        ready: PageRevision,
    ) -> Result<(), CatalogError> {
        let page = self
            .pages
            .get(&request.id)
            .ok_or(CatalogError::UnknownPage)?;
        if !Arc::ptr_eq(&self.generation, &request.generation) || page.revision != request.revision
        {
            return Err(CatalogError::StalePage);
        }
        if page.needs_alpha && ready.alpha_generation.is_none() {
            self.withdraw_page(request.id)?;
            return Err(CatalogError::MissingAlpha);
        }
        self.set_ready(request.id, Some(ready))
    }

    pub fn withdraw_page(&mut self, id: Id) -> Result<(), CatalogError> {
        self.set_ready(id, None)
    }

    fn set_ready(&mut self, id: Id, ready: Option<PageRevision>) -> Result<(), CatalogError> {
        let revision = self.next_revision();
        let page = self.pages.get_mut(&id).ok_or(CatalogError::UnknownPage)?;
        page.revision = revision;
        if page.ready == ready {
            return Ok(());
        }
        let was_pending = page.ready.is_none();
        page.ready = ready;
        let tiles = page.tiles;
        for tile in tiles.iter() {
            if let Some(column) = self.columns.get_mut(&tile) {
                column.pending += usize::from(ready.is_none());
                column.pending -= usize::from(was_pending);
                column.revision = revision;
            }
        }
        Ok(())
    }

    fn next_revision(&mut self) -> u64 {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("tile revision exhausted");
        self.revision
    }

    fn stamp(&self, tile: TileCoord) -> Option<ColumnStamp> {
        if !matches!(self.state, CatalogState::Complete) {
            return None;
        }
        let column = self.columns.get(&tile);
        if matches!(self.authority, CoverageAuthority::Draws)
            && column.is_some_and(|column| column.pending != 0)
        {
            return None;
        }
        let revision = column.map_or(self.descriptor_revision, |column| column.revision);
        Some(ColumnStamp {
            generation: Arc::clone(&self.generation),
            revision,
        })
    }
}

#[cfg(test)]
#[path = "tile_pages/tests.rs"]
mod tests;

#[derive(Clone, Debug)]
struct ColumnStamp {
    generation: Arc<()>,
    revision: u64,
}

impl ColumnStamp {
    fn matches(&self, other: &Self) -> bool {
        self.revision == other.revision && Arc::ptr_eq(&self.generation, &other.generation)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CalibratedTileCost {
    /// Conservative submitted GPU time estimate established for this work type.
    pub gpu_upper_bound: Duration,
    pub staging_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pending {
    CasterCoverage,
    Calibration,
    InFlight,
    FrameTime,
    StagingMemory,
}

#[derive(Clone, Debug)]
pub struct TileWork {
    tile: TileCoord,
    token: Arc<()>,
    stamp: ColumnStamp,
    bytes: u64,
}

impl TileWork {
    pub(crate) fn current<Id: Copy + Ord>(&self, catalog: &TilePages<Id>) -> bool {
        catalog
            .stamp(self.tile)
            .is_some_and(|now| now.matches(&self.stamp))
    }
}

/// Receipt for an acknowledged job. The atlas owner must also check its producing
/// transform and slot before publishing and while keeping the result visible.
pub struct CompletedTile {
    tile: TileCoord,
    stamp: ColumnStamp,
}

impl CompletedTile {
    pub fn current<Id: Copy + Ord>(&self, catalog: &TilePages<Id>) -> bool {
        catalog
            .stamp(self.tile)
            .is_some_and(|now| now.matches(&self.stamp))
    }
}

pub struct TileAdmission {
    staging_limit: u64,
    staging_bytes: u64,
    in_flight: BTreeMap<TileCoord, TileWork>,
}

impl TileAdmission {
    pub fn new(staging_limit: u64) -> Self {
        Self {
            staging_limit,
            staging_bytes: 0,
            in_flight: BTreeMap::new(),
        }
    }

    pub fn reserve<Id: Copy + Ord>(
        &mut self,
        tile: TileCoord,
        catalog: &TilePages<Id>,
        cost: Option<CalibratedTileCost>,
        remaining_gpu: &mut Duration,
    ) -> Result<TileWork, Pending> {
        let stamp = catalog.stamp(tile).ok_or(Pending::CasterCoverage)?;
        if self.in_flight.contains_key(&tile) {
            return Err(Pending::InFlight);
        }
        let (staging_bytes, remaining) = match catalog.authority {
            CoverageAuthority::Draws => {
                let cost = cost
                    .filter(|cost| !cost.gpu_upper_bound.is_zero() && cost.staging_bytes != 0)
                    .ok_or(Pending::Calibration)?;
                let remaining = remaining_gpu
                    .checked_sub(cost.gpu_upper_bound)
                    .ok_or(Pending::FrameTime)?;
                (cost.staging_bytes, remaining)
            }
            CoverageAuthority::PackedDepth { staging_bytes }
                if cost.is_none() && staging_bytes > 0 =>
            {
                (staging_bytes, *remaining_gpu)
            }
            CoverageAuthority::PackedDepth { .. } => return Err(Pending::Calibration),
        };
        let bytes = self
            .staging_bytes
            .checked_add(staging_bytes)
            .filter(|&total| total <= self.staging_limit)
            .ok_or(Pending::StagingMemory)?;
        let work = TileWork {
            tile,
            token: Arc::new(()),
            stamp,
            bytes: staging_bytes,
        };
        self.staging_bytes = bytes;
        *remaining_gpu = remaining;
        self.in_flight.insert(tile, work.clone());
        Ok(work)
    }

    /// Release bytes only when submitted work is acknowledged. Invalidation
    /// immediately prevents publication while the old GPU slot is still held.
    pub fn finish<Id: Copy + Ord>(
        &mut self,
        work: TileWork,
        catalog: &TilePages<Id>,
        success: bool,
    ) -> Option<CompletedTile> {
        if !self
            .in_flight
            .get(&work.tile)
            .is_some_and(|pending| Arc::ptr_eq(&pending.token, &work.token))
        {
            return None;
        }
        let entry = self
            .in_flight
            .remove(&work.tile)
            .expect("matching in-flight work");
        self.staging_bytes -= entry.bytes;
        let complete = CompletedTile {
            tile: work.tile,
            stamp: entry.stamp,
        };
        (success && complete.current(catalog)).then_some(complete)
    }
}
