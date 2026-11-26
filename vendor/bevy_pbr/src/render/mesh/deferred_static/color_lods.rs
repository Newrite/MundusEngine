use super::*;
use bevy_ecs::entity::EntityHashMap;
use bevy_material::{
    OpaqueRendererMethod, RenderPhaseType,
    key::{ErasedMaterialPipelineKey, ErasedMeshPipelineKey},
};
use bevy_render::{ExtractSchedule, sync_world::MainEntityHashMap, view::Msaa};
use std::sync::Mutex;

/// A resident mesh and surface selected for the main G-buffer. The source mesh
/// identifies the owning static model rows and stays bound in the scene.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StaticColorLod {
    pub source: AssetId<Mesh>,
    pub mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
}

/// Changes to the main view's selection. The renderer verifies the weak asset
/// identities against current prepared resources and the model owner.
#[derive(Default, Resource)]
pub struct StaticColorLods(Mutex<EntityHashMap<Option<StaticColorLod>>>);

impl StaticColorLods {
    pub fn set(&mut self, owner: Entity, lod: Option<StaticColorLod>) {
        self.0
            .get_mut()
            .expect("static color LOD changes")
            .insert(owner, lod);
    }
}

#[derive(Default, Resource)]
pub(super) struct ExtractedColorLods {
    pub selections: MainEntityHashMap<StaticColorLod>,
    pub changed: MainEntityHashSet,
    pub materials: HashSet<AssetId<StandardMaterial>>,
}

pub(super) fn install(app: &mut bevy_app::App) {
    app.init_resource::<StaticColorLods>();
    app.sub_app_mut(bevy_render::RenderApp)
        .init_resource::<ExtractedColorLods>()
        .add_systems(ExtractSchedule, extract);
}

fn extract(
    frame: Extract<Res<FrameCount>>,
    changes: Extract<Res<StaticColorLods>>,
    owners: Extract<Query<(), With<StaticMeshInstances>>>,
    mut removed: Extract<RemovedComponents<StaticMeshInstances>>,
    mut materials: Extract<MessageReader<bevy_asset::AssetEvent<StandardMaterial>>>,
    mut extracted: ResMut<ExtractedColorLods>,
) {
    let started =
        tracing::enabled!(target: "bevy_core_pipeline::gbuffer_work", tracing::Level::DEBUG)
            .then(bevy_platform::time::Instant::now);
    let changes = &mut *changes.0.lock().expect("static color LOD changes");
    let received = changes.len();
    let ExtractedColorLods {
        selections,
        changed,
        materials: material_changes,
    } = &mut *extracted;
    changed.clear();
    material_changes.clear();
    material_changes.extend(materials.read().filter_map(|event| match *event {
        bevy_asset::AssetEvent::Modified { id }
        | bevy_asset::AssetEvent::Removed { id }
        | bevy_asset::AssetEvent::Unused { id }
        | bevy_asset::AssetEvent::Added { id } => Some(id),
        _ => None,
    }));
    for (entity, lod) in changes.drain() {
        let entity = MainEntity::from(entity);
        match lod.filter(|_| owners.contains(entity.id())) {
            Some(lod) if selections.get(&entity) != Some(&lod) => {
                selections.insert(entity, lod);
                changed.insert(entity);
            }
            None if selections.remove(&entity).is_some() => {
                changed.insert(entity);
            }
            _ => {}
        }
    }
    for entity in removed.read() {
        let entity = MainEntity::from(entity);
        if !owners.contains(entity.id()) && selections.remove(&entity).is_some() {
            changed.insert(entity);
        }
    }
    if let Some(started) = started {
        tracing::debug!(target: "bevy_core_pipeline::gbuffer_work",
            frame = frame.0,
            received, changed = changed.len(), tracked = selections.len(),
            material_events = material_changes.len(),
            cpu_us = started.elapsed().as_micros() as u64,
            "static color LOD extraction",
        );
    }
}

#[derive(Clone, Copy)]
pub(super) struct ColorLodPipeline {
    pub stock: CachedRenderPipelineId,
    pub phase: usize,
    pub material: MaterialBindingId,
}

/// Resolve the alternative using the ordinary prepass pipeline cache. The
/// owner has no skin, morphs, lightmap or visibility-range dithering.
pub(super) fn specialize(
    world: &mut World,
    eye: Entity,
    retained: RetainedViewEntity,
    lod: StaticColorLod,
) -> Option<ColorLodPipeline> {
    let materials = world.resource::<ErasedRenderAssets<PreparedMaterial>>();
    let material = materials.get(lod.material.untyped())?;
    let properties = &material.properties;
    if !properties.prepass_enabled
        || properties.reads_view_transmission_texture
        || properties.render_method != OpaqueRendererMethod::Deferred
    {
        return None;
    }
    let phase = match properties.render_phase_type {
        RenderPhaseType::Opaque => 0,
        RenderPhaseType::AlphaMask => 1,
        _ => return None,
    };
    let mesh = world.resource::<RenderAssets<RenderMesh>>().get(lod.mesh)?;
    let view_key = *world
        .resource::<crate::ViewKeyPrepassCache>()
        .get(&retained)?;
    let msaa = *world.get::<Msaa>(eye)?;
    let mut mesh_key = view_key | MeshPipelineKey::from_bits_retain(mesh.key_bits.bits());
    mesh_key |= MeshPipelineKey::DEFERRED_PREPASS
        | crate::alpha_mode_pipeline_key(properties.alpha_mode, &msaa);
    if properties.prepass_reads_material() {
        mesh_key |= MeshPipelineKey::PREPASS_READS_MATERIAL;
    }
    let key = ErasedMaterialPipelineKey {
        type_id: TypeId::of::<StandardMaterial>(),
        mesh_key: ErasedMeshPipelineKey::new(mesh_key),
        material_key: properties.material_key.clone(),
    };
    let specialize = properties.prepass_specialize?;
    let properties = properties.clone();
    let layout = mesh.layout.clone();
    let material = material.binding;
    let stock = specialize(world, &key, &layout, &properties).ok()?;
    Some(ColorLodPipeline {
        stock,
        phase,
        material,
    })
}
