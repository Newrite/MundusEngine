//! Physical C2 working set from independently verified current stock views.

use super::{
    C2Restore, DepthWrite, EncodedTile, IoResult, Owner, Plan, ReceiverFootprint, Restore,
    StaticTileAtlas, Status, TileCoord, TilePages, encode_native, next_restore_job, packed,
};
use bevy::{
    diagnostic::FrameCount,
    pbr::{ShadowOverlayView, ViewLightEntities, ViewShadowBindings, linked_planar_shadow_camera},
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
    time::{Duration, Instant},
};

#[derive(SystemSet, Clone, Debug, Eq, Hash, PartialEq)]
pub(in super::super) struct C2AtlasDemand;

#[derive(Clone, Copy)]
pub(in super::super) enum C2Eye {
    Primary,
    Mirror,
}

impl C2Eye {
    pub(in super::super) fn index(self) -> usize {
        self as usize
    }
}

#[derive(Eq, PartialEq)]
pub(in super::super) struct View {
    pub(in super::super) camera: Entity,
    pub(in super::super) shadow: ShadowOverlayView,
}

impl View {
    fn projection(&self) -> Projection {
        Projection {
            clip: self.shadow.clip_from_world,
            size: self.shadow.size,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Projection {
    clip: [u32; 16],
    size: [u32; 2],
}

pub(super) fn collect_views(world: &mut World) {
    let source = world
        .get_resource::<C2Restore>()
        .map_or_else(|| world.resource::<Restore>(), |c2| &c2.0);
    let mirror_enabled = source.c2_mirror_table_bytes.is_some();
    let views = source.owner.clone().map_or([None, None], |owner| {
        let Some(camera) = primary_camera(world, &owner) else {
            return [None, None];
        };
        let primary = stock_view(world, camera, owner.sun);
        let mirror = if mirror_enabled {
            linked_planar_shadow_camera(world, camera)
                .and_then(|camera| stock_view(world, camera, owner.sun))
        } else {
            None
        };
        [primary, mirror]
    });
    let frame = world.resource::<FrameCount>().0;
    if let Some(mut c2) = world.get_resource_mut::<C2Restore>() {
        let restore = &mut c2.0;
        // Publish an exact cut immediately when its requested layers were
        // already fenced. Only the later atlas owner reads, polls and writes.
        if let Some(limit) = restore.c2_mirror_table_bytes
            && let super::Phase::C2(working) = &mut restore.phase
            && let Err(error) = working.select_views(&views, Some(limit), frame)
        {
            restore.fail(error.to_string());
        }
        restore.c2_views = views;
    } else {
        world.resource_mut::<Restore>().c2_views = views;
    }
}

fn primary_camera(world: &mut World, owner: &Owner) -> Option<Entity> {
    let mut views = world.query_filtered::<(Entity, &ExtractedView), With<ExtractedCamera>>();
    let mut primary = views.iter(world).filter(|(_, view)| {
        let retained = view.retained_view_entity;
        retained.main_entity.id() == owner.eye
            && retained.auxiliary_entity.is_none()
            && retained.subview_index == 0
    });
    let (camera, _) = primary.next()?;
    primary.next().is_none().then_some(camera)
}

fn stock_view(world: &World, camera: Entity, sun: Entity) -> Option<View> {
    let retained = world.get::<ExtractedView>(camera)?.retained_view_entity;
    if retained.auxiliary_entity.is_some() || retained.subview_index != 0 {
        return None;
    }
    let bindings = world.get::<ViewShadowBindings>(camera)?;
    let expected = bindings.directional_light_depth_texture.id();
    let lights = world.get::<ViewLightEntities>(camera)?;
    let mut eligible = lights
        .lights
        .iter()
        .filter_map(|&view| ShadowOverlayView::current(world, view))
        .filter(|view| {
            view.retained.subview_index == 2
                && view.retained.main_entity.id() == sun
                && view.retained.auxiliary_entity == Some(retained.main_entity)
                && view.stock_texture == expected
        });
    let shadow = eligible.next()?;
    eligible.next().is_none().then_some(View { camera, shadow })
}

pub(super) struct WorkingSet {
    pub(super) plan: Plan,
    pub(super) atlas: StaticTileAtlas,
    write: DepthWrite,
    projections: [Option<Projection>; 2],
    per_view: [Option<BTreeSet<TileCoord>>; 2],
    view_ready: [bool; 2],
    wanted: Option<BTreeSet<TileCoord>>,
    // Completion belongs to this atlas and source. The stamp ranks only
    // off-demand victims and never grants receiver access.
    resident: BTreeMap<TileCoord, NonZeroU64>,
    retiring: Option<TileCoord>,
    revision: NonZeroU64,
    ready: bool,
    body: Option<Body>,
    pending: BTreeMap<TileCoord, Write>,
    last_issue: Option<u32>,
    rejected: Option<&'static str>,
    mirror_rejected: Option<&'static str>,
    reported_read_limit: bool,
    read_budget: BodyReadBudget,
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
    layer: u32,
    demand_revision: NonZeroU64,
    app_frame: u32,
    job_id: Option<u64>,
    // The command must be moved to the native queue fence before publication.
    encoded: Option<EncodedTile>,
}

#[derive(Clone, Copy)]
pub(super) struct ReadWindow {
    pub(super) burst_bytes: u64,
    pub(super) duration: Duration,
}

enum BodyReadBudget {
    Cumulative(u64),
    Window {
        policy: ReadWindow,
        // Byte-nanoseconds retain fractional refill credit between updates.
        credit: u128,
        updated: Instant,
    },
}

impl BodyReadBudget {
    fn new(initial_bytes: u64, window: Option<ReadWindow>, now: Instant) -> Self {
        match window {
            None => Self::Cumulative(initial_bytes),
            Some(policy) => Self::Window {
                policy,
                credit: u128::from(initial_bytes) * policy.duration.as_nanos(),
                updated: now,
            },
        }
    }

    fn remaining(&self) -> u64 {
        match self {
            Self::Cumulative(bytes) => *bytes,
            Self::Window { policy, credit, .. } => (*credit / policy.duration.as_nanos()) as u64,
        }
    }

    fn charge(&mut self, bytes: u64, now: Instant) -> bool {
        match self {
            Self::Cumulative(available) => {
                let Some(next) = available.checked_sub(bytes) else {
                    return false;
                };
                *available = next;
            }
            Self::Window {
                policy,
                credit,
                updated,
            } => {
                let period = policy.duration.as_nanos();
                let elapsed = now.saturating_duration_since(*updated).min(policy.duration);
                let burst = u128::from(policy.burst_bytes);
                *credit = (*credit + burst * elapsed.as_nanos()).min(burst * period);
                *updated = (*updated).max(now);
                let Some(next) = credit.checked_sub(u128::from(bytes) * period) else {
                    return false;
                };
                *credit = next;
            }
        }
        true
    }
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
            in_flight_limit = plan.c2_in_flight,
            cpu_body_bytes = plan.layer_bytes,
            remaining_body_read_bytes = plan.remaining_read,
            body_read_window_ms = ?plan.c2_read_window.map(|window| window.duration.as_millis()),
            body_read_burst_bytes = ?plan.c2_read_window.map(|window| window.burst_bytes),
            "C2 packed shadow residency admitted"
        );
        let read_budget =
            BodyReadBudget::new(plan.remaining_read, plan.c2_read_window, Instant::now());
        Ok(Self {
            plan,
            atlas,
            write,
            projections: [None, None],
            per_view: [None, None],
            view_ready: [false; 2],
            wanted: None,
            resident: BTreeMap::new(),
            retiring: None,
            revision: NonZeroU64::MIN,
            ready: false,
            body: None,
            pending: BTreeMap::new(),
            last_issue: None,
            rejected: None,
            mirror_rejected: None,
            reported_read_limit: false,
            read_budget,
            body_reads: 0,
            discarded_bodies: 0,
            pressure_evictions: 0,
            reader_wait_frames: 0,
            uploads: 0,
        })
    }

    pub(super) fn current_revision(&self, eye: C2Eye, view: &View) -> Option<NonZeroU64> {
        let index = eye.index();
        (self.view_ready[index] && self.projections[index] == Some(view.projection()))
            .then_some(self.revision)
    }

    pub(super) fn required_layers(&self) -> usize {
        self.wanted.as_ref().map_or(0, BTreeSet::len)
    }

    pub(super) fn acknowledge_after_submit(&mut self) {
        for upload in self.pending.values_mut() {
            if let Some(encoded) = upload.encoded.take() {
                self.atlas.acknowledge_after_submit(encoded);
            }
        }
    }

    pub(super) fn step(
        &mut self,
        ctx: &mut RenderContext,
        derived: &Vfs,
        views: &[Option<View>; 2],
        mirror_table_byte_limit: Option<usize>,
        app_frame: u32,
        capture: bool,
    ) -> Status<bool> {
        self.select_views(views, mirror_table_byte_limit, app_frame)?;
        self.poll_fences(app_frame)?;
        if let Some(body) = self.body.take() {
            self.body = Some(body.poll()?);
        }
        self.issue(ctx, app_frame, capture)?;
        if !self.ready && self.body.is_none() {
            self.start_read(derived, app_frame);
        }
        for (request, ready) in self.per_view.iter().zip(&mut self.view_ready) {
            if !*ready {
                *ready = footprint_ready(request.as_ref(), &self.resident);
            }
        }

        let now_ready = self.wanted.is_some()
            && self
                .per_view
                .iter()
                .zip(self.view_ready)
                .all(|(request, ready)| request.is_none() || ready);
        let published = now_ready && !self.ready;
        self.ready = now_ready;
        if published {
            info!(texture = ?self.atlas.texture_id(), revision = self.revision.get(),
                app_frame, occupied = self.required_layers(), resident_layers = self.resident.len(),
                retained_layers = self.resident.len() - self.required_layers(),
                capacity = self.plan.layout.layers(), body_reads = self.body_reads,
                body_read_bytes = self.body_reads.saturating_mul(self.plan.layer_bytes),
                discarded_bodies = self.discarded_bodies, pressure_evictions = self.pressure_evictions,
                reader_wait_frames = self.reader_wait_frames, in_flight = self.pending.len(),
                total_uploads = self.uploads, uploaded_bytes = self.uploads * self.plan.layer_bytes,
                caster_raster_jobs = 0, bitwise_readbacks = 0,
                "C2 packed shadow working set published");
        }
        Ok(published)
    }

    fn select_views(
        &mut self,
        views: &[Option<View>; 2],
        mirror_table_byte_limit: Option<usize>,
        app_frame: u32,
    ) -> Status<()> {
        let projections = views.each_ref().map(|view| {
            view.as_ref()
                .filter(|view| view.shadow.frame == app_frame)
                .map(View::projection)
        });
        self.select(projections, mirror_table_byte_limit, app_frame)
    }

    fn select(
        &mut self,
        projections: [Option<Projection>; 2],
        mirror_table_byte_limit: Option<usize>,
        app_frame: u32,
    ) -> Status<()> {
        if self.projections == projections {
            return Ok(());
        }
        self.projections = projections;
        let cap = self.plan.layout.layers() as usize;
        // Both linked resolves have the same per-view table grant. An unusable
        // primary lookup must not reserve slots needed by a viable mirror.
        let selection = self.select_view(projections[0], mirror_table_byte_limit);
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
        let primary = selection.ok();
        let mirror = mirror_table_byte_limit.and_then(|limit| {
            let result = self
                .select_view(projections[1], Some(limit))
                .and_then(|layers| reserve_mirror(primary.as_ref(), layers, cap));
            let rejected = result.as_ref().err().copied();
            if self.mirror_rejected != rejected {
                if let Some(reason) = rejected {
                    info!(
                        app_frame,
                        reason, "C2 mirror packed working set retained stock"
                    );
                }
                self.mirror_rejected = rejected;
            }
            result.ok()
        });
        let requested = [primary, mirror];
        for (index, (old, next)) in self.per_view.iter().zip(&requested).enumerate() {
            if old != next {
                self.view_ready[index] = footprint_ready(next.as_ref(), &self.resident);
            }
        }
        let wanted = if requested[1].is_none() {
            requested[0].clone()
        } else {
            Some(requested.iter().flatten().flatten().copied().collect())
        };
        self.per_view = requested;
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
            primary_layers = ?self.per_view[0].as_ref().map(BTreeSet::len),
            mirror_layers = ?self.per_view[1].as_ref().map(BTreeSet::len),
            resident_layers = self.resident.len(), capacity = self.plan.layout.layers(),
            active_layers = active, retained_layers = self.resident.len() - active,
            reused_layers = reused, missing_layers = wanted.as_ref().map_or(0, BTreeSet::len) - active,
            body_reads = self.body_reads, body_read_bytes = self.body_reads.saturating_mul(self.plan.layer_bytes),
            pressure_evictions = self.pressure_evictions, reader_wait_frames = self.reader_wait_frames,
            in_flight = self.pending.len(),
            "C2 packed shadow working set demand");
        self.wanted = wanted;
        Ok(())
    }

    fn select_view(
        &self,
        projection: Option<Projection>,
        table_byte_limit: Option<usize>,
    ) -> Result<BTreeSet<TileCoord>, &'static str> {
        let projection = projection.ok_or("no current stock C2 view")?;
        let clip = Mat4::from_cols_array(&projection.clip.map(f32::from_bits));
        let (footprint, _) = self
            .plan
            .grid
            .stock_layer_footprint(clip, projection.size, self.plan.bounds)
            .ok_or("current C2 projection does not fit the packed grid")?;
        if let Some(limit) = table_byte_limit
            && super::ReceiverTable::byte_len(&footprint).is_none_or(|bytes| bytes > limit)
        {
            return Err("current C2 lookup exceeds its resolve buffer");
        }
        occupied(
            &footprint,
            &self.plan.coverage,
            self.plan.layout.layers() as usize,
        )
        .ok_or("current C2 occupied footprint exceeds resident layer capacity")
    }

    fn poll_fences(&mut self, app_frame: u32) -> Status<()> {
        let mut rejected = None;
        let pending = &mut self.pending;
        let resident = &mut self.resident;
        let wanted = self.wanted.as_ref();
        let revision = self.revision;
        let texture = self.atlas.texture_id();
        self.atlas.apply_completions(
            &self.plan.coverage,
            |tile, layer, _, published| match take_completion(pending, tile, layer, published) {
                Ok(write) => {
                    let active = wanted.is_some_and(|wanted| wanted.contains(&tile));
                    let last_use = if active { revision } else { write.demand_revision };
                    resident.insert(tile, last_use);
                    info!(?texture, tile_x = tile.x, tile_y = tile.y,
                        layer, issued_frame = write.app_frame, fence_frame = app_frame,
                        job_id = ?write.job_id, retained = true, active, resident_layers = resident.len(),
                        issued_revision = write.demand_revision.get(), demand_revision = revision.get(),
                        in_flight = pending.len(), "C2 packed shadow layer completed");
                }
                Err(reason) => {
                    rejected.get_or_insert(reason);
                }
            },
        );
        if let Some(reason) = rejected {
            return Err(reason.into());
        }
        if let Some(retired) = self.retiring
            && self.atlas.has_free_layer()
        {
            self.retiring = None;
            info!(
                ?texture,
                app_frame,
                victim_x = retired.x,
                victim_y = retired.y,
                "C2 packed shadow pressure retirement fence released"
            );
        }
        Ok(())
    }

    fn issue(&mut self, ctx: &mut RenderContext, app_frame: u32, capture: bool) -> Status<()> {
        let Some(Body::Buffered(tile, _)) = self.body.as_ref() else {
            return Ok(());
        };
        // The GPU limit must not hold the only CPU buffer across a cut.
        let earlier_primary = self.per_view[0].as_ref().is_some_and(|wanted| {
            !wanted.contains(tile) && wanted.iter().any(|&primary| self.needs_tile(primary))
        });
        if !self.needs_tile(*tile) || earlier_primary {
            self.body = None;
            self.discarded_bodies += 1;
            return Ok(());
        }
        if self.pending.len() >= self.plan.c2_in_flight || self.last_issue == Some(app_frame) {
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
        let previous = self.pending.insert(
            tile,
            Write {
                layer: encoded.stage().layer(),
                demand_revision: self.revision,
                app_frame,
                job_id,
                encoded: Some(encoded),
            },
        );
        debug_assert!(previous.is_none());
        self.last_issue = Some(app_frame);
        self.uploads += 1;
        info!(texture = ?self.atlas.texture_id(), tile_x = tile.x, tile_y = tile.y, app_frame,
            job_id = ?job_id, upload_bytes = self.plan.layer_bytes,
            in_flight = self.pending.len(), resident_layers = self.resident.len(),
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

    fn needs_tile(&self, tile: TileCoord) -> bool {
        self.wanted
            .as_ref()
            .is_some_and(|wanted| wanted.contains(&tile))
            && !self.resident.contains_key(&tile)
            && !self.pending.contains_key(&tile)
    }

    fn start_read(&mut self, derived: &Vfs, app_frame: u32) {
        let Some(tile) = self
            .per_view
            .iter()
            .flatten()
            .flatten()
            .copied()
            .find(|&tile| self.needs_tile(tile))
        else {
            return;
        };
        let layer_bytes = self.plan.layer_bytes;
        // Charge before initiating I/O. Neither a cut nor a discarded body
        // refunds a read that may have reached the VFS.
        if !self.read_budget.charge(layer_bytes, Instant::now()) {
            if !self.reported_read_limit {
                self.reported_read_limit = true;
                info!(app_frame, texture = ?self.atlas.texture_id(),
                    remaining_body_read_bytes = self.read_budget.remaining(), layer_bytes,
                    windowed = self.plan.c2_read_window.is_some(), body_reads = self.body_reads,
                    "C2 packed shadow body read grant exhausted");
            }
            return;
        }
        self.body_reads = self.body_reads.saturating_add(1);
        if std::mem::take(&mut self.reported_read_limit) {
            info!(app_frame, texture = ?self.atlas.texture_id(),
                remaining_body_read_bytes = self.read_budget.remaining(), body_reads = self.body_reads,
                "C2 packed shadow body read window resumed");
        }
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

fn footprint_ready(
    tiles: Option<&BTreeSet<TileCoord>>,
    resident: &BTreeMap<TileCoord, NonZeroU64>,
) -> bool {
    tiles.is_some_and(|tiles| tiles.iter().all(|tile| resident.contains_key(tile)))
}

fn reserve_mirror(
    primary: Option<&BTreeSet<TileCoord>>,
    mirror: BTreeSet<TileCoord>,
    cap: usize,
) -> Result<BTreeSet<TileCoord>, &'static str> {
    if mirror.is_empty() {
        return Err("current mirror C2 source is empty");
    }
    if mirror.len() > cap {
        return Err("current C2 occupied footprint exceeds resident layer capacity");
    }
    if primary.is_some_and(|layers| layers.union(&mirror).count() > cap) {
        return Err("current primary and mirror C2 layers exceed resident capacity");
    }
    Ok(mirror)
}

fn take_completion(
    pending: &mut BTreeMap<TileCoord, Write>,
    tile: TileCoord,
    layer: u32,
    published: bool,
) -> Result<Write, &'static str> {
    if !published {
        return Err("C2 restored tile lost current coverage before its fence");
    }
    let Some(write) = pending.remove(&tile) else {
        return Err("C2 restore fence has no matching pending coordinate");
    };
    if write.layer != layer || write.encoded.is_some() {
        return Err("C2 restore fence does not own the submitted layer");
    }
    Ok(write)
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

    #[test]
    fn staggered_c2_fences_publish_current_tiles_before_an_off_demand_write() {
        let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap());
        let [old, first, second, spare] = [0, 1, 2, 3].map(|x| TileCoord { x, y: 0 });
        let mut coverage = TilePages::for_packed_depth(4, 64, grid.clone(), 3, 512);
        for (id, tile) in [old, first, second, spare].into_iter().enumerate() {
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
        let layout = AtlasLayout::new(16, 3, 3, 1 << 20).unwrap();
        let mut atlas = TileAtlas::new(grid.clone(), layout, 3 * 512).unwrap();
        let reserve = |atlas: &mut TileAtlas, tile| {
            let mut time = Duration::ZERO;
            atlas.reserve(
                tile,
                LightDepthRange::new(-20., 20.).unwrap(),
                &coverage,
                None,
                &mut time,
            )
        };
        let revision = NonZeroU64::MIN;
        let mut pending = BTreeMap::new();
        let stages = [old, first, second].map(|tile| {
            let stage = reserve(&mut atlas, tile).unwrap();
            pending.insert(
                tile,
                Write {
                    layer: stage.layer(),
                    demand_revision: revision,
                    app_frame: 1,
                    job_id: None,
                    encoded: None,
                },
            );
            stage
        });
        assert!(matches!(
            reserve(&mut atlas, spare),
            Err(StageUnavailable::AtlasFull)
        ));
        let [old_stage, first_stage, second_stage] = stages;
        let current = grid
            .receiver_footprint(&[[24., 8., 0.], [40., 8., 0.]], 1.)
            .unwrap();
        for (tile, stage) in [(second, second_stage), (first, first_stage)] {
            let layer = stage.layer();
            let published = atlas.acknowledge(stage, &coverage, true);
            assert!(take_completion(&mut pending, tile, layer, published).is_ok());
        }
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key(&old));
        assert!(atlas.receiver_table(&current, 3, &coverage, 8).is_some());
        let old_layer = old_stage.layer();
        let published = atlas.acknowledge(old_stage, &coverage, true);
        assert!(take_completion(&mut pending, old, old_layer, published).is_ok());
        assert!(take_completion(&mut pending, old, old_layer, true).is_err());
        assert!(pending.is_empty());
    }

    #[test]
    fn body_read_window_refills_fractionally_with_a_finite_burst() {
        let start = Instant::now();
        let window = ReadWindow {
            burst_bytes: 10,
            duration: Duration::from_millis(100),
        };
        let mut budget = BodyReadBudget::new(7, Some(window), start);
        assert!(budget.charge(7, start));
        assert!(!budget.charge(1, start + Duration::from_millis(5)));
        assert!(budget.charge(1, start + Duration::from_millis(10)));
        assert!(budget.charge(10, start + Duration::from_secs(20)));
        assert!(!budget.charge(1, start + Duration::from_secs(20)));
        assert!(!budget.charge(11, start + Duration::from_secs(21)));
        assert_eq!(budget.remaining(), 10);

        let mut old = BodyReadBudget::new(7, None, start);
        assert!(old.charge(7, start));
        assert!(!old.charge(1, start + Duration::from_secs(20)));
        assert_eq!(old.remaining(), 0);
    }
}
#[test]
fn mirror_union_keeps_the_primary_footprint_and_its_independent_readiness() {
    let tile = |x| TileCoord { x, y: 0 };
    let primary = (0..216).map(tile).collect::<BTreeSet<_>>();
    let mirror = (2..250).map(tile).collect::<BTreeSet<_>>();
    let mirror_over_cap = (2..257).map(tile).collect::<BTreeSet<_>>();
    assert!(reserve_mirror(Some(&primary), mirror.clone(), 256).is_ok());
    assert!(reserve_mirror(Some(&primary), mirror_over_cap.clone(), 256).is_err());
    // These same 255 mirror layers fit on their own when the primary becomes
    // ineligible. No truncation, standby slot expansion or inherited readiness.
    assert_eq!(
        reserve_mirror(None, mirror_over_cap.clone(), 256),
        Ok(mirror_over_cap.clone())
    );
    assert!(reserve_mirror(None, (0..257).map(tile).collect(), 256).is_err());
    assert!(reserve_mirror(None, BTreeSet::new(), 256).is_err());
    let fenced_mirror = mirror_over_cap
        .iter()
        .map(|&tile| (tile, NonZeroU64::MIN))
        .collect();
    assert!(footprint_ready(Some(&mirror_over_cap), &fenced_mirror));
    assert!(!footprint_ready(None, &fenced_mirror));
    assert!(!footprint_ready(Some(&primary), &fenced_mirror));

    let mut fenced = primary
        .iter()
        .map(|&tile| (tile, NonZeroU64::MIN))
        .collect::<BTreeMap<_, _>>();
    assert!(footprint_ready(Some(&primary), &fenced));
    assert!(!footprint_ready(Some(&mirror), &fenced));
    fenced.extend(mirror.iter().map(|&tile| (tile, NonZeroU64::MIN)));
    assert_eq!(fenced.len(), 250);
    assert!(footprint_ready(Some(&mirror), &fenced));
    assert!(footprint_ready(Some(&primary), &fenced));
    assert!(!footprint_ready(None, &fenced));
}
