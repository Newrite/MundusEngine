//! Conservative, render-facing depth content revision for ordinary directional shadows.
//!
//! GPU mesh extraction supplies changes to the world-space caster roster. Asset
//! preparation certifies the distinct sources in that roster, independently of
//! view visibility and color asset updates. The caller still needs a physical
//! submission receipt and the retained receiver/caster coverage for its layer.

use alloc::sync::Weak;
use core::any::TypeId;

use bevy_app::App;
use bevy_asset::{AssetEvent, AssetId, Assets, UntypedAssetId};
use bevy_camera::{
    primitives::Aabb,
    visibility::{
        InheritedVisibility, NoCpuCulling, NoFrustumCulling, RenderLayers, VisibilityRange,
    },
};
use bevy_ecs::{prelude::*, query::QueryItem, system::lifetimeless::Read};
use bevy_image::Image;
use bevy_light::{DirectionalLight, NotShadowCaster};
use bevy_math::{Affine2, Affine3A};
use bevy_mesh::{Mesh, Mesh3d, MeshTag, UvChannel, morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy_platform::collections::{HashMap, HashSet};
use bevy_render::{
    Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
    erased_render_asset::ErasedRenderAssets,
    mesh::RenderMesh,
    render_asset::RenderAssets,
    render_resource::Face,
    sync_world::{MainEntity, MainEntityHashMap},
    texture::GpuImage,
};
use bevy_shader::Shader;
use bevy_transform::components::GlobalTransform;
use smallvec::SmallVec;

use crate::{
    AlphaMode, Material, MeshExtractionSystems, PreparedMaterial, StandardMaterial,
    StaticMeshInstances, late_sweep_material_instances,
};

/// Depth inputs declared by a material whose shadow vertex/fragment inputs are known.
/// A custom provider must include all sampled data affecting depth or discard.
#[derive(Clone, Debug, PartialEq)]
pub struct DirectionalShadowMaterial {
    alpha: AlphaMode,
    base_alpha: u32,
    uv: Option<(UvChannel, Affine2)>,
    cull: Option<Face>,
    double_sided: bool,
    bias: u32,
    images: SmallVec<[AssetId<Image>; 2]>,
}

impl DirectionalShadowMaterial {
    /// Recognize the ordinary rigid opaque and alpha-mask StandardMaterial paths.
    pub fn standard(material: &StandardMaterial) -> Option<Self> {
        let masked = match material.alpha_mode {
            AlphaMode::Opaque => false,
            AlphaMode::Mask(cutoff) if cutoff.is_finite() => true,
            _ => return None,
        };
        if material.depth_map.is_some() || !material.depth_bias.is_finite() {
            return None;
        }
        let alpha = material.base_color.to_linear().alpha;
        if masked && (!alpha.is_finite() || !material.uv_transform.is_finite()) {
            return None;
        }
        let mut inputs = Self {
            alpha: material.alpha_mode,
            base_alpha: if masked { alpha.to_bits() } else { 0 },
            uv: masked.then(|| (material.base_color_channel.clone(), material.uv_transform)),
            cull: material.cull_mode,
            double_sided: material.double_sided,
            bias: material.depth_bias.to_bits(),
            images: SmallVec::new(),
        };
        if masked && let Some(image) = &material.base_color_texture {
            inputs.images.push(image.id());
        }
        Some(inputs)
    }

    /// Include a depth-affecting image supplied by a custom shadow shader.
    pub fn with_image(mut self, image: AssetId<Image>) -> Self {
        self.images.push(image);
        self
    }
}

#[derive(Resource)]
struct MaterialInputs<M: Material>(fn(&M) -> Option<DirectionalShadowMaterial>);

#[derive(SystemSet, Clone, Debug, PartialEq, Eq, Hash)]
struct ObserveShadowMaterials;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    MissingExtraction,
    UnsupportedCaster,
    MissingBinding,
    Mesh(AssetId<Mesh>),
    Material(UntypedAssetId),
    UnsupportedMaterial(UntypedAssetId),
    Image(AssetId<Image>),
}

/// The most recent render-ready content revision. Missing authority, pending
/// source assets, and unsupported dynamic/custom casters withhold publication.
#[derive(Resource, Default)]
pub struct DirectionalCasterContent {
    revision: u64,
    prepared: bool,
    last_prepared: bool,
    mesh_extraction_seen: bool,
    dirty: bool,
    unsupported_casters: usize,
    casters: MainEntityHashMap<Caster>,
    bindings: MainEntityHashMap<SmallVec<[UntypedAssetId; 1]>>,
    missing_bindings: usize,
    meshes: HashMap<AssetId<Mesh>, usize>,
    materials: HashMap<UntypedAssetId, usize>,
    material_inputs: HashMap<UntypedAssetId, Option<DirectionalShadowMaterial>>,
    changed_images: HashSet<AssetId<Image>>,
    pending: Option<Pending>,
}

impl DirectionalCasterContent {
    pub fn install(app: &mut App) {
        let Some(render) = app.get_sub_app_mut(RenderApp) else {
            return;
        };
        if render.world().contains_resource::<Self>() {
            return;
        }
        render
            .init_resource::<Self>()
            .configure_sets(
                ExtractSchedule,
                ObserveShadowMaterials
                    .after(MeshExtractionSystems)
                    .after(late_sweep_material_instances),
            )
            .add_systems(
                ExtractSchedule,
                extract_source_events.after(ObserveShadowMaterials),
            )
            .add_systems(
                Render,
                prepare_revision.in_set(RenderSystems::PrepareMeshes),
            );
        Self::register_material::<StandardMaterial>(app, DirectionalShadowMaterial::standard);
    }

    /// Register a material with a stable depth shader and an exhaustive input description.
    /// Return `None` for unsupported asset values. Install this before the first extraction.
    pub fn register_material<M: Material>(
        app: &mut App,
        inputs: fn(&M) -> Option<DirectionalShadowMaterial>,
    ) {
        let Some(render) = app.get_sub_app_mut(RenderApp) else {
            return;
        };
        if render.world().contains_resource::<MaterialInputs<M>>() {
            return;
        }
        render.insert_resource(MaterialInputs(inputs)).add_systems(
            ExtractSchedule,
            extract_material_inputs::<M>.in_set(ObserveShadowMaterials),
        );
    }

    /// Read after `PrepareMeshes`, before choosing a retained layer.
    pub fn revision(&self) -> Option<u64> {
        self.prepared.then_some(self.revision)
    }

    pub(super) fn finish_mesh_extraction(&mut self) {
        self.mesh_extraction_seen = true;
    }

    pub(super) fn observe_caster(&mut self, entity: MainEntity, next: Option<Caster>) {
        if self.casters.get(&entity) == next.as_ref() {
            return;
        }
        let binding = self.binding(entity);
        if let Some(old) = self.casters.remove(&entity) {
            remove_ref(&mut self.meshes, old.mesh);
            self.unsupported_casters -= usize::from(old.unsupported);
            self.remove_material_ref(binding);
        }
        if let Some(next) = next {
            *self.meshes.entry(next.mesh).or_default() += 1;
            self.unsupported_casters += usize::from(next.unsupported);
            self.add_material_ref(binding);
            self.casters.insert(entity, next);
        }
        self.dirty = true;
    }

    pub(crate) fn observe_material<M: Material>(
        &mut self,
        entity: MainEntity,
        next: Option<AssetId<M>>,
    ) {
        let next = next.map(AssetId::untyped);
        let old_by_type = self.bindings.get(&entity).and_then(|ids| {
            ids.iter()
                .find(|id| id.type_id() == TypeId::of::<M>())
                .copied()
        });
        if old_by_type == next {
            return;
        }
        let old = self.binding(entity);
        let bindings = self.bindings.entry(entity).or_default();
        bindings.retain(|id| id.type_id() != TypeId::of::<M>());
        bindings.extend(next);
        if bindings.is_empty() {
            self.bindings.remove(&entity);
        }
        let next = self.binding(entity);
        if old != next && self.casters.contains_key(&entity) {
            self.remove_material_ref(old);
            self.add_material_ref(next);
            self.dirty = true;
        }
    }

    fn binding(&self, entity: MainEntity) -> Option<UntypedAssetId> {
        let [id] = self.bindings.get(&entity)?.as_slice() else {
            return None;
        };
        Some(*id)
    }

    fn add_material_ref(&mut self, binding: Option<UntypedAssetId>) {
        if let Some(id) = binding {
            *self.materials.entry(id).or_default() += 1;
        } else {
            self.missing_bindings += 1;
        }
    }

    fn remove_material_ref(&mut self, binding: Option<UntypedAssetId>) {
        if let Some(id) = binding {
            if remove_ref(&mut self.materials, id) {
                self.material_inputs.remove(&id);
            }
        } else {
            self.missing_bindings -= 1;
        }
    }
}

fn remove_ref<K: Copy + Eq + core::hash::Hash>(refs: &mut HashMap<K, usize>, key: K) -> bool {
    let count = refs.get_mut(&key).expect("registered shadow dependency");
    *count -= 1;
    if *count == 0 {
        refs.remove(&key);
        true
    } else {
        false
    }
}

pub(super) type CasterQuery = (
    Read<Mesh3d>,
    Read<GlobalTransform>,
    Read<InheritedVisibility>,
    Option<Read<Aabb>>,
    Option<Read<RenderLayers>>,
    Option<Read<MeshTag>>,
    Option<Read<StaticMeshInstances>>,
    Has<NotShadowCaster>,
    Has<NoCpuCulling>,
    Has<NoFrustumCulling>,
    Has<VisibilityRange>,
    Has<SkinnedMesh>,
    Has<MeshMorphWeights>,
    Has<DirectionalLight>,
);

pub(super) struct Caster {
    mesh: AssetId<Mesh>,
    pose: Affine3A,
    bounds: Option<Aabb>,
    layers: Option<RenderLayers>,
    tag: Option<u32>,
    instances: Option<Weak<[Affine3A]>>,
    no_frustum: bool,
    unsupported: bool,
}

impl PartialEq for Caster {
    fn eq(&self, other: &Self) -> bool {
        self.mesh == other.mesh
            && self.pose == other.pose
            && self.bounds == other.bounds
            && self.layers == other.layers
            && self.tag == other.tag
            && self.no_frustum == other.no_frustum
            && self.unsupported == other.unsupported
            && match (&self.instances, &other.instances) {
                (None, None) => true,
                (Some(a), Some(b)) => Weak::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Caster {
    pub(super) fn observe(row: QueryItem<'_, '_, CasterQuery>) -> Option<Self> {
        let (
            mesh,
            transform,
            visible,
            bounds,
            layers,
            tag,
            instances,
            no_shadow,
            no_cpu,
            no_frustum,
            range,
            skin,
            morph,
            light,
        ) = row;
        if !visible.get()
            || no_shadow
            || no_cpu
            || light
            || layers.is_some_and(|layers| layers.iter().next().is_none())
        {
            return None;
        }
        let pose = transform.affine();
        Some(Self {
            mesh: mesh.id(),
            pose,
            bounds: bounds.copied(),
            layers: layers.cloned(),
            tag: tag.map(|tag| tag.value),
            instances: instances.map(StaticMeshInstances::pose_lifetime),
            no_frustum,
            unsupported: range || skin || morph || !pose.is_finite(),
        })
    }
}

fn event_id<A: bevy_asset::Asset>(event: &AssetEvent<A>) -> Option<AssetId<A>> {
    match *event {
        AssetEvent::Added { id }
        | AssetEvent::Modified { id }
        | AssetEvent::Removed { id }
        | AssetEvent::Unused { id } => Some(id),
        AssetEvent::LoadedWithDependencies { .. } => None,
    }
}

fn extract_material_inputs<M: Material>(
    inputs: Res<MaterialInputs<M>>,
    source: Extract<Res<Assets<M>>>,
    mut events: Extract<MessageReader<AssetEvent<M>>>,
    mut content: ResMut<DirectionalCasterContent>,
) {
    let mut changed = events
        .read()
        .filter_map(event_id)
        .map(AssetId::untyped)
        .collect::<HashSet<_>>();
    changed.extend(
        content
            .materials
            .keys()
            .copied()
            .filter(|id| !content.material_inputs.contains_key(id)),
    );
    for id in changed
        .into_iter()
        .filter(|id| id.type_id() == TypeId::of::<M>())
    {
        if !content.materials.contains_key(&id) {
            continue;
        }
        let next = source.get(id.typed::<M>()).and_then(inputs.0);
        if content.material_inputs.get(&id) != Some(&next) {
            content.material_inputs.insert(id, next);
            content.dirty = true;
        }
    }
}

fn extract_source_events(
    mut meshes: Extract<MessageReader<AssetEvent<Mesh>>>,
    mut images: Extract<MessageReader<AssetEvent<Image>>>,
    mut shaders: Extract<MessageReader<AssetEvent<Shader>>>,
    mut content: ResMut<DirectionalCasterContent>,
) {
    content.prepared = false;
    for id in meshes.read().filter_map(event_id) {
        if content.meshes.contains_key(&id) {
            content.dirty = true;
        }
    }
    content
        .changed_images
        .extend(images.read().filter_map(event_id));
    if shaders.read().any(|event| {
        matches!(
            event,
            AssetEvent::Modified { .. } | AssetEvent::Removed { .. }
        )
    }) {
        content.dirty = true;
    }
}

fn prepare_revision(
    mut content: ResMut<DirectionalCasterContent>,
    meshes: Res<RenderAssets<RenderMesh>>,
    images: Res<RenderAssets<GpuImage>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
) {
    let mut image_changed = false;
    let readiness = (|| {
        if !content.mesh_extraction_seen {
            return Err(Pending::MissingExtraction);
        }
        if cfg!(feature = "meshlet") || content.unsupported_casters != 0 {
            return Err(Pending::UnsupportedCaster);
        }
        if content.missing_bindings != 0 {
            return Err(Pending::MissingBinding);
        }
        for id in content.meshes.keys().copied() {
            meshes.get(id).ok_or(Pending::Mesh(id))?;
        }
        for id in content.materials.keys().copied() {
            let prepared = materials.get(id).ok_or(Pending::Material(id))?;
            if !prepared.properties.shadows_enabled {
                continue;
            }
            let Some(Some(inputs)) = content.material_inputs.get(&id) else {
                return Err(Pending::UnsupportedMaterial(id));
            };
            for image in inputs.images.iter().copied() {
                image_changed |= content.changed_images.contains(&image);
                images.get(image).ok_or(Pending::Image(image))?;
            }
        }
        Ok(())
    })();
    let ready = readiness.is_ok();
    let pending = readiness.err();
    if content.pending != pending {
        tracing::debug!(
            ?pending,
            casters = content.casters.len(),
            "directional caster content readiness"
        );
        content.pending = pending;
    }
    content.changed_images.clear();
    if content.dirty || image_changed || ready != content.last_prepared {
        content.revision = content
            .revision
            .checked_add(1)
            .expect("directional caster content revision");
    }
    content.dirty = false;
    content.prepared = ready;
    content.last_prepared = ready;
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_color::Color;

    #[test]
    fn standard_depth_inputs_ignore_color_changes_and_track_mask_dependencies() {
        let mut material = StandardMaterial::default();
        let opaque = DirectionalShadowMaterial::standard(&material);
        material.base_color = Color::srgba(0.3, 0.6, 0.2, 0.5);
        material.perceptual_roughness = 0.8;
        let mut images = Assets::<Image>::default();
        let image = images.add(Image::default());
        material.base_color_texture = Some(image.clone());
        assert_eq!(DirectionalShadowMaterial::standard(&material), opaque);

        material.alpha_mode = AlphaMode::Mask(0.3);
        let mask = DirectionalShadowMaterial::standard(&material).unwrap();
        assert_eq!(mask.images.as_slice(), &[image.id()]);
        material.base_color = Color::srgba(0.5, 0.2, 0.3, 0.5);
        assert_eq!(
            DirectionalShadowMaterial::standard(&material),
            Some(mask.clone())
        );
        material.alpha_mode = AlphaMode::Mask(0.7);
        assert_ne!(DirectionalShadowMaterial::standard(&material), Some(mask));
    }

    #[test]
    fn caster_and_material_extraction_order_maintains_dependencies() {
        let mut content = DirectionalCasterContent::default();
        let entity = Entity::PLACEHOLDER.into();
        let material = AssetId::<StandardMaterial>::default();
        let mesh = AssetId::<Mesh>::default();
        let caster = || Caster {
            mesh,
            pose: Affine3A::IDENTITY,
            bounds: None,
            layers: None,
            tag: None,
            instances: None,
            no_frustum: false,
            unsupported: false,
        };
        content.observe_caster(entity, Some(caster()));
        assert_eq!(content.missing_bindings, 1);
        content.observe_material(entity, Some(material));
        assert_eq!(content.missing_bindings, 0);
        content.dirty = false;
        content.observe_caster(entity, Some(caster()));
        content.observe_material(entity, Some(material));
        assert!(!content.dirty);
        assert_eq!(content.materials.get(&material.untyped()), Some(&1));
        assert_eq!(content.meshes.get(&mesh), Some(&1));

        content.observe_caster(entity, None);
        content.observe_material::<StandardMaterial>(entity, None);
        assert_eq!(content.missing_bindings, 0);
        assert!(content.materials.is_empty());
        assert!(content.meshes.is_empty());
    }
}
