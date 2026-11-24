//! GPU resources shared by every view: the field and chunk tables, the scene
//! buffer (masks, then heightmaps), the blue-noise tile, the gust texture, the shared index
//! buffer and the per-frame uniform. Uploaded only when the fields change.

use bevy::camera::{Camera3d, visibility::RenderLayers};

use bevy::asset::Handle;
use bevy::ecs::prelude::*;
use bevy::log::warn_once;
use bevy::math::{UVec4, Vec2};
use bevy::render::render_resource::binding_types::{
    sampler, storage_buffer_read_only_sized, storage_buffer_sized, texture_2d, uniform_buffer,
};
use bevy::render::render_resource::{
    AddressMode, BindGroup, BindGroupEntries, BindGroupLayoutDescriptor, BindGroupLayoutEntries,
    Buffer, BufferInitDescriptor, BufferUsages, Extent3d, FilterMode, PipelineCache, Sampler,
    SamplerBindingType, SamplerDescriptor, ShaderStages, ShaderType, TextureDataOrder,
    TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType, TextureUsages,
    TextureView, TextureViewDescriptor, UniformBuffer,
};
use bevy::render::renderer::{RenderDevice, RenderQueue};
use bevy::render::view::{ExtractedView, ViewUniform, ViewUniforms};
use bevy::shader::Shader;

use super::compute::ComputePass;
pub(crate) use super::extract::{ExtractedGrass, extract_cameras, extract_grass};
use super::memory::GrassMemory;
use super::platform;
use super::source_memory::SourceBuffers;
use super::view::ViewUniformData;
use crate::GrassSettings;
use crate::api::NoGrass;
use crate::fields::layer_mask;
use crate::gpu_layout::{ChunkGpu, FieldGpu, NO_MAP};
use crate::shader_model::{self, GUST_SIZE, gust_noise};
use crate::wind::GrassWindFrame;

/// The embedded shaders, loaded in the main app and handed to the render app.
#[derive(Resource, Debug, Clone)]
pub(crate) struct GrassShaders {
    pub main: Handle<Shader>,
    pub prepass: Handle<Shader>,
    pub shadow: Handle<Shader>,
    pub generate: Handle<Shader>,
    pub trample: Handle<Shader>,
}

/// Mirrors `Frame` in `common.wesl`.
#[derive(Debug, Clone, Copy, Default, ShaderType)]
pub(crate) struct FrameUniform {
    pub time: f32,
    pub previous_time: f32,
    pub chunk_size: f32,
    pub chunk_count: u32,
    pub lod_rows: UVec4,
}

/// Mirrors `Wind` in `wind.wesl`: [`GrassWindFrame`] as the shaders read it.
///
/// The public frame is plain data and this is its GPU layout, so a new wind
/// term in the shaders changes this struct, not the type every custom wind
/// source writes. Built once a frame, in `extract_grass` and for each
/// far-grass material.
#[derive(Debug, Clone, Copy, Default, PartialEq, ShaderType)]
pub(crate) struct WindUniform {
    pub direction: Vec2,
    pub strength: f32,
    pub gust_scale: f32,
    pub gust_offset: Vec2,
    pub previous_gust_offset: Vec2,
    pub sway: f32,
    pub sway_speed: f32,
    pub flutter: f32,
    pub gust_contrast: f32,
}

impl From<GrassWindFrame> for WindUniform {
    fn from(wind: GrassWindFrame) -> Self {
        Self {
            direction: wind.direction,
            strength: wind.strength,
            gust_scale: wind.gust_scale,
            gust_offset: wind.gust_offset,
            previous_gust_offset: wind.previous_gust_offset,
            sway: wind.sway,
            sway_speed: wind.sway_speed,
            flutter: wind.flutter,
            gust_contrast: wind.gust_contrast,
        }
    }
}

/// Mirrors `LodTable` in `common.wesl`.
#[derive(Debug, Clone, Copy, Default, ShaderType)]
struct LodTable {
    index_count: UVec4,
    first_index: UVec4,
}

/// Bind group layouts, shared by the pipelines and the bind groups.
#[derive(Resource, Debug, Clone)]
pub(crate) struct GrassLayouts {
    /// Group 0 of the compute passes: everything shared by the views.
    pub shared: BindGroupLayoutDescriptor,
    /// Group 1 of `cull` and `generate`: the view's buffers they fill.
    pub generate_view: BindGroupLayoutDescriptor,
    /// Group 1 of `size_dispatch` and `write_draw_args`: the counters and the
    /// draw arguments made from them.
    pub args_view: BindGroupLayoutDescriptor,
    /// Group 1 of the trample passes: the trample cells and interactors.
    pub trample_view: BindGroupLayoutDescriptor,
    /// Group 2 of `size_dispatch`: the view's indirect dispatch arguments.
    pub dispatch: BindGroupLayoutDescriptor,
    /// Group 2 of every grass draw: one view's instances.
    pub draw: BindGroupLayoutDescriptor,
    /// Group 0 of the shadow pass: the light view's uniform.
    pub shadow_view: BindGroupLayoutDescriptor,
    /// Group 1 of the shadow pass, empty so the grass group stays at 2.
    pub empty: BindGroupLayoutDescriptor,
}

impl GrassLayouts {
    pub(crate) fn new() -> Self {
        let read = || storage_buffer_read_only_sized(false, None);
        let read_write = || storage_buffer_sized(false, None);
        let shared = BindGroupLayoutDescriptor::new(
            "grass_shared",
            &BindGroupLayoutEntries::sequential(
                ShaderStages::COMPUTE,
                (
                    uniform_buffer::<FrameUniform>(false),
                    read(),
                    read(),
                    // The scene: masks, then heightmaps.
                    read(),
                    read(),
                    texture_2d(TextureSampleType::Float { filterable: true }),
                    sampler(SamplerBindingType::Filtering),
                    uniform_buffer::<LodTable>(false),
                    read(),
                    // The tuft table.
                    read(),
                    uniform_buffer::<WindUniform>(false),
                ),
            ),
        );
        // A view's compute buffers, split by the passes that use them: each
        // storage buffer in a pipeline's layout counts against the device's
        // limit per shader stage, used by the entry point or not. The binding
        // numbers stay those of `generate.wesl` and `trample.wesl`: 0 the
        // view, 1 visible slices, 2 counters, 3 instances, 4 draw arguments,
        // 5 trample cells, 6 interactors.
        let view = || (0, uniform_buffer::<ViewUniformData>(false));
        let generate_view = BindGroupLayoutDescriptor::new(
            "grass_generate_view",
            &BindGroupLayoutEntries::with_indices(
                ShaderStages::COMPUTE,
                (
                    view(),
                    (1, read_write()),
                    (2, read_write()),
                    (3, read_write()),
                    (5, read_write()),
                ),
            ),
        );
        let args_view = BindGroupLayoutDescriptor::new(
            "grass_args_view",
            &BindGroupLayoutEntries::with_indices(
                ShaderStages::COMPUTE,
                (view(), (2, read_write()), (4, read_write())),
            ),
        );
        let trample_view = BindGroupLayoutDescriptor::new(
            "grass_trample_view",
            &BindGroupLayoutEntries::with_indices(
                ShaderStages::COMPUTE,
                (view(), (5, read_write()), (6, read_write())),
            ),
        );
        let dispatch = BindGroupLayoutDescriptor::new(
            "grass_dispatch",
            &BindGroupLayoutEntries::single(ShaderStages::COMPUTE, read_write()),
        );
        let draw = BindGroupLayoutDescriptor::new(
            "grass_draw",
            // Vertex only, but for the view: the blade's look is worked out
            // per vertex, and the fragment shaders read only the view. A
            // fragment-stage storage buffer would add to Bevy's own there.
            &BindGroupLayoutEntries::sequential(
                ShaderStages::VERTEX,
                (
                    uniform_buffer::<FrameUniform>(false),
                    uniform_buffer::<ViewUniformData>(false)
                        .visibility(ShaderStages::VERTEX_FRAGMENT),
                    read(),
                    read(),
                    // The noise the colour patches come from.
                    texture_2d(TextureSampleType::Float { filterable: true }),
                    sampler(SamplerBindingType::Filtering),
                    uniform_buffer::<WindUniform>(false),
                ),
            ),
        );
        let shadow_view = BindGroupLayoutDescriptor::new(
            "grass_shadow_view",
            &BindGroupLayoutEntries::single(
                ShaderStages::VERTEX,
                uniform_buffer::<ViewUniform>(true),
            ),
        );
        let empty = BindGroupLayoutDescriptor::new("grass_empty", &[]);
        Self {
            shared,
            generate_view,
            args_view,
            trample_view,
            dispatch,
            draw,
            shadow_view,
            empty,
        }
    }

    /// The layouts of the compute pipeline for `pass`. `run_generate` binds
    /// the view group that matches.
    pub(crate) fn compute(&self, pass: ComputePass) -> Vec<BindGroupLayoutDescriptor> {
        let view = match pass {
            ComputePass::TrampleDecay | ComputePass::TrampleStamp => &self.trample_view,
            ComputePass::SizeDispatch | ComputePass::WriteDrawArgs => &self.args_view,
            ComputePass::Cull | ComputePass::Generate => &self.generate_view,
        };
        let mut layout = vec![self.shared.clone(), view.clone()];
        if pass == ComputePass::SizeDispatch {
            layout.push(self.dispatch.clone());
        }
        layout
    }
}

/// The shared GPU buffers.
#[derive(Resource)]
pub(crate) struct GrassShared {
    pub frame: UniformBuffer<FrameUniform>,
    pub wind: UniformBuffer<WindUniform>,
    pub(super) sources: SourceBuffers,
    tile: Buffer,
    clumps: Buffer,
    tufts: Buffer,
    lods: UniformBuffer<LodTable>,
    /// All three LODs' indices, back to back.
    pub indices: Buffer,
    /// The rows per LOD `indices` was built for.
    blade_rows: [u32; 3],
    pub gust_view: TextureView,
    pub gust_sampler: Sampler,
    pub(super) uploaded_version: u64,
    /// Chunks in the table; zero means no grass anywhere.
    pub chunk_count: u32,
}

#[cfg(test)]
impl GrassShared {
    /// The scene buffer, masks first, for a test to read back.
    pub(crate) fn masks_buffer(&self) -> Option<&Buffer> {
        self.sources.scene.as_ref().map(|s| &s.buffer)
    }
}

/// Bind groups shared by every view, rebuilt when their buffers might move.
#[derive(Resource, Default)]
pub(crate) struct GrassSharedBindGroups {
    pub compute: Option<BindGroup>,
    pub shadow_view: Option<BindGroup>,
    pub empty: Option<BindGroup>,
}

/// Creates every shared resource once the render device exists.
pub(crate) fn init_shared(
    mut commands: Commands,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
) {
    let rows = GrassSettings::HIGH.blade_rows;
    let (indices, table) = blade_indices(&device, rows);
    let mut lods = UniformBuffer::from(table);
    lods.write_buffer(&device, &queue);

    let tile_points: Vec<[f32; 2]> = shader_model::blue_noise_tile()
        .iter()
        .map(Vec2::to_array)
        .collect();
    let tile = device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("grass_blue_noise_tile"),
        contents: bytemuck::cast_slice(&tile_points),
        usage: BufferUsages::STORAGE,
    });

    let clumps = device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("grass_clumps"),
        contents: bytemuck::cast_slice(shader_model::clump_table()),
        usage: BufferUsages::STORAGE,
    });

    let tufts = device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("grass_tufts"),
        contents: bytemuck::cast_slice(shader_model::tuft_table()),
        usage: BufferUsages::STORAGE,
    });

    let gust = device.create_texture_with_data(
        &queue,
        &TextureDescriptor {
            label: Some("grass_gust_noise"),
            size: Extent3d {
                width: GUST_SIZE,
                height: GUST_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::R8Unorm,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        },
        TextureDataOrder::LayerMajor,
        &gust_noise(GUST_SIZE),
    );
    let gust_view = gust.create_view(&TextureViewDescriptor::default());
    let gust_sampler = device.create_sampler(&SamplerDescriptor {
        label: Some("grass_gust_sampler"),
        address_mode_u: AddressMode::Repeat,
        address_mode_v: AddressMode::Repeat,
        mag_filter: FilterMode::Linear,
        min_filter: FilterMode::Linear,
        ..Default::default()
    });

    let shared = GrassShared {
        frame: UniformBuffer::default(),
        wind: UniformBuffer::default(),
        sources: SourceBuffers::default(),
        tile,
        clumps,
        tufts,
        lods,
        indices,
        blade_rows: rows,
        gust_view,
        gust_sampler,
        uploaded_version: u64::MAX,
        chunk_count: 0,
    };
    commands.insert_resource(GrassLayouts::new());
    commands.insert_resource(shared);
}

/// Ensure all source bindings describe this same revision before drawing.
fn prepare_sources(
    shared: &mut GrassShared,
    extracted: &ExtractedGrass,
    device: &RenderDevice,
    queue: &RenderQueue,
    memory: Option<&GrassMemory>,
    demanded: bool,
) {
    let tables = &extracted.tables;
    shared.chunk_count = 0;
    shared.uploaded_version = u64::MAX;
    if !demanded && let Some(memory) = memory {
        shared.sources.reclaim(memory);
    }
    // A field-table growth request can be denied independently of the scene
    // buffer. Its retained, current masks must still receive this frame's edits.
    let scene_current = shared
        .sources
        .scene
        .as_ref()
        .is_some_and(|s| s.version == Some(tables.structure_version));
    if scene_current {
        write_mask_patches(shared, extracted, queue);
    }
    if !demanded && memory.is_some() {
        if tables.chunks.is_empty() {
            // No source binding is needed to prove an empty authored table.
            shared.uploaded_version = tables.version;
        }
        return;
    }
    let limit = device.limits().max_storage_buffer_binding_size;
    if let Some(bytes) = platform::scene_too_large(tables.masks.len(), tables.heights.len(), limit)
    {
        warn_once!(
            "bevy_grass: mask and height tables require {bytes} bytes, GPU binding limit is {limit}"
        );
        if let Some(memory) = memory {
            shared.sources.reclaim(memory);
        }
        return;
    }
    let fields_current = shared
        .sources
        .fields
        .as_ref()
        .is_some_and(|s| s.version == Some(tables.version));
    let chunks_current = shared
        .sources
        .chunks
        .as_ref()
        .is_some_and(|s| s.version == Some(tables.structure_version));
    if !(fields_current && chunks_current && scene_current) {
        let sizes = [
            (tables.fields.len().max(1) * size_of::<FieldGpu>()) as u64,
            (tables.chunks.len().max(1) * size_of::<ChunkGpu>()) as u64,
            ((tables.masks.len() + tables.heights.len()).max(1) * size_of::<u32>()) as u64,
        ];
        if !shared.sources.prepare(sizes, device, memory) {
            return;
        }
        if !fields_current {
            // Height offsets are relative to the combined mask/height binding.
            let mut fields = tables.fields.as_ref().clone();
            if fields.is_empty() {
                fields.push(FieldGpu::default());
            }
            for field in &mut fields {
                if field.placement.w != NO_MAP {
                    field.placement.w += tables.masks.len() as u32;
                }
            }
            let dst = shared.sources.fields.as_mut().unwrap();
            queue.write_buffer(&dst.buffer, 0, bytemuck::cast_slice(&fields));
            dst.version = Some(tables.version);
        }
        if !chunks_current {
            let dummy = [ChunkGpu::default()];
            let chunks = if tables.chunks.is_empty() {
                &dummy
            } else {
                tables.chunks.as_slice()
            };
            let dst = shared.sources.chunks.as_mut().unwrap();
            queue.write_buffer(&dst.buffer, 0, bytemuck::cast_slice(chunks));
            dst.version = Some(tables.structure_version);
        }
        if !scene_current {
            let dst = shared.sources.scene.as_mut().unwrap();
            if !extracted.masks.is_empty() {
                queue.write_buffer(&dst.buffer, 0, bytemuck::cast_slice(&extracted.masks));
            }
            if !tables.heights.is_empty() {
                queue.write_buffer(
                    &dst.buffer,
                    (tables.masks.len() * 4) as u64,
                    bytemuck::cast_slice(&tables.heights),
                );
            }
            dst.version = Some(tables.structure_version);
        }
    }
    shared.uploaded_version = tables.version;
    shared.chunk_count = tables.chunks.len() as u32;
}

fn write_mask_patches(shared: &GrassShared, extracted: &ExtractedGrass, queue: &RenderQueue) {
    if let Some(scene) = &shared.sources.scene {
        for (at, words) in extracted.mask_patches.writes() {
            queue.write_buffer(&scene.buffer, (at * 4) as u64, bytemuck::cast_slice(words));
        }
    }
}

/// The index buffer of blades with `rows` rows per level of detail, all three
/// back to back, and the table of where each begins.
fn blade_indices(device: &RenderDevice, rows: [u32; 3]) -> (Buffer, LodTable) {
    let mut index_data = Vec::new();
    let mut index_count = UVec4::ZERO;
    let mut first_index = UVec4::ZERO;
    for (lod, rows) in rows.iter().enumerate() {
        let lod_indices = shader_model::lod_indices(*rows);
        first_index[lod] = index_data.len() as u32;
        index_count[lod] = lod_indices.len() as u32;
        index_data.extend(lod_indices);
    }
    let indices = device.create_buffer_with_data(&BufferInitDescriptor {
        label: Some("grass_indices"),
        contents: bytemuck::cast_slice(&index_data),
        usage: BufferUsages::INDEX,
    });
    (
        indices,
        LodTable {
            index_count,
            first_index,
        },
    )
}

/// Uploads rebuilt tables and this frame's uniform.
pub(super) fn prepare_shared(
    mut shared: ResMut<GrassShared>,
    witness: Option<ResMut<super::disjoint::Submission>>,
    extracted: Res<ExtractedGrass>,
    memory: Option<Res<GrassMemory>>,
    cameras: Query<Option<&RenderLayers>, (With<ExtractedView>, With<Camera3d>, Without<NoGrass>)>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
) {
    let demanded = !extracted.tables.chunks.is_empty()
        && cameras
            .iter()
            .any(|layers| layer_mask(layers) & extracted.field_layers != 0);
    prepare_sources(
        &mut shared,
        &extracted,
        &device,
        &queue,
        memory.as_deref(),
        demanded,
    );
    // A game that changes the blades' rows gets new meshes, once.
    if extracted.settings.blade_rows != shared.blade_rows {
        let (indices, table) = blade_indices(&device, extracted.settings.blade_rows);
        shared.indices = indices;
        shared.blade_rows = extracted.settings.blade_rows;
        shared.lods.set(table);
        shared.lods.write_buffer(&device, &queue);
    }
    shared.frame.set(extracted.frame);
    shared.frame.write_buffer(&device, &queue);
    shared.wind.set(extracted.wind);
    shared.wind.write_buffer(&device, &queue);
    if let Some(mut witness) = witness {
        witness.prepared = true;
    }
}

/// Rebuilds the shared bind groups. Cheap, and a write can reallocate the
/// uniform and storage buffers, so this runs every frame.
pub(crate) fn prepare_shared_bind_groups(
    mut groups: ResMut<GrassSharedBindGroups>,
    shared: Res<GrassShared>,
    layouts: Res<GrassLayouts>,
    pipeline_cache: Res<PipelineCache>,
    device: Res<RenderDevice>,
    view_uniforms: Res<ViewUniforms>,
) {
    groups.compute = None;
    let bindings = (
        shared.frame.binding(),
        shared
            .sources
            .fields
            .as_ref()
            .map(|s| s.buffer.as_entire_binding()),
        shared
            .sources
            .chunks
            .as_ref()
            .map(|s| s.buffer.as_entire_binding()),
        shared
            .sources
            .scene
            .as_ref()
            .map(|s| s.buffer.as_entire_binding()),
        shared.lods.binding(),
        shared.wind.binding(),
    );
    if let (Some(frame), Some(fields), Some(chunks), Some(scene), Some(lods), Some(wind)) = bindings
    {
        groups.compute = Some(device.create_bind_group(
            "grass_shared",
            &pipeline_cache.get_bind_group_layout(&layouts.shared),
            &BindGroupEntries::sequential((
                frame,
                fields,
                chunks,
                scene,
                shared.tile.as_entire_binding(),
                &shared.gust_view,
                &shared.gust_sampler,
                lods,
                shared.clumps.as_entire_binding(),
                shared.tufts.as_entire_binding(),
                wind,
            )),
        ));
    }
    if groups.empty.is_none() {
        groups.empty = Some(device.create_bind_group(
            "grass_empty",
            &pipeline_cache.get_bind_group_layout(&layouts.empty),
            &[],
        ));
    }
    groups.shadow_view = view_uniforms.uniforms.binding().map(|view| {
        device.create_bind_group(
            "grass_shadow_view",
            &pipeline_cache.get_bind_group_layout(&layouts.shadow_view),
            &BindGroupEntries::single(view),
        )
    });
}
