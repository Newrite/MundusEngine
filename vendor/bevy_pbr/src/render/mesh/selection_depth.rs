//! Depth-only replay of one row per selected model part in the current eye.

use super::*;
use bevy_app::App;
use bevy_asset::Handle;
use bevy_camera::{MainPassResolutionOverride, Viewport};
use bevy_core_pipeline::prepass::{AlphaMask3dPrepass, Opaque3dPrepass};
use bevy_material::key::{ErasedMaterialPipelineKey, ErasedMeshPipelineKey};
use bevy_render::{
    camera::ExtractedCamera,
    erased_render_asset::ErasedRenderAssets,
    render_phase::{
        AddRenderCommand, BinnedPhaseItem, CachedRenderPipelinePhaseItem, DrawFunctions,
        SetItemPipeline, ViewBinnedRenderPhases, ViewSortedRenderPhases,
    },
    renderer::RenderContext,
    sync_world::MainEntity,
    view::ExtractedView,
};

/// One submitted part of a placement. A resident static batch contributes only
/// the specified row, measured from the beginning of its bound model range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionDepthDraw {
    pub entity: Entity,
    pub row: Option<u32>,
}

#[derive(Default)]
pub struct SelectionDepthPipelines {
    variants: DepthVariants,
    row_streams: Vec<(Buffer, [u32; 3])>,
    streams_used: usize,
    uploads: usize,
}

#[derive(Default)]
struct DepthVariants {
    depth_only: HashMap<CachedRenderPipelineId, CachedRenderPipelineId>,
    blended: HashMap<(CachedRenderPipelineId, MeshPipelineKey), CachedRenderPipelineId>,
}

#[derive(Default)]
pub struct SelectionDepthResult {
    pub draws: u64,
    pub index_references: u64,
    pub vertex_references: u64,
    pub row_uploads: usize,
    pub pending: bool,
}

#[derive(Resource)]
struct SelectMaskShader(Handle<Shader>);

type DrawSelection = (
    SetItemPipeline,
    SetPrepassViewBindGroup<0>,
    SetPrepassViewEmptyBindGroup<1>,
    SetMeshBindGroup<2>,
    SetMaterialBindGroup<3>,
    DrawMesh<true>,
);

pub fn install_selection_depth(app: &mut App) {
    embedded_asset!(app, "selection_depth.wesl");
    let shader = load_embedded_asset!(app, "selection_depth.wesl");
    app.sub_app_mut(bevy_render::RenderApp)
        .insert_resource(SelectMaskShader(shader))
        .add_render_command::<Opaque3dPrepass, DrawSelection>()
        .add_render_command::<AlphaMask3dPrepass, DrawSelection>()
        .add_render_command::<Opaque3dDeferred, DrawSelection>()
        .add_render_command::<AlphaMask3dDeferred, DrawSelection>()
        .add_render_command::<Transparent3d, DrawSelection>();
}

trait PrepassItem:
    BinnedPhaseItem<
        BatchSetKey = bevy_core_pipeline::prepass::OpaqueNoLightmap3dBatchSetKey,
        BinKey = bevy_core_pipeline::prepass::OpaqueNoLightmap3dBinKey,
    > + CachedRenderPipelinePhaseItem
{
    fn pipeline_mut(&mut self) -> &mut CachedRenderPipelineId;
}

macro_rules! prepass_items {
    ($($item:ty),+) => {$(
        impl PrepassItem for $item {
            fn pipeline_mut(&mut self) -> &mut CachedRenderPipelineId {
                &mut self.batch_set_key.pipeline
            }
        }
    )+};
}

prepass_items!(
    Opaque3dPrepass,
    AlphaMask3dPrepass,
    Opaque3dDeferred,
    AlphaMask3dDeferred
);

fn selection_pipeline(
    world: &World,
    pipelines: &mut DepthVariants,
    stock: CachedRenderPipelineId,
) -> CachedRenderPipelineId {
    let cache = world.resource::<PipelineCache>();
    *pipelines.depth_only.entry(stock).or_insert_with(|| {
        depth_pipeline(world, cache.get_render_pipeline_descriptor(stock).clone())
    })
}

fn depth_pipeline(world: &World, mut depth: RenderPipelineDescriptor) -> CachedRenderPipelineId {
    depth.label = Some("selected placement depth".into());
    if depth.vertex.shader_defs.iter().any(|def| matches!(def,
        ShaderDefVal::Bool(name, true)
        if matches!(name.as_ref(), "MAY_DISCARD" | "VISIBILITY_RANGE_DITHER" | "UNCLIPPED_DEPTH_ORTHO_EMULATION")
    )) {
        let fragment = depth.fragment.as_mut().expect("stock prepass fragment");
        fragment.shader = world.resource::<SelectMaskShader>().0.clone();
        fragment.targets.clear();
    } else {
        depth.fragment = None;
    }
    world
        .resource::<PipelineCache>()
        .queue_render_pipeline(depth)
}

#[expect(
    clippy::too_many_arguments,
    reason = "same-view depth replay of prepared render parts"
)]
pub fn draw_selection_depth(
    world: &World,
    eye: Entity,
    view: &ExtractedView,
    camera: &ExtractedCamera,
    resolution: Option<&MainPassResolutionOverride>,
    selection: &[(SelectionDepthDraw, Entity)],
    pipelines: &mut SelectionDepthPipelines,
    depth: &TextureView,
    ctx: &mut RenderContext<'_, '_>,
) -> SelectionDepthResult {
    pipelines.streams_used = 0;
    pipelines.uploads = 0;
    let color: Vec<_> = selection
        .iter()
        .map(|(part, _)| prepare_color_lod(world, eye, *part, pipelines))
        .collect();
    let SelectionDepthPipelines {
        variants,
        row_streams,
        uploads,
        ..
    } = pipelines;
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some("selected placement depth"),
        color_attachments: &[],
        depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: Some(Operations {
                load: LoadOp::Clear(0.),
                store: StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        ..default()
    });
    if let Some(viewport) =
        Viewport::from_viewport_and_override(camera.viewport.as_ref(), resolution)
    {
        pass.set_camera_viewport(&viewport);
    }
    pass.start_draw_census();
    let mut pending = false;
    for ((part, render), color) in selection.iter().zip(&color) {
        let prepared = if let Some((selected, pipeline, stream)) = color {
            let prepared = world
                .resource::<PipelineCache>()
                .get_render_pipeline(*pipeline);
            if let Some(prepared) = prepared {
                selected.record(
                    &mut pass,
                    *pipeline,
                    prepared,
                    stream.map(|index| &row_streams[index].0),
                );
            }
            Some(prepared.is_some())
        } else {
            replay::<Opaque3dPrepass>(world, eye, view, *part, *render, variants, &mut pass)
                .or_else(|| {
                    replay::<AlphaMask3dPrepass>(
                        world, eye, view, *part, *render, variants, &mut pass,
                    )
                })
                .or_else(|| {
                    replay::<Opaque3dDeferred>(
                        world, eye, view, *part, *render, variants, &mut pass,
                    )
                })
                .or_else(|| {
                    replay::<AlphaMask3dDeferred>(
                        world, eye, view, *part, *render, variants, &mut pass,
                    )
                })
                .or_else(|| replay_blended(world, eye, view, *part, *render, variants, &mut pass))
        };
        pending |= prepared == Some(false);
    }
    let counts = pass.end_draw_census().expect("selected depth pass census");
    SelectionDepthResult {
        draws: counts.direct_draws,
        index_references: counts.direct_index_references,
        vertex_references: counts.direct_vertex_references,
        row_uploads: *uploads,
        pending,
    }
}

fn prepare_color_lod<'w>(
    world: &'w World,
    eye: Entity,
    part: SelectionDepthDraw,
    pipelines: &mut SelectionDepthPipelines,
) -> Option<(
    deferred_static::gpu_scene::SelectedColorDraw<'w>,
    CachedRenderPipelineId,
    Option<usize>,
)> {
    let (selected, stream) = bind_selected_color_row(world, eye, part, pipelines)?;
    let pipeline = selection_pipeline(world, &mut pipelines.variants, selected.pipeline());
    Some((selected, pipeline, stream))
}

fn bind_selected_color_row<'w>(
    world: &'w World, eye: Entity, part: SelectionDepthDraw, pipelines: &mut SelectionDepthPipelines,
) -> Option<(deferred_static::gpu_scene::SelectedColorDraw<'w>, Option<usize>)> {
    let selected =
        deferred_static::gpu_scene::selected_color_draw(world, eye, part.entity.into(), part.row?)?;
    let stream = selected.row_stream().map(|row| {
        let index = pipelines.streams_used;
        pipelines.streams_used += 1;
        if index == pipelines.row_streams.len() {
            let buffer =
                world
                    .resource::<RenderDevice>()
                    .create_buffer_with_data(&BufferInitDescriptor {
                        label: Some("selected static color row"),
                        usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
                        contents: bytemuck::bytes_of(&row),
                    });
            pipelines.row_streams.push((buffer, row));
            pipelines.uploads += 1;
        } else if pipelines.row_streams[index].1 != row {
            let (buffer, current) = &mut pipelines.row_streams[index];
            world
                .resource::<RenderQueue>()
                .write_buffer(buffer, 0, bytemuck::bytes_of(&row));
            *current = row;
            pipelines.uploads += 1;
        }
        index
    });
    Some((selected, stream))
}

fn prepared_prepass<P: PrepassItem>(
    world: &World,
    eye: Entity,
    view: &ExtractedView,
    part: SelectionDepthDraw,
    render: Entity,
) -> Option<P> {
    let phase = world
        .resource::<ViewBinnedRenderPhases<P>>()
        .get(&view.retained_view_entity)?;
    let main = MainEntity::from(part.entity);
    let mut item = phase.prepared_direct_member(main, render).or_else(|| {
        part.row
            .and_then(|_| phase.prepared_model_alias(main, render))
    })?;
    if let Some(row) = part.row {
        let mesh = world.resource::<RenderMeshInstances>().mesh_asset_id(main);
        let buffers = world.resource::<StaticMeshInstanceBuffers>();
        if !matches!(
            buffers.draw_in_view(&item, mesh, Some(eye)),
            static_instances::Draw::Ready(_, _)
        ) {
            return None;
        }
        *item.batch_range_mut() = row..row.checked_add(1)?;
    }
    Some(item)
}

fn replay<'w, P: PrepassItem>(
    world: &'w World,
    eye: Entity,
    view: &ExtractedView,
    part: SelectionDepthDraw,
    render: Entity,
    pipelines: &mut DepthVariants,
    pass: &mut TrackedRenderPass<'w>,
) -> Option<bool> {
    let mut item = prepared_prepass::<P>(world, eye, view, part, render)?;
    let cache = world.resource::<PipelineCache>();
    let stock = item.cached_pipeline();
    if cache.get_render_pipeline(stock).is_none() {
        return Some(false);
    }
    let pipeline = selection_pipeline(world, pipelines, stock);
    if cache.get_render_pipeline(pipeline).is_none() {
        return Some(false);
    }
    *item.pipeline_mut() = pipeline;
    draw(world, eye, &item, pass);
    Some(true)
}

fn replay_blended<'w>(
    world: &'w World,
    eye: Entity,
    view: &ExtractedView,
    part: SelectionDepthDraw,
    render: Entity,
    pipelines: &mut DepthVariants,
    pass: &mut TrackedRenderPass<'w>,
) -> Option<bool> {
    let main = MainEntity::from(part.entity);
    let phase = world
        .resource::<ViewSortedRenderPhases<Transparent3d>>()
        .get(&view.retained_view_entity)?;
    let stock = phase.items.get(&(render, main))?;
    let (row, extra_index) = phase.prepared_direct_row((render, main))?;
    let materials = world.resource::<ErasedRenderAssets<PreparedMaterial>>();
    let material = world
        .resource::<RenderMaterialInstances>()
        .mesh_material(main)?;
    if material.type_id() != TypeId::of::<StandardMaterial>() {
        return None;
    }
    let properties = &materials.get(material)?.properties;
    let view_key = *world
        .resource::<ViewKeyPrepassCache>()
        .get(&view.retained_view_entity)?;
    let mesh_id = world
        .resource::<RenderMeshInstances>()
        .mesh_asset_id(main)?;
    let mesh = world.resource::<RenderAssets<RenderMesh>>().get(mesh_id)?;
    let mut mesh_key = view_key
        | MeshPipelineKey::from_bits_retain(mesh.key_bits.bits())
        | MeshPipelineKey::MAY_DISCARD
        | MeshPipelineKey::PREPASS_READS_MATERIAL;
    if world
        .resource::<RenderVisibilityRanges>()
        .entity_has_crossfading_visibility_ranges(main)
    {
        mesh_key |= MeshPipelineKey::VISIBILITY_RANGE_DITHER;
    }
    let cache_key = (stock.pipeline, mesh_key);
    let pipeline = match pipelines.blended.entry(cache_key) {
        Entry::Occupied(entry) => *entry.get(),
        Entry::Vacant(entry) => {
            let specializer = PrepassPipelineSpecializer {
                pipeline: world.resource::<PrepassPipeline>().clone(),
                properties: properties.clone(),
            };
            let key = ErasedMaterialPipelineKey {
                type_id: TypeId::of::<StandardMaterial>(),
                mesh_key: ErasedMeshPipelineKey::new(mesh_key),
                material_key: properties.material_key.clone(),
            };
            let descriptor = match specializer.specialize(key, &mesh.layout) {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    error!(
                        ?error,
                        "selected blended placement depth specialization failed"
                    );
                    return None;
                }
            };
            *entry.insert(depth_pipeline(world, descriptor))
        }
    };
    if world
        .resource::<PipelineCache>()
        .get_render_pipeline(pipeline)
        .is_none()
    {
        return Some(false);
    }
    let item = Transparent3d {
        sorting_info: stock.sorting_info,
        distance: stock.distance,
        pipeline,
        entity: stock.entity,
        draw_function: stock.draw_function,
        batch_range: row..row + 1,
        extra_index,
        indexed: stock.indexed,
    };
    draw(world, eye, &item, pass);
    Some(true)
}

fn draw<'w, P: PhaseItem + CachedRenderPipelinePhaseItem>(
    world: &'w World,
    eye: Entity,
    item: &P,
    pass: &mut TrackedRenderPass<'w>,
) {
    let mut functions = world.resource::<DrawFunctions<P>>().write();
    let id = functions.id::<DrawSelection>();
    functions.prepare(world);
    if let Err(error) = functions
        .get_mut(id)
        .expect("selection depth command")
        .draw(world, pass, eye, item)
    {
        error!(?error, "selected placement depth draw failed");
    }
}

#[cfg(feature = "render-debug")]
pub(super) type DrawSelectedForward = (
    SetItemPipeline,
    crate::SetMeshViewBindGroup<0>,
    crate::SetMeshViewBindingArrayBindGroup<1>,
    SetMeshBindGroup<2>,
    SetMaterialBindGroup<3>,
    DrawMesh<true>,
);

#[cfg(feature = "render-debug")]
pub(super) fn prepare_diagnostic_rows<'w>(
    world: &'w World,
    eye: Entity,
    selection: &[SelectionDepthDraw],
    buffers: &mut SelectionDepthPipelines,
) -> Vec<Option<(deferred_static::gpu_scene::SelectedColorDraw<'w>, Option<usize>)>> {
    buffers.streams_used = 0;
    buffers.uploads = 0;
    selection.iter().map(|&part| bind_selected_color_row(world, eye, part, buffers)).collect()
}

#[cfg(feature = "render-debug")]
pub(super) fn replay_diagnostic_rows<'w>(
    world: &'w World,
    eye: Entity,
    view: &ExtractedView,
    selection: &[SelectionDepthDraw],
    packed: &[Option<(deferred_static::gpu_scene::SelectedColorDraw<'w>, Option<usize>)>],
    buffers: &'w SelectionDepthPipelines,
    pass: &mut TrackedRenderPass<'w>,
) -> Result<usize, bevy_render::render_phase::DrawError> {
    use bevy_core_pipeline::core_3d::{AlphaMask3d, Opaque3d};
    use crate::{DrawMaterial, prepass::DrawPrepass};

    fn forward<'w, P: BinnedPhaseItem>(
        world: &'w World,
        eye: Entity,
        view: &ExtractedView,
        part: SelectionDepthDraw,
        pass: &mut TrackedRenderPass<'w>,
    ) -> Option<Result<(), bevy_render::render_phase::DrawError>> {
        let phase = world.resource::<ViewBinnedRenderPhases<P>>().get(&view.retained_view_entity)?;
        let main = MainEntity::from(part.entity);
        let mut item = phase.prepared_direct_member(main, Entity::PLACEHOLDER).or_else(|| {
            part.row.and_then(|_| phase.prepared_model_alias(main, Entity::PLACEHOLDER))
        })?;
        if let Some(row) = part.row {
            let mesh = world.resource::<RenderMeshInstances>().mesh_asset_id(main);
            let models = world.resource::<StaticMeshInstanceBuffers>();
            if !matches!(models.draw_in_view(&item, mesh, Some(eye)), static_instances::Draw::Ready(_, _)) {
                return None;
            }
            *item.batch_range_mut() = row..row.checked_add(1)?;
        }
        let mut functions = world.resource::<DrawFunctions<P>>().write();
        if functions.get_id::<DrawMaterial>() != Some(item.draw_function()) {
            return None;
        }
        functions.prepare(world);
        let id = functions.id::<DrawSelectedForward>();
        Some(functions.get_mut(id)?.draw(world, pass, eye, &item))
    }

    fn deferred<'w, P: PrepassItem>(
        world: &'w World,
        eye: Entity,
        view: &ExtractedView,
        part: SelectionDepthDraw,
        pass: &mut TrackedRenderPass<'w>,
    ) -> Option<Result<(), bevy_render::render_phase::DrawError>> {
        let item = prepared_prepass::<P>(world, eye, view, part, Entity::PLACEHOLDER)?;
        let mut functions = world.resource::<DrawFunctions<P>>().write();
        if functions.get_id::<DrawPrepass>() != Some(item.draw_function()) {
            return None;
        }
        // The selected depth command binds one relative static row and shares the
        // regular prepass vertex/material bind groups.
        functions.prepare(world);
        let id = functions.id::<DrawSelection>();
        Some(functions.get_mut(id)?.draw(world, pass, eye, &item))
    }

    let cache = world.resource::<PipelineCache>();
    let mut resolved = 0;
    for (&part, packed) in selection.iter().zip(packed) {
        if let Some((packed, stream)) = packed {
            if let Some(pipeline) = cache.get_render_pipeline(packed.pipeline()) {
                let before = pass.draw_census().expect("selected geometry census").draws;
                packed.record(pass, packed.pipeline(), pipeline, stream.map(|index| &buffers.row_streams[index].0));
                if pass.draw_census().expect("selected geometry census").draws > before {
                    let receipt = &packed.mesh_receipt;
                    pass.record_mesh_draw(bevy_render::render_phase::MeshDrawReceipt {
                        entity: receipt.entity,
                        source: receipt.source,
                        emitted: receipt.emitted,
                        index_references: receipt.index_references,
                    });
                }
                resolved += 1;
            }
        } else if let Some(result) = deferred::<Opaque3dDeferred>(world, eye, view, part, pass)
            .or_else(|| deferred::<AlphaMask3dDeferred>(world, eye, view, part, pass))
            .or_else(|| forward::<Opaque3d>(world, eye, view, part, pass))
            .or_else(|| forward::<AlphaMask3d>(world, eye, view, part, pass))
        {
            result?;
            resolved += 1;
        }
    }
    Ok(resolved)
}
