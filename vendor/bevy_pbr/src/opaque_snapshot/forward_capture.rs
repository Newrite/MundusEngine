//! Select a complete forward producer for one current linked planar capture.
use super::{PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver, WaterEyeTarget, eye_target};
use crate::{
    MainPassAlphaMaskDrawFunction, MainPassOpaqueDrawFunction, Material, MeshPipelineKey,
    PreparedMaterial, RenderLightmaps, RenderMaterialInstances, RenderMeshInstances,
    StandardMaterial, StaticMeshInstanceBuffers, ViewKeyCache, material::material_mesh_key,
};
use alloc::sync::Arc;
use bevy_app::App;
use bevy_asset::{AssetId, UntypedAssetId};
use bevy_camera::{Camera3d, Camera3dDepthLoadOp};
use bevy_core_pipeline::{
    deferred::{AlphaMask3dDeferred, Opaque3dDeferred},
    prepass::{
        AlphaMask3dPrepass, DeferredPrepass, DeferredPrepassDoubleBuffer, DepthPrepass,
        DepthPrepassDoubleBuffer, Opaque3dPrepass, ViewPrepassTextures,
    },
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::{
    prelude::*,
    system::{SystemParam, SystemState},
};
use bevy_material::{
    AlphaMode, MaterialProperties, OpaqueRendererMethod,
    key::{ErasedMaterialPipelineKey, ErasedMeshPipelineKey},
};
use bevy_mesh::{Mesh, Mesh3d, MeshVertexBufferLayoutRef};
use bevy_platform::collections::HashMap;
use bevy_render::{
    Render, RenderApp, RenderSystems,
    camera::{DirtySpecializations, ExtractedCamera},
    erased_render_asset::ErasedRenderAssets,
    extract_component::{ExtractComponent, ExtractComponentPlugin},
    material_bind_groups::MaterialBindGroupAllocators,
    mesh::{RenderMesh, allocator::MeshAllocator},
    render_asset::RenderAssets,
    render_phase::ViewBinnedRenderPhases,
    render_resource::{CachedRenderPipelineId, PipelineCache, TextureId},
    sync_world::{MainEntity, MainEntityHashMap},
    view::{
        ExtractedView, NoIndirectDrawing, RenderVisibilityRanges, RenderVisibleEntities,
        RetainedViewEntity,
    },
};
use core::any::TypeId;

/// Requests an independently prepared opaque color route. Stock remains available.
#[derive(Component, Clone, Copy, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct RequestPlanarForwardCapture;

#[derive(Resource)]
struct TerrainMaterial(TypeId);

/// This frame's closed forward program for the ordinary mirror color queue.
#[derive(Default, Resource)]
pub struct ForwardCaptures {
    active: Option<(RetainedViewEntity, PlanarWaterLink)>,
    pipelines: MainEntityHashMap<CachedRenderPipelineId>,
    last_status: Option<(u64, &'static str)>,
}

impl ForwardCaptures {
    pub(crate) fn for_view(
        &self,
        view: RetainedViewEntity,
    ) -> Option<&MainEntityHashMap<CachedRenderPipelineId>> {
        (self.active?.0 == view).then_some(&self.pipelines)
    }

    pub(super) fn exported(
        &self,
        view: RetainedViewEntity,
        link: PlanarWaterLink,
        frame: u32,
        [hdr, depth, export]: [TextureId; 3],
    ) -> Option<impl FnOnce() + Send + 'static + use<>> {
        let count = self.for_view(view)?.len();
        (self.active?.1 == link).then_some(move || {
            tracing::info!(
                app_frame = frame,
                camera = link.mirror.to_bits(),
                eye = link.eye.to_bits(),
                generation = link.revision,
                visible_material_draws = count,
                ?hdr,
                ?depth,
                ?export,
                "planar forward HDR and depth export submitted"
            );
        })
    }
}

/// Enable the exact forward experiment for captures explicitly carrying the request.
pub fn install_planar_forward_capture<M: Material>(app: &mut App) {
    app.add_plugins(ExtractComponentPlugin::<RequestPlanarForwardCapture>::default());
    app.sub_app_mut(RenderApp)
        .insert_resource(TerrainMaterial(TypeId::of::<M>()))
        .init_resource::<ForwardCaptures>()
        .add_systems(
            Render,
            select
                .after(RenderSystems::Specialize)
                .before(RenderSystems::Queue),
        );
}

#[derive(SystemParam)]
struct Admissions<'w, 's> {
    views: Query<
        'w,
        's,
        (
            Entity,
            &'static ExtractedCamera,
            &'static Camera3d,
            &'static ExtractedView,
            &'static RenderVisibleEntities,
            &'static PlanarWaterCapture,
            Has<NoIndirectDrawing>,
        ),
        With<RequestPlanarForwardCapture>,
    >,
    receivers: Query<
        'w,
        's,
        (
            &'static ExtractedCamera,
            &'static ExtractedView,
            &'static PlanarWaterReceiver,
        ),
    >,
    view_keys: Res<'w, ViewKeyCache>,
    terrain: Res<'w, TerrainMaterial>,
    meshes: Res<'w, RenderAssets<RenderMesh>>,
    instances: Res<'w, RenderMeshInstances>,
    models: Res<'w, StaticMeshInstanceBuffers>,
    material_instances: Res<'w, RenderMaterialInstances>,
    materials: Res<'w, ErasedRenderAssets<PreparedMaterial>>,
    bindings: Res<'w, MaterialBindGroupAllocators>,
    allocator: Res<'w, MeshAllocator>,
    lightmaps: Res<'w, RenderLightmaps>,
    ranges: Res<'w, RenderVisibilityRanges>,
}

#[derive(Default)]
struct Programs {
    keys: HashMap<(UntypedAssetId, AssetId<Mesh>), usize>,
    draws: Vec<(MainEntity, usize)>,
    choices: Vec<Program>,
}

struct Program {
    material: UntypedAssetId,
    mesh_key: MeshPipelineKey,
    layout: MeshVertexBufferLayoutRef,
    properties: Arc<MaterialProperties>,
    ready: Option<CachedRenderPipelineId>,
}

impl Admissions<'_, '_> {
    fn collect(
        &self,
        programs: &mut Programs,
    ) -> Option<(
        Entity,
        RetainedViewEntity,
        PlanarWaterLink,
        Result<(), &'static str>,
    )> {
        let (entity, camera, camera_3d, view, visible, capture, direct) =
            self.views.single().ok()?;
        let retained = view.retained_view_entity;
        let link = capture.0;
        let admitted = (|| {
            let (receiver, eye, requested) = self.receivers.single().map_err(|_| "receiver")?;
            if requested.0 != link
                || retained.main_entity.id() != link.mirror
                || eye.retained_view_entity.main_entity.id() != link.eye
                || eye_target(camera) != Some(WaterEyeTarget::Image(link.mirror_target))
                || eye_target(receiver) != Some(link.eye_target)
                || camera.order >= receiver.order
                || !camera.hdr
                || !direct
                || !matches!(camera_3d.depth_load_op, Camera3dDepthLoadOp::Clear(0.0))
                || !super::matches_mirror(eye, view, link.plane_height)
            {
                return Err("link or view");
            }
            let mut key = *self.view_keys.get(&retained).ok_or("view pipeline key")?;
            let unsupported = MeshPipelineKey::NORMAL_PREPASS
                | MeshPipelineKey::MOTION_VECTOR_PREPASS
                | MeshPipelineKey::SCREEN_SPACE_REFLECTIONS
                | MeshPipelineKey::CONTACT_SHADOWS
                | MeshPipelineKey::OIT_ENABLED
                | MeshPipelineKey::SCREEN_SPACE_AMBIENT_OCCLUSION
                | MeshPipelineKey::TEMPORAL_JITTER;
            if key.msaa_samples() != 1 || key.intersects(unsupported) {
                return Err("view effect needs stock prepass");
            }
            key.remove(MeshPipelineKey::DEPTH_PREPASS | MeshPipelineKey::DEFERRED_PREPASS);
            let visible = visible.get::<Mesh3d>().ok_or("visible mesh set")?;
            for (_, &entity) in visible.iter_visible() {
                let mesh = self
                    .instances
                    .mesh_asset_id(entity)
                    .ok_or("mesh instance pending")?;
                let material = self
                    .material_instances
                    .mesh_material(entity)
                    .ok_or("material instance pending")?;
                if self.lightmaps.render_lightmaps.contains_key(&entity)
                    || self.ranges.entity_has_crossfading_visibility_ranges(entity)
                {
                    return Err("lightmap or visibility transition");
                }
                let prepared = self.materials.get(material).ok_or("material pending")?;
                if self.models.contains_group(entity) {
                    let model = self
                        .models
                        .depth_source(entity)
                        .ok_or("static group pending")?;
                    if model.mesh != mesh
                        || model.material.untyped() != material
                        || self.models.bound_material_slot(entity) != Some(prepared.binding.slot)
                    {
                        return Err("static group source changed");
                    }
                }
                let program = (material, mesh);
                let id = if let Some(id) = programs.keys.get(&program) {
                    *id
                } else {
                    let kind = material.type_id();
                    let props = &prepared.properties;
                    if !(kind == TypeId::of::<StandardMaterial>()
                        || (kind == self.terrain.0
                            && props.render_method == OpaqueRendererMethod::Forward))
                        || props.reads_view_transmission_texture
                    {
                        return Err("unsupported material family");
                    }
                    let draw_ready = match props.alpha_mode {
                        AlphaMode::Opaque | AlphaMode::AlphaToCoverage => props
                            .get_draw_function(MainPassOpaqueDrawFunction)
                            .is_some(),
                        AlphaMode::Mask(_) => props
                            .get_draw_function(MainPassAlphaMaskDrawFunction)
                            .is_some(),
                        _ => false,
                    };
                    if !draw_ready
                        || self
                            .bindings
                            .get(&kind)
                            .and_then(|alloc| alloc.get(prepared.binding.group))
                            .and_then(|slab| slab.bind_group())
                            .is_none()
                    {
                        return Err("opaque or mask binding pending or unsupported");
                    }
                    let render_mesh = self.meshes.get(mesh).ok_or("mesh pending")?;
                    self.allocator
                        .mesh_slabs(&mesh)
                        .ok_or("mesh slabs pending")?;
                    let id = programs.choices.len();
                    programs.choices.push(Program {
                        material,
                        mesh_key: material_mesh_key(key, render_mesh, props),
                        layout: render_mesh.layout.clone(),
                        properties: props.clone(),
                        ready: None,
                    });
                    programs.keys.insert(program, id);
                    id
                };
                programs.draws.push((entity, id));
            }
            if programs.draws.is_empty() {
                return Err("empty color roster");
            }
            Ok(())
        })();
        Some((entity, retained, link, admitted))
    }
}

fn select(world: &mut World, inputs: &mut SystemState<Admissions>, mut programs: Local<Programs>) {
    programs.keys.clear();
    programs.draws.clear();
    programs.choices.clear();
    let candidate = inputs
        .get(world)
        .ok()
        .and_then(|inputs| inputs.collect(&mut programs));
    let mut selected = None;
    let mut status = "unlinked";
    if let Some((entity, retained, link, support)) = candidate {
        status = match support {
            Ok(()) => {
                // Warm every needed program and leave the full stock route live
                // until this frame's entire prepared material roster can issue.
                for program in &mut programs.choices {
                    let key = ErasedMaterialPipelineKey {
                        type_id: program.material.type_id(),
                        mesh_key: ErasedMeshPipelineKey::new(program.mesh_key),
                        material_key: program.properties.material_key.clone(),
                    };
                    program.ready = program
                        .properties
                        .base_specialize
                        .and_then(|specialize| {
                            specialize(world, key, &program.layout, &program.properties).ok()
                        })
                        .filter(|&id| {
                            world
                                .resource::<PipelineCache>()
                                .get_render_pipeline(id)
                                .is_some()
                        });
                }
                if programs
                    .choices
                    .iter()
                    .all(|program| program.ready.is_some())
                {
                    selected = Some((entity, retained, link));
                    "forward"
                } else {
                    "forward pipeline pending"
                }
            }
            Err(reason) => reason,
        };
    }
    let active = selected.map(|(_, retained, link)| (retained, link));
    let frame = world.resource::<FrameCount>().0;
    let last = {
        let mut plans = world.resource_mut::<ForwardCaptures>();
        let last = core::mem::replace(&mut plans.active, active);
        plans.pipelines.clear();
        if selected.is_some() {
            plans
                .pipelines
                .extend(programs.draws.iter().map(|&(entity, index)| {
                    (
                        entity,
                        programs.choices[index]
                            .ready
                            .expect("closed forward program"),
                    )
                }));
        }
        let stamp = (candidate.map_or(0, |(_, _, link, _)| link.revision), status);
        if plans.last_status != Some(stamp) {
            tracing::info!(
                app_frame = frame,
                generation = stamp.0,
                status,
                visible_material_draws = programs.draws.len(),
                programs = programs.choices.len(),
                "planar forward capture selection"
            );
            plans.last_status = Some(stamp);
        }
        last
    };
    if last.map(|(view, _)| view) != active.map(|(view, _)| view) {
        let mut dirty = world.resource_mut::<DirtySpecializations>();
        dirty
            .views
            .extend(last.into_iter().chain(active).map(|(view, _)| view));
    }
    if let Some((entity, retained, _)) = selected {
        world.entity_mut(entity).remove::<(
            DepthPrepass,
            DeferredPrepass,
            DepthPrepassDoubleBuffer,
            DeferredPrepassDoubleBuffer,
            ViewPrepassTextures,
        )>();
        world
            .resource_mut::<ViewBinnedRenderPhases<Opaque3dPrepass>>()
            .remove(&retained);
        world
            .resource_mut::<ViewBinnedRenderPhases<AlphaMask3dPrepass>>()
            .remove(&retained);
        world
            .resource_mut::<ViewBinnedRenderPhases<Opaque3dDeferred>>()
            .remove(&retained);
        world
            .resource_mut::<ViewBinnedRenderPhases<AlphaMask3dDeferred>>()
            .remove(&retained);
    }
}
