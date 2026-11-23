//! Physical C2 working set from the exact current primary stock footprint.

use super::{
    C2Restore, DepthWrite, EncodedTile, IoResult, Owner, Plan, ReceiverFootprint, Restore,
    StaticTileAtlas, Status, TileCoord, TilePages, encode_native, next_restore_job, packed,
};
use bevy::{
    pbr::{ShadowOverlayView, ViewLightEntities, ViewShadowBindings},
    prelude::*,
    render::{
        camera::ExtractedCamera,
        renderer::{RenderContext, RenderQueue},
        view::ExtractedView,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::Vfs;
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

#[derive(SystemSet, Clone, Debug, Eq, Hash, PartialEq)]
pub(in super::super) struct C2AtlasDemand;

#[derive(Clone, Copy)]
pub(super) struct View {
    pub(super) frame: u32,
    projection: Projection,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Projection {
    clip: [u32; 16],
    size: [u32; 2],
}

pub(super) fn collect_primary_view(world: &mut World) {
    let source = world
        .get_resource::<C2Restore>()
        .map_or_else(|| world.resource::<Restore>(), |c2| &c2.0);
    let view = source
        .owner
        .as_ref()
        .cloned()
        .and_then(|owner| primary_view(world, &owner));
    if let Some(mut c2) = world.get_resource_mut::<C2Restore>() {
        c2.0.c2_view = view;
    } else {
        world.resource_mut::<Restore>().c2_view = view;
    }
}

fn primary_view(world: &mut World, owner: &Owner) -> Option<View> {
    let mut views = world.query_filtered::<(Entity, &ExtractedView), With<ExtractedCamera>>();
    let mut primary = views.iter(world).filter(|(_, view)| {
        let retained = view.retained_view_entity;
        retained.main_entity.id() == owner.eye
            && retained.auxiliary_entity.is_none()
            && retained.subview_index == 0
    });
    let (eye, _) = primary.next()?;
    if primary.next().is_some() {
        return None;
    }
    let bindings = world.get::<ViewShadowBindings>(eye)?;
    let expected = bindings.directional_light_depth_texture.id();
    let lights = world.get::<ViewLightEntities>(eye)?;
    let mut eligible = lights
        .lights
        .iter()
        .filter_map(|&view| ShadowOverlayView::current(world, view))
        .filter(|view| {
            view.retained.subview_index == 2
                && view.retained.main_entity.id() == owner.sun
                && view.retained.auxiliary_entity.map(|eye| eye.id()) == Some(owner.eye)
                && view.stock_texture == expected
        });
    let view = eligible.next()?;
    eligible.next().is_none().then_some(View {
        frame: view.frame,
        projection: Projection {
            clip: view.clip_from_world,
            size: view.size,
        },
    })
}

pub(super) struct WorkingSet {
    pub(super) plan: Plan,
    pub(super) atlas: StaticTileAtlas,
    write: DepthWrite,
    projection: Option<Projection>,
    wanted: Option<BTreeSet<TileCoord>>,
    // Completion belongs to this atlas and source. The stamp ranks only
    // off-demand victims and never grants receiver access.
    resident: BTreeMap<TileCoord, NonZeroU64>,
    retiring: Option<TileCoord>,
    revision: NonZeroU64,
    ready: bool,
    body: Option<Body>,
    pending: Option<Write>,
    last_issue: Option<u32>,
    rejected: Option<&'static str>,
    reported_read_limit: bool,
    body_reads: u64,
    discarded_bodies: u64,
    pressure_evictions: u64,
    reader_wait_frames: u64,
    uploads: u64,
}

enum Body {
    Reading(TileCoord, Task<IoResult<Vec<u8>>>),
    Buffered(TileCoord, Vec<u8>),
}

impl Body {
    fn poll(self) -> IoResult<Self> {
        match self {
            Self::Reading(tile, mut read) => match block_on(poll_once(&mut read)) {
                Some(body) => Ok(Self::Buffered(tile, body?)),
                None => Ok(Self::Reading(tile, read)),
            },
            buffered => Ok(buffered),
        }
    }
}

struct Write {
    tile: TileCoord,
    demand_revision: NonZeroU64,
    app_frame: u32,
    job_id: Option<u64>,
    // The command must be moved to the native queue fence before publication.
    encoded: Option<EncodedTile>,
}

impl WorkingSet {
    pub(super) fn new(ctx: &RenderContext, queue: &RenderQueue, plan: Plan) -> Status<Self> {
        let atlas = plan.allocate(ctx, queue)?;
        let write = DepthWrite::new(ctx.render_device().wgpu_device(), plan.layout.side());
        info!(
            catalog_tiles = plan.atlas_record.tile_count(),
            catalog_links = plan.coverage.page_links(),
            resident_slots = plan.layout.layers(),
            atlas_bytes = plan.layout.bytes(),
            gpu_staging_bytes = plan.staging_bytes,
            cpu_body_bytes = plan.layer_bytes,
            remaining_body_read_bytes = plan.remaining_read,
            "C2 packed shadow residency admitted"
        );
        Ok(Self {
            plan,
            atlas,
            write,
            projection: None,
            wanted: None,
            resident: BTreeMap::new(),
            retiring: None,
            revision: NonZeroU64::MIN,
            ready: false,
            body: None,
            pending: None,
            last_issue: None,
            rejected: None,
            reported_read_limit: false,
            body_reads: 0,
            discarded_bodies: 0,
            pressure_evictions: 0,
            reader_wait_frames: 0,
            uploads: 0,
        })
    }

    pub(super) fn current_revision(&self, view: View) -> Option<NonZeroU64> {
        (self.ready && self.projection == Some(view.projection)).then_some(self.revision)
    }

    pub(super) fn required_layers(&self) -> usize {
        self.wanted.as_ref().map_or(0, BTreeSet::len)
    }

    pub(super) fn acknowledge_after_submit(&mut self) {
        if let Some(encoded) = self
            .pending
            .as_mut()
            .and_then(|pending| pending.encoded.take())
        {
            self.atlas.acknowledge_after_submit(encoded);
        }
    }

    pub(super) fn step(
        &mut self,
        ctx: &mut RenderContext,
        derived: &Vfs,
        view: Option<View>,
        app_frame: u32,
        capture: bool,
    ) -> Status<bool> {
        let projection = view
            .filter(|view| view.frame == app_frame)
            .map(|view| view.projection);
        self.select(projection, app_frame)?;
        self.poll_fences(app_frame)?;
        if let Some(body) = self.body.take() {
            self.body = Some(body.poll()?);
        }
        self.issue(ctx, app_frame, capture)?;
        if !self.ready && self.body.is_none() {
            self.start_read(derived, app_frame);
        }
        let now_ready = self.ready
            || self
                .wanted
                .as_ref()
                .is_some_and(|wanted| wanted.iter().all(|tile| self.resident.contains_key(tile)));
        let published = now_ready && !self.ready;
        self.ready = now_ready;
        if published {
            info!(texture = ?self.atlas.texture_id(), revision = self.revision.get(),
                app_frame, occupied = self.required_layers(), resident_layers = self.resident.len(),
                retained_layers = self.resident.len() - self.required_layers(),
                capacity = self.plan.layout.layers(), body_reads = self.body_reads,
                body_read_bytes = self.body_reads * self.plan.layer_bytes,
                discarded_bodies = self.discarded_bodies, pressure_evictions = self.pressure_evictions,
                reader_wait_frames = self.reader_wait_frames,
                total_uploads = self.uploads, uploaded_bytes = self.uploads * self.plan.layer_bytes,
                caster_raster_jobs = 0, bitwise_readbacks = 0,
                "C2 packed shadow working set published");
        }
        Ok(published)
    }

    fn select(&mut self, projection: Option<Projection>, app_frame: u32) -> Status<()> {
        if self.projection == projection {
            return Ok(());
        }
        self.projection = projection;
        let selection = projection
            .ok_or("no current primary stock C2 view")
            .and_then(|projection| {
                let clip = Mat4::from_cols_array(&projection.clip.map(f32::from_bits));
                let (footprint, _) = self
                    .plan
                    .grid
                    .stock_layer_footprint(clip, projection.size, self.plan.bounds)
                    .ok_or("current C2 projection does not fit the packed grid")?;
                occupied(
                    &footprint,
                    &self.plan.coverage,
                    self.plan.layout.layers() as usize,
                )
                .ok_or("current C2 occupied footprint exceeds resident layer capacity")
            });
        let rejected = selection.as_ref().err().copied();
        if self.rejected != rejected {
            if let Some(reason) = rejected {
                info!(
                    app_frame,
                    reason, "C2 packed shadow working set retained stock"
                );
            }
            self.rejected = rejected;
        }
        let wanted = selection.ok();
        if self.wanted == wanted {
            return Ok(());
        }
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("C2 atlas revision exhausted")?;
        self.ready = false;
        let (active, reused) = refresh_active(
            &mut self.resident,
            self.wanted.as_ref(),
            wanted.as_ref(),
            self.revision,
        );
        info!(texture = ?self.atlas.texture_id(), revision = self.revision.get(),
            app_frame, demand_layers = ?wanted.as_ref().map(BTreeSet::len),
            resident_layers = self.resident.len(), capacity = self.plan.layout.layers(),
            active_layers = active, retained_layers = self.resident.len() - active,
            reused_layers = reused, missing_layers = wanted.as_ref().map_or(0, BTreeSet::len) - active,
            body_reads = self.body_reads, body_read_bytes = self.body_reads * self.plan.layer_bytes,
            pressure_evictions = self.pressure_evictions, reader_wait_frames = self.reader_wait_frames,
            "C2 packed shadow working set demand");
        self.wanted = wanted;
        Ok(())
    }

    fn poll_fences(&mut self, app_frame: u32) -> Status<()> {
        let mut rejected = false;
        self.atlas
            .apply_completions(&self.plan.coverage, |_, _, _, published| {
                rejected |= !published;
            });
        if rejected {
            return Err("C2 restored tile lost current coverage before its fence".into());
        }
        if let Some(retired) = self.retiring
            && self.atlas.has_free_layer()
        {
            self.retiring = None;
            info!(texture = ?self.atlas.texture_id(), app_frame,
                victim_x = retired.x, victim_y = retired.y,
                "C2 packed shadow pressure retirement fence released");
        }
        let Some(write) = self.pending.as_ref() else {
            return Ok(());
        };
        let Some(layer) = self.atlas.published_tile(write.tile, &self.plan.coverage) else {
            return Ok(());
        };
        let write = self.pending.take().expect("published C2 write");
        let active = self
            .wanted
            .as_ref()
            .is_some_and(|wanted| wanted.contains(&write.tile));
        let last_use = if active {
            self.revision
        } else {
            write.demand_revision
        };
        self.resident.insert(write.tile, last_use);
        info!(texture = ?self.atlas.texture_id(), tile_x = write.tile.x, tile_y = write.tile.y,
            layer = layer.layer, issued_frame = write.app_frame, fence_frame = app_frame,
            job_id = ?write.job_id, retained = true, active, resident_layers = self.resident.len(),
            issued_revision = write.demand_revision.get(), demand_revision = self.revision.get(),
            "C2 packed shadow layer completed");
        Ok(())
    }

    fn issue(&mut self, ctx: &mut RenderContext, app_frame: u32, capture: bool) -> Status<()> {
        if self.pending.is_some() || self.last_issue == Some(app_frame) {
            return Ok(());
        }
        let Some(Body::Buffered(tile, _)) = self.body.as_ref() else {
            return Ok(());
        };
        if self
            .wanted
            .as_ref()
            .is_none_or(|wanted| !wanted.contains(tile))
        {
            self.body = None;
            self.discarded_bodies += 1;
            return Ok(());
        }
        let tile = *tile;
        if !self.make_room(tile, app_frame) {
            return Ok(());
        }
        let Some(Body::Buffered(_, bytes)) = self.body.as_ref() else {
            unreachable!("admission does not change the buffered body");
        };
        let job_id = next_restore_job(capture);
        let Some(encoded) = encode_native(
            &self.plan,
            &mut self.atlas,
            &self.write,
            ctx,
            tile,
            bytes,
            job_id,
        )?
        else {
            return Ok(()); // Retiring layers are fenced. Keep the authenticated body.
        };
        self.body = None;
        self.pending = Some(Write {
            tile,
            demand_revision: self.revision,
            app_frame,
            job_id,
            encoded: Some(encoded),
        });
        self.last_issue = Some(app_frame);
        self.uploads += 1;
        info!(texture = ?self.atlas.texture_id(), tile_x = tile.x, tile_y = tile.y, app_frame,
            job_id = ?job_id, upload_bytes = self.plan.layer_bytes,
            in_flight = 1, resident_layers = self.resident.len(),
            depth_pixels = self.plan.layer_bytes / 4, "C2 packed shadow layer encoded");
        Ok(())
    }

    fn make_room(&mut self, tile: TileCoord, app_frame: u32) -> bool {
        if self.atlas.has_free_layer() {
            return true;
        }
        if self.retiring.is_some() {
            self.reader_wait_frames += 1;
            return false;
        }
        let wanted = self
            .wanted
            .as_ref()
            .expect("a current body needs an accepted demand");
        let Some(victim) = pressure_victim(&self.resident, wanted) else {
            return false;
        };
        self.atlas.retire(victim);
        self.resident.remove(&victim);
        self.pressure_evictions += 1;
        let waiting_for_reader = !self.atlas.has_free_layer();
        if waiting_for_reader {
            self.retiring = Some(victim);
            self.reader_wait_frames += 1;
        }
        info!(texture = ?self.atlas.texture_id(), app_frame,
            tile_x = tile.x, tile_y = tile.y, victim_x = victim.x, victim_y = victim.y,
            resident_layers = self.resident.len(), waiting_for_reader,
            "C2 packed shadow layer evicted under pressure");
        !waiting_for_reader
    }

    fn start_read(&mut self, derived: &Vfs, app_frame: u32) {
        let queued = self.pending.as_ref().map(|write| write.tile);
        let Some(tile) = self.wanted.as_ref().and_then(|wanted| {
            wanted
                .iter()
                .copied()
                .find(|tile| Some(*tile) != queued && !self.resident.contains_key(tile))
        }) else {
            return;
        };
        let layer_bytes = self.plan.layer_bytes;
        let Some(remaining) = self.plan.remaining_read.checked_sub(layer_bytes) else {
            if !self.reported_read_limit {
                self.reported_read_limit = true;
                info!(app_frame, texture = ?self.atlas.texture_id(),
                    remaining_body_read_bytes = self.plan.remaining_read, layer_bytes,
                    "C2 packed shadow body read grant exhausted");
            }
            return;
        };
        // Charge before initiating I/O. A turn may discard the result, but it
        // may already have been read and is never refunded.
        self.plan.remaining_read = remaining;
        self.body_reads += 1;
        let record = self.plan.atlas_record.clone();
        let vfs = derived.clone();
        let task = IoTaskPool::get().spawn(async move {
            let mut grant = layer_bytes;
            record
                .read_tile(&vfs, packed(tile), &mut grant)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "C2 packed shadow layer body is missing".to_owned())
        });
        self.body = Some(Body::Reading(tile, task));
    }
}

fn refresh_active(
    resident: &mut BTreeMap<TileCoord, NonZeroU64>,
    previous: Option<&BTreeSet<TileCoord>>,
    wanted: Option<&BTreeSet<TileCoord>>,
    revision: NonZeroU64,
) -> (usize, usize) {
    let mut active = 0;
    let mut reused = 0;
    for tile in wanted.into_iter().flatten() {
        if let Some(last_used) = resident.get_mut(tile) {
            *last_used = revision;
            active += 1;
            reused += usize::from(previous.is_none_or(|previous| !previous.contains(tile)));
        }
    }
    (active, reused)
}

fn pressure_victim(
    resident: &BTreeMap<TileCoord, NonZeroU64>,
    wanted: &BTreeSet<TileCoord>,
) -> Option<TileCoord> {
    // This visits at most the admitted physical slot count. Ties are resolved
    // in world tile order, independently of completion or hash order.
    resident
        .iter()
        .filter(|(tile, _)| !wanted.contains(*tile))
        .min_by_key(|(_, last_used)| **last_used)
        .map(|(&tile, _)| tile)
}

fn occupied<Id: Copy + Ord>(
    footprint: &ReceiverFootprint<'_>,
    coverage: &TilePages<Id>,
    cap: usize,
) -> Option<BTreeSet<TileCoord>> {
    if coverage.nonempty_columns().is_none() {
        return None;
    }
    let mut selected = BTreeSet::new();
    for tile in footprint
        .tiles()
        .iter()
        .filter(|&tile| !coverage.known_empty(tile))
    {
        if selected.len() == cap {
            return None;
        }
        selected.insert(tile);
    }
    Some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::shadow_lod::{
        tile_atlas::{AtlasLayout, LightDepthRange, StageUnavailable, TileAtlas},
        tile_coverage::{TileGrid, WorldBounds},
    };
    use std::{sync::Arc, time::Duration};

    #[test]
    fn working_set_counts_only_certified_occupied_rows_and_never_truncates() {
        let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap());
        let mut coverage = TilePages::for_packed_depth(2, 64, grid.clone(), 3, 512);
        for (id, x) in [(1, 8.), (2, 40.)] {
            coverage
                .set_bounded_page(
                    id,
                    WorldBounds::new([x, 8., -1.], [x + 1., 9., 1.]).unwrap(),
                    false,
                )
                .unwrap();
        }
        coverage.finish_catalog().unwrap();
        let footprint = grid
            .receiver_footprint(&[[8., 8., 0.], [40., 8., 0.]], 1.)
            .unwrap();
        assert_eq!(footprint.tiles().count(), 3);
        assert_eq!(
            occupied(&footprint, &coverage, 2),
            Some(BTreeSet::from([
                TileCoord { x: 0, y: 0 },
                TileCoord { x: 2, y: 0 }
            ]))
        );
        assert_eq!(occupied(&footprint, &coverage, 1), None);
        coverage.invalidate_source();
        assert_eq!(occupied(&footprint, &coverage, 3), None);
    }

    #[test]
    fn warm_coastal_turn_reuses_off_demand_layers_and_replaces_only_pressure_deficit() {
        let tiles = |range: std::ops::Range<i32>| range.map(|x| TileCoord { x, y: 0 });
        let west: BTreeSet<_> = tiles(0..216).collect();
        let east: BTreeSet<_> = tiles(161..271).collect();
        let old = NonZeroU64::MIN;
        let east_revision = old.checked_add(1).unwrap();
        let west_again = east_revision.checked_add(1).unwrap();
        let mut resident: BTreeMap<_, _> = west.iter().map(|&tile| (tile, old)).collect();

        assert_eq!(
            refresh_active(&mut resident, Some(&west), Some(&east), east_revision),
            (55, 0),
        );
        assert_eq!(resident.len(), 216);

        let mut replaced = 0;
        for tile in east.difference(&west).copied() {
            if resident.len() == 256 {
                let victim = pressure_victim(&resident, &east).unwrap();
                assert!(!east.contains(&victim));
                resident.remove(&victim);
                replaced += 1;
            }
            resident.insert(tile, east_revision);
        }
        assert_eq!(replaced, 15);
        assert_eq!(resident.len(), 256);
        assert_eq!(
            refresh_active(&mut resident, Some(&east), Some(&west), west_again),
            (201, 146),
        );
        assert!(east.iter().all(|tile| resident.contains_key(tile)));
    }

    #[test]
    fn pressure_uses_an_off_demand_slot_only_after_its_reader_retires() {
        let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap());
        let mut coverage = TilePages::for_packed_depth(3, 64, grid.clone(), 3, 512);
        let [old, shared, next] = [0, 1, 2].map(|x| TileCoord { x, y: 0 });
        for (id, tile) in [old, shared, next].into_iter().enumerate() {
            let x = 8. + 16. * f64::from(tile.x);
            coverage
                .set_bounded_page(
                    id,
                    WorldBounds::new([x, 8., -1.], [x + 1., 9., 1.]).unwrap(),
                    false,
                )
                .unwrap();
        }
        coverage.finish_catalog().unwrap();
        let layout = AtlasLayout::new(16, 3, 2, 1 << 20).unwrap();
        let mut atlas = TileAtlas::new(grid.clone(), layout, 512).unwrap();
        let reserve = |atlas: &mut TileAtlas, tile| {
            let mut remaining = Duration::ZERO;
            atlas.reserve(
                tile,
                LightDepthRange::new(-20., 20.).unwrap(),
                &coverage,
                None,
                &mut remaining,
            )
        };
        let shared_stage = reserve(&mut atlas, shared).unwrap();
        assert!(atlas.acknowledge(shared_stage, &coverage, true));
        let old_stage = reserve(&mut atlas, old).unwrap();
        let old_layer = old_stage.layer();
        let current = grid.receiver_footprint(&[[24., 8., 0.]], 1.).unwrap();
        // A completed current footprint remains readable while an unrelated
        // upload from the previous view still owns its own slot.
        assert!(atlas.receiver_table(&current, 3, &coverage, 8).is_some());
        assert!(atlas.acknowledge(old_stage, &coverage, true));
        let old_view = grid.receiver_footprint(&[[8., 8., 0.]], 1.).unwrap();
        assert!(atlas.receiver_table(&old_view, 3, &coverage, 9).is_some());

        let epoch = NonZeroU64::MIN;
        let resident = BTreeMap::from([(old, epoch), (shared, epoch)]);
        let wanted = BTreeSet::from([shared, next]);
        assert_eq!(pressure_victim(&resident, &wanted), Some(old));
        atlas.retire(old);
        assert!(!atlas.has_free_layer());
        atlas.retire_completed(8);
        assert!(matches!(
            reserve(&mut atlas, next),
            Err(StageUnavailable::AtlasFull)
        ));
        atlas.retire_completed(9);
        let load = reserve(&mut atlas, next).unwrap();
        assert_eq!(load.layer(), old_layer);
        assert!(atlas.receiver_table(&current, 3, &coverage, 10).is_some());
        assert!(atlas.receiver_table(&old_view, 3, &coverage, 10).is_none());
    }
}
