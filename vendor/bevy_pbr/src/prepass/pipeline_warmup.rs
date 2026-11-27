//! Shader-only specialization of an ordinary deferred mesh before it is drawn.

use core::any::TypeId;

use bevy_app::App;
use bevy_asset::AssetId;
use bevy_core_pipeline::prepass::DeferredPrepass;
use bevy_ecs::prelude::*;
use bevy_material::{
    AlphaMode, OpaqueRendererMethod, RenderPhaseType,
    key::{ErasedMaterialPipelineKey, ErasedMeshPipelineKey},
};
use bevy_mesh::{BaseMeshPipelineKey, Mesh, MeshVertexBufferLayouts};
use bevy_render::{
    Render, RenderApp, RenderSystems,
    erased_render_asset::ErasedRenderAssets,
    render_resource::{CachedRenderPipelineId, IndexFormat, PipelineCache},
    view::{ExtractedView, Msaa},
};

use super::{
    ViewKeyPrepassCache, prepass_material_mesh_key, prepass_specialization_key,
    specialize_prepass_material_meshes,
};
use crate::{MeshPipelineKey, PreparedMaterial, StandardMaterial};

/// Requests one ordinary opaque deferred pipeline for a static mesh layout.
/// The layout description is never extracted as an asset or queued as a draw.
#[derive(Resource)]
pub struct DeferredMeshPipelineWarmup {
    view: Option<Entity>,
    material: AssetId<StandardMaterial>,
    shape: Mesh,
    mesh_key: MeshPipelineKey,
    pipeline: Option<WarmPipeline>,
}

struct WarmPipeline {
    key: ErasedMaterialPipelineKey,
    id: CachedRenderPipelineId,
    ready: bool,
}

impl DeferredMeshPipelineWarmup {
    pub fn install(app: &mut App, material: AssetId<StandardMaterial>, shape: Mesh) {
        let Some(render) = app.get_sub_app_mut(RenderApp) else {
            return;
        };
        let mesh_key = BaseMeshPipelineKey::from_primitive_topology_and_strip_index(
            shape.primitive_topology(),
            shape.indices().map(IndexFormat::from),
        );
        render
            .insert_resource(Self {
                view: None,
                material,
                shape,
                mesh_key: MeshPipelineKey::from_bits_retain(mesh_key.bits()),
                pipeline: None,
            })
            .add_systems(
                Render,
                warm_deferred_mesh_pipeline
                    .in_set(RenderSystems::PrepareMeshes)
                    .before(specialize_prepass_material_meshes),
            );
    }

    /// Select the live render entity for the main deferred view.
    pub fn set_view(&mut self, view: Option<Entity>) {
        self.view = view;
    }

    fn prepare(&mut self, world: &mut World) {
        let Some(view) = self.view else {
            return;
        };
        let (retained, mesh_key, properties) = {
            let Some(extracted) = world.get::<ExtractedView>(view) else {
                return;
            };
            if world.get::<DeferredPrepass>(view).is_none() {
                return;
            }
            let Some(msaa) = world.get::<Msaa>(view) else {
                return;
            };
            let retained = extracted.retained_view_entity;
            let Some(view_key) = world
                .get_resource::<ViewKeyPrepassCache>()
                .and_then(|keys| keys.get(&retained))
            else {
                return;
            };
            let Some(material) = world
                .get_resource::<ErasedRenderAssets<PreparedMaterial>>()
                .and_then(|materials| materials.get(self.material.untyped()))
            else {
                return;
            };
            let properties = &material.properties;
            if !properties.prepass_enabled
                || properties.reads_view_transmission_texture
                || properties.alpha_mode != AlphaMode::Opaque
                || !matches!(properties.render_phase_type, RenderPhaseType::Opaque)
                || properties.render_method != OpaqueRendererMethod::Deferred
            {
                return;
            }
            let mesh_key =
                prepass_material_mesh_key(*view_key, self.mesh_key, msaa, properties, true);
            (retained, mesh_key, properties.clone())
        };
        if self.pipeline.as_ref().is_none_or(|pipeline| {
            pipeline.key.mesh_key != ErasedMeshPipelineKey::new(mesh_key)
                || pipeline.key.material_key != properties.material_key
        }) {
            let Some(specialize) = properties.prepass_specialize else {
                return;
            };
            let key =
                prepass_specialization_key(TypeId::of::<StandardMaterial>(), mesh_key, &properties);
            let layout = self.shape.get_mesh_vertex_buffer_layout(
                &mut world.resource_mut::<MeshVertexBufferLayouts>(),
            );
            match specialize(world, &key, &layout, &properties) {
                Ok(id) => {
                    tracing::debug!(
                        ?retained,
                        ?id,
                        ?mesh_key,
                        "deferred mesh pipeline warmup queued"
                    );
                    let mut cache = world.resource_mut::<PipelineCache>();
                    cache.nominate_startup_render_pipeline(id);
                    cache.trace_render_pipeline_timing(id);
                    self.pipeline = Some(WarmPipeline {
                        key,
                        id,
                        ready: false,
                    });
                }
                Err(error) => {
                    tracing::debug!(?retained, %error, "deferred mesh pipeline warmup rejected");
                    return;
                }
            }
        }
        let Some(pipeline) = &mut self.pipeline else {
            return;
        };
        if !pipeline.ready
            && world
                .resource::<PipelineCache>()
                .get_render_pipeline(pipeline.id)
                .is_some()
        {
            pipeline.ready = true;
            tracing::debug!(?retained, id = ?pipeline.id, "deferred mesh pipeline warmup ready");
        }
    }
}

fn warm_deferred_mesh_pipeline(world: &mut World) {
    world
        .resource_scope(|world, mut warmup: Mut<DeferredMeshPipelineWarmup>| warmup.prepare(world));
}
