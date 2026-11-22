//! Render warmed cooked caster ranges into an independently owned depth array.

use super::{
    tile_atlas::{AtlasLayout, LightDepthRange, StageUnavailable, TileStage},
    tile_atlas_gpu::{EncodedTile, StaticTileAtlas},
    tile_coverage::{ReceiverFootprint, TileCoord, WorldBounds},
    tile_draws::{DispatchCapacity, DispatchCursor, TileCasterBatches, TileDispatch},
    tile_pages::{CalibratedTileCost, PageRevision, Pending},
    tile_payload::{CasterAlpha, CasterGeometry},
    tile_pipeline::{compact_pipeline, depth_pipeline},
    tile_receiver::ReceiverTable,
    tile_upload::CasterArena,
};
use crate::config::CookedShadowRaster;
use bevy::{
    log::info,
    render::renderer::{RenderContext, RenderDevice, RenderQueue},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wgpu::util::DeviceExt;

pub(super) struct PackedTileProducer {
    atlas: StaticTileAtlas,
    depth: wgpu::RenderPipeline,
    compact: wgpu::ComputePipeline,
    materials: BTreeMap<CasterAlpha, wgpu::BindGroup>,
    remaining: VecDeque<TileCoord>,
    waiting: VecDeque<TimedDraw>,
    partial: VecDeque<PartialDraw>,
    receiver_depth: LightDepthRange,
    policy: CookedShadowRaster,
    timestamp_period: f32,
    reserved_bytes: u64,
    generation: u64,
    denied: usize,
    reported: bool,
}

type TileTicks = Arc<Mutex<Option<[u64; 4]>>>;

struct TimedDraw {
    tile: TileCoord,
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
    ) -> Option<Self> {
        if !device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::INDIRECT_FIRST_INSTANCE)
        {
            return None;
        }
        let grid = arena.payloads.coverage().grid()?.clone();
        let remaining: VecDeque<_> = arena.payloads.coverage().nonempty_columns()?.collect();
        let layout = AtlasLayout::new(
            128,
            3,
            u32::try_from(remaining.len()).ok()?,
            u64::from(policy.atlas_bytes.get()),
        )?;
        let staging_limit = u64::from(policy.staging_bytes.get());
        if arena
            .body_bytes
            .checked_add(layout.bytes())?
            .checked_add(staging_limit)?
            > arena_limit
        {
            return None;
        }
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
                || !matches!(group.key.geometry, CasterGeometry::Mesh(slot) if arena.meshes.contains_key(&slot)))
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
        info!(tiles = remaining.len(), atlas_bytes = layout.bytes(), staging_limit,
            allocation = ?atlas.texture_id(), "cooked sun private atlas created");
        Some(Self {
            atlas,
            depth,
            compact,
            materials,
            remaining,
            receiver_depth,
            policy,
            waiting: VecDeque::new(),
            partial: VecDeque::new(),
            denied: 0,
            reported: false,
            timestamp_period: queue.get_timestamp_period(),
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

    pub fn receiver(
        &mut self,
        footprint: &ReceiverFootprint<'_>,
        arena: &CasterArena,
        submission: u64,
        table_byte_limit: usize,
    ) -> Option<(bevy::render::render_resource::TextureView, ReceiverTable)> {
        let (depth, table) = self.atlas.receiver(
            footprint,
            3,
            arena.payloads.coverage(),
            submission,
            table_byte_limit,
        )?;
        Some((depth.clone(), table))
    }

    pub fn acknowledge_reader(&mut self, submission: u64) {
        self.atlas.acknowledge_readers_after_submit(submission);
    }

    pub fn raster(&mut self, ctx: &mut RenderContext, arena: &CasterArena) {
        self.atlas.apply_completions(arena.payloads.coverage());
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
            let ns = |i: usize| {
                ticks[2 * i + 1].saturating_sub(ticks[2 * i]) as f64
                    * f64::from(self.timestamp_period)
            };
            let measured =
                ticks[3].saturating_sub(ticks[0]) as f64 * f64::from(self.timestamp_period);
            let accepted = ticks[0] != 0
                && ns(0) > 0.
                && ticks[2] >= ticks[1]
                && ticks[3] >= ticks[2]
                && measured <= sample.planned.as_nanos() as f64;
            info!(tile_x = sample.tile.x, tile_y = sample.tile.y, raw_ticks = ?ticks,
                compute_us = ns(0) / 1000., raster_us = ns(1) / 1000.,
                staged_us = measured / 1000.,
                admitted_us = sample.planned.as_secs_f64() * 1e6,
                draw_commands = sample.draw_commands, candidate_index_work = sample.index_work,
                staging_bytes = sample.stage_bytes, final_chunk = sample.continuation.is_none(),
                accepted,
                "cooked sun private raster timing");
            if accepted && let Some(continuation) = sample.continuation {
                self.partial.push_back(PartialDraw {
                    tile: sample.tile,
                    continuation,
                    encoded: sample.encoded,
                });
                continue;
            }
            let encoded = if !accepted {
                self.denied += 1;
                sample.encoded.reject()
            } else {
                sample.encoded
            };
            // The map callback proves these commands really reached the queue.
            self.atlas.acknowledge_after_submit(encoded);
        }
        self.waiting = waiting;
        if self.remaining.is_empty()
            && self.waiting.is_empty()
            && self.partial.is_empty()
            && !self.reported
            && let Some(published) = self.atlas.settled_resident_count()
        {
            self.reported = true;
            info!(
                published,
                unavailable = self.denied,
                "cooked sun private atlas warm-up settled"
            );
        }
        let frame_budget = Duration::from_micros(u64::from(self.policy.update_budget_us.get()));
        let mut remaining = frame_budget;
        let deadline =
            Instant::now() + Duration::from_micros(u64::from(self.policy.planning_budget_us.get()));
        let device = ctx.render_device().clone();
        let limits = device.limits();
        let mut capacity = DispatchCapacity {
            work: self.index_capacity(frame_budget),
            scratch: u64::from(self.policy.staging_bytes.get()),
            span_count: limits.max_compute_workgroups_per_dimension as usize,
            storage_buffer: u64::from(limits.max_storage_buffer_binding_size)
                .min(limits.max_buffer_size),
            indirect_buffer: limits.max_buffer_size,
        };
        while Instant::now() < deadline {
            capacity.work = self.index_capacity(remaining);
            if let Some(mut partial) = self.partial.pop_front() {
                capacity.scratch = partial.continuation.scratch;
                let Some((dispatch, cursor)) = partial
                    .continuation
                    .full
                    .chunk(partial.continuation.cursor, &capacity)
                else {
                    capacity.work = self.index_capacity(frame_budget);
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
                );
                continue;
            }
            let Some(&tile) = self.remaining.front() else {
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
                capacity.work = self.index_capacity(frame_budget);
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
                    self.encode(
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
                    );
                    self.remaining.pop_front();
                }
                Err(StageUnavailable::Pending(Pending::FrameTime | Pending::StagingMemory)) => {
                    break;
                }
                Err(_) => self.deny(tile, "atlas or producing coverage is unavailable"),
            }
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
                Some(arena.meshes.get(&slot)?.index_count)
            },
        )
    }

    fn cost(&self, work: u64) -> Option<Duration> {
        let ns =
            (work as f64 * self.policy.ns_per_index + f64::from(self.policy.fixed_ns.get())).ceil();
        (ns > 0. && ns < u64::MAX as f64).then(|| Duration::from_nanos(ns as u64))
    }

    fn index_capacity(&self, remaining: Duration) -> u64 {
        ((remaining.as_nanos() as f64 - f64::from(self.policy.fixed_ns.get()))
            / self.policy.ns_per_index)
            .floor() as u64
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
    ) {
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
        let encoder = ctx.command_encoder();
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
                let mesh = &arena.meshes[&slot];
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
                self.atlas.cancel(stage, catalog);
                self.report_rejection(tile, "initial depth recording rejected");
                return;
            };
            encoded
        };
        let raw_ticks = map_timings(raw, ctx.command_encoder(), &timings);
        self.waiting.push_back(TimedDraw {
            tile,
            planned,
            draw_commands: dispatch.draws.len(),
            index_work: dispatch.index_work,
            stage_bytes: dispatch.scratch_bytes(),
            raw_ticks,
            encoded,
            continuation,
        });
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
                    Some(slot) => &**arena.alpha.get(&slot)?,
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
