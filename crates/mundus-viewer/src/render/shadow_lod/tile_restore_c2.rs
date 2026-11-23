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
use std::{collections::BTreeSet, num::NonZeroU64};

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
    resident: BTreeSet<TileCoord>,
    revision: NonZeroU64,
    ready: bool,
    body: Option<Body>,
    pending: Option<Write>,
    last_issue: Option<u32>,
    rejected: Option<&'static str>,
    reported_read_limit: bool,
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
            resident: BTreeSet::new(),
            revision: NonZeroU64::MIN,
            ready: false,
            body: None,
            pending: None,
            last_issue: None,
            rejected: None,
            reported_read_limit: false,
            uploads: 0,
        })
    }

    pub(super) fn current_revision(&self, view: View) -> Option<NonZeroU64> {
        (self.ready && self.projection == Some(view.projection)).then_some(self.revision)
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
                .is_some_and(|wanted| wanted.is_subset(&self.resident));
        let published = now_ready && !self.ready;
        self.ready = now_ready;
        if published {
            info!(texture = ?self.atlas.texture_id(), revision = self.revision.get(),
                app_frame, occupied = self.resident.len(), capacity = self.plan.layout.layers(),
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
        if let Some(wanted) = &wanted {
            let atlas = &mut self.atlas;
            self.resident.retain(|tile| {
                if wanted.contains(tile) {
                    true
                } else {
                    atlas.retire(*tile);
                    false
                }
            });
        }
        info!(texture = ?self.atlas.texture_id(), revision = self.revision.get(),
            app_frame, demand_layers = ?wanted.as_ref().map(BTreeSet::len),
            resident_layers = self.resident.len(), capacity = self.plan.layout.layers(),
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
        let Some(write) = self.pending.as_ref() else {
            return Ok(());
        };
        let Some(layer) = self.atlas.published_tile(write.tile, &self.plan.coverage) else {
            return Ok(());
        };
        let write = self.pending.take().expect("published C2 write");
        let retained = self
            .wanted
            .as_ref()
            .is_none_or(|wanted| wanted.contains(&write.tile));
        if retained {
            self.resident.insert(write.tile);
        } else {
            self.atlas.retire(write.tile);
        }
        info!(texture = ?self.atlas.texture_id(), tile_x = write.tile.x, tile_y = write.tile.y,
            layer = layer.layer, issued_frame = write.app_frame, fence_frame = app_frame,
            job_id = ?write.job_id, retained, "C2 packed shadow layer completed");
        Ok(())
    }

    fn issue(&mut self, ctx: &mut RenderContext, app_frame: u32, capture: bool) -> Status<()> {
        if self.pending.is_some() || self.last_issue == Some(app_frame) {
            return Ok(());
        }
        let Some(Body::Buffered(tile, bytes)) = self.body.as_ref() else {
            return Ok(());
        };
        if self
            .wanted
            .as_ref()
            .is_none_or(|wanted| !wanted.contains(tile))
        {
            self.body = None;
            return Ok(());
        }
        let tile = *tile;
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
            app_frame,
            job_id,
            encoded: Some(encoded),
        });
        self.last_issue = Some(app_frame);
        self.uploads += 1;
        info!(texture = ?self.atlas.texture_id(), tile_x = tile.x, tile_y = tile.y, app_frame,
            job_id = ?job_id, upload_bytes = self.plan.layer_bytes,
            depth_pixels = self.plan.layer_bytes / 4, "C2 packed shadow layer encoded");
        Ok(())
    }

    fn start_read(&mut self, derived: &Vfs, app_frame: u32) {
        let queued = self.pending.as_ref().map(|write| write.tile);
        let Some(tile) = self.wanted.as_ref().and_then(|wanted| {
            wanted
                .difference(&self.resident)
                .copied()
                .find(|tile| Some(*tile) != queued)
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
    use crate::render::shadow_lod::tile_coverage::{TileGrid, WorldBounds};
    use std::sync::Arc;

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
}
