//! Sparse changes to the asset fields of resident model rows.
use super::*;
use bevy_app::App;
use bevy_render::{
    RenderApp, RenderStartup,
    diagnostic::RecordDiagnostics,
    render_resource::binding_types::{storage_buffer, storage_buffer_read_only_sized},
    renderer::{PendingCommandBuffers, RenderContext, RenderGraph, RenderGraphSystems},
};
use bytemuck::{Pod, Zeroable};

const WORKGROUP_SIZE: u32 = 64;
pub(super) const UPDATE_BYTES: u64 = size_of::<RowBindingUpdate>() as u64;
const LABEL: &str = "static model row binding updates";

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct RowBindingUpdate {
    first_row: u32,
    row_count: u32,
    metadata_index: u32,
    material_slot: u32,
}

struct Scratch {
    buffer: Buffer,
    capacity: usize,
    _reservation: DedicatedGpuReservation,
}

struct PageUpdates {
    bind_group: BindGroup,
    range: core::ops::Range<u32>,
}

#[derive(Resource)]
pub(in crate::render::mesh) struct RowBindingUpdates {
    layout: BindGroupLayoutDescriptor,
    pipeline: CachedComputePipelineId,
    scratch: Option<Scratch>,
    updates: Vec<RowBindingUpdate>,
    pages: Vec<PageUpdates>,
    prepared_pipeline: Option<ComputePipeline>,
}

pub(in crate::render::mesh) fn install_row_binding_updates(app: &mut App) {
    embedded_asset!(app, "row_bindings.wesl");
    app.sub_app_mut(RenderApp)
        .add_systems(RenderStartup, initialize)
        .add_systems(RenderGraph, record.in_set(RenderGraphSystems::Begin));
}

fn initialize(
    mut commands: Commands,
    device: Res<RenderDevice>,
    adapter: Res<RenderAdapter>,
    cache: Res<PipelineCache>,
    server: Res<AssetServer>,
) {
    let limits = device.limits();
    if !device.features().contains(WgpuFeatures::IMMEDIATES)
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(DownlevelFlags::COMPUTE_SHADERS)
        || limits.max_storage_buffers_per_shader_stage < 2
        || limits.max_compute_workgroup_size_x < WORKGROUP_SIZE
        || limits.max_compute_invocations_per_workgroup < WORKGROUP_SIZE
        || limits.max_compute_workgroups_per_dimension == 0
        || limits.max_immediate_size < 4
    {
        commands.remove_resource::<RowBindingUpdates>();
        return;
    }

    let layout = BindGroupLayoutDescriptor::new(
        LABEL,
        &BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                storage_buffer::<MeshUniform>(false),
                storage_buffer_read_only_sized(false, core::num::NonZeroU64::new(UPDATE_BYTES)),
            ),
        ),
    );
    let pipeline = cache.queue_compute_pipeline(ComputePipelineDescriptor {
        label: Some(LABEL.into()),
        layout: vec![layout.clone()],
        immediate_size: 4,
        shader: load_embedded_asset!(server.as_ref(), "row_bindings.wesl"),
        entry_point: Some("update_bindings".into()),
        ..default()
    });

    commands.insert_resource(RowBindingUpdates {
        layout,
        pipeline,
        scratch: None,
        updates: Vec::new(),
        pages: Vec::new(),
        prepared_pipeline: None,
    });
}

impl RowBindingUpdates {
    pub(super) fn prepare_frame(&mut self, budget: Option<&DedicatedGpuBudget>) -> bool {
        debug_assert!(self.pages.is_empty());
        let admitted = budget.is_some_and(|budget| budget.pressure() == 0);
        if !admitted {
            self.scratch = None;
        }
        admitted
    }

    pub(super) fn stage(
        &mut self,
        uploads: &mut [PendingBindingUpdate],
        pages: &HashMap<PageKey, Page>,
        budget: &DedicatedGpuBudget,
        device: &RenderDevice,
        queue: &RenderQueue,
        cache: &PipelineCache,
        frame: u32,
    ) -> bool {
        let Some(pipeline) = cache.get_compute_pipeline(self.pipeline) else {
            return false;
        };
        let limits = device.limits();
        let limit = (u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size)
            / UPDATE_BYTES) as usize;
        if uploads.len() > limit || budget.pressure() != 0 {
            return false;
        }

        if self
            .scratch
            .as_ref()
            .is_none_or(|scratch| scratch.capacity < uploads.len())
        {
            let capacity = uploads.len().next_power_of_two().min(limit);
            let bytes = capacity as u64 * UPDATE_BYTES;
            let Some(mut reservation) = budget.reserve(bytes) else {
                return false;
            };
            reservation.begin_allocation();
            let buffer = device.create_buffer(&BufferDescriptor {
                label: Some(LABEL),
                size: bytes,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            reservation.confirm();
            self.scratch = Some(Scratch {
                buffer,
                capacity,
                _reservation: reservation,
            });
        }

        let scratch = self.scratch.as_ref().expect("reserved row binding updates");
        let layout = cache.get_bind_group_layout(&self.layout);
        self.updates.clear();
        uploads.sort_unstable_by_key(|patch| (patch.storage, patch.upload.range.start));
        for page_uploads in uploads.chunk_by(|left, right| left.storage == right.storage) {
            let storage = pages[&page_uploads[0].upload.page]
                .buffer
                .as_ref()
                .expect("resident static model page");
            let first_update = self.updates.len() as u32;
            for patch in page_uploads {
                let upload = &patch.upload;
                let binding = upload.prepared.key.rows;
                self.updates.push(RowBindingUpdate {
                    first_row: upload.range.start,
                    row_count: upload.range.len() as u32,
                    metadata_index: binding.metadata_index,
                    material_slot: binding.material_slot.0,
                });
            }
            let bind_group = device.create_bind_group(
                LABEL,
                &layout,
                &BindGroupEntries::sequential((
                    storage.as_entire_binding(),
                    scratch.buffer.as_entire_binding(),
                )),
            );
            self.pages.push(PageUpdates {
                bind_group,
                range: first_update..self.updates.len() as u32,
            });
        }
        queue.write_buffer(&scratch.buffer, 0, bytemuck::cast_slice(&self.updates));
        self.prepared_pipeline = Some(pipeline.clone());
        tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
            frame, patches = self.updates.len(),
            patch_bytes = self.updates.len() as u64 * UPDATE_BYTES,
            pages = self.pages.len(), "static model row binding uploads");
        true
    }
}

fn record(
    updates: Option<ResMut<RowBindingUpdates>>,
    mut pending: ResMut<PendingCommandBuffers>,
    context: RenderContext,
) {
    let Some(mut updates) = updates else {
        return;
    };
    let Some(pipeline) = updates.prepared_pipeline.take() else {
        return;
    };
    let device = context.render_device();
    let diagnostics = context.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let max_groups = device.limits().max_compute_workgroups_per_dimension;
    let mut encoder =
        device.create_command_encoder(&CommandEncoderDescriptor { label: Some(LABEL) });
    {
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
            label: Some(LABEL),
            timestamp_writes: None,
        });
        let span = diagnostics.pass_span(&mut pass, LABEL);
        pass.set_pipeline(&pipeline);
        for page in updates.pages.drain(..) {
            pass.set_bind_group(0, &page.bind_group, &[]);
            for first in page.range.clone().step_by(max_groups as usize) {
                pass.set_immediates(0, bytemuck::bytes_of(&first));
                pass.dispatch_workgroups((page.range.end - first).min(max_groups), 1, 1);
            }
        }
        span.end(&mut pass);
    }
    // Begin runs before camera schedules. Its encoder precedes all model readers
    // even when the command buffers are finished in parallel.
    pending.push_encoder(encoder, LABEL);
}
