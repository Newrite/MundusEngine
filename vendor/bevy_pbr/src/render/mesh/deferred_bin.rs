//! One current deferred bin. Only accepted private arguments bypass the stock tuple.
mod bindings;
use super::*;
use crate::{DrawPrepass, PreparedMaterial, PrepassViewBindGroup, RenderMaterialInstances};
use bevy_asset::UntypedAssetId;
use bevy_core_pipeline::prepass::{
    OpaqueNoLightmap3dBatchSetKey as BatchKey, OpaqueNoLightmap3dBinKey as BinKey,
    PreviousViewUniformOffset,
};
use bevy_render::{
    erased_render_asset::ErasedRenderAssets,
    material_bind_groups::MaterialBindGroupAllocators,
    render_phase::{
        BinnedPhaseItem, Draw, DrawError, DrawFunctions, PrivateUnbatchableBinDraw,
        RenderCommandState,
    },
    view::ViewUniformOffset,
};
use bindings::BoundBin;

/// Select only the two known G-buffer tuples. The phase also requires an armed native MDI eye.
pub fn install_deferred_static_bins(world: &mut World) {
    register::<Opaque3dDeferred>(world);
    register::<AlphaMask3dDeferred>(world);
}

fn register<P>(world: &mut World)
where
    P: BinnedPhaseItem<BatchSetKey = BatchKey, BinKey = BinKey> + CachedRenderPipelinePhaseItem,
{
    let stock = world
        .resource::<DrawFunctions<P>>()
        .read()
        .id::<DrawPrepass>();
    world.insert_resource(PrivateUnbatchableBinDraw::<P> {
        stock,
        command_type: TypeId::of::<RenderCommandState<P, DrawPrepass<DrawMaterialMesh>>>(),
        batch_function: |key| key.draw_function,
        draw: draw::<P>,
    });
}

struct Common<'w> {
    mesh: AssetId<Mesh>,
    pipeline: &'w RenderPipeline,
    view: &'w BindGroup,
    empty: &'w BindGroup,
    offsets: [u32; 2],
    offset_count: usize,
    vertex: &'w Buffer,
    vertex_offset: u64,
    index: &'w Buffer,
    index_range: core::ops::Range<u32>,
    format: IndexFormat,
    count: u32,
}

impl<'w> Common<'w> {
    fn resolve(world: &'w World, eye: Entity, key: &BatchKey, bin: &BinKey) -> Option<Self> {
        let cache = world.get_resource::<PipelineCache>()?;
        let pipeline = cache.get_render_pipeline(key.pipeline)?;
        if let Some(preprocess) = world.get_resource::<PreprocessPipelines>()
            && (world.get::<PreprocessBindGroups>(eye).is_none()
                || !preprocess
                    .pipelines_are_loaded(cache, world.get_resource::<GpuPreprocessingSupport>()?))
        {
            return None;
        }
        let mesh = bin.asset_id.try_typed::<Mesh>().ok()?;
        let allocator = world.get_resource::<MeshAllocator>()?;
        if allocator.mesh_slabs(&mesh) != Some(key.slabs) || key.material_bind_group_index.is_none()
        {
            return None;
        }
        let geometry = ShadowDrawGeometry::get(
            mesh,
            world.get_resource::<RenderAssets<RenderMesh>>()?,
            allocator,
        )?;
        let RenderMeshBufferInfo::Indexed {
            index_format,
            count,
        } = geometry.mesh.buffer_info
        else {
            return None;
        };
        if geometry.mesh.has_morph_targets()
            || geometry.mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            || geometry.mesh.primitive_topology() != PrimitiveTopology::TriangleList
        {
            return None;
        }
        let index = geometry.index?;
        if count == 0 || index.range.start.checked_add(count)? > index.range.end {
            return None;
        }
        let (vertex_offset, _) = static_instances::local_vertex_stream(
            geometry.vertex.range,
            geometry.mesh.layout.0.layout().array_stride,
        );
        let groups = world.get_resource::<PrepassViewBindGroup>()?;
        let (view, offsets, offset_count) = groups.binding(
            world.get::<ViewUniformOffset>(eye)?,
            world.get::<MotionVectorPrepass>(eye).is_some(),
            world.get::<PreviousViewUniformOffset>(eye),
        )?;
        Some(Self {
            mesh,
            pipeline,
            view,
            empty: &groups.empty_bind_group,
            offsets,
            offset_count,
            vertex: geometry.vertex.buffer,
            vertex_offset,
            index: index.buffer,
            index_range: index.range,
            format: index_format,
            count,
        })
    }
}

fn draw<'w, P: BinnedPhaseItem + CachedRenderPipelinePhaseItem>(
    world: &'w World,
    pass: &mut TrackedRenderPass<'w>,
    view: Entity,
    batch: &BatchKey,
    bin: &BinKey,
    items: &mut dyn Iterator<Item = P>,
    stock: &mut dyn Draw<P>,
) -> Result<(), DrawError> {
    let start = pass
        .private_bin_sampled()
        .then(bevy_platform::time::Instant::now);
    let setup_ns = || start.map_or(0, |t| t.elapsed().as_nanos().try_into().unwrap_or(u64::MAX));
    let current = (|| {
        let draws = world.get_resource::<StaticIndexedDraws>()?;
        if !draws.source.bulk_ready(view) {
            return None;
        }
        Some((
            Common::resolve(world, view, batch, bin)?,
            draws,
            world.get_resource::<StaticMeshInstanceBuffers>()?,
            world.get_resource::<RenderMeshInstances>()?,
            world.get_resource::<RenderMaterialInstances>()?,
            world.get_resource::<ErasedRenderAssets<PreparedMaterial>>()?,
            world.get_resource::<MaterialBindGroupAllocators>()?,
        ))
    })();
    let Some((common, draws, models, meshes, material_instances, materials, allocators)) = current
    else {
        let ns = setup_ns();
        let mut count = 0;
        for item in items {
            stock.draw(world, pass, view, &item)?;
            count += 1;
        }
        pass.record_private_bin([0, count], ns, 0);
        return Ok(());
    };
    let source = &*draws.source;
    let mut previous_material: Option<(UntypedAssetId, MaterialBindGroupSlot, &BindGroup)> = None;
    let mut bound = BoundBin::new();
    let mut counts = [0, 0];
    let mut material_resolves = 0;
    let ns = setup_ns();
    for item in items {
        let accepted = (|| {
            let entity = item.main_entity();
            if item.cached_pipeline() != batch.pipeline
                || !matches!(item.extra_index(), PhaseItemExtraIndex::None)
                || meshes.mesh_asset_id(entity) != Some(common.mesh)
            {
                return None;
            }
            let id = material_instances.instances.get(&entity)?.asset_id;
            let (_, material_slot, material) = match previous_material {
                Some(last) if last.0 == id => last,
                _ => {
                    material_resolves += 1;
                    let (binding, group) = prepared_material_binding(materials, allocators, id)?;
                    if Some(binding.group.0) != batch.material_bind_group_index {
                        return None;
                    }
                    let last = (id, binding.slot, group);
                    previous_material = Some(last);
                    last
                }
            };
            let (model, instances, slot) =
                models.deferred_model(entity, common.mesh, id, material_slot)?;
            let bound_instances = instances.end - instances.start;
            let (args, offset) = source.try_bulk_arguments(&StaticIndexedDraw {
                view,
                phase: TypeId::of::<P>(),
                pipeline: batch.pipeline,
                entity,
                mesh: common.mesh,
                first_index: common.index_range.start,
                index_end: common.index_range.end,
                index_count: common.count,
                index_buffer: common.index.id(),
                instances,
                slot: Some(slot),
            })?;
            Some((model, material, args, offset, bound_instances))
        })();
        let Some((model, material, args, offset, bound_instances)) = accepted else {
            counts[1] += 1;
            stock.draw(world, pass, view, &item)?;
            bound.stock();
            continue;
        };
        let bind = bound.accept(model.id(), material.id());
        if bind.common {
            pass.set_render_pipeline(common.pipeline);
            pass.set_bind_group(0, common.view, &common.offsets[..common.offset_count]);
            pass.set_bind_group(1, common.empty, &[]);
        }
        if bind.model {
            pass.set_bind_group(2, model, &[]);
        }
        if bind.material {
            pass.set_bind_group(3, material, &[]);
        }
        if bind.common {
            pass.set_vertex_buffer(0, common.vertex.slice(common.vertex_offset..));
            pass.set_index_buffer(common.index.slice(..), common.format);
        }
        draws.issued.fetch_add(1, Ordering::Relaxed);
        pass.draw_private_indexed_indirect(args, offset);
        if let Some(observer) = draws.observe_issue.as_deref() {
            observer(
                view,
                TypeId::of::<P>(),
                common.mesh,
                common.count,
                bound_instances,
                Some((args.id(), offset)),
            );
        }
        counts[0] += 1;
    }
    pass.record_private_bin(counts, ns, material_resolves);
    Ok(())
}
