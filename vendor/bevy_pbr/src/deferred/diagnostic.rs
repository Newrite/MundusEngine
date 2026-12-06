//! Request-only outputs of the actual deferred lighting draw.
use bevy_asset::AssetId;
use bevy_core_pipeline::prepass::ViewPrepassTextures;
use bevy_diagnostic::FrameCount;
use bevy_ecs::{prelude::*, system::SystemParam};
use bevy_image::Image;
use bevy_math::UVec4;
use bevy_platform::collections::HashMap;
use bevy_render::{
    render_resource::{
        binding_types::{storage_buffer_sized, texture_2d, uniform_buffer},
        *,
    },
    renderer::{RenderAdapter, RenderContext, RenderQueue, ViewQuery},
    view::{ExtractedView, RetainedViewEntity},
};

#[derive(Resource)]
pub struct DeferredFrameDiagnostic {
    pub view: RetainedViewEntity,
    /// Relative to the prepass textures, including a nonzero viewport origin.
    pub rect: UVec4,
    /// Base color, perceptual roughness, metallic, shading normal, direct,
    /// indirect, GI coverage and directional shadow, in that order.
    /// Offset zero means the channel is not requested.
    pub offsets: [u32; 8],
    pub stride: u32,
    pub irradiance: Option<ViewIrradianceBindingDiagnostic>,
    pub result: Result<Option<DeferredDiagnosticOutput>, DeferredDiagnosticError>,
}

/// Request and receipt for the exact mesh-view group used by the selected draw.
pub struct ViewIrradianceBindingDiagnostic {
    pub view: Entity,
    pub prepared: Option<(u32, IrradianceAtlasBindings)>,
}

#[derive(Clone, Copy, Default)]
pub enum IrradianceBindingLayout {
    #[default]
    Absent,
    Single,
    Array,
}

#[derive(Default)]
pub struct IrradianceAtlasBindings {
    pub layout: IrradianceBindingLayout,
    pub missing_image_slots: usize,
    atlases: [Option<AssetId<Image>>; crate::MAX_VIEW_LIGHT_PROBES],
}

impl IrradianceAtlasBindings {
    pub(crate) fn record(&mut self, slot: usize, active: bool, atlas: Option<AssetId<Image>>) {
        self.atlases[slot] = atlas;
        self.missing_image_slots += usize::from(active && atlas.is_none());
    }

    /// Real GPU images only. Inactive, missing, and padding slots use fallback.
    pub fn bound_atlas_slots(&self) -> usize {
        self.atlases.iter().flatten().count()
    }

    /// Translate a probe's logical texture index to a matching physical slot.
    pub fn physical_slot(&self, probe_slot: usize, atlas: AssetId<Image>) -> Option<usize> {
        let slot = match self.layout {
            IrradianceBindingLayout::Absent => return None,
            IrradianceBindingLayout::Single => 0,
            IrradianceBindingLayout::Array => probe_slot,
        };
        (self.atlases.get(slot).copied().flatten() == Some(atlas)).then_some(slot)
    }
}

pub struct DeferredDiagnosticOutput {
    pub frame: u32,
    pub words: Buffer,
    pub uses_irradiance_volumes: bool,
}

#[derive(Clone, Copy)]
pub enum DeferredDiagnosticError {
    Unsupported(&'static str),
    Pending(&'static str),
    Failed(&'static str),
}

#[derive(ShaderType)]
struct DeferredDiagnosticParams {
    rect: UVec4,
    offsets: [UVec4; 2],
    stride: UVec4,
}

#[derive(SystemParam)]
pub struct DiagnosticParam<'w, 's> {
    request: Option<ResMut<'w, DeferredFrameDiagnostic>>,
    view: ViewQuery<'w, 's, (&'static ExtractedView, Option<&'static ViewPrepassTextures>)>,
    adapter: Res<'w, RenderAdapter>,
    queue: Res<'w, RenderQueue>,
    pipelines: Local<'s, HashMap<CachedRenderPipelineId, CachedRenderPipelineId>>,
}

pub(super) struct Draw<'a> {
    pub pipeline: &'a RenderPipeline,
    pub group: BindGroup,
}

impl DiagnosticParam<'_, '_> {
    pub(super) fn prepare<'a>(
        mut self,
        ctx: &RenderContext,
        cache: &'a PipelineCache,
        stock: CachedRenderPipelineId,
        frame: Option<&FrameCount>,
    ) -> Option<Draw<'a>> {
        let request = self.request.as_deref_mut()?;
        let (view, prepass) = self.view.into_inner();
        if request.view != view.retained_view_entity {
            return None;
        }
        let result = prepare(
            &self.adapter,
            &self.queue,
            &mut self.pipelines,
            ctx,
            cache,
            stock,
            frame,
            prepass,
            request,
        );
        match result {
            Ok((draw, output)) => {
                request.result = Ok(Some(output));
                Some(draw)
            }
            Err(error) => {
                request.result = Err(error);
                None
            }
        }
    }
}

fn prepare<'a>(
    adapter: &RenderAdapter,
    queue: &RenderQueue,
    pipelines: &mut HashMap<CachedRenderPipelineId, CachedRenderPipelineId>,
    ctx: &RenderContext,
    cache: &'a PipelineCache,
    stock: CachedRenderPipelineId,
    frame: Option<&FrameCount>,
    prepass: Option<&ViewPrepassTextures>,
    request: &DeferredFrameDiagnostic,
) -> Result<(Draw<'a>, DeferredDiagnosticOutput), DeferredDiagnosticError> {
    use DeferredDiagnosticError::{Failed, Pending, Unsupported};

    let frame = frame
        .ok_or(Pending("render frame counter is unavailable"))?
        .0;
    let prepass = prepass.ok_or(Pending("deferred prepass attachments are not prepared"))?;
    let ids = prepass
        .deferred_lighting_pass_id
        .as_ref()
        .ok_or(Unsupported("deferred lighting pass IDs are unavailable"))?;
    if request.rect.x + request.rect.z > prepass.size.width
        || request.rect.y + request.rect.w > prepass.size.height
        || ids.texture.texture.sample_count() != 1
        || !ids
            .texture
            .texture
            .usage()
            .contains(TextureUsages::TEXTURE_BINDING)
    {
        return Err(Unsupported(
            "deferred lighting pass IDs are not sampleable at this viewport",
        ));
    }
    let device = ctx.render_device();
    let limits = device.limits();
    let bytes =
        u64::from(request.rect.z) * u64::from(request.rect.w) * u64::from(request.stride) * 4;
    if bytes == 0
        || bytes > limits.max_buffer_size
        || bytes > u64::from(limits.max_storage_buffer_binding_size)
    {
        return Err(Unsupported(
            "selected deferred channels exceed the device storage binding limit",
        ));
    }
    let descriptor = cache.get_render_pipeline_descriptor(stock);
    let bind_group = descriptor.layout.len() as u32;
    let stage_slots = |matches: fn(BindingType) -> bool| {
        descriptor
            .layout
            .iter()
            .flat_map(|group| &group.entries)
            .filter(|entry| entry.visibility.contains(ShaderStages::FRAGMENT) && matches(entry.ty))
            .map(|entry| entry.count.map_or(1, |count| count.get()))
            .sum::<u32>()
    };
    let storage_slots = stage_slots(|ty| {
        matches!(
            ty,
            BindingType::Buffer {
                ty: BufferBindingType::Storage { .. },
                ..
            }
        )
    });
    let uniform_slots = stage_slots(|ty| {
        matches!(
            ty,
            BindingType::Buffer {
                ty: BufferBindingType::Uniform,
                ..
            }
        )
    });
    let texture_slots = stage_slots(|ty| matches!(ty, BindingType::Texture { .. }));
    if bind_group >= limits.max_bind_groups
        || storage_slots >= limits.max_storage_buffers_per_shader_stage
        || uniform_slots >= limits.max_uniform_buffers_per_shader_stage
        || texture_slots >= limits.max_sampled_textures_per_shader_stage
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(DownlevelFlags::FRAGMENT_WRITABLE_STORAGE)
    {
        return Err(Unsupported(
            "device or current deferred layout cannot write fragment diagnostic storage",
        ));
    }
    let id = *pipelines.entry(stock).or_insert_with(|| {
        let mut descriptor = descriptor.clone();
        let layout = BindGroupLayoutDescriptor::new(
            "deferred_frame_diagnostic_layout",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::FRAGMENT,
                (
                    uniform_buffer::<DeferredDiagnosticParams>(false),
                    texture_2d(TextureSampleType::Uint),
                    storage_buffer_sized(false, BufferSize::new(4)),
                ),
            ),
        );
        descriptor.layout.push(layout);
        descriptor.label = Some("deferred_lighting_frame_diagnostic".into());
        descriptor
            .fragment
            .as_mut()
            .expect("deferred fragment stage")
            .shader_defs
            .push("DEFERRED_FRAME_DIAGNOSTIC".into());
        cache.queue_render_pipeline(descriptor)
    });
    let pipeline = match cache.get_render_pipeline_state(id) {
        CachedPipelineState::Ok(_) => cache.get_render_pipeline(id).expect("compiled pipeline"),
        CachedPipelineState::Err(_) => {
            return Err(Failed("diagnostic deferred shader could not compile"));
        }
        _ => return Err(Pending("diagnostic deferred shader is preparing")),
    };
    let mut params = UniformBuffer::from(DeferredDiagnosticParams {
        rect: request.rect,
        offsets: std::array::from_fn(|half| UVec4::from_slice(&request.offsets[half * 4..])),
        stride: UVec4::new(request.stride, 0, 0, 0),
    });
    params.write_buffer(device, queue);
    // WebGPU initializes a fresh buffer to zero before its first use. Zero is
    // the coverage marker for pixels the selected deferred draw did not write.
    let words = device.create_buffer(&BufferDescriptor {
        label: Some("deferred diagnostic producer samples"),
        size: bytes,
        usage: BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(
        "deferred_frame_diagnostic",
        &cache.get_bind_group_layout(
            &cache.get_render_pipeline_descriptor(id).layout[bind_group as usize],
        ),
        &BindGroupEntries::sequential((
            params.binding().expect("diagnostic uniforms uploaded"),
            &ids.texture.default_view,
            words.as_entire_buffer_binding(),
        )),
    );
    let uses_irradiance_volumes = descriptor
        .fragment
        .as_ref()
        .is_some_and(|fragment| fragment.shader_defs.contains(&"IRRADIANCE_VOLUME".into()));
    Ok((
        Draw { pipeline, group },
        DeferredDiagnosticOutput {
            frame,
            words,
            uses_irradiance_volumes,
        },
    ))
}
