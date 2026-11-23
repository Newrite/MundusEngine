//! Owns private tile slots and the generation-checked metadata published for a view.

use super::{
    tile_coverage::{ReceiverFootprint, TileCoord, TileGrid},
    tile_pages::{CalibratedTileCost, CompletedTile, Pending, TileAdmission, TilePages, TileWork},
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightDepthRange {
    min: f64,
    max: f64,
}

impl LightDepthRange {
    pub fn new(min: f64, max: f64) -> Option<Self> {
        (min.is_finite() && max.is_finite() && min <= max).then_some(Self { min, max })
    }

    fn covers(self, required: Self) -> bool {
        self.min <= required.min && required.max <= self.max
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TileProjection {
    clip_from_world: [f32; 16],
    depth: LightDepthRange,
}

impl TileProjection {
    pub fn clip_from_world(self) -> [f32; 16] {
        self.clip_from_world
    }

    pub(super) fn light_depth(self) -> [f64; 2] {
        [self.depth.min, self.depth.max]
    }
}

/// Resident D32 allocations are charged separately from transient job scratch.
#[derive(Clone, Copy, Debug)]
pub struct AtlasLayout {
    core_texels: u32,
    side: u32,
    apron: u32,
    layers: u32,
    bytes: u64,
}

impl AtlasLayout {
    pub fn new(core_texels: u32, apron: u32, layers: u32, resident_limit: u64) -> Option<Self> {
        let side = core_texels.checked_add(apron.checked_mul(2)?)?;
        let bytes = u64::from(side)
            .checked_pow(2)?
            .checked_mul(4)?
            .checked_mul(u64::from(layers))?;
        (core_texels > 0 && layers > 0 && bytes <= resident_limit).then_some(Self {
            core_texels,
            side,
            apron,
            layers,
            bytes,
        })
    }

    pub fn side(self) -> u32 {
        self.side
    }
    pub fn layers(self) -> u32 {
        self.layers
    }
    pub fn bytes(self) -> u64 {
        self.bytes
    }
}

#[derive(Clone, Debug)]
pub struct TileStage {
    layer: u32,
    token: Arc<()>,
}

impl TileStage {
    pub(super) fn layer(&self) -> u32 {
        self.layer
    }
}

struct Build {
    token: Arc<()>,
    tile: TileCoord,
    projection: TileProjection,
    work: TileWork,
}

struct Resident {
    projection: TileProjection,
    completion: CompletedTile,
    last_sample: u64,
}

enum Layer {
    Free,
    Rendering(Build),
    Resident(Resident),
    Retiring(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub enum StageUnavailable {
    Projection,
    EmptyCoverage,
    AtlasFull,
    Pending(Pending),
}

#[derive(Clone, Copy, Debug)]
pub struct ResidentTile {
    pub tile: TileCoord,
    pub layer: u32,
    pub projection: TileProjection,
}

#[derive(Clone, Copy, Debug)]
pub enum ReceiverTile {
    Empty(TileCoord),
    Resident(ResidentTile),
}

pub struct TileAtlas {
    grid: Arc<TileGrid>,
    layout: AtlasLayout,
    layers: Vec<Layer>,
    resident: BTreeMap<TileCoord, u32>,
    completed_submission: u64,
    admission: TileAdmission,
}

impl TileAtlas {
    pub fn new(grid: Arc<TileGrid>, layout: AtlasLayout, staging_limit: u64) -> Option<Self> {
        if layout.core_texels != grid.tile_texels() {
            return None;
        }
        Some(Self {
            grid,
            layout,
            layers: (0..layout.layers).map(|_| Layer::Free).collect(),
            resident: BTreeMap::new(),
            completed_submission: 0,
            admission: TileAdmission::new(staging_limit),
        })
    }

    pub(super) fn resident_count(&self) -> usize {
        self.resident.len()
    }

    pub(super) fn has_free_layer(&self) -> bool {
        self.layers.iter().any(|layer| matches!(layer, Layer::Free))
    }

    pub(super) fn export_grid(&self) -> Option<mundus_world::shadow_atlas::AtlasGrid> {
        self.grid.export_grid(self.layout.apron)
    }

    /// Offline observation. The slot's accepted caster completion must still
    /// be current. This does not claim a receiver footprint or modify ownership.
    pub(super) fn published_tile<Id: Copy + Ord>(
        &self,
        tile: TileCoord,
        catalog: &TilePages<Id>,
    ) -> Option<ResidentTile> {
        let &layer = self.resident.get(&tile)?;
        let Layer::Resident(resident) = self.layers.get(layer as usize)? else {
            return None;
        };
        resident
            .completion
            .current(catalog)
            .then_some(ResidentTile {
                tile,
                layer,
                projection: resident.projection,
            })
    }

    pub fn reserve<Id: Copy + Ord>(
        &mut self,
        tile: TileCoord,
        receiver_depth: LightDepthRange,
        catalog: &TilePages<Id>,
        cost: Option<CalibratedTileCost>,
        remaining: &mut Duration,
    ) -> Result<TileStage, StageUnavailable> {
        if !catalog.covers_grid(&self.grid, self.layout.apron) {
            return Err(StageUnavailable::Projection);
        }
        if catalog.known_empty(tile) {
            return Err(StageUnavailable::EmptyCoverage);
        }
        let layer = self
            .layers
            .iter()
            .position(|state| matches!(state, Layer::Free))
            .ok_or(StageUnavailable::AtlasFull)?;
        let bounds = catalog
            .producing_depth(tile, [receiver_depth.min, receiver_depth.max])
            .ok_or(StageUnavailable::Pending(Pending::CasterCoverage))?;
        let [low, high] = [bounds[0].next_down(), bounds[1].next_up()];
        let depth = LightDepthRange::new(low, high).ok_or(StageUnavailable::Projection)?;
        let clip_from_world = self
            .grid
            .tile_projection(tile, self.layout.apron, [low, high])
            .ok_or(StageUnavailable::Projection)?;
        let projection = TileProjection {
            clip_from_world,
            depth,
        };
        let work = self
            .admission
            .reserve(tile, catalog, cost, remaining)
            .map_err(StageUnavailable::Pending)?;
        let token = Arc::new(());
        self.layers[layer] = Layer::Rendering(Build {
            token: token.clone(),
            tile,
            projection,
            work,
        });
        Ok(TileStage {
            layer: layer as u32,
            token,
        })
    }

    fn build(&self, stage: &TileStage) -> Option<&Build> {
        let Layer::Rendering(build) = self.layers.get(stage.layer as usize)? else {
            return None;
        };
        Arc::ptr_eq(&build.token, &stage.token).then_some(build)
    }

    pub(super) fn owns_stage(&self, stage: &TileStage) -> bool {
        self.build(stage).is_some()
    }

    pub(super) fn staging_tile(&self, stage: &TileStage) -> Option<TileCoord> {
        Some(self.build(stage)?.tile)
    }

    pub fn target<Id: Copy + Ord>(
        &self,
        stage: &TileStage,
        catalog: &TilePages<Id>,
    ) -> Option<(u32, TileProjection)> {
        let build = self.build(stage)?;
        build
            .work
            .current(catalog)
            .then_some((stage.layer, build.projection))
    }

    /// The caller acknowledges completion of every draw for this slot. The slot
    /// stays private until the planner revalidates the producing caster revisions.
    pub fn acknowledge<Id: Copy + Ord>(
        &mut self,
        stage: TileStage,
        catalog: &TilePages<Id>,
        complete: bool,
    ) -> bool {
        if self.build(&stage).is_none() {
            return false;
        }
        let Layer::Rendering(build) =
            std::mem::replace(&mut self.layers[stage.layer as usize], Layer::Free)
        else {
            unreachable!()
        };
        let Some(completion) = self.admission.finish(build.work, catalog, complete) else {
            return false;
        };
        if let Some(old) = self.resident.insert(build.tile, stage.layer) {
            self.retire_layer(old);
        }
        self.layers[stage.layer as usize] = Layer::Resident(Resident {
            projection: build.projection,
            completion,
            last_sample: 0,
        });
        true
    }

    /// Eviction removes metadata immediately. The layer stays reserved while a
    /// previously exposed receiver table can still sample it.
    pub fn retire(&mut self, tile: TileCoord) {
        if let Some(layer) = self.resident.remove(&tile) {
            self.retire_layer(layer);
        }
    }

    fn retire_layer(&mut self, layer: u32) {
        let slot = &mut self.layers[layer as usize];
        let Layer::Resident(resident) = slot else {
            unreachable!()
        };
        *slot = if resident.last_sample <= self.completed_submission {
            Layer::Free
        } else {
            Layer::Retiring(resident.last_sample)
        };
    }

    /// Advance only after the owning render queue confirms sampling has finished.
    pub fn retire_completed(&mut self, submission: u64) {
        self.completed_submission = self.completed_submission.max(submission);
        for slot in &mut self.layers {
            if matches!(slot, Layer::Retiring(after) if *after <= self.completed_submission) {
                *slot = Layer::Free;
            }
        }
    }

    /// Return one coherent table for the current receiver. Missing, stale or
    /// unguarded coverage leaves the caller on its existing shadow path.
    pub fn receiver_table<Id: Copy + Ord>(
        &mut self,
        footprint: &ReceiverFootprint<'_>,
        filter_apron: u32,
        catalog: &TilePages<Id>,
        submission: u64,
    ) -> Option<Vec<ReceiverTile>> {
        let tiles = footprint.tiles();
        if !std::ptr::eq(footprint.grid(), &*self.grid)
            || !catalog.covers_grid(&self.grid, self.layout.apron)
            || filter_apron > self.layout.apron
            || submission <= self.completed_submission
        {
            return None;
        }
        let [low, high] = footprint.depth();
        let depth = LightDepthRange {
            min: low,
            max: high,
        };
        let mut table = Vec::new();
        table
            .try_reserve_exact(usize::try_from(tiles.count()).ok()?)
            .ok()?;
        for tile in tiles.iter() {
            if catalog.known_empty(tile) {
                table.push(ReceiverTile::Empty(tile));
                continue;
            }
            let layer = *self.resident.get(&tile)?;
            let Layer::Resident(resident) = &self.layers[layer as usize] else {
                return None;
            };
            if !resident.projection.depth.covers(depth) || !resident.completion.current(catalog) {
                return None;
            }
            table.push(ReceiverTile::Resident(ResidentTile {
                tile,
                layer,
                projection: resident.projection,
            }));
        }
        for entry in &table {
            let ReceiverTile::Resident(entry) = entry else {
                continue;
            };
            let Layer::Resident(resident) = &mut self.layers[entry.layer as usize] else {
                unreachable!()
            };
            resident.last_sample = resident.last_sample.max(submission);
        }
        Some(table)
    }
}

#[cfg(test)]
#[path = "tile_atlas/tests.rs"]
mod tests;
