//! Render ownership for the shared static directional depth array.

use super::{
    tile_atlas::{
        AtlasLayout, LightDepthRange, ResidentTile, StageUnavailable, TileAtlas, TileProjection,
        TileStage,
    },
    tile_coverage::{ReceiverFootprint, TileCoord, TileGrid},
    tile_pages::{CalibratedTileCost, TilePages},
    tile_receiver::{ReceiverTable, SELECTION_OFFSET},
};
use bevy::{
    log::info,
    pbr::StaticSunTileBindings,
    render::{
        render_phase::TrackedRenderPass,
        render_resource::{
            Buffer, BufferDescriptor, BufferUsages, CommandEncoder, Extent3d, LoadOp, Operations,
            RenderPassDepthStencilAttachment, RenderPassDescriptor, RenderPassTimestampWrites,
            StoreOp, Texture, TextureDescriptor, TextureDimension, TextureFormat, TextureId,
            TextureUsages, TextureView, TextureViewDescriptor, TextureViewDimension,
        },
        renderer::{QueueSubmitSnapshot, RenderContext, RenderDevice, RenderQueue},
    },
};

#[derive(Clone, Copy)]
pub(super) struct TileCapture {
    pub app_frame: u32,
    pub camera: u64,
}

pub(super) struct ReceiverTableUpload {
    capture: TileCapture,
    before: Option<QueueSubmitSnapshot>,
    after: Option<QueueSubmitSnapshot>,
    table_bytes: usize,
    selection_bytes: usize,
}

impl ReceiverTableUpload {
    pub fn report(self) {
        info!(
            app_frame = self.capture.app_frame,
            camera = self.capture.camera,
            table_bytes = self.table_bytes,
            reset_bytes = self.selection_bytes,
            selection_bytes = self.selection_bytes,
            before_queue = self.before.map_or(0, |s| s.queue_id),
            before_submit = self.before.map_or(0, |s| s.submitted),
            after_queue = self.after.map_or(0, |s| s.queue_id),
            after_submit = self.after.map_or(0, |s| s.submitted),
            "cooked sun receiver table writes queued"
        );
    }
}

#[derive(Clone)]
pub(super) struct TileReceiverArm {
    table: Buffer,
    enable_selection: Buffer,
}

impl TileReceiverArm {
    pub fn new(device: &RenderDevice, table_bytes: u64) -> Option<Self> {
        let limits = device.limits();
        if table_bytes < ReceiverTable::disabled_storage().len() as u64
            || table_bytes % 16 != 0
            || table_bytes > u64::from(limits.max_storage_buffer_binding_size)
            || table_bytes > limits.max_buffer_size
        {
            return None;
        }
        let allocate = |label, size, usage| {
            device.create_buffer(&BufferDescriptor {
                label: Some(label),
                size,
                usage: usage | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Some(Self {
            table: allocate(
                "mundus.lighting/shadow/receiver_table",
                table_bytes,
                BufferUsages::STORAGE,
            ),
            enable_selection: allocate(
                "mundus.lighting/shadow/receiver_table",
                8,
                BufferUsages::COPY_SRC,
            ),
        })
    }

    /// Queue a dormant table before recording this frame. The owning queue
    /// orders the upload after the previous frame's uses of this buffer.
    pub fn prepare(
        &self,
        queue: &RenderQueue,
        depth: TextureView,
        overlay: TextureView,
        table: ReceiverTable,
        light_index: u32,
        cascades: u32,
        capture: Option<TileCapture>,
    ) -> Option<(StaticSunTileBindings, Option<ReceiverTableUpload>)> {
        let mut table = table.select_sun(light_index, cascades)?;
        if table.bytes().len() as u64 > self.table.size() {
            return None;
        }
        let selection = table.dormant_selection();
        let before = capture.and_then(|_| queue.submission_snapshot());
        queue.write_buffer(&self.table, 0, table.bytes());
        queue.write_buffer(&self.enable_selection, 0, &selection);
        let upload = capture.map(|capture| ReceiverTableUpload {
            capture,
            before,
            after: queue.submission_snapshot(),
            table_bytes: table.bytes().len(),
            selection_bytes: selection.len(),
        });
        Some((
            StaticSunTileBindings {
                table: self.table.clone(),
                atlas: depth,
                overlay,
            },
            upload,
        ))
    }

    /// Record after encoding both current overlay layers, in the same command
    /// stream as the PBR read. The earlier GPU binding begins disabled.
    pub fn record(&self, encoder: &mut CommandEncoder) {
        encoder.copy_buffer_to_buffer(&self.enable_selection, 0, &self.table, SELECTION_OFFSET, 8);
    }
}
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

struct Completion {
    stage: TileStage,
    complete: bool,
    signaled: Arc<AtomicBool>,
}

pub struct EncodedTile {
    stage: TileStage,
    complete: bool,
    last_chunk: bool,
}

impl EncodedTile {
    pub(super) fn stage(&self) -> &TileStage {
        &self.stage
    }

    pub(super) fn recorded(&self) -> bool {
        self.complete
    }

    pub fn reject(mut self) -> Self {
        self.complete = false;
        self
    }
}

pub struct StaticTileAtlas {
    slots: TileAtlas,
    texture: Texture,
    queue: RenderQueue,
    receiver_view: TextureView,
    encoded: BTreeSet<u32>,
    submitted: BTreeMap<u32, Completion>,
    latest_reader: u64,
    signaled_reader: Arc<AtomicU64>,
}

impl StaticTileAtlas {
    pub fn new(
        device: &RenderDevice,
        queue: &RenderQueue,
        grid: Arc<TileGrid>,
        layout: AtlasLayout,
        staging_bytes: u64,
    ) -> Option<Self> {
        let limits = device.limits();
        if layout.side() > limits.max_texture_dimension_2d
            || layout.layers() > limits.max_texture_array_layers
        {
            return None;
        }
        let slots = TileAtlas::new(grid, layout, staging_bytes)?;
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("mundus.lighting/shadow/static_depth_atlas"),
            size: Extent3d {
                width: layout.side(),
                height: layout.side(),
                depth_or_array_layers: layout.layers(),
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Depth32Float,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let receiver_view = texture.create_view(&TextureViewDescriptor {
            label: Some("mundus_static_sun_receiver_depth_array"),
            dimension: Some(TextureViewDimension::D2Array),
            usage: Some(TextureUsages::TEXTURE_BINDING),
            ..Default::default()
        });
        Some(Self {
            slots,
            texture,
            queue: queue.clone(),
            receiver_view,
            encoded: BTreeSet::new(),
            submitted: BTreeMap::new(),
            latest_reader: 0,
            signaled_reader: Arc::new(AtomicU64::new(0)),
        })
    }

    pub(super) fn texture(&self) -> &Texture {
        &self.texture
    }

    pub fn texture_id(&self) -> TextureId {
        self.texture.id()
    }

    pub fn settled_resident_count(&self) -> Option<usize> {
        self.encoded.is_empty().then(|| self.slots.resident_count())
    }

    pub(super) fn has_free_layer(&self) -> bool {
        self.slots.has_free_layer()
    }

    pub(super) fn export_grid(&self) -> Option<mundus_world::shadow_atlas::AtlasGrid> {
        self.slots.export_grid()
    }

    pub(super) fn published_tile<Id: Copy + Ord>(
        &self,
        tile: TileCoord,
        catalog: &TilePages<Id>,
    ) -> Option<ResidentTile> {
        self.slots.published_tile(tile, catalog)
    }

    pub(super) fn sampled_layer(&self, layer: u32) -> TextureView {
        self.texture.create_view(&TextureViewDescriptor {
            label: Some("offline shadow tile D32 export layer"),
            dimension: Some(TextureViewDimension::D2),
            usage: Some(TextureUsages::TEXTURE_BINDING),
            base_array_layer: layer,
            array_layer_count: Some(1),
            ..Default::default()
        })
    }

    pub(super) fn stage_pending(&self, stage: &TileStage) -> bool {
        self.slots.owns_stage(stage)
    }

    pub fn reserve<Id: Copy + Ord>(
        &mut self,
        tile: TileCoord,
        receiver_depth: LightDepthRange,
        catalog: &TilePages<Id>,
        cost: Option<CalibratedTileCost>,
        remaining: &mut Duration,
    ) -> Result<TileStage, StageUnavailable> {
        self.slots
            .reserve(tile, receiver_depth, catalog, cost, remaining)
    }

    pub fn projection<Id: Copy + Ord>(
        &self,
        stage: &TileStage,
        catalog: &TilePages<Id>,
    ) -> Option<TileProjection> {
        self.slots
            .target(stage, catalog)
            .map(|(_, projection)| projection)
    }

    /// Check the receipt just before encoding. Revocation after encoding is
    /// checked again when the actual GPU callback is polled.
    pub fn encode<'w, Id: Copy + Ord>(
        &mut self,
        ctx: &'w mut RenderContext,
        stage: &TileStage,
        catalog: &TilePages<Id>,
        timing: Option<RenderPassTimestampWrites<'_>>,
        record: impl FnOnce(&mut TrackedRenderPass<'w>, TileProjection) -> bool,
    ) -> Option<EncodedTile> {
        self.begin_tile(ctx, stage, catalog, true, timing, record)
    }

    pub(super) fn begin_tile<'w, Id: Copy + Ord>(
        &mut self,
        ctx: &'w mut RenderContext,
        stage: &TileStage,
        catalog: &TilePages<Id>,
        last_chunk: bool,
        timing: Option<RenderPassTimestampWrites<'_>>,
        record: impl FnOnce(&mut TrackedRenderPass<'w>, TileProjection) -> bool,
    ) -> Option<EncodedTile> {
        let (layer, projection) = self.slots.target(stage, catalog)?;
        if !self.encoded.insert(layer) {
            return None;
        }
        let complete = self.write_layer(ctx, layer, projection, LoadOp::Clear(0.), timing, record);
        Some(EncodedTile {
            stage: stage.clone(),
            complete,
            last_chunk,
        })
    }

    pub(super) fn extend_tile<'w, Id: Copy + Ord>(
        &self,
        ctx: &'w mut RenderContext,
        mut encoded: EncodedTile,
        catalog: &TilePages<Id>,
        last_chunk: bool,
        timing: Option<RenderPassTimestampWrites<'_>>,
        record: impl FnOnce(&mut TrackedRenderPass<'w>, TileProjection) -> bool,
    ) -> EncodedTile {
        let Some((layer, projection)) = self.slots.target(&encoded.stage, catalog) else {
            return encoded.reject();
        };
        if !encoded.complete || encoded.last_chunk || !self.encoded.contains(&layer) {
            return encoded.reject();
        }
        encoded.complete = self.write_layer(ctx, layer, projection, LoadOp::Load, timing, record);
        encoded.last_chunk = last_chunk;
        encoded
    }

    fn write_layer<'w>(
        &self,
        ctx: &'w mut RenderContext,
        layer: u32,
        projection: TileProjection,
        load: LoadOp<f32>,
        timing: Option<RenderPassTimestampWrites<'_>>,
        record: impl FnOnce(&mut TrackedRenderPass<'w>, TileProjection) -> bool,
    ) -> bool {
        let view = self.texture.create_view(&TextureViewDescriptor {
            label: Some("mundus_static_sun_staging_layer"),
            dimension: Some(TextureViewDimension::D2),
            usage: Some(TextureUsages::RENDER_ATTACHMENT),
            base_array_layer: layer,
            array_layer_count: Some(1),
            ..Default::default()
        });
        let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
            label: Some("mundus_static_sun_tile_stage"),
            depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                view: &view,
                depth_ops: Some(Operations {
                    load,
                    store: StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: timing,
            ..Default::default()
        });
        record(&mut pass, projection)
    }

    /// Call after submitting all the recorded draws for this stage. The callback
    /// owns a signal that is set only when all preceding commands have finished.
    pub fn acknowledge_after_submit(&mut self, encoded: EncodedTile) {
        let EncodedTile {
            stage,
            complete,
            last_chunk,
        } = encoded;
        let layer = stage.layer();
        if !self.slots.owns_stage(&stage) || self.submitted.contains_key(&layer) {
            return;
        }
        let signaled = Arc::new(AtomicBool::new(false));
        self.submitted.insert(
            layer,
            Completion {
                stage,
                complete: complete && last_chunk,
                signaled: signaled.clone(),
            },
        );
        self.queue.on_submitted_work_done(move || {
            signaled.store(true, Ordering::Release);
        });
    }

    /// Discard a stage whose commands will never be submitted.
    pub fn cancel<Id: Copy + Ord>(&mut self, stage: TileStage, catalog: &TilePages<Id>) {
        if !self.encoded.contains(&stage.layer()) {
            self.slots.acknowledge(stage, catalog, false);
        }
    }

    /// Check every guarded tile before exposing the texture and matching table.
    /// Submission serials increase in the same order as the owning queue.
    pub fn receiver<Id: Copy + Ord>(
        &mut self,
        footprint: &ReceiverFootprint<'_>,
        filter_apron: u32,
        catalog: &TilePages<Id>,
        submission: u64,
        table_byte_limit: usize,
    ) -> Option<(&TextureView, ReceiverTable)> {
        if submission <= self.latest_reader
            || ReceiverTable::byte_len(footprint)? > table_byte_limit
        {
            return None;
        }
        let table = self
            .slots
            .receiver_table(footprint, filter_apron, catalog, submission)?;
        let encoded = ReceiverTable::encode(footprint, &table, table_byte_limit)?;
        Some((&self.receiver_view, encoded))
    }

    pub fn acknowledge_readers_after_submit(&mut self, submission: u64) {
        if submission <= self.latest_reader {
            return;
        }
        self.latest_reader = submission;
        let signaled = self.signaled_reader.clone();
        self.queue.on_submitted_work_done(move || {
            signaled.fetch_max(submission, Ordering::AcqRel);
        });
    }

    pub fn retire(&mut self, tile: TileCoord) {
        self.slots.retire(tile);
    }

    /// Drain after polling the owning device. Only the current catalog is
    /// consulted for publication, even if the recorded work had an older catalog.
    pub fn apply_completions<Id: Copy + Ord>(
        &mut self,
        catalog: &TilePages<Id>,
        mut observe: impl FnMut(TileCoord, u32, bool, bool),
    ) {
        self.slots
            .retire_completed(self.signaled_reader.load(Ordering::Acquire));
        self.submitted.retain(|layer, completion| {
            if !completion.signaled.load(Ordering::Acquire) {
                return true;
            }
            let tile = self.slots.staging_tile(&completion.stage);
            let published =
                self.slots
                    .acknowledge(completion.stage.clone(), catalog, completion.complete);
            self.encoded.remove(layer);
            if let Some(tile) = tile {
                observe(tile, *layer, completion.complete, published);
            }
            false
        });
    }
}
