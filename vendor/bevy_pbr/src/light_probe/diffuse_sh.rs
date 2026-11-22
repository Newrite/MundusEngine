use bevy_app::{App, Plugin};
use bevy_asset::{AssetServer, embedded_asset, load_embedded_asset};
use bevy_ecs::{
    resource::Resource,
    system::{Commands, Res},
};
use bevy_render::{
    RenderApp, RenderStartup,
    diagnostic::RecordDiagnostics,
    render_resource::{binding_types::*, *},
    renderer::{RenderContext, RenderDevice},
};

/// Selects order-two spherical harmonics for privately generated atmosphere irradiance.
pub struct AtmosphereDiffuseShPlugin;

impl Plugin for AtmosphereDiffuseShPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "diffuse_sh.wesl");
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render.add_systems(RenderStartup, initialize);
        }
    }
}

const GROUPS_PER_FACE: u32 = 64;
const COEFFICIENTS: u32 = 9;
const SCRATCH_BYTES: u64 = ((GROUPS_PER_FACE * 6 + 1) * COEFFICIENTS * 16) as u64;

/// Device resources for the optional atmosphere irradiance pipelines.
#[derive(Resource)]
pub struct DiffuseSh {
    layout: BindGroupLayoutDescriptor,
    moments: Buffer,
    pipelines: [CachedComputePipelineId; 3],
}

fn initialize(
    device: Res<RenderDevice>,
    cache: Res<PipelineCache>,
    assets: Res<AssetServer>,
    mut commands: Commands,
) {
    let limits = device.limits();
    if limits.max_compute_workgroup_storage_size < 64 * 9 * 16
        || limits.max_compute_invocations_per_workgroup < 64
        || limits.max_compute_workgroup_size_x < 64
        || limits.max_storage_buffers_per_shader_stage < 1
        || u64::from(limits.max_storage_buffer_binding_size) < SCRATCH_BYTES
    {
        return;
    }
    let layout = BindGroupLayoutDescriptor::new(
        "atmosphere_diffuse_sh",
        &BindGroupLayoutEntries::sequential(
            ShaderStages::COMPUTE,
            (
                texture_2d_array(TextureSampleType::Float { filterable: false }),
                storage_buffer_sized(false, BufferSize::new(SCRATCH_BYTES)),
                texture_storage_2d_array(
                    TextureFormat::Rgba16Float,
                    StorageTextureAccess::WriteOnly,
                ),
            ),
        ),
    );
    let shader = load_embedded_asset!(assets.as_ref(), "diffuse_sh.wesl");
    let pipelines = ["project", "reduce", "reconstruct"].map(|entry| {
        cache.queue_compute_pipeline(ComputePipelineDescriptor {
            label: Some(entry.into()),
            shader: shader.clone(),
            layout: vec![layout.clone()],
            entry_point: Some(entry.into()),
            ..Default::default()
        })
    });
    let moments = device.create_buffer(&BufferDescriptor {
        label: Some("atmosphere diffuse SH moments"),
        size: SCRATCH_BYTES,
        usage: BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    commands.insert_resource(DiffuseSh {
        layout,
        moments,
        pipelines,
    });
}

impl DiffuseSh {
    pub(super) fn bind(
        &self,
        device: &RenderDevice,
        cache: &PipelineCache,
        source: &TextureView,
        output: &TextureView,
    ) -> BindGroup {
        device.create_bind_group(
            "atmosphere_diffuse_sh",
            &cache.get_bind_group_layout(&self.layout),
            &BindGroupEntries::sequential((source, self.moments.as_entire_binding(), output)),
        )
    }

    pub(super) fn stages<'a>(&self, cache: &'a PipelineCache) -> Option<[&'a ComputePipeline; 3]> {
        let [project, reduce, reconstruct] =
            self.pipelines.map(|id| cache.get_compute_pipeline(id));
        Some([project?, reduce?, reconstruct?])
    }
}

pub(super) fn encode(
    ctx: &mut RenderContext,
    stages: [&ComputePipeline; 3],
    bind_group: &BindGroup,
    output_size: u32,
) {
    let diagnostics = ctx.diagnostic_recorder();
    let diagnostics = diagnostics.as_deref();
    let output = output_size.div_ceil(8);
    for ((name, [x, y, z]), pipeline) in [
        ("lightprobe_sh_project", [GROUPS_PER_FACE, 1, 6]),
        ("lightprobe_sh_reduce", [COEFFICIENTS, 1, 1]),
        ("lightprobe_sh_reconstruct", [output, output, 6]),
    ]
    .into_iter()
    .zip(stages)
    {
        let mut pass = ctx
            .command_encoder()
            .begin_compute_pass(&ComputePassDescriptor {
                label: Some(name),
                timestamp_writes: None,
            });
        let span = diagnostics.pass_span_with_pending_owner(
            &mut pass,
            name,
            Some("environment_map_filter"),
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.dispatch_workgroups(x, y, z);
        span.end(&mut pass);
    }
}
