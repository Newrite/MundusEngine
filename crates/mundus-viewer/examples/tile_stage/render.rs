use bevy::{
    pbr::{
        DrawDepthOnlyPrepass, DrawPrepass, DrawShadowMesh, MeshInputUniform, MeshUniform,
        PreparedMaterial, RenderMaterialInstances, RenderMeshInstances, Shadow, ShadowView,
        ViewShadowBindings,
    },
    prelude::*,
    render::{
        batching::gpu_preprocessing::{
            BatchedInstanceBuffers, PhaseBatchedInstanceBuffers, PreprocessWorkItemBuffers,
        },
        erased_render_asset::ErasedRenderAssets,
        material_bind_groups::MaterialBindGroupAllocators,
        mesh::allocator::MeshAllocator,
        render_asset::RenderAssets,
        render_phase::{
            DrawFunctionId, DrawFunctions, PhaseItem, PhaseItemExtraIndex, ViewBinnedRenderPhases,
        },
        render_resource::{
            BindGroupId, BufferId, PipelineCache, RenderPipelineId, SamplerId, Texture, TextureId,
            TextureViewId,
        },
        renderer::{RenderContext, RenderQueue, ViewQuery},
        texture::GpuImage,
        view::{ExtractedView, RetainedViewEntity, ViewUniformOffset},
    },
};
use serde::Serialize;
use std::{
    any::TypeId,
    collections::BTreeSet,
    ops::Range,
    sync::{Arc, Mutex},
};

use super::{STOCK_SIDE, Settings, TILE_SIDE, raster_binding, readback, scene};
use crate::{
    tile_coverage::TileGrid,
    tile_crop::TileCrop,
    tile_pages::{CalibratedTileCost, PageRevision, TileAdmission, TilePages, TileWork},
};

#[derive(Resource, Default, Clone)]
pub(super) struct ReportSlot(Arc<ReportState>);

#[derive(Default)]
struct ReportState {
    outcome: Mutex<Option<Result<Report, String>>>,
    first_gates: Mutex<BTreeSet<&'static str>>,
}

struct Gate {
    name: &'static str,
    detail: String,
}

impl Gate {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            detail: String::new(),
        }
    }

    fn detail(name: &'static str, detail: String) -> Self {
        Self { name, detail }
    }
}

impl ReportSlot {
    pub fn take(&self) -> Option<Result<Report, String>> {
        self.0.outcome.lock().expect("tile report slot").take()
    }

    fn report(&self, value: Result<Report, String>) {
        *self.0.outcome.lock().expect("tile report slot") = Some(value);
    }

    fn gate(&self, gate: Gate) {
        if self
            .0
            .first_gates
            .lock()
            .expect("tile readiness gates")
            .insert(gate.name)
        {
            info!(gate = gate.name, detail = %gate.detail, "tile staging readiness");
        }
    }
}

#[derive(Serialize)]
pub(super) struct Report {
    pub accepted: bool,
    cropped_at: [u32; 2],
    tile_side: u32,
    stock_clip_from_world: [f32; 16],
    tile_clip_from_world: [f32; 16],
    stock_allocation: String,
    private_allocations: [String; 2],
    prepared_alpha_allocation: String,
    prepared_alpha_view: String,
    prepared_alpha_sampler: String,
    prepared_draw_ranges: [Range<u32>; 2],
    prepared_draw_generations: [String; 2],
    draw_counts: [u64; 2],
    estimated_gpu_upper_bound_ns: u128,
    staging_bytes: u64,
    period_ns: f32,
    raw_ticks: [u64; 4],
    gpu_ns: [f64; 2],
    stock_difference_words: usize,
    negative_difference_words: usize,
    foreground_in_card_interior: usize,
    holes_in_card_interior: usize,
    revoke_before_ack: bool,
    completion_current: bool,
}

#[derive(Resource, Clone, Copy)]
struct CropView {
    source: Entity,
    view: Entity,
    rectangle: TileCrop,
    stock: Mat4,
    tile: Mat4,
}

pub(super) fn prepare_crop(world: &mut World) {
    let previous = world.remove_resource::<CropView>();
    let (source, view, rectangle, stock, tile) = match crop_inputs(world) {
        Ok(inputs) => inputs,
        Err(gate) => {
            world.resource::<ReportSlot>().gate(gate);
            if let Some(previous) = previous {
                world.despawn(previous.view);
            }
            return;
        }
    };
    let entity = if let Some(previous) = previous.filter(|old| world.get_entity(old.view).is_ok()) {
        world.entity_mut(previous.view).insert(view);
        previous.view
    } else {
        world.spawn(view).id()
    };
    world.insert_resource(CropView {
        source,
        view: entity,
        rectangle,
        stock,
        tile,
    });
    world
        .resource::<ReportSlot>()
        .gate(Gate::new("crop_view_ready"));
}

fn crop_inputs(world: &mut World) -> Result<(Entity, ExtractedView, TileCrop, Mat4, Mat4), Gate> {
    let scene = world
        .get_resource::<scene::Sources>()
        .ok_or_else(|| Gate::new("fixture_scene_extraction"))?;
    let (camera, light) = (scene.camera, scene.light);
    let center = (STOCK_SIDE - TILE_SIDE) / 2;
    let crop = TileCrop::new(STOCK_SIDE, center, center, TILE_SIDE)
        .ok_or_else(|| Gate::new("fixture_crop_bounds"))?;
    let mut views = world.query_filtered::<(Entity, &ExtractedView), With<ShadowView>>();
    let candidate = views.iter(world).find(|(_, view)| {
        let retained = view.retained_view_entity;
        retained.main_entity.id() == light
            && retained.subview_index == 3
            && retained
                .auxiliary_entity
                .is_some_and(|owner| owner.id() == camera)
    });
    let (source_id, source) = candidate.ok_or_else(|| {
        Gate::detail(
            "stock_c3_view",
            format!(
                "camera={camera:?}, sun={light:?}, stock_views={}",
                views.iter(world).count()
            ),
        )
    })?;
    let [scale, x, y] = crop.clip_remap();
    let remap = Mat4::from_cols(
        Vec4::X * scale,
        Vec4::Y * scale,
        Vec4::Z,
        Vec4::new(x, y, 0., 1.),
    );
    let stock = source
        .clip_from_world
        .unwrap_or_else(|| source.clip_from_view * source.world_from_view.to_matrix().inverse());
    let tile = remap * stock;
    if !stock.is_finite()
        || !tile.is_finite()
        || source.clip_from_view.w_axis.w != 1.
        || source.viewport != UVec4::new(0, 0, STOCK_SIDE, STOCK_SIDE)
    {
        return Err(Gate::detail(
            "stock_projection",
            format!(
                "viewport={:?}, clip_view={:?}",
                source.viewport, source.clip_from_view
            ),
        ));
    }
    let view = ExtractedView {
        retained_view_entity: RetainedViewEntity::new(light.into(), Some(camera.into()), u32::MAX),
        clip_from_view: remap * source.clip_from_view,
        world_from_view: source.world_from_view,
        clip_from_world: Some(tile),
        target_format: source.target_format,
        viewport: UVec4::new(0, 0, crop.side(), crop.side()),
        color_grading: source.color_grading.clone(),
        invert_culling: source.invert_culling,
    };
    Ok((source_id, view, crop, stock, tile))
}

#[derive(Debug, PartialEq, Eq)]
struct DrawGeneration {
    entity: Entity,
    mesh: AssetId<Mesh>,
    material_asset: AssetId<StandardMaterial>,
    world_from_local: [u32; 12],
    input_index: u32,
    input_buffer: BufferId,
    instance_buffers: ShadowInstanceBuffers,
    command: DrawFunctionId,
    pipeline: RenderPipelineId,
    material: Option<BindGroupId>,
    vertex: BufferId,
    index: BufferId,
    vertices: Range<u32>,
    indices: Range<u32>,
    instances: Range<u32>,
    extra_index: PhaseItemExtraIndex,
}

/// Bevy swaps the two prepared shadow allocations in collect_buffers_for_phase.
/// Each submitted draw still identifies its actual active allocation and range.
#[derive(Clone, Copy, Debug, Eq)]
struct ShadowInstanceBuffers {
    active: BufferId,
    standby: BufferId,
}

impl PartialEq for ShadowInstanceBuffers {
    fn eq(&self, other: &Self) -> bool {
        let same = self.active == other.active && self.standby == other.standby;
        let swapped = self.active == other.standby && self.standby == other.active;
        same || swapped
    }
}

struct PreparedDraw {
    item: Shadow,
    generation: DrawGeneration,
    masked: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct AlphaGeneration {
    texture: TextureId,
    view: TextureViewId,
    sampler: SamplerId,
}

fn prepared_draws(
    world: &World,
    scene: &scene::Sources,
    crop: CropView,
) -> Result<(Vec<PreparedDraw>, AlphaGeneration), Gate> {
    let view = world
        .get::<ExtractedView>(crop.source)
        .ok_or_else(|| Gate::new("stock_extracted_view"))?;
    world
        .get::<ViewUniformOffset>(crop.view)
        .ok_or_else(|| Gate::new("private_view_uniform"))?;
    let phase = world
        .resource::<ViewBinnedRenderPhases<Shadow>>()
        .get(&view.retained_view_entity)
        .ok_or_else(|| Gate::new("stock_shadow_phase"))?;
    if !phase.multidrawable_meshes.is_empty()
        || !phase.unbatchable_meshes.is_empty()
        || !phase.non_mesh_items.is_empty()
    {
        return Err(Gate::detail(
            "non_direct_shadow_bins",
            format!(
                "multi={} unbatchable={} non_mesh={} direct_bins={}",
                phase.multidrawable_meshes.len(),
                phase.unbatchable_meshes.len(),
                phase.non_mesh_items.len(),
                phase.batchable_meshes.len()
            ),
        ));
    }
    let functions = world.resource::<DrawFunctions<Shadow>>().read();
    let depth_only_command = functions
        .get_id::<DrawDepthOnlyPrepass<DrawShadowMesh>>()
        .ok_or_else(|| Gate::new("registered_depth_only_shadow_command"))?;
    let material_command = functions
        .get_id::<DrawPrepass<DrawShadowMesh>>()
        .ok_or_else(|| Gate::new("registered_material_shadow_command"))?;
    let meshes = world.resource::<RenderMeshInstances>();
    if !matches!(meshes, RenderMeshInstances::GpuBuilding(_)) {
        return Err(Gate::new("gpu_mesh_instance_preprocessing"));
    }
    let buffers = world
        .get_resource::<BatchedInstanceBuffers<MeshUniform, MeshInputUniform>>()
        .ok_or_else(|| Gate::new("preprocessing_buffers"))?;
    let input_buffer = buffers
        .current_input_buffer
        .buffer()
        .buffer()
        .ok_or_else(|| Gate::new("preprocessing_input_buffer"))?
        .id();
    let shadow_buffers = buffers
        .phase_instance_buffers
        .get(&TypeId::of::<Shadow>())
        .ok_or_else(|| Gate::new("shadow_phase_buffers"))?;
    let instance_buffer = shadow_buffers
        .data_buffer
        .buffer()
        .ok_or_else(|| Gate::new("shadow_instance_buffer"))?
        .id();
    let standby = world
        .get_resource::<PhaseBatchedInstanceBuffers<Shadow, MeshUniform>>()
        .and_then(|phase| phase.buffers.data_buffer.buffer())
        .ok_or_else(|| Gate::new("shadow_standby_instance_buffer"))?
        .id();
    let instance_buffers = ShadowInstanceBuffers {
        active: instance_buffer,
        standby,
    };
    let Some(PreprocessWorkItemBuffers::Direct(work_items)) = shadow_buffers
        .work_item_buffers
        .get(&view.retained_view_entity)
    else {
        return Err(Gate::new("stock_direct_preprocess_buffer"));
    };
    if work_items.values().len() != 2 {
        return Err(Gate::detail(
            "stock_direct_preprocess_count",
            format!(
                "work_items={} direct_bins={}",
                work_items.values().len(),
                phase.batchable_meshes.len()
            ),
        ));
    }
    let material_instances = world.resource::<RenderMaterialInstances>();
    let materials = world.resource::<ErasedRenderAssets<PreparedMaterial>>();
    let allocator = world.resource::<MeshAllocator>();
    let pipelines = world.resource::<PipelineCache>();
    let allocators = world.resource::<MaterialBindGroupAllocators>();
    let material_allocator = allocators
        .get(&TypeId::of::<StandardMaterial>())
        .ok_or_else(|| Gate::new("pbr_material_allocator"))?;
    let alpha = world
        .resource::<RenderAssets<GpuImage>>()
        .get(scene.alpha)
        .ok_or_else(|| Gate::new("prepared_alpha_image"))?;
    if !alpha.had_data || alpha.texture.mip_level_count() != 1 || alpha.texture.sample_count() != 1
    {
        return Err(Gate::detail(
            "alpha_image_layout",
            format!(
                "has_data={} mips={} samples={}",
                alpha.had_data,
                alpha.texture.mip_level_count(),
                alpha.texture.sample_count()
            ),
        ));
    }
    let (view, sampler) =
        raster_binding::prepared_pair(scene.materials[1], alpha, materials, allocators)
            .ok_or_else(|| Gate::new("physically_bound_alpha_view_and_sampler"))?;

    let mut draws = Vec::with_capacity(2);
    let mut seen = [false; 2];
    let mut accepted = Ok(());
    phase.visit_direct_batches_while(|batch, bin, item| {
        let mut accept = || -> Result<(), Gate> {
            let main = item.representative_entity.1;
            let i = scene
                .casters
                .iter()
                .position(|&entity| entity == main.id())
                .ok_or_else(|| Gate::detail("unexpected_caster", format!("{main:?}")))?;
            let mesh = meshes.render_mesh_queue_data(main).ok_or_else(|| Gate::new("prepared_caster_instance"))?;
            let input_index = mesh.current_uniform_index.0;
            let command = batch.draw_function;
            let reads_material = command == material_command;
            // The stock queue can use the material command for an opaque caster
            // when the specialized shader reads material or emulates unclipped depth.
            let stock_command = reads_material || (i == 0 && command == depth_only_command);
            if seen[i]
                || !stock_command
                || item.instance_range.len() != 1
                || !matches!(item.extra_index, PhaseItemExtraIndex::None)
                || bin.asset_id != scene.meshes[i].untyped()
                || mesh.mesh_asset_id() != scene.meshes[i]
            {
                return Err(Gate::detail("direct_draw_item", format!(
                    "caster={i} seen={} command={command:?} depth_only={depth_only_command:?} material={material_command:?} range={:?} extra={:?} bin={:?} mesh={:?}",
                    seen[i], item.instance_range, item.extra_index,
                    bin.asset_id, mesh.mesh_asset_id()
                )));
            }
            if !work_items.values().iter().any(|work| {
                    work.input_index == input_index
                        && work.output_or_indirect_parameters_index == item.instance_range.start
                })
            {
                return Err(Gate::detail("direct_preprocess_mapping", format!(
                    "caster={i} input={input_index} output={:?} work={:?}", item.instance_range,
                    work_items.values().iter().map(|work| [work.input_index, work.output_or_indirect_parameters_index]).collect::<Vec<_>>()
                )));
            }
            let material = material_instances.instances.get(&main).ok_or_else(|| Gate::new("caster_material_instance"))?;
            if material.asset_id != scene.materials[i].untyped() {
                return Err(Gate::detail("caster_material_identity", format!("caster={i} asset={:?}", material.asset_id)));
            }
            let prepared = materials.get(material.asset_id).ok_or_else(|| Gate::new("prepared_caster_material"))?;
            match (i, prepared.properties.alpha_mode) {
                (0, AlphaMode::Opaque) => {}
                (1, AlphaMode::Mask(cutoff)) if cutoff.to_bits() == 0.5_f32.to_bits() => {}
                _ => return Err(Gate::detail("caster_alpha_mode", format!("caster={i} mode={:?}", prepared.properties.alpha_mode))),
            }
            let expected_group = reads_material.then_some(prepared.binding.group.0);
            if batch.material_bind_group_index != expected_group {
                return Err(Gate::detail("stock_shadow_material_binding", format!(
                    "caster={i} command={command:?} group={:?} expected={expected_group:?}", batch.material_bind_group_index
                )));
            }
            let material = if reads_material {
                Some(
                    material_allocator
                        .get(prepared.binding.group).ok_or_else(|| Gate::new("shadow_material_slot"))?
                        .bind_group().ok_or_else(|| Gate::new("shadow_material_bind_group"))?
                        .id(),
                )
            } else {
                None
            };
            let vertex = allocator.mesh_vertex_slice(&scene.meshes[i]).ok_or_else(|| Gate::new("caster_vertex_allocation"))?;
            let index = allocator.mesh_index_slice(&scene.meshes[i]).ok_or_else(|| Gate::new("caster_index_allocation"))?;
            let pipeline = pipelines.get_render_pipeline(batch.pipeline).ok_or_else(|| Gate::new("stock_shadow_pipeline"))?.id();
            let input = buffers.current_input_buffer.get(input_index).ok_or_else(|| Gate::new("caster_input_uniform"))?;
            seen[i] = true;
            draws.push(PreparedDraw {
                item: Shadow {
                    batch_set_key: batch.clone(),
                    bin_key: bin.clone(),
                    representative_entity: item.representative_entity,
                    batch_range: item.instance_range.clone(),
                    extra_index: item.extra_index.clone(),
                },
                generation: DrawGeneration {
                    entity: item.representative_entity.0,
                    mesh: scene.meshes[i],
                    material_asset: scene.materials[i],
                    world_from_local: std::array::from_fn(|j| {
                        input.world_from_local[j / 4][j % 4].to_bits()
                    }),
                    input_index,
                    input_buffer,
                    instance_buffers,
                    command,
                    pipeline,
                    material,
                    vertex: vertex.buffer.id(),
                    index: index.buffer.id(),
                    vertices: vertex.range,
                    indices: index.range,
                    instances: item.instance_range.clone(),
                    extra_index: item.extra_index.clone(),
                },
                masked: i == 1,
            });
            Ok(())
        };
        accepted = accept();
        accepted.is_ok()
    });
    accepted?;
    if seen != [true; 2] {
        return Err(Gate::detail(
            "direct_shadow_draw_count",
            format!("seen={seen:?}"),
        ));
    }
    Ok((
        draws,
        AlphaGeneration {
            texture: alpha.texture.id(),
            view,
            sampler,
        },
    ))
}

struct Active {
    crop: CropView,
    prepared: Vec<PreparedDraw>,
    alpha: AlphaGeneration,
    stock: TextureId,
    private: [Texture; 2],
    draw_counts: [u64; 2],
    catalog: TilePages<u8>,
    admission: TileAdmission,
    work: TileWork,
    mapped: readback::PendingMap,
    period_ns: f32,
}

#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    Waiting(Box<Active>),
    Finished,
}

#[derive(Resource, Default)]
pub(super) struct Staging(Mutex<Stage>);

pub(super) fn probe(
    world: &World,
    eye: ViewQuery<(&ExtractedView, Option<&ViewShadowBindings>)>,
    mut ctx: RenderContext,
) {
    let report = world.resource::<ReportSlot>();
    let Some(scene) = world.get_resource::<scene::Sources>() else {
        report.gate(Gate::new("fixture_scene_extraction"));
        return;
    };
    let (eye, bindings) = eye.into_inner();
    if eye.retained_view_entity.main_entity.id() != scene.camera
        || eye.retained_view_entity.auxiliary_entity.is_some()
    {
        return;
    }
    report.gate(Gate::new("main_camera_render_probe"));
    let Some(bindings) = bindings else {
        report.gate(Gate::new("main_camera_shadow_bindings"));
        return;
    };
    let settings = world.resource::<Settings>();
    let mut stage = world
        .resource::<Staging>()
        .0
        .lock()
        .expect("tile staging state");
    match &mut *stage {
        Stage::Finished => {}
        Stage::Waiting(active) => {
            let ready = active.mapped.lock().expect("tile map slot").take();
            let Some(ready) = ready else {
                report.gate(Gate::new("gpu_readback_pending"));
                return;
            };
            let current = || -> Result<bool, Gate> {
                let crop = world
                    .get_resource::<CropView>()
                    .copied()
                    .ok_or_else(|| Gate::new("crop_view_at_acknowledgement"))?;
                let (draws, alpha) = prepared_draws(world, scene, crop)?;
                let bits = |matrix: Mat4| matrix.to_cols_array().map(f32::to_bits);
                let view_matches = active.crop.source == crop.source
                    && bits(active.crop.stock) == bits(crop.stock)
                    && bits(active.crop.tile) == bits(crop.tile);
                let alpha_matches = alpha == active.alpha;
                let depth_matches = bindings.directional_light_depth_texture.id() == active.stock;
                let draws_match = draws
                    .iter()
                    .map(|draw| &draw.generation)
                    .eq(active.prepared.iter().map(|draw| &draw.generation));
                if !view_matches || !alpha_matches || !depth_matches || !draws_match {
                    report.gate(Gate::detail("generation_at_acknowledgement", format!(
                        "view={view_matches} alpha={alpha_matches} depth={depth_matches} draws={draws_match}"
                    )));
                }
                Ok(view_matches && alpha_matches && depth_matches && draws_match)
            };
            let current = current().unwrap_or_else(|gate| {
                report.gate(gate);
                false
            });
            let rebound = std::mem::take(&mut *stage);
            let Stage::Waiting(active) = rebound else {
                unreachable!()
            };
            report.report(ready.and_then(|data| finish(*active, current, data, settings)));
            *stage = Stage::Finished;
        }
        Stage::Idle => {
            let Some(crop) = world.get_resource::<CropView>().copied() else {
                report.gate(Gate::new("crop_view_in_render_graph"));
                return;
            };
            let (draws, alpha) = match prepared_draws(world, scene, crop) {
                Ok(ready) => ready,
                Err(gate) => {
                    report.gate(gate);
                    return;
                }
            };
            report.gate(Gate::new("stock_draws_prepared"));
            match submit(world, &mut ctx, bindings, settings, crop, draws, alpha) {
                Ok(active) => *stage = Stage::Waiting(Box::new(active)),
                Err(error) => {
                    report.report(Err(error));
                    *stage = Stage::Finished;
                }
            }
        }
    }
}

fn submit(
    world: &World,
    ctx: &mut RenderContext,
    bindings: &ViewShadowBindings,
    settings: &Settings,
    crop: CropView,
    prepared: Vec<PreparedDraw>,
    alpha: AlphaGeneration,
) -> Result<Active, String> {
    let stock = &bindings.directional_light_depth_texture;
    let depth = world
        .get::<ShadowView>(crop.source)
        .and_then(|view| view.depth_attachment.depth_stencil_views.depth_only_view())
        .ok_or("missing stock shadow depth view")?;
    let device = ctx.render_device();
    if stock.width() != STOCK_SIDE
        || stock.height() != STOCK_SIDE
        || stock.sample_count() != 1
        || stock.format() != wgpu::TextureFormat::Depth32Float
        || !stock.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || !device.features().contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        return Err("unsupported stock depth or timestamp device".into());
    }

    // The two fixture casters are the complete independently authored page list.
    // The stock projection supplies the producing interval for this experiment.
    let grid = TileGrid::new([0., 0., -1.], 1., 1, 2).map_err(|e| e.to_string())?;
    let rect = grid
        .receiver_footprint(&[[0.5; 3]], 0.)
        .map_err(|e| e.to_string())?
        .tiles();
    let coordinate = rect.iter().next().ok_or("missing fixture tile")?;
    let mut catalog = TilePages::new(2, 2);
    for id in 0..2 {
        catalog
            .set_page(id, rect, id == 1)
            .map_err(|e| format!("fixture catalog: {e:?}"))?;
        let request = catalog.request_page(id).ok_or("missing fixture page")?;
        catalog
            .confirm_page(
                request,
                PageRevision {
                    draw_generation: 1,
                    alpha_generation: (id == 1).then_some(1),
                },
            )
            .map_err(|e| format!("fixture acknowledgement: {e:?}"))?;
    }
    catalog
        .finish_catalog()
        .map_err(|e| format!("fixture catalog: {e:?}"))?;
    let mut admission = TileAdmission::new(readback::STAGING_BYTES);
    let mut available = settings.upper_bound;
    let work = admission
        .reserve(
            coordinate,
            &catalog,
            Some(CalibratedTileCost {
                gpu_upper_bound: settings.upper_bound,
                staging_bytes: readback::STAGING_BYTES,
            }),
            &mut available,
        )
        .map_err(|e| format!("fixture admission: {e:?}"))?;

    let texture = |label| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: TILE_SIDE,
                height: TILE_SIDE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    };
    let private = [
        texture("far shadow tile positive"),
        texture("far shadow tile opaque control"),
    ];
    let views = private
        .each_ref()
        .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
    let queries = device
        .wgpu_device()
        .create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("far shadow tile positive and opaque-only draw intervals"),
            ty: wgpu::QueryType::Timestamp,
            count: 4,
        });
    let mut functions = world.resource::<DrawFunctions<Shadow>>().write();
    functions.prepare(world);
    let mut draw_counts = [0; 2];
    for (i, target) in views.iter().enumerate() {
        let first = (2 * i) as u32;
        let mut pass = ctx.begin_tracked_render_pass(wgpu::RenderPassDescriptor {
            label: Some(if i == 0 {
                "far shadow tile with alpha mask"
            } else {
                "far shadow tile opaque-only control"
            }),
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: target,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                query_set: &queries,
                beginning_of_pass_write_index: Some(first),
                end_of_pass_write_index: Some(first + 1),
            }),
            ..default()
        });
        pass.start_draw_census();
        for draw in prepared.iter().filter(|draw| i == 0 || !draw.masked) {
            functions
                .get_mut(draw.item.draw_function())
                .ok_or("lost stock draw function")?
                .draw(world, &mut pass, crop.view, &draw.item)
                .map_err(|e| format!("stock staging draw: {e:?}"))?;
        }
        let census = pass
            .end_draw_census()
            .ok_or("missing staging draw census")?;
        if census.raw_accesses != 0
            || census.draws != census.direct_draws
            || census.direct_draws != (2 - i) as u64
        {
            return Err(format!(
                "incomplete physical staging draw census: {census:?}"
            ));
        }
        draw_counts[i] = census.direct_draws;
    }
    drop(functions);
    let mapped = readback::encode(ctx, [depth, &views[0], &views[1]], &queries);
    if settings.revoke {
        catalog
            .withdraw_page(1)
            .map_err(|e| format!("fixture revoke: {e:?}"))?;
    }
    let period_ns = world.resource::<RenderQueue>().get_timestamp_period();
    Ok(Active {
        crop,
        prepared,
        alpha,
        stock: stock.id(),
        private,
        draw_counts,
        catalog,
        admission,
        work,
        mapped,
        period_ns,
    })
}

fn finish(
    mut active: Active,
    source_current: bool,
    data: readback::Snapshot,
    settings: &Settings,
) -> Result<Report, String> {
    let completion_current = active
        .admission
        .finish(active.work, &active.catalog, source_current)
        .is_some();
    let area = (TILE_SIDE * TILE_SIDE) as usize;
    if data.words.len() != 3 * area
        || !active.period_ns.is_finite()
        || active.period_ns <= 0.
        || data
            .ticks
            .chunks_exact(2)
            .any(|pair| pair[0] == 0 || pair[1] <= pair[0])
    {
        return Err("invalid tile readback or GPU ticks".into());
    }
    let (stock, rest) = data.words.split_at(area);
    let (positive, negative) = rest.split_at(area);
    let stock_difference_words = stock.iter().zip(positive).filter(|(a, b)| a != b).count();
    let negative_difference_words = stock.iter().zip(negative).filter(|(a, b)| a != b).count();
    let gpu_ns = std::array::from_fn(|i| {
        (data.ticks[2 * i + 1] - data.ticks[2 * i]) as f64 * f64::from(active.period_ns)
    });
    let inset = 0.75 * scene::MASK_HALF;
    let a = active
        .crop
        .tile
        .project_point3(Vec3::new(-inset, -inset, scene::MASK_Z));
    let b = active
        .crop
        .tile
        .project_point3(Vec3::new(inset, inset, scene::MASK_Z));
    let inside = |value: f32, x: f32, y: f32| value > x.min(y) && value < x.max(y);
    let side = TILE_SIDE as f32;
    let mut foreground_in_card_interior = 0;
    let mut holes_in_card_interior = 0;
    for (i, (&drawn, &opaque)) in positive.iter().zip(negative).enumerate() {
        let x = 2. * ((i % TILE_SIDE as usize) as f32 + 0.5) / side - 1.;
        let y = 1. - 2. * ((i / TILE_SIDE as usize) as f32 + 0.5) / side;
        if opaque != 0 && inside(x, a.x, b.x) && inside(y, a.y, b.y) {
            foreground_in_card_interior += usize::from(drawn > opaque);
            holes_in_card_interior += usize::from(drawn == opaque);
        }
    }
    Ok(Report {
        accepted: source_current
            && completion_current != settings.revoke
            && stock_difference_words == 0
            && negative_difference_words > 0
            && foreground_in_card_interior > 0
            && holes_in_card_interior > 0
            && gpu_ns.into_iter().sum::<f64>() <= settings.upper_bound.as_nanos() as f64,
        cropped_at: active.crop.rectangle.origin(),
        tile_side: TILE_SIDE,
        stock_clip_from_world: active.crop.stock.to_cols_array(),
        tile_clip_from_world: active.crop.tile.to_cols_array(),
        stock_allocation: format!("{:?}", active.stock),
        private_allocations: active.private.map(|t| format!("{:?}", t.id())),
        prepared_alpha_allocation: format!("{:?}", active.alpha.texture),
        prepared_alpha_view: format!("{:?}", active.alpha.view),
        prepared_alpha_sampler: format!("{:?}", active.alpha.sampler),
        prepared_draw_ranges: std::array::from_fn(|i| {
            active.prepared[i].generation.instances.clone()
        }),
        prepared_draw_generations: std::array::from_fn(|i| {
            format!("{:?}", active.prepared[i].generation)
        }),
        draw_counts: active.draw_counts,
        estimated_gpu_upper_bound_ns: settings.upper_bound.as_nanos(),
        staging_bytes: readback::STAGING_BYTES,
        period_ns: active.period_ns,
        raw_ticks: data.ticks,
        gpu_ns,
        stock_difference_words,
        negative_difference_words,
        foreground_in_card_interior,
        holes_in_card_interior,
        revoke_before_ack: settings.revoke,
        completion_current,
    })
}
