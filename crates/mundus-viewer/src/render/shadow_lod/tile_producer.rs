//! Render warmed cooked caster ranges into an independently owned depth array.

use super::{
    tile_atlas::{AtlasLayout, LightDepthRange, ResidentTile, StageUnavailable, TileStage},
    tile_atlas_gpu::{EncodedTile, StaticTileAtlas, TileCapture},
    tile_coverage::{ReceiverFootprint, TileCoord, WorldBounds},
    tile_draws::{DispatchCapacity, DispatchCursor, TileCasterBatches, TileDispatch},
    tile_pages::{CalibratedTileCost, PageRevision, Pending},
    tile_payload::{CasterAlpha, CasterGeometry},
    tile_pipeline::{compact_pipeline, depth_pipeline},
    tile_receiver::ReceiverTable,
    tile_selected::SelectedOpaqueWriter,
    tile_timing::{TileCosts, TileTiming},
    tile_upload::CasterArena,
};
use crate::config::CookedShadowRaster;
use bevy::{
    log::info,
    render::renderer::{RenderContext, RenderDevice, RenderQueue},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use wgpu::util::DeviceExt;

pub(super) struct PackedTileProducer {
    selected: Option<(Arc<SelectedOpaqueWriter>, Arc<()>)>,
    atlas: StaticTileAtlas,
    depth: wgpu::RenderPipeline,
    compact: wgpu::ComputePipeline,
    materials: BTreeMap<CasterAlpha, wgpu::BindGroup>,
    remaining: VecDeque<QueuedTile>,
    export_ready: Option<VecDeque<TileCoord>>,
    waiting: VecDeque<TimedDraw>,
    partial: VecDeque<PartialDraw>,
    retry_after_release: VecDeque<RetryAfterRelease>,
    receiver_depth: LightDepthRange,
    policy: CookedShadowRaster,
    timestamp_period: f32,
    costs: TileCosts,
    reserved_bytes: u64,
    generation: u64,
    denied: usize,
    timing_misses: usize,
    retried: usize,
    reported: bool,
}

type TileTicks = Arc<Mutex<Option<[u64; 4]>>>;

#[derive(Clone, Copy)]
struct QueuedTile {
    tile: TileCoord,
    retry: bool,
}

struct RetryAfterRelease {
    tile: TileCoord,
    stage: TileStage,
}

struct TimedDraw {
    tile: TileCoord,
    issued_frame: u64,
    job_id: Option<u64>,
    fixed_ns: u64,
    planned: Duration,
    draw_commands: usize,
    index_work: u64,
    stage_bytes: u64,
    raw_ticks: TileTicks,
    encoded: EncodedTile,
    continuation: Option<RemainingDraws>,
}

struct RemainingDraws {
    stage: TileStage,
    full: TileDispatch,
    cursor: DispatchCursor,
    scratch: u64,
}

struct PartialDraw {
    tile: TileCoord,
    continuation: RemainingDraws,
    encoded: EncodedTile,
}

impl PackedTileProducer {
    pub fn new(
        device: &RenderDevice,
        queue: &RenderQueue,
        arena: &mut CasterArena,
        policy: CookedShadowRaster,
        arena_limit: u64,
        generation: u64,
        export_layers: Option<NonZeroU32>,
    ) -> Option<Self> {
        if !device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::INDIRECT_FIRST_INSTANCE)
        {
            return None;
        }
        if !arena.source.owns(&arena.payloads) {
            return None;
        }
        match (&arena.selected, arena.source.selection()) {
            (None, None) => (),
            (Some(writer), Some(page))
                if Arc::ptr_eq(writer.page(), page)
                    && writer.assets_current()
                    && export_layers.is_none() =>
            {
                ()
            }
            _ => return None,
        }
        let grid = arena.payloads.coverage().grid()?.clone();
        let remaining: VecDeque<_> = arena
            .payloads
            .coverage()
            .nonempty_columns()?
            .map(|tile| QueuedTile { tile, retry: false })
            .collect();
        let staging_limit = u64::from(policy.staging_bytes.get());
        let resident_limit = arena_limit
            .checked_sub(arena.body_bytes)?
            .checked_sub(staging_limit)?
            .min(u64::from(policy.atlas_bytes.get()));
        let layers = if let Some(grant) = export_layers {
            let layer_bytes = AtlasLayout::new(128, 3, 1, u64::MAX)?.bytes();
            let affordable = u32::try_from(resident_limit / layer_bytes).unwrap_or(u32::MAX);
            u32::try_from(remaining.len())
                .unwrap_or(u32::MAX)
                .min(grant.get())
                .min(device.limits().max_texture_array_layers)
                .min(affordable)
        } else {
            u32::try_from(remaining.len()).ok()?
        };
        let layout = AtlasLayout::new(128, 3, layers, resident_limit)?;
        let bounds = arena.source.placements().space().bounds;
        let bounds = WorldBounds::new(bounds.min.map(f64::from), bounds.max.map(f64::from))?;
        let [low, high] = grid.projected_depth(bounds).ok()?;
        let receiver_depth = LightDepthRange::new(low - 1., high + 1.)?;
        let atlas = StaticTileAtlas::new(device, queue, grid, layout, staging_limit)?;
        let raw = device.wgpu_device();
        let depth = depth_pipeline(raw);
        let compact = compact_pipeline(raw);
        let materials = prepare_material_bindings(raw, queue, &depth, arena)?;
        for &id in arena.pages.keys() {
            let (request, packet) = arena.payloads.request_draws(id)?;
            if packet.groups.iter().any(|group| !materials.contains_key(&group.key.alpha)
                || !matches!(group.key.geometry, CasterGeometry::Mesh(slot) if arena.raster_mesh(slot).is_some()))
            {
                return None;
            }
            let masked = packet
                .groups
                .iter()
                .any(|group| group.key.alpha != CasterAlpha::Opaque);
            // The catalog and this arena own a single physical draw/alpha binding set.
            arena
                .payloads
                .confirm_draws(
                    request,
                    PageRevision {
                        draw_generation: 1,
                        alpha_generation: masked.then_some(1),
                    },
                )
                .ok()?;
        }
        info!(tiles = remaining.len(), atlas_bytes = layout.bytes(), staging_limit, resident_layers = layers,
            allocation = ?atlas.texture_id(), "cooked sun private atlas created");
        Some(Self {
            selected: arena
                .selected
                .clone()
                .map(|writer| (writer, arena.source.identity().clone())),
            atlas,
            depth,
            compact,
            materials,
            remaining,
            export_ready: export_layers.map(|_| VecDeque::new()),
            receiver_depth,
            policy,
            waiting: VecDeque::new(),
            partial: VecDeque::new(),
            retry_after_release: VecDeque::new(),
            denied: 0,
            timing_misses: 0,
            retried: 0,
            reported: false,
            timestamp_period: queue.get_timestamp_period(),
            costs: TileCosts::new(policy.fixed_ns.get(), policy.ns_per_index),
            reserved_bytes: layout.bytes() + staging_limit,
            generation,
        })
    }

    pub fn reserved_bytes(&self) -> u64 {
        self.reserved_bytes
    }

    pub fn identity(&self) -> (u64, bevy::render::render_resource::TextureId) {
        (self.generation, self.atlas.texture_id())
    }

    pub(super) fn atlas_for_export(&self) -> Option<Result<&StaticTileAtlas, &'static str>> {
        (self.selected.is_none() && (self.reported || self.export_ready.is_some())).then(|| {
            if self.denied != 0 {
                Err("the native producer did not publish every requested tile")
            } else {
                Ok(&self.atlas)
            }
        })
    }

    pub(super) fn next_export_tile(
        &self,
        arena: &CasterArena,
    ) -> Result<Option<ResidentTile>, &'static str> {
        if self.selected.is_some() || arena.selected.is_some() {
            return Err("selected writer atlas cannot export whole-source depth");
        }
        let Some(&tile) = self.export_ready.as_ref().and_then(|ready| ready.front()) else {
            return if self.reported {
                Err("the native producer drained before all authored coordinates were written")
            } else {
                Ok(None)
            };
        };
        self.atlas
            .published_tile(tile, arena.payloads.coverage())
            .map(Some)
            .ok_or("the completed coordinate lost its current GPU lease")
    }

    pub(super) fn retire_exported_tile(
        &mut self,
        coordinate: TileCoord,
    ) -> Result<(), &'static str> {
        let ready = self
            .export_ready
            .as_mut()
            .ok_or("producer is not a streaming exporter")?;
        if ready.front().copied() != Some(coordinate) {
            return Err("export tried to retire a different GPU coordinate");
        }
        ready.pop_front();
        self.atlas.retire(coordinate);
        Ok(())
    }

    pub fn receiver(
        &mut self,
        footprint: &ReceiverFootprint<'_>,
        arena: &CasterArena,
        submission: u64,
        table_byte_limit: usize,
    ) -> Option<(bevy::render::render_resource::TextureView, ReceiverTable)> {
        if self.selected.is_some() || arena.selected.is_some() {
            return None;
        }
        let (depth, table) = self.atlas.receiver(
            footprint,
            3,
            arena.payloads.coverage(),
            submission,
            table_byte_limit,
        )?;
        Some((depth.clone(), table))
    }

    pub(super) fn selected_receiver(
        &mut self,
        arena: &CasterArena,
        writer: &Arc<SelectedOpaqueWriter>,
        footprint: &ReceiverFootprint<'_>,
        submission: u64,
        table_bytes: usize,
    ) -> Option<(bevy::render::render_resource::TextureView, ReceiverTable)> {
        let (expected, identity) = self.selected.as_ref()?;
        if !self.complete()
            || !Arc::ptr_eq(expected, writer)
            || !Arc::ptr_eq(arena.selected.as_ref()?, writer)
            || !Arc::ptr_eq(identity, arena.source.identity())
            || !arena.source.owns(&arena.payloads)
            || !writer.assets_current()
        {
            return None;
        }
        let (view, table) = self.atlas.receiver(
            footprint,
            3,
            arena.payloads.coverage(),
            submission,
            table_bytes,
        )?;
        Some((view.clone(), table))
    }

    pub(super) fn complete(&self) -> bool {
        self.export_ready.is_none() && self.reported && self.denied == 0
    }

    pub fn acknowledge_reader(&mut self, submission: u64) {
        self.atlas.acknowledge_readers_after_submit(submission);
    }

    pub fn raster(
        &mut self,
        ctx: &mut RenderContext,
        arena: &CasterArena,
        frame: u64,
        capture: Option<TileCapture>,
    ) {
        match (&self.selected, &arena.selected) {
            (None, None) => (),
            (Some((expected, source)), Some(actual))
                if Arc::ptr_eq(expected, actual)
                    && Arc::ptr_eq(source, arena.source.identity())
                    && arena.source.owns(&arena.payloads)
                    && actual.assets_current() =>
            {
                ()
            }
            _ => return,
        }
        let catalog = arena.payloads.coverage();
        let frame_budget = Duration::from_micros(u64::from(self.policy.update_budget_us.get()));
        let denied = &mut self.denied;
        let export_ready = &mut self.export_ready;
        self.atlas
            .apply_completions(catalog, |tile, layer, expected_publish, published| {
                if expected_publish && !published {
                    *denied += 1;
                } else if published && let Some(ready) = export_ready {
                    ready.push_back(tile);
                }
                info!(
                    tile_x = tile.x,
                    tile_y = tile.y,
                    layer,
                    expected_publish,
                    published,
                    "cooked sun private tile GPU lease released"
                );
            });
        let mut waiting = VecDeque::new();
        while let Some(sample) = self.waiting.pop_front() {
            let ticks = sample
                .raw_ticks
                .lock()
                .expect("cooked tile timestamps")
                .take();
            let Some(ticks) = ticks else {
                waiting.push_back(sample);
                continue;
            };
            let timing = TileTiming::from_ticks(ticks, self.timestamp_period);
            let stage = sample.encoded.stage();
            let current =
                sample.encoded.recorded() && self.atlas.projection(stage, catalog).is_some();
            let accepted =
                current && timing.is_some_and(|timing| timing.inclusive <= sample.planned);
            let us = |field: fn(TileTiming) -> Duration| {
                timing.map_or(0., |value| field(value).as_secs_f64() * 1e6)
            };
            info!(tile_x = sample.tile.x, tile_y = sample.tile.y, layer = stage.layer(), issued_frame = sample.issued_frame,
                raw_ticks = ?ticks, timestamp_period_ns = self.timestamp_period,
                compute_us = us(|t| t.compute), raster_us = us(|t| t.raster),
                gap_us = us(|t| t.gap), staged_us = us(|t| t.inclusive),
                admitted_us = sample.planned.as_secs_f64() * 1e6, fixed_ns = sample.fixed_ns,
                draw_commands = sample.draw_commands, candidate_index_work = sample.index_work,
                staging_bytes = sample.stage_bytes, final_chunk = sample.continuation.is_none(),
                accepted, job_id = sample.job_id.unwrap_or(0),
                "cooked sun private raster timing");
            if accepted && let Some(continuation) = sample.continuation {
                self.partial.push_back(PartialDraw {
                    tile: sample.tile,
                    continuation,
                    encoded: sample.encoded,
                });
                continue;
            }
            let encoded = if accepted {
                sample.encoded
            } else {
                let reason = if !current {
                    "staged geometry or source revision changed"
                } else if let Some(timing) = timing {
                    self.timing_misses += 1;
                    if let Some(revised_fixed_ns) =
                        self.costs
                            .recover(timing, sample.fixed_ns, sample.index_work, frame_budget)
                    {
                        info!(
                            tile_x = sample.tile.x,
                            tile_y = sample.tile.y,
                            failed_layer = stage.layer(),
                            issued_frame = sample.issued_frame,
                            prior_fixed_ns = sample.fixed_ns,
                            revised_fixed_ns,
                            "cooked sun private tile timing miss pending lease release"
                        );
                        self.retry_after_release.push_back(RetryAfterRelease {
                            tile: sample.tile,
                            stage: stage.clone(),
                        });
                        self.atlas.acknowledge_after_submit(sample.encoded.reject());
                        continue;
                    }
                    "inclusive timing margin leaves no work inside a full update"
                } else {
                    "invalid tile timestamp receipt"
                };
                self.report_rejection(sample.tile, reason);
                sample.encoded.reject()
            };
            // The map callback proves these commands really reached the queue.
            self.atlas.acknowledge_after_submit(encoded);
        }
        self.waiting = waiting;
        if self.remaining.is_empty()
            && self.waiting.is_empty()
            && self.partial.is_empty()
            && self.retry_after_release.is_empty()
            && !self.reported
            && let Some(published) = self.atlas.settled_resident_count()
        {
            self.reported = true;
            info!(
                frame,
                app_frame = capture.as_ref().map(|capture| capture.app_frame),
                published,
                unavailable = self.denied,
                timing_misses = self.timing_misses,
                retried = self.retried,
                "cooked sun private atlas warm-up settled"
            );
        }
        let mut remaining = frame_budget;
        let deadline =
            Instant::now() + Duration::from_micros(u64::from(self.policy.planning_budget_us.get()));
        let device = ctx.render_device().clone();
        let limits = device.limits();
        let mut capacity = DispatchCapacity {
            work: self.costs.index_capacity(frame_budget),
            scratch: u64::from(self.policy.staging_bytes.get()),
            span_count: limits.max_compute_workgroups_per_dimension as usize,
            storage_buffer: u64::from(limits.max_storage_buffer_binding_size)
                .min(limits.max_buffer_size),
            indirect_buffer: limits.max_buffer_size,
        };
        while Instant::now() < deadline {
            if self
                .retry_after_release
                .front()
                .is_some_and(|retry| !self.atlas.stage_pending(&retry.stage))
            {
                let retry = self
                    .retry_after_release
                    .pop_front()
                    .expect("released stage");
                info!(
                    tile_x = retry.tile.x,
                    tile_y = retry.tile.y,
                    rejected_layer = retry.stage.layer(),
                    "cooked sun private tile retry ready after lease release"
                );
                self.remaining.push_back(QueuedTile {
                    tile: retry.tile,
                    retry: true,
                });
            }
            capacity.work = self.costs.index_capacity(remaining);
            if let Some(mut partial) = self.partial.pop_front() {
                capacity.scratch = partial.continuation.scratch;
                let Some((dispatch, cursor)) = partial
                    .continuation
                    .full
                    .chunk(partial.continuation.cursor, &capacity)
                else {
                    capacity.work = self.costs.index_capacity(frame_budget);
                    if partial
                        .continuation
                        .full
                        .chunk(partial.continuation.cursor, &capacity)
                        .is_some()
                    {
                        self.partial.push_front(partial);
                        break;
                    }
                    self.reject_partial(partial, "remaining draw cannot fit the calibrated update");
                    continue;
                };
                let Some(planned) = self
                    .costs
                    .cost(dispatch.index_work)
                    .filter(|&cost| cost <= remaining)
                else {
                    self.partial.push_front(partial);
                    break;
                };
                let stage = partial.continuation.stage.clone();
                let Some(projection) = self.atlas.projection(&stage, arena.payloads.coverage())
                else {
                    self.reject_partial(partial, "producing tile revision was withdrawn");
                    continue;
                };
                remaining -= planned;
                partial.continuation.cursor = cursor;
                let continuation =
                    (!partial.continuation.full.complete(cursor)).then_some(partial.continuation);
                self.encode(
                    &device,
                    ctx,
                    arena,
                    partial.tile,
                    stage,
                    projection,
                    dispatch,
                    planned,
                    Some(partial.encoded),
                    continuation,
                    frame,
                    capture,
                );
                continue;
            }
            if self.export_ready.is_some() && !self.atlas.has_free_layer() {
                break;
            }
            let Some(&QueuedTile { tile, retry }) = self.remaining.front() else {
                break;
            };
            let Some(full) = self.plan(arena, tile) else {
                self.deny(tile, "incomplete packet or absolute GPU range");
                continue;
            };
            capacity.scratch = full
                .scratch_bytes()
                .min(u64::from(self.policy.staging_bytes.get()));
            let start = DispatchCursor::default();
            let Some((dispatch, cursor)) = full.chunk(start, &capacity) else {
                capacity.work = self.costs.index_capacity(frame_budget);
                if full.chunk(start, &capacity).is_some() {
                    break;
                }
                self.deny(
                    tile,
                    "first draw cannot fit calibrated update or scratch capacity",
                );
                continue;
            };
            let Some(upper) = self
                .costs
                .cost(dispatch.index_work)
                .filter(|&cost| cost <= remaining)
            else {
                break;
            };
            let scratch = if full.complete(cursor) {
                dispatch.scratch_bytes()
            } else {
                capacity.scratch
            };
            let cost = CalibratedTileCost {
                gpu_upper_bound: upper,
                staging_bytes: scratch,
            };
            let stage = self.atlas.reserve(
                tile,
                self.receiver_depth,
                arena.payloads.coverage(),
                Some(cost),
                &mut remaining,
            );
            match stage {
                Ok(stage) => {
                    let Some(projection) = self.atlas.projection(&stage, arena.payloads.coverage())
                    else {
                        self.atlas.cancel(stage, arena.payloads.coverage());
                        self.deny(tile, "initial staging receipt rejected");
                        continue;
                    };
                    let continuation = (!full.complete(cursor)).then_some(RemainingDraws {
                        stage: stage.clone(),
                        full,
                        cursor,
                        scratch,
                    });
                    let recorded = self.encode(
                        &device,
                        ctx,
                        arena,
                        tile,
                        stage,
                        projection,
                        dispatch,
                        upper,
                        None,
                        continuation,
                        frame,
                        capture,
                    );
                    if retry && recorded {
                        self.retried += 1;
                        info!(
                            tile_x = tile.x,
                            tile_y = tile.y,
                            issued_frame = frame,
                            planned_us = upper.as_secs_f64() * 1e6,
                            fixed_ns = self.costs.fixed_ns(),
                            "cooked sun private tile retry admitted from clear"
                        );
                    }
                    self.remaining.pop_front();
                }
                Err(StageUnavailable::Pending(Pending::FrameTime | Pending::StagingMemory)) => {
                    break;
                }
                Err(StageUnavailable::AtlasFull) if self.export_ready.is_some() => break,
                Err(_) => self.deny(tile, "atlas or producing coverage is unavailable"),
            }
        }
        if remaining < frame_budget {
            info!(
                issued_frame = frame,
                admitted_us = (frame_budget - remaining).as_secs_f64() * 1e6,
                cap_us = frame_budget.as_secs_f64() * 1e6,
                "cooked sun private tiles update allowance"
            );
        }
    }

    fn reject_partial(&mut self, partial: PartialDraw, reason: &str) {
        self.atlas
            .acknowledge_after_submit(partial.encoded.reject());
        self.report_rejection(partial.tile, reason);
    }

    fn deny(&mut self, tile: TileCoord, reason: &str) {
        self.remaining.pop_front();
        self.report_rejection(tile, reason);
    }

    fn report_rejection(&mut self, tile: TileCoord, reason: &str) {
        self.denied += 1;
        info!(
            tile_x = tile.x,
            tile_y = tile.y,
            reason,
            denied = self.denied,
            "cooked sun private tile unavailable"
        );
    }

    fn plan(&self, arena: &CasterArena, tile: TileCoord) -> Option<TileDispatch> {
        TileCasterBatches::plan(
            &arena.payloads,
            tile,
            self.policy.staging_bytes.get() as usize,
        )?
        .dispatch(
            |id| arena.pages.get(&id).cloned(),
            |key| {
                let CasterGeometry::Mesh(slot) = key.geometry else {
                    return None;
                };
                Some(arena.raster_mesh(slot)?.index_count)
            },
        )
    }

    fn encode(
        &mut self,
        device: &RenderDevice,
        ctx: &mut RenderContext,
        arena: &CasterArena,
        tile: TileCoord,
        stage: TileStage,
        projection: super::tile_atlas::TileProjection,
        dispatch: TileDispatch,
        planned: Duration,
        previous: Option<EncodedTile>,
        continuation: Option<RemainingDraws>,
        issued_frame: u64,
        capture: Option<TileCapture>,
    ) -> bool {
        let raw = device.wgpu_device();
        let matrix = projection.clip_from_world();
        let xy = [0, 1].map(|row| [0, 1, 2, 3].map(|col| matrix[4 * col + row]));
        let clip = init(
            raw,
            "mundus.lighting/shadow/stage_projection",
            floats(matrix),
            wgpu::BufferUsages::UNIFORM,
        );
        let axes = init(
            raw,
            "mundus.lighting/shadow/stage_planes",
            floats(xy.into_iter().flatten()),
            wgpu::BufferUsages::UNIFORM,
        );
        let spans = init(
            raw,
            "mundus.lighting/shadow/stage_spans",
            dispatch
                .spans
                .iter()
                .flatten()
                .copied()
                .flat_map(u32::to_le_bytes)
                .collect(),
            wgpu::BufferUsages::STORAGE,
        );
        let indices = allocate(
            raw,
            "mundus.lighting/shadow/stage_indices",
            u64::from(dispatch.candidate_count) * 4,
            wgpu::BufferUsages::STORAGE,
        );
        let counts = allocate(
            raw,
            "mundus.lighting/shadow/stage_draw_counts",
            4 * dispatch.draws.len() as u64,
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
        );
        let indirect = init(
            raw,
            "mundus.lighting/shadow/stage_indirect",
            dispatch
                .draws
                .iter()
                .flat_map(|draw| [draw.index_count, 0, 0, 0, draw.first_output])
                .flat_map(u32::to_le_bytes)
                .collect(),
            wgpu::BufferUsages::INDIRECT | wgpu::BufferUsages::COPY_DST,
        );
        let compact_group = bind_buffers(
            raw,
            &self.compact.get_bind_group_layout(0),
            &[&arena.bounds, &spans, &counts, &indices, &axes],
        );
        let raster_group = bind_buffers(
            raw,
            &self.depth.get_bind_group_layout(0),
            &[&clip, &arena.affines, &indices],
        );
        let timings = raw.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("packed viewer tile stage raw ticks"),
            ty: wgpu::QueryType::Timestamp,
            count: 4,
        });
        // The batch can execute even if depth recording or publication fails.
        // Keep the marker on the same pending encoder as the actual commands.
        static NEXT_JOB: AtomicU64 = AtomicU64::new(1);
        let job_id = capture.map(|_| NEXT_JOB.fetch_add(1, Ordering::Relaxed));
        let recorder = capture.and_then(|_| ctx.diagnostic_recorder());
        let atlas_generation = self.generation;
        let layer = stage.layer();
        let report_encoded = |depth_recorded, readback| {
            if let Some((capture, job_id)) = capture.zip(job_id) {
                info!(
                    job_id,
                    app_frame = capture.app_frame,
                    camera = capture.camera,
                    atlas_generation,
                    tile_x = tile.x,
                    tile_y = tile.y,
                    layer,
                    issued_frame,
                    depth_recorded,
                    readback,
                    "cooked sun private tile commands encoded"
                );
            }
        };
        let encoder = ctx.command_encoder();
        let span = recorder.as_ref().zip(job_id).map(|(recorder, job_id)| {
            recorder.job_time_span(encoder, "shadow_atlas_chunk", job_id)
        });
        encoder.clear_buffer(&counts, 0, None);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("packed viewer sun tile compaction"),
                timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                    query_set: &timings,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
            });
            pass.set_pipeline(&self.compact);
            pass.set_bind_group(0, &compact_group, &[]);
            pass.dispatch_workgroups(dispatch.spans.len() as u32, 1, 1);
        }
        for i in 0..dispatch.draws.len() as u64 {
            encoder.copy_buffer_to_buffer(&counts, 4 * i, &indirect, 20 * i + 4, 4);
        }
        let timing = Some(wgpu::RenderPassTimestampWrites {
            query_set: &timings,
            beginning_of_pass_write_index: Some(2),
            end_of_pass_write_index: Some(3),
        });
        let draws = |pass: &mut bevy::render::render_phase::TrackedRenderPass<'_>,
                     exact_projection: super::tile_atlas::TileProjection| {
            if exact_projection.clip_from_world() != matrix {
                return false;
            }
            let pass = pass.wgpu_pass();
            pass.set_pipeline(&self.depth);
            pass.set_bind_group(0, &raster_group, &[]);
            for (i, draw) in dispatch.draws.iter().enumerate() {
                let CasterGeometry::Mesh(slot) = draw.key.geometry else {
                    return false;
                };
                let Some(mesh) = arena.raster_mesh(slot) else {
                    return false;
                };
                pass.set_bind_group(1, &self.materials[&draw.key.alpha], &[]);
                pass.set_vertex_buffer(0, wgpu::Buffer::slice(&mesh.vertex, ..));
                pass.set_index_buffer(
                    wgpu::Buffer::slice(&mesh.index, ..),
                    wgpu::IndexFormat::Uint32,
                );
                pass.draw_indexed_indirect(&indirect, 20 * i as u64);
            }
            true
        };
        let catalog = arena.payloads.coverage();
        let last_chunk = continuation.is_none();
        let encoded = if let Some(previous) = previous {
            self.atlas
                .extend_tile(ctx, previous, catalog, last_chunk, timing, draws)
        } else {
            let Some(encoded) = self
                .atlas
                .begin_tile(ctx, &stage, catalog, last_chunk, timing, draws)
            else {
                if let Some(span) = span {
                    span.end(ctx.command_encoder());
                }
                report_encoded(false, false);
                self.atlas.cancel(stage, catalog);
                self.report_rejection(tile, "initial depth recording rejected");
                return false;
            };
            encoded
        };
        let raw_ticks = map_timings(raw, ctx.command_encoder(), &timings);
        if let Some(span) = span {
            span.end(ctx.command_encoder());
        }
        report_encoded(encoded.recorded(), true);
        self.waiting.push_back(TimedDraw {
            tile,
            issued_frame,
            job_id,
            fixed_ns: self.costs.fixed_ns(),
            planned,
            draw_commands: dispatch.draws.len(),
            index_work: dispatch.index_work,
            stage_bytes: dispatch.scratch_bytes(),
            raw_ticks,
            encoded,
            continuation,
        });
        true
    }
}

fn prepare_material_bindings(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    depth: &wgpu::RenderPipeline,
    arena: &CasterArena,
) -> Option<BTreeMap<CasterAlpha, wgpu::BindGroup>> {
    let mut keys = BTreeSet::new();
    for &id in arena.pages.keys() {
        let packet = arena.payloads.current_payload(id)?;
        keys.extend(packet.groups.iter().map(|group| group.key.alpha));
    }
    let solid = device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some("mundus.lighting/shadow/opaque_placeholder"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::MipMajor,
        &[255; 4],
    );
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Linear,
        ..Default::default()
    });
    let mut materials = BTreeMap::new();
    for key in keys {
        let (texture, cutoff) = match key {
            CasterAlpha::Opaque => (&solid, -1.),
            CasterAlpha::Mask { texture, cutoff } => (
                match texture {
                    Some(slot) => &**arena.alpha_texture(slot)?,
                    None => &solid,
                },
                f32::from_bits(cutoff),
            ),
        };
        let view = texture.create_view(&Default::default());
        let params = init(
            device,
            "mundus.lighting/shadow/material_cutoff",
            floats([cutoff, 0., 0., 0.]),
            wgpu::BufferUsages::UNIFORM,
        );
        let material = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fixed cooked sun caster material"),
            layout: &depth.get_bind_group_layout(1),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        materials.insert(key, material);
    }
    Some(materials)
}

fn floats(values: impl IntoIterator<Item = f32>) -> Vec<u8> {
    values.into_iter().flat_map(f32::to_le_bytes).collect()
}

fn init(
    device: &wgpu::Device,
    label: &str,
    data: Vec<u8>,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: &data,
        usage,
    })
}

fn allocate(
    device: &wgpu::Device,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    })
}

fn bind_buffers(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buffers: &[&wgpu::Buffer],
) -> wgpu::BindGroup {
    let entries: Vec<_> = buffers
        .iter()
        .enumerate()
        .map(|(binding, buffer)| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: buffer.as_entire_binding(),
        })
        .collect();
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("typed cooked tile shader buffers"),
        layout,
        entries: &entries,
    })
}

fn map_timings(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    queries: &wgpu::QuerySet,
) -> TileTicks {
    let resolved = allocate(
        device,
        "mundus.lighting/shadow/stage_timestamp_resolve",
        32,
        wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
    );
    let mapped = allocate(
        device,
        "mundus.lighting/shadow/stage_timestamp_readback",
        32,
        wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
    );
    encoder.resolve_query_set(queries, 0..4, &resolved, 0);
    encoder.copy_buffer_to_buffer(&resolved, 0, &mapped, 0, 32);
    let ready: TileTicks = Arc::default();
    let callback = ready.clone();
    let source = mapped.clone();
    encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |result| {
        let ticks = (|| {
            result.ok()?;
            let view = source.slice(..).get_mapped_range().ok()?;
            let ticks = std::array::from_fn(|i| {
                u64::from_le_bytes(view[i * 8..i * 8 + 8].try_into().unwrap())
            });
            drop(view);
            source.unmap();
            Some(ticks)
        })();
        *callback.lock().expect("cooked tile timestamps") = Some(ticks.unwrap_or_default());
    });
    ready
}
