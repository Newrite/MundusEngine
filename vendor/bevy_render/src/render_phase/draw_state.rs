use super::indirect_runs::{
    Change, IndexedRunSummary, IndexedRuns, PrivateBatch, Span, binding_change,
};
use crate::{
    diagnostic::internal::{Pass, PassKind, WritePipelineStatistics, WriteTimestamp},
    render_resource::{
        BindGroup, BindGroupId, Buffer, BufferId, BufferSlice, CachedRenderPipelineId,
        RenderPipeline, RenderPipelineId,
    },
    renderer::RenderDevice,
};
use bevy_camera::Viewport;
use bevy_color::LinearRgba;
use bevy_utils::default;
use core::ops::Range;
use wgpu::{IndexFormat, QuerySet, RenderPass};

mod pipeline_binding;
use pipeline_binding::PipelineBinding;

#[cfg(feature = "detailed_trace")]
use bevy_log::trace;

type BufferSliceKey = (BufferId, wgpu::BufferAddress, wgpu::BufferAddress);

/// Tracks the state of a [`TrackedRenderPass`].
///
/// This is used to skip redundant operations on the [`TrackedRenderPass`] (e.g. setting an already
/// set pipeline, binding an already bound bind group). These operations can otherwise be fairly
/// costly due to IO to the GPU, so deduplicating these calls results in a speedup.
#[derive(Debug, Default)]
struct DrawState {
    pipeline: Option<RenderPipelineId>,
    bind_groups: Vec<(Option<BindGroupId>, Vec<u32>)>,
    /// List of vertex buffers by [`BufferId`], offset, and size. See [`DrawState::buffer_slice_key`]
    vertex_buffers: Vec<Option<BufferSliceKey>>,
    index_buffer: Option<(BufferSliceKey, IndexFormat)>,

    /// Stores whether this state is populated or empty for quick state invalidation
    stores_state: bool,
}

impl DrawState {
    /// Marks the `pipeline` as bound.
    fn set_pipeline(&mut self, pipeline: RenderPipelineId) {
        // TODO: do these need to be cleared?
        // self.bind_groups.clear();
        // self.vertex_buffers.clear();
        // self.index_buffer = None;
        self.pipeline = Some(pipeline);
        self.stores_state = true;
    }

    /// Checks, whether the `pipeline` is already bound.
    fn is_pipeline_set(&self, pipeline: RenderPipelineId) -> bool {
        self.pipeline == Some(pipeline)
    }

    /// Marks the `bind_group` as bound to the `index`.
    fn set_bind_group(&mut self, index: usize, bind_group: BindGroupId, dynamic_indices: &[u32]) {
        let group = &mut self.bind_groups[index];
        group.0 = Some(bind_group);
        group.1.clear();
        group.1.extend(dynamic_indices);
        self.stores_state = true;
    }

    /// Marks the vertex `buffer` as bound to the `index`.
    fn set_vertex_buffer(&mut self, index: usize, buffer_slice: BufferSlice) {
        self.vertex_buffers[index] = Some(self.buffer_slice_key(&buffer_slice));
        self.stores_state = true;
    }

    /// Checks, whether the vertex `buffer` is already bound to the `index`.
    fn is_vertex_buffer_set(&self, index: usize, buffer_slice: &BufferSlice) -> bool {
        if let Some(current) = self.vertex_buffers.get(index) {
            *current == Some(self.buffer_slice_key(buffer_slice))
        } else {
            false
        }
    }

    /// Returns the value used for checking whether `BufferSlice`s are equivalent.
    fn buffer_slice_key(&self, buffer_slice: &BufferSlice) -> BufferSliceKey {
        (
            buffer_slice.id(),
            buffer_slice.offset(),
            buffer_slice.size(),
        )
    }

    /// Marks the index `buffer` as bound.
    fn set_index_buffer(&mut self, buffer_slice: &BufferSlice, index_format: IndexFormat) {
        self.index_buffer = Some((self.buffer_slice_key(buffer_slice), index_format));
        self.stores_state = true;
    }

    /// Checks, whether the index `buffer` is already bound.
    fn is_index_buffer_set(&self, buffer: &BufferSlice, index_format: IndexFormat) -> bool {
        self.index_buffer == Some((self.buffer_slice_key(buffer), index_format))
    }

    /// Resets tracking state
    pub fn reset_tracking(&mut self) {
        if !self.stores_state {
            return;
        }
        self.pipeline = None;
        self.bind_groups.iter_mut().for_each(|val| {
            val.0 = None;
            val.1.clear();
        });
        self.vertex_buffers.iter_mut().for_each(|val| {
            *val = None;
        });
        self.index_buffer = None;
        self.stores_state = false;
    }
}

/// A [`RenderPass`], which tracks the current pipeline state to skip redundant operations.
///
/// It is used to set the current [`RenderPipeline`], [`BindGroup`]s and [`Buffer`]s.
/// After all requirements are specified, draw calls can be issued.
pub struct TrackedRenderPass<'a> {
    pass: RenderPass<'a>,
    state: DrawState,
    pipeline_binding: PipelineBinding<CachedRenderPipelineId, &'a RenderPipeline>,
    runs: Option<Box<IndexedRuns<BufferId>>>,
    private_batch: Option<PrivateBatch<&'a Buffer>>,
}

impl<'a> TrackedRenderPass<'a> {
    /// Tracks the supplied render pass.
    pub fn new(device: &RenderDevice, pass: RenderPass<'a>) -> Self {
        let limits = device.limits();
        let max_bind_groups = limits.max_bind_groups as usize;
        let max_vertex_buffers = limits.max_vertex_buffers as usize;
        Self {
            state: DrawState {
                bind_groups: vec![(None, Vec::new()); max_bind_groups],
                vertex_buffers: vec![None; max_vertex_buffers],
                ..default()
            },
            pass,
            pipeline_binding: PipelineBinding::Immediate,
            runs: None,
            private_batch: None,
        }
    }

    #[inline]
    fn command(&mut self, change: Change) -> &mut RenderPass<'a> {
        if let Some(pipeline) = self.pipeline_binding.take_before(change) {
            self.bind_pipeline(pipeline);
        }
        self.record_change(change);
        &mut self.pass
    }

    #[inline]
    fn command_observed(
        &mut self,
        change: Change,
        observe: impl FnOnce(&mut IndexedRuns<BufferId>),
    ) -> &mut RenderPass<'a> {
        self.command(change);
        if let Some(runs) = self.runs.as_mut() {
            observe(runs);
        }
        &mut self.pass
    }

    #[inline]
    fn record_change(&mut self, change: Change) {
        if let Some(batch) = &mut self.private_batch
            && let Some(span) = batch.barrier(change)
        {
            Self::issue_private(&mut self.pass, &mut self.runs, span);
        }
        if let Some(runs) = self.runs.as_mut() {
            runs.change(change);
        }
    }

    /// Defer stock phase item pipeline requests until a draw or other observing command.
    /// Start before encoding draws in a pass that can use certified compatible variants.
    pub fn start_pipeline_deferral(&mut self) {
        if self.private_batch.is_none()
            && matches!(self.pipeline_binding, PipelineBinding::Immediate)
        {
            self.pipeline_binding = PipelineBinding::Deferred(None);
        }
    }

    /// End deferral at the end of the draw scope, discarding any unused pipeline request.
    pub fn end_pipeline_deferral(&mut self) {
        self.pipeline_binding = PipelineBinding::Immediate;
    }

    fn keep_pipeline_immediate(&mut self) {
        self.flush_pending_pipeline();
        self.end_pipeline_deferral();
    }

    #[inline]
    fn flush_pending_pipeline(&mut self) {
        if let Some(pipeline) = self.pipeline_binding.take() {
            self.bind_pipeline(pipeline);
        }
    }

    /// Begin a temporary command census on this render pass.
    pub fn start_indexed_runs(&mut self) {
        self.runs = Some(Box::new(IndexedRuns::new()));
    }

    /// Observe physical pipeline binds and ordered direct arguments for one shadow pass.
    pub fn start_direct_draw_census(&mut self) {
        let mut runs = IndexedRuns::new();
        runs.start_direct_order();
        self.runs = Some(Box::new(runs));
    }

    /// Finish the temporary census and return its actual issued-command counts.
    pub fn end_indexed_runs(&mut self, success: bool) -> Option<IndexedRunSummary> {
        self.runs.take().map(|runs| runs.finish(success))
    }

    pub(super) fn next_unbatchable_bin(&mut self) {
        self.command(Change::Bin);
    }

    /// Whether this private command scope requested the existing sampled diagnostic.
    pub fn private_bin_sampled(&self) -> bool {
        self.runs.is_some()
    }

    /// Records preparation cost, binding resolutions and handled/stock-fallback items once per sampled bin.
    pub fn record_private_bin(&mut self, items: [u64; 2], setup_ns: u64, materials: u64) {
        if let Some(runs) = &mut self.runs {
            runs.bulk_bin(items, setup_ns, materials);
        }
    }

    pub(super) fn start_private_batch(&mut self, device_limit: u32) {
        // A queued private draw must retain its physical pipeline until it is issued.
        self.keep_pipeline_immediate();
        self.private_batch = Some(PrivateBatch::new(device_limit));
    }

    pub(super) fn end_private_batch(&mut self) {
        if let Some(mut batch) = self.private_batch.take()
            && let Some(span) = batch.barrier(Change::PhaseEnd)
        {
            Self::issue_private(&mut self.pass, &mut self.runs, span);
        }
    }

    #[inline]
    fn issue_private(
        pass: &mut RenderPass<'a>,
        runs: &mut Option<Box<IndexedRuns<BufferId>>>,
        span: Span<&'a Buffer>,
    ) {
        if let Some(runs) = runs {
            runs.issued(span.count);
        }
        if span.count == 1 {
            pass.draw_indexed_indirect(span.buffer, span.offset);
        } else {
            pass.multi_draw_indexed_indirect(span.buffer, span.offset, span.count);
        }
    }

    /// Issue the individually verified private indexed command under the original draw semantics.
    /// The sampled deferred stock tuple binds view, empty view, model and material at 0..4.
    pub fn draw_private_indexed_indirect(&mut self, buffer: &'a Buffer, offset: u64) {
        self.flush_pending_pipeline();
        if self.runs.is_some() || self.private_batch.is_some() {
            let complete = self.state.pipeline.is_some()
                && self
                    .state
                    .bind_groups
                    .get(..4)
                    .is_some_and(|groups| groups.iter().all(|g| g.0.is_some()))
                && self
                    .state
                    .vertex_buffers
                    .first()
                    .is_some_and(Option::is_some)
                && self.state.index_buffer.is_some();
            if let Some(runs) = &mut self.runs {
                runs.private_draw(buffer.id(), offset, complete);
            }
            if let Some(batch) = &mut self.private_batch {
                batch.push(
                    buffer,
                    offset,
                    buffer.size(),
                    complete,
                    |a, b| a.id() == b.id(),
                    |span| Self::issue_private(&mut self.pass, &mut self.runs, span),
                );
                return;
            }
        }
        #[cfg(feature = "detailed_trace")]
        trace!("draw indexed indirect: {:?} {}", buffer, offset);
        Self::issue_private(
            &mut self.pass,
            &mut self.runs,
            Span {
                buffer,
                offset,
                count: 1,
            },
        );
    }

    /// Returns the wgpu [`RenderPass`].
    ///
    /// Function invalidates internal tracking state,
    /// some redundant pipeline operations may not be skipped.
    pub fn wgpu_pass(&mut self) -> &mut RenderPass<'a> {
        self.command(Change::RawAccess);
        // Raw commands can set immediates, which depend on pipeline layout transitions.
        self.end_pipeline_deferral();
        self.state.reset_tracking();
        &mut self.pass
    }

    /// Sets the active [`RenderPipeline`].
    ///
    /// Subsequent draw calls will exhibit the behavior defined by the `pipeline`.
    pub fn set_render_pipeline(&mut self, pipeline: &'a RenderPipeline) {
        #[cfg(feature = "detailed_trace")]
        trace!("set pipeline: {:?}", pipeline);
        self.flush_pending_pipeline();
        self.bind_pipeline(pipeline);
    }

    pub(super) fn set_item_pipeline(
        &mut self,
        id: CachedRenderPipelineId,
        pipeline: &'a RenderPipeline,
    ) {
        if let Some(pipeline) = self.pipeline_binding.request(id, pipeline) {
            self.bind_pipeline(pipeline);
        }
    }

    /// Set a variant that shares the stock pipeline's layout. While deferring,
    /// this can replace a pending request for that exact stock pipeline.
    pub fn set_compatible_pipeline_variant(
        &mut self,
        stock: CachedRenderPipelineId,
        variant: &'a RenderPipeline,
    ) {
        if !self.pipeline_binding.replace(stock, variant) {
            self.set_render_pipeline(variant);
        }
    }

    #[inline]
    fn bind_pipeline(&mut self, pipeline: &'a RenderPipeline) {
        #[cfg(feature = "detailed_trace")]
        trace!("bind pipeline: {:?}", pipeline);
        if self.state.is_pipeline_set(pipeline.id()) {
            return;
        }
        self.record_change(Change::Pipeline);
        self.pass.set_pipeline(pipeline);
        self.state.set_pipeline(pipeline.id());
    }

    /// Sets the active bind group for a given bind group index. The bind group layout
    /// in the active pipeline when any `draw()` function is called must match the layout of
    /// this bind group.
    ///
    /// If the bind group have dynamic offsets, provide them in binding order.
    /// These offsets have to be aligned to [`WgpuLimits::min_uniform_buffer_offset_alignment`](crate::settings::WgpuLimits::min_uniform_buffer_offset_alignment)
    /// or [`WgpuLimits::min_storage_buffer_offset_alignment`](crate::settings::WgpuLimits::min_storage_buffer_offset_alignment) appropriately.
    pub fn set_bind_group(
        &mut self,
        index: usize,
        bind_group: &'a BindGroup,
        dynamic_uniform_indices: &[u32],
    ) {
        let Some(change) = binding_change(
            self.state.bind_groups.get(index),
            index,
            bind_group.id(),
            dynamic_uniform_indices,
        ) else {
            #[cfg(feature = "detailed_trace")]
            trace!(
                "set bind_group {} (already set): {:?} ({:?})",
                index, bind_group, dynamic_uniform_indices
            );
            return;
        };
        #[cfg(feature = "detailed_trace")]
        trace!(
            "set bind_group {}: {:?} ({:?})",
            index, bind_group, dynamic_uniform_indices
        );

        self.command(change)
            .set_bind_group(index as u32, bind_group, dynamic_uniform_indices);
        self.state
            .set_bind_group(index, bind_group.id(), dynamic_uniform_indices);
    }

    /// Assign a vertex buffer to a slot.
    ///
    /// Subsequent calls to [`draw`] and [`draw_indexed`] on this
    /// [`TrackedRenderPass`] will use `buffer` as one of the source vertex buffers.
    ///
    /// The `slot_index` refers to the index of the matching descriptor in
    /// [`VertexState::buffers`](crate::render_resource::VertexState::buffers).
    ///
    /// [`draw`]: TrackedRenderPass::draw
    /// [`draw_indexed`]: TrackedRenderPass::draw_indexed
    pub fn set_vertex_buffer(&mut self, slot_index: usize, buffer_slice: BufferSlice<'a>) {
        if self.state.is_vertex_buffer_set(slot_index, &buffer_slice) {
            #[cfg(feature = "detailed_trace")]
            trace!(
                "set vertex buffer {} (already set): {:?} (offset = {}, size = {})",
                slot_index,
                buffer_slice.id(),
                buffer_slice.offset(),
                buffer_slice.size(),
            );
            return;
        }
        #[cfg(feature = "detailed_trace")]
        trace!(
            "set vertex buffer {}: {:?} (offset = {}, size = {})",
            slot_index,
            buffer_slice.id(),
            buffer_slice.offset(),
            buffer_slice.size(),
        );

        self.command(Change::Vertex)
            .set_vertex_buffer(slot_index as u32, *buffer_slice);
        self.state.set_vertex_buffer(slot_index, buffer_slice);
    }

    /// Sets the active index buffer.
    ///
    /// Subsequent calls to [`TrackedRenderPass::draw_indexed`] will use the buffer referenced by
    /// `buffer_slice` as the source index buffer.
    pub fn set_index_buffer(&mut self, buffer_slice: BufferSlice<'a>, index_format: IndexFormat) {
        let already_set = self.state.is_index_buffer_set(&buffer_slice, index_format);
        #[cfg(feature = "detailed_trace")]
        trace!(
            "set index buffer{}: {:?} (offset = {}, size = {})",
            if already_set { " (already set)" } else { "" },
            buffer_slice.id(),
            buffer_slice.offset(),
            buffer_slice.size(),
        );
        if already_set {
            return;
        }
        self.command(Change::Index)
            .set_index_buffer(*buffer_slice, index_format);
        self.state.set_index_buffer(&buffer_slice, index_format);
    }

    /// Draws primitives from the active vertex buffer(s).
    ///
    /// The active vertex buffer(s) can be set with [`TrackedRenderPass::set_vertex_buffer`].
    pub fn draw(&mut self, vertices: Range<u32>, instances: Range<u32>) {
        #[cfg(feature = "detailed_trace")]
        trace!("draw: {:?} {:?}", vertices, instances);
        self.command_observed(Change::OtherDraw, |runs| {
            runs.direct([
                0,
                vertices.start,
                vertices.end,
                0,
                instances.start,
                instances.end,
            ]);
        })
        .draw(vertices, instances);
    }

    /// Draws using a mesh pipeline.
    ///
    /// Note that the current pipeline must be a mesh pipeline.
    ///
    /// If the mesh pipeline has a task shader, this runs the task shader with every workgroup specified
    ///
    /// If the mesh pipeline has *no* task shader, this runs the mesh shader with every workgroup specified
    pub fn draw_mesh_tasks(&mut self, group_count_x: u32, group_count_y: u32, group_count_z: u32) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "draw_mesh_tasks: x:{:?} y:{:?} z:{:?}",
            group_count_x, group_count_y, group_count_z
        );
        self.command(Change::OtherDraw).draw_mesh_tasks(
            group_count_x,
            group_count_y,
            group_count_z,
        );
    }

    /// Draws using a mesh pipeline, based on the contents of the `indirect_buffer`
    ///
    /// This is like calling `draw_mesh_tasks` but the contents of the call are specified in the `indirect_buffer`
    ///
    /// The structure expected in `indirect_buffer` is the following:
    ///
    /// ```
    /// #[repr(C)]
    /// pub struct DispatchIndirectArgs {
    ///     pub x: u32,
    ///     pub y: u32,
    ///     pub z: u32,
    /// }
    /// ```
    pub fn draw_mesh_tasks_indirect(&mut self, indirect_buffer: &Buffer, indirect_offset: u64) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "draw_mesh_tasks indirect: {:?} {}",
            indirect_buffer, indirect_offset
        );
        self.command(Change::OtherDraw)
            .draw_mesh_tasks_indirect(indirect_buffer, indirect_offset);
    }

    /// Dispatches multiple draw calls based on the contents of the `indirect_buffer`. `count` draw calls are issued.
    ///
    /// The structure expected in `indirect_buffer` is the following:
    ///
    /// ```
    /// #[repr(C)]
    /// pub struct DispatchIndirectArgs {
    ///     pub x: u32,
    ///     pub y: u32,
    ///     pub z: u32,
    /// }
    /// ```
    pub fn multi_draw_mesh_tasks_indirect(
        &mut self,
        indirect_buffer: &'a Buffer,
        indirect_offset: u64,
        count: u32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "multi draw mesh tasks indirect: {:?} {}, {}x",
            indirect_buffer, indirect_offset, count
        );
        self.command(Change::OtherDraw)
            .multi_draw_mesh_tasks_indirect(indirect_buffer, indirect_offset, count);
    }

    /// Dispatches multiple draw calls based on the contents of the `indirect_buffer`. The count buffer is read to determine how many draws to issue.
    ///
    /// The indirect buffer must be long enough to account for `max_count` draws, however only count draws will be read. If count is greater than `max_count`, `max_count` will be used.
    ///
    /// The structure expected in `indirect_buffer` is the following:
    ///
    /// ```
    /// #[repr(C)]
    /// pub struct DispatchIndirectArgs {
    ///     pub x: u32,
    ///     pub y: u32,
    ///     pub z: u32,
    /// }
    /// ```
    pub fn multi_draw_mesh_tasks_indirect_count(
        &mut self,
        indirect_buffer: &'a Buffer,
        indirect_offset: u64,
        count_buffer: &'a Buffer,
        count_offset: u64,
        max_count: u32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "multi draw mesh tasks indirect count: {:?} {}, ({:?} {})x, max {}x",
            indirect_buffer, indirect_offset, count_buffer, count_offset, max_count
        );
        self.command(Change::OtherDraw)
            .multi_draw_mesh_tasks_indirect_count(
                indirect_buffer,
                indirect_offset,
                count_buffer,
                count_offset,
                max_count,
            );
    }

    /// Draws indexed primitives using the active index buffer and the active vertex buffer(s).
    ///
    /// The active index buffer can be set with [`TrackedRenderPass::set_index_buffer`], while the
    /// active vertex buffer(s) can be set with [`TrackedRenderPass::set_vertex_buffer`].
    pub fn draw_indexed(&mut self, indices: Range<u32>, base_vertex: i32, instances: Range<u32>) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "draw indexed: {:?} {} {:?}",
            indices, base_vertex, instances
        );
        self.command_observed(Change::OtherDraw, |runs| {
            runs.direct([
                1,
                indices.start,
                indices.end,
                base_vertex as u32,
                instances.start,
                instances.end,
            ]);
        })
        .draw_indexed(indices, base_vertex, instances);
    }

    /// Draws primitives from the active vertex buffer(s) based on the contents of the
    /// `indirect_buffer`.
    ///
    /// The active vertex buffers can be set with [`TrackedRenderPass::set_vertex_buffer`].
    ///
    /// The structure expected in `indirect_buffer` is the following:
    ///
    /// ```
    /// #[repr(C)]
    /// struct DrawIndirect {
    ///     vertex_count: u32, // The number of vertices to draw.
    ///     instance_count: u32, // The number of instances to draw.
    ///     first_vertex: u32, // The Index of the first vertex to draw.
    ///     first_instance: u32, // The instance ID of the first instance to draw.
    ///     // has to be 0, unless [`Features::INDIRECT_FIRST_INSTANCE`] is enabled.
    /// }
    /// ```
    pub fn draw_indirect(&mut self, indirect_buffer: &'a Buffer, indirect_offset: u64) {
        #[cfg(feature = "detailed_trace")]
        trace!("draw indirect: {:?} {}", indirect_buffer, indirect_offset);
        self.command(Change::OtherDraw)
            .draw_indirect(indirect_buffer, indirect_offset);
    }

    /// Draws indexed primitives using the active index buffer and the active vertex buffers,
    /// based on the contents of the `indirect_buffer`.
    ///
    /// The active index buffer can be set with [`TrackedRenderPass::set_index_buffer`], while the
    /// active vertex buffers can be set with [`TrackedRenderPass::set_vertex_buffer`].
    ///
    /// The structure expected in `indirect_buffer` is the following:
    ///
    /// ```
    /// #[repr(C)]
    /// struct DrawIndexedIndirect {
    ///     vertex_count: u32, // The number of vertices to draw.
    ///     instance_count: u32, // The number of instances to draw.
    ///     first_index: u32, // The base index within the index buffer.
    ///     vertex_offset: i32, // The value added to the vertex index before indexing into the vertex buffer.
    ///     first_instance: u32, // The instance ID of the first instance to draw.
    ///     // has to be 0, unless [`Features::INDIRECT_FIRST_INSTANCE`] is enabled.
    /// }
    /// ```
    pub fn draw_indexed_indirect(&mut self, indirect_buffer: &'a Buffer, indirect_offset: u64) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "draw indexed indirect: {:?} {}",
            indirect_buffer, indirect_offset
        );
        self.command(Change::OtherDraw)
            .draw_indexed_indirect(indirect_buffer, indirect_offset);
    }

    /// Dispatches multiple draw calls from the active vertex buffer(s) based on the contents of the
    /// `indirect_buffer`.`count` draw calls are issued.
    ///
    /// The active vertex buffers can be set with [`TrackedRenderPass::set_vertex_buffer`].
    ///
    /// `indirect_buffer` should contain `count` tightly packed elements of the following structure:
    ///
    /// ```
    /// #[repr(C)]
    /// struct DrawIndirect {
    ///     vertex_count: u32, // The number of vertices to draw.
    ///     instance_count: u32, // The number of instances to draw.
    ///     first_vertex: u32, // The Index of the first vertex to draw.
    ///     first_instance: u32, // The instance ID of the first instance to draw.
    ///     // has to be 0, unless [`Features::INDIRECT_FIRST_INSTANCE`] is enabled.
    /// }
    /// ```
    pub fn multi_draw_indirect(
        &mut self,
        indirect_buffer: &'a Buffer,
        indirect_offset: u64,
        count: u32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "multi draw indirect: {:?} {}, {}x",
            indirect_buffer, indirect_offset, count
        );
        self.command(Change::OtherDraw).multi_draw_indirect(
            indirect_buffer,
            indirect_offset,
            count,
        );
    }

    /// Dispatches multiple draw calls from the active vertex buffer(s) based on the contents of
    /// the `indirect_buffer`.
    /// The count buffer is read to determine how many draws to issue.
    ///
    /// The indirect buffer must be long enough to account for `max_count` draws, however only
    /// `count` elements will be read, where `count` is the value read from `count_buffer` capped
    /// at `max_count`.
    ///
    /// The active vertex buffers can be set with [`TrackedRenderPass::set_vertex_buffer`].
    ///
    /// `indirect_buffer` should contain `count` tightly packed elements of the following structure:
    ///
    /// ```
    /// #[repr(C)]
    /// struct DrawIndirect {
    ///     vertex_count: u32, // The number of vertices to draw.
    ///     instance_count: u32, // The number of instances to draw.
    ///     first_vertex: u32, // The Index of the first vertex to draw.
    ///     first_instance: u32, // The instance ID of the first instance to draw.
    ///     // has to be 0, unless [`Features::INDIRECT_FIRST_INSTANCE`] is enabled.
    /// }
    /// ```
    pub fn multi_draw_indirect_count(
        &mut self,
        indirect_buffer: &'a Buffer,
        indirect_offset: u64,
        count_buffer: &'a Buffer,
        count_offset: u64,
        max_count: u32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "multi draw indirect count: {:?} {}, ({:?} {})x, max {}x",
            indirect_buffer, indirect_offset, count_buffer, count_offset, max_count
        );
        self.command(Change::OtherDraw).multi_draw_indirect_count(
            indirect_buffer,
            indirect_offset,
            count_buffer,
            count_offset,
            max_count,
        );
    }

    /// Dispatches multiple draw calls from the active index buffer and the active vertex buffers,
    /// based on the contents of the `indirect_buffer`. `count` draw calls are issued.
    ///
    /// The active index buffer can be set with [`TrackedRenderPass::set_index_buffer`], while the
    /// active vertex buffers can be set with [`TrackedRenderPass::set_vertex_buffer`].
    ///
    /// `indirect_buffer` should contain `count` tightly packed elements of the following structure:
    ///
    /// ```
    /// #[repr(C)]
    /// struct DrawIndexedIndirect {
    ///     vertex_count: u32, // The number of vertices to draw.
    ///     instance_count: u32, // The number of instances to draw.
    ///     first_index: u32, // The base index within the index buffer.
    ///     vertex_offset: i32, // The value added to the vertex index before indexing into the vertex buffer.
    ///     first_instance: u32, // The instance ID of the first instance to draw.
    ///     // has to be 0, unless [`Features::INDIRECT_FIRST_INSTANCE`] is enabled.
    /// }
    /// ```
    pub fn multi_draw_indexed_indirect(
        &mut self,
        indirect_buffer: &'a Buffer,
        indirect_offset: u64,
        count: u32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "multi draw indexed indirect: {:?} {}, {}x",
            indirect_buffer, indirect_offset, count
        );
        self.command(Change::OtherDraw).multi_draw_indexed_indirect(
            indirect_buffer,
            indirect_offset,
            count,
        );
    }

    /// Dispatches multiple draw calls from the active index buffer and the active vertex buffers,
    /// based on the contents of the `indirect_buffer`.
    /// The count buffer is read to determine how many draws to issue.
    ///
    /// The indirect buffer must be long enough to account for `max_count` draws, however only
    /// `count` elements will be read, where `count` is the value read from `count_buffer` capped
    /// at `max_count`.
    ///
    /// The active index buffer can be set with [`TrackedRenderPass::set_index_buffer`], while the
    /// active vertex buffers can be set with [`TrackedRenderPass::set_vertex_buffer`].
    ///
    /// `indirect_buffer` should contain `count` tightly packed elements of the following structure:
    ///
    /// ```
    /// #[repr(C)]
    /// struct DrawIndexedIndirect {
    ///     vertex_count: u32, // The number of vertices to draw.
    ///     instance_count: u32, // The number of instances to draw.
    ///     first_index: u32, // The base index within the index buffer.
    ///     vertex_offset: i32, // The value added to the vertex index before indexing into the vertex buffer.
    ///     first_instance: u32, // The instance ID of the first instance to draw.
    ///     // has to be 0, unless [`Features::INDIRECT_FIRST_INSTANCE`] is enabled.
    /// }
    /// ```
    pub fn multi_draw_indexed_indirect_count(
        &mut self,
        indirect_buffer: &'a Buffer,
        indirect_offset: u64,
        count_buffer: &'a Buffer,
        count_offset: u64,
        max_count: u32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "multi draw indexed indirect count: {:?} {}, ({:?} {})x, max {}x",
            indirect_buffer, indirect_offset, count_buffer, count_offset, max_count
        );
        self.command(Change::OtherDraw)
            .multi_draw_indexed_indirect_count(
                indirect_buffer,
                indirect_offset,
                count_buffer,
                count_offset,
                max_count,
            );
    }

    /// Sets the stencil reference.
    ///
    /// Subsequent stencil tests will test against this value.
    pub fn set_stencil_reference(&mut self, reference: u32) {
        #[cfg(feature = "detailed_trace")]
        trace!("set stencil reference: {}", reference);
        self.command(Change::OtherCommand)
            .set_stencil_reference(reference);
    }

    /// Sets the scissor region.
    ///
    /// Subsequent draw calls will discard any fragments that fall outside this region.
    pub fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32) {
        #[cfg(feature = "detailed_trace")]
        trace!("set_scissor_rect: {} {} {} {}", x, y, width, height);
        self.command(Change::OtherCommand)
            .set_scissor_rect(x, y, width, height);
    }

    /// Set immediates data.
    ///
    /// `Features::IMMEDIATES` must be enabled on the device in order to call these functions.
    pub fn set_immediates(&mut self, offset: u32, data: &[u8]) {
        #[cfg(feature = "detailed_trace")]
        trace!("set immediates offset: {} data.len: {}", offset, data.len());
        // wgpu can clear immediates when changing layouts. Keep those transitions
        // once a command starts relying on immediate data.
        self.keep_pipeline_immediate();
        self.command(Change::OtherCommand)
            .set_immediates(offset, data);
    }

    /// Set the rendering viewport.
    ///
    /// Subsequent draw calls will be projected into that viewport.
    pub fn set_viewport(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        min_depth: f32,
        max_depth: f32,
    ) {
        #[cfg(feature = "detailed_trace")]
        trace!(
            "set viewport: {} {} {} {} {} {}",
            x, y, width, height, min_depth, max_depth
        );
        self.command(Change::OtherCommand)
            .set_viewport(x, y, width, height, min_depth, max_depth);
    }

    /// Set the rendering viewport to the given camera [`Viewport`].
    ///
    /// Subsequent draw calls will be projected into that viewport.
    pub fn set_camera_viewport(&mut self, viewport: &Viewport) {
        self.set_viewport(
            viewport.physical_position.x as f32,
            viewport.physical_position.y as f32,
            viewport.physical_size.x as f32,
            viewport.physical_size.y as f32,
            viewport.depth.start,
            viewport.depth.end,
        );
    }

    /// Insert a single debug marker.
    ///
    /// This is a GPU debugging feature. This has no effect on the rendering itself.
    pub fn insert_debug_marker(&mut self, label: &str) {
        #[cfg(feature = "detailed_trace")]
        trace!("insert debug marker: {}", label);
        self.command(Change::OtherCommand)
            .insert_debug_marker(label);
    }

    /// Start a new debug group.
    ///
    /// Push a new debug group over the internal stack. Subsequent render commands and debug
    /// markers are grouped into this new group, until [`pop_debug_group`] is called.
    ///
    /// ```
    /// # fn example(mut pass: bevy_render::render_phase::TrackedRenderPass<'static>) {
    /// pass.push_debug_group("Render the car");
    /// // [setup pipeline etc...]
    /// pass.draw(0..64, 0..1);
    /// pass.pop_debug_group();
    /// # }
    /// ```
    ///
    /// Note that [`push_debug_group`] and [`pop_debug_group`] must always be called in pairs.
    ///
    /// This is a GPU debugging feature. This has no effect on the rendering itself.
    ///
    /// [`push_debug_group`]: TrackedRenderPass::push_debug_group
    /// [`pop_debug_group`]: TrackedRenderPass::pop_debug_group
    pub fn push_debug_group(&mut self, label: &str) {
        #[cfg(feature = "detailed_trace")]
        trace!("push_debug_group marker: {}", label);
        self.command(Change::OtherCommand).push_debug_group(label);
    }

    /// End the current debug group.
    ///
    /// Subsequent render commands and debug markers are not grouped anymore in
    /// this group, but in the previous one (if any) or the default top-level one
    /// if the debug group was the last one on the stack.
    ///
    /// Note that [`push_debug_group`] and [`pop_debug_group`] must always be called in pairs.
    ///
    /// This is a GPU debugging feature. This has no effect on the rendering itself.
    ///
    /// [`push_debug_group`]: TrackedRenderPass::push_debug_group
    /// [`pop_debug_group`]: TrackedRenderPass::pop_debug_group
    pub fn pop_debug_group(&mut self) {
        #[cfg(feature = "detailed_trace")]
        trace!("pop_debug_group");
        self.command(Change::OtherCommand).pop_debug_group();
    }

    /// Sets the blend color as used by some of the blending modes.
    ///
    /// Subsequent blending tests will test against this value.
    pub fn set_blend_constant(&mut self, color: LinearRgba) {
        #[cfg(feature = "detailed_trace")]
        trace!("set blend constant: {:?}", color);
        self.command(Change::OtherCommand)
            .set_blend_constant(wgpu::Color::from(color));
    }
}

impl WriteTimestamp for TrackedRenderPass<'_> {
    fn write_timestamp(&mut self, query_set: &QuerySet, index: u32) {
        self.command(Change::OtherCommand)
            .write_timestamp(query_set, index);
    }
}

impl WritePipelineStatistics for TrackedRenderPass<'_> {
    fn begin_pipeline_statistics_query(&mut self, query_set: &QuerySet, index: u32) {
        self.command(Change::OtherCommand)
            .begin_pipeline_statistics_query(query_set, index);
    }

    fn end_pipeline_statistics_query(&mut self) {
        self.command(Change::OtherCommand)
            .end_pipeline_statistics_query();
    }
}

impl Pass for TrackedRenderPass<'_> {
    const KIND: PassKind = PassKind::Render;
}
