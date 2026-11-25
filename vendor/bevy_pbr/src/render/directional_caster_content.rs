//! Conservative, render-facing depth content revision for ordinary directional shadows.
//!
//! GPU mesh extraction supplies changes to the world-space caster roster. Asset
//! preparation certifies the distinct sources in that roster, independently of
//! view visibility and color asset updates. The caller still needs a physical
//! submission receipt and the retained receiver/caster coverage for its layer.

use alloc::sync::Weak;
use core::any::TypeId;
use std::collections::VecDeque;

use bevy_app::App;
use bevy_asset::{AssetEvent, AssetId, Assets, UntypedAssetId};
use bevy_camera::{
    primitives::{Aabb, Frustum},
    visibility::{
        InheritedVisibility, NoCpuCulling, NoFrustumCulling, RenderLayers, VisibilityRange,
    },
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::{prelude::*, query::QueryItem, system::lifetimeless::Read};
use bevy_image::Image;
use bevy_light::{
    DirectionalLight, NotShadowCaster,
    shadow_spatial::{ProjectedShadowReceivers, ShadowReceiverRegion},
};
use bevy_math::{Affine2, Affine3A, DVec3, Vec3A};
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
use bevy_shape::ViewFrustum;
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
    prepared_frame: Option<u32>,
    last_prepared: bool,
    mesh_extraction_seen: bool,
    global_dirty: bool,
    history: ChangeHistory,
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
        self.prepared_frame.map(|_| self.revision)
    }

    /// Check changes after `PrepareMeshes` using the last physical writer's evidence.
    /// Supply its guarded caster frustum and optional padded receiver region if
    /// its geometry has bounded support. The rebind callback may prove that an
    /// immutable group continued to use the same physical shadow geometry.
    /// A positive static span permits small, bounded placement changes to wait
    /// until the caller's already scheduled refresh deadline.
    pub fn valid_since(
        &self,
        revision: u64,
        frame: u32,
        spatial: Option<(&Frustum, Option<&ProjectedShadowReceivers>)>,
        layers: &RenderLayers,
        rebind: impl FnMut(MainEntity, AssetId<Mesh>, AssetId<Mesh>) -> bool,
        max_static_span_m: Option<f64>,
    ) -> bool {
        self.prepared_frame == Some(frame)
            && (revision == self.revision
                || (revision < self.revision
                    && self.history.valid_since(
                        revision,
                        spatial,
                        layers,
                        rebind,
                        max_static_span_m,
                    )))
    }

    pub(super) fn finish_mesh_extraction(&mut self) {
        self.mesh_extraction_seen = true;
    }

    pub(super) fn observe_caster(&mut self, entity: MainEntity, next: Option<Caster>) {
        if self.casters.get(&entity) == next.as_ref() {
            return;
        }
        let previous = self.casters.remove(&entity);
        let binding = self.binding(entity);
        if self.last_prepared && !self.global_dirty {
            // Mesh extraction can see a newly streamed caster before its first
            // material binding. The binding observer records that first attach
            // separately, including an immediate change for unsupported types.
            let static_material =
                binding.map_or(previous.is_none(), |id| self.tracked_standard(id));
            let old = previous.as_ref();
            let new = next.as_ref();
            let rebind = old.zip(new).filter(|(old, new)| {
                old.mesh != new.mesh && old.instances.is_some() && old.same_inputs(new)
            });
            let change = if let Some((old, new)) = rebind {
                Some(ChangedOccurrence::new(
                    new,
                    OccurrenceChange::Rebind {
                        entity,
                        old: old.mesh,
                        new: new.mesh,
                        admits_static_span: static_material,
                    },
                ))
            } else if static_material {
                ChangedOccurrence::static_geometry(old, new)
            } else {
                None
            };
            if let Some(change) = change {
                self.global_dirty |= !self.history.push(change);
            } else {
                self.global_dirty |= old.into_iter().chain(new).any(|caster| {
                    !self
                        .history
                        .push(ChangedOccurrence::new(caster, OccurrenceChange::Geometry))
                });
            }
        }
        // Geometry changes alone keep the material dependency alive, even if
        // this is its only caster. Preserve the existing asset edit baseline.
        if previous.is_some() && next.is_none() {
            self.remove_material_ref(binding);
        } else if previous.is_none() && next.is_some() {
            self.add_material_ref(binding);
        }
        if let Some(old) = previous {
            remove_ref(&mut self.meshes, old.mesh);
            self.unsupported_casters -= usize::from(old.unsupported);
        }
        if let Some(next) = next {
            *self.meshes.entry(next.mesh).or_default() += 1;
            self.unsupported_casters += usize::from(next.unsupported);
            self.casters.insert(entity, next);
        }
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
        if old != next
            && let Some(caster) = self.casters.get(&entity)
        {
            if self.last_prepared && !self.global_dirty {
                let first_standard = old.is_none()
                    && next.is_some_and(|id| id.type_id() == TypeId::of::<StandardMaterial>());
                let change = first_standard
                    .then(|| ChangedOccurrence::static_geometry(None, Some(caster)))
                    .flatten()
                    .unwrap_or_else(|| ChangedOccurrence::new(caster, OccurrenceChange::Geometry));
                self.global_dirty |= !self.history.push(change);
            }
            self.remove_material_ref(old);
            self.add_material_ref(next);
        }
    }

    fn tracked_standard(&self, material: UntypedAssetId) -> bool {
        material.type_id() == TypeId::of::<StandardMaterial>()
            && self
                .material_inputs
                .get(&material)
                .is_some_and(Option::is_some)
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

// Limits apply only to retained evidence. An expired or overflowing history
// requests a current raster and never limits the number of world casters.
const HISTORY_FRAMES: u32 = 16;
const OCCURRENCES_PER_FRAME: usize = 1024;

#[derive(Default)]
struct ChangeHistory {
    /// A producer older than this revision has lost required evidence.
    floor: u64,
    epochs: VecDeque<ChangeEpoch>,
    pending: Vec<ChangedOccurrence>,
}

struct ChangeEpoch {
    frame: u32,
    revision: u64,
    changed: Vec<ChangedOccurrence>,
}

#[derive(PartialEq)]
struct ChangedOccurrence {
    bounds: Option<WorldBounds>,
    layers: RenderLayers,
    kind: OccurrenceChange,
}

#[derive(Clone, Copy, PartialEq)]
enum OccurrenceChange {
    Geometry,
    StaticGeometry,
    Rebind {
        entity: MainEntity,
        old: AssetId<Mesh>,
        new: AssetId<Mesh>,
        admits_static_span: bool,
    },
}

impl ChangedOccurrence {
    fn new(caster: &Caster, kind: OccurrenceChange) -> Self {
        Self {
            bounds: WorldBounds::of(caster),
            layers: caster.layers.clone().unwrap_or_default(),
            kind,
        }
    }

    fn static_geometry(old: Option<&Caster>, new: Option<&Caster>) -> Option<Self> {
        let current = new.or(old)?;
        if old
            .zip(new)
            .is_some_and(|(old, new)| old.layers != new.layers)
        {
            return None;
        }
        let mut bounds = None;
        for caster in old.into_iter().chain(new) {
            caster.instances.as_ref()?;
            let support = WorldBounds::of(caster)?;
            bounds = Some(bounds.map_or(support, |bounds: WorldBounds| bounds.union(support)));
        }
        Some(Self {
            bounds,
            layers: current.layers.clone().unwrap_or_default(),
            kind: OccurrenceChange::StaticGeometry,
        })
    }
}

impl ChangeHistory {
    fn push(&mut self, changed: ChangedOccurrence) -> bool {
        if self.pending.last() == Some(&changed) {
            return true;
        }
        if self.pending.len() == OCCURRENCES_PER_FRAME {
            return false;
        }
        self.pending.push(changed);
        true
    }

    fn finish(&mut self, frame: u32, revision: u64, global: bool) {
        if global {
            self.epochs.clear();
            self.pending.clear();
            self.floor = revision;
            return;
        }
        while self
            .epochs
            .front()
            .is_some_and(|epoch| frame.wrapping_sub(epoch.frame) >= HISTORY_FRAMES)
        {
            self.floor = self.epochs.pop_front().unwrap().revision;
        }
        if !self.pending.is_empty() {
            self.epochs.push_back(ChangeEpoch {
                frame,
                revision,
                changed: core::mem::take(&mut self.pending),
            });
        }
    }

    fn valid_since(
        &self,
        revision: u64,
        spatial: Option<(&Frustum, Option<&ProjectedShadowReceivers>)>,
        layers: &RenderLayers,
        mut rebind: impl FnMut(MainEntity, AssetId<Mesh>, AssetId<Mesh>) -> bool,
        max_static_span_m: Option<f64>,
    ) -> bool {
        if revision < self.floor {
            return false;
        }
        let spatial = spatial.filter(|(frustum, _)| {
            caster_planes(frustum).all(|plane| {
                let normal = plane.normal();
                normal.is_finite() && normal.length_squared() > 0. && plane.d().is_finite()
            })
        });
        let max_static_span_m = max_static_span_m.filter(|span| span.is_finite() && *span > 0.);
        self.epochs
            .iter()
            .rev()
            .take_while(|epoch| epoch.revision > revision)
            .flat_map(|epoch| epoch.changed.iter())
            .all(|change| {
                if spatial.is_some_and(|(frustum, receivers)| {
                    !change.layers.intersects(layers)
                        || change.bounds.is_some_and(|bounds| {
                            bounds.outside(frustum)
                                || receivers.is_some_and(|region| {
                                    bounds.as_aabb().is_some_and(|bound| region.outside(&bound))
                                })
                        })
                }) {
                    return true;
                }
                let admits_static_span = match change.kind {
                    OccurrenceChange::StaticGeometry => true,
                    OccurrenceChange::Rebind {
                        entity,
                        old,
                        new,
                        admits_static_span,
                    } => {
                        if rebind(entity, old, new) {
                            return true;
                        }
                        admits_static_span
                    }
                    OccurrenceChange::Geometry => false,
                };
                admits_static_span
                    && change
                        .bounds
                        .zip(max_static_span_m)
                        .is_some_and(|(bounds, span)| bounds.diameter() <= span)
            })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct WorldBounds {
    center: DVec3,
    half: DVec3,
}

impl WorldBounds {
    fn of(caster: &Caster) -> Option<Self> {
        let local = caster.bounds?;
        // StaticMeshInstances explicitly requires a local AABB enclosing the
        // union of its immutable rows. A generic culling bypass carries no
        // such guarantee. Treat its change as unbounded for matching layers.
        if caster.unsupported
            || (caster.no_frustum && caster.instances.is_none())
            || !local.center.is_finite()
            || !local.half_extents.is_finite()
            || !local.half_extents.cmpge(Vec3A::ZERO).all()
        {
            return None;
        }

        let c = local.center.as_dvec3();
        let h = local.half_extents.as_dvec3();
        let [x, y, z] = [
            caster.pose.matrix3.x_axis,
            caster.pose.matrix3.y_axis,
            caster.pose.matrix3.z_axis,
        ]
        .map(|axis| axis.as_dvec3());
        let translation = caster.pose.translation.as_dvec3();
        let center = translation + x * c.x + y * c.y + z * c.z;
        let size = c.abs() + h;
        let magnitude = translation.abs() + x.abs() * size.x + y.abs() * size.y + z.abs() * size.z;
        if !magnitude.is_finite() || magnitude.max_element() >= f64::from(f32::MAX) {
            return None;
        }
        // Budget roundoff from the f32 affine transform, including large
        // cancelling terms. An identity root reuses the grower's union AABB.
        let padding = magnitude.max(DVec3::ONE) * (32. * f64::from(f32::EPSILON));
        let half = x.abs() * h.x + y.abs() * h.y + z.abs() * h.z + padding;
        Some(Self { center, half })
    }

    fn diameter(self) -> f64 {
        (2. * self.half.length() * (1. + 8. * f64::EPSILON)).next_up()
    }

    fn union(self, other: Self) -> Self {
        let min = (self.center - self.half).min(other.center - other.half);
        let max = (self.center + self.half).max(other.center + other.half);
        let center = min.midpoint(max);
        Self {
            center,
            half: (max - center).max(center - min),
        }
    }

    fn outside(self, frustum: &Frustum) -> bool {
        caster_planes(frustum).any(|plane| {
            let normal = plane.normal().as_dvec3();
            let plane_d = f64::from(plane.d());
            let abs = normal.abs();
            let farthest = normal.dot(self.center) + plane_d + abs.dot(self.half);
            let rounding = (abs.dot(self.center.abs() + self.half) + plane_d.abs()).max(1.)
                * (32. * f64::from(f32::EPSILON));
            farthest < -rounding
        })
    }

    fn as_aabb(self) -> Option<Aabb> {
        let center = self.center.as_vec3a();
        let rounded_half = (self.half + (self.center - center.as_dvec3()).abs()).as_vec3a();
        let half_extents = Vec3A::new(
            rounded_half.x.next_up(),
            rounded_half.y.next_up(),
            rounded_half.z.next_up(),
        );
        (center.is_finite() && half_extents.is_finite()).then_some(Aabb {
            center,
            half_extents,
        })
    }
}

fn caster_planes(frustum: &Frustum) -> impl Iterator<Item = &bevy_shape::HalfSpace> {
    // Directional visibility admits upstream casters beyond the near plane.
    frustum
        .half_spaces
        .iter()
        .enumerate()
        .filter_map(|(i, plane)| (i != ViewFrustum::NEAR_PLANE_IDX).then_some(plane))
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
        self.mesh == other.mesh && self.same_inputs(other)
    }
}

impl Caster {
    fn same_inputs(&self, other: &Self) -> bool {
        self.pose == other.pose && self.same_group(other)
    }

    fn same_group(&self, other: &Self) -> bool {
        self.bounds == other.bounds
            && self.layers == other.layers
            && self.tag == other.tag
            && self.no_frustum == other.no_frustum
            && self.unsupported == other.unsupported
            && self.same_rows(other)
    }

    fn same_rows(&self, other: &Self) -> bool {
        match (&self.instances, &other.instances) {
            (None, None) => true,
            (Some(a), Some(b)) => Weak::ptr_eq(a, b),
            _ => false,
        }
    }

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
        let previous = content.material_inputs.get(&id);
        let had_previous = previous.is_some();
        if previous != Some(&next) {
            // The caster observations already locate a newly referenced
            // material. A mutation to a shared input lacks that scope.
            content.global_dirty |= had_previous;
            content.material_inputs.insert(id, next);
        }
    }
}

fn asset_mutation<A: bevy_asset::Asset>(event: &AssetEvent<A>) -> Option<AssetId<A>> {
    match *event {
        AssetEvent::Modified { id } | AssetEvent::Removed { id } | AssetEvent::Unused { id } => {
            Some(id)
        }
        AssetEvent::Added { .. } | AssetEvent::LoadedWithDependencies { .. } => None,
    }
}

fn extract_source_events(
    mut meshes: Extract<MessageReader<AssetEvent<Mesh>>>,
    mut images: Extract<MessageReader<AssetEvent<Image>>>,
    mut shaders: Extract<MessageReader<AssetEvent<Shader>>>,
    mut content: ResMut<DirectionalCasterContent>,
) {
    content.prepared_frame = None;
    for event in meshes.read() {
        // An in-place edit can affect a shadow-only alternative. Removing an
        // unbound GPU source is residency. Its previously rasterized depth
        // remains usable, and any changed Mesh3d binding has its own journal entry.
        let changed = match event {
            AssetEvent::Modified { .. } => true,
            AssetEvent::Removed { id } => content.meshes.contains_key(id),
            _ => false,
        };
        content.global_dirty |= changed;
    }
    content
        .changed_images
        .extend(images.read().filter_map(asset_mutation));
    for event in shaders.read() {
        content.global_dirty |= matches!(
            event,
            AssetEvent::Modified { .. } | AssetEvent::Removed { .. }
        );
    }
}

fn prepare_revision(
    mut content: ResMut<DirectionalCasterContent>,
    frame: Res<FrameCount>,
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
    let readiness_changed = ready != content.last_prepared;
    let global = content.global_dirty || image_changed || readiness_changed;
    let occurrences = content.history.pending.len();
    if global || occurrences != 0 {
        content.revision = content
            .revision
            .checked_add(1)
            .expect("directional caster content revision");
        tracing::debug!(
            frame = frame.0,
            revision = content.revision,
            global,
            occurrences,
            source_or_overflow = content.global_dirty,
            image_changed,
            readiness_changed,
            "directional caster content revision"
        );
    }
    let revision = content.revision;
    content.history.finish(frame.0, revision, global);
    content.global_dirty = false;
    content.prepared_frame = ready.then_some(frame.0);
    content.last_prepared = ready;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use bevy_color::Color;
    use bevy_math::{Mat4, Vec3, Vec3A};

    fn caster_at(x: f32, layers: usize) -> Caster {
        Caster {
            mesh: AssetId::<Mesh>::default(),
            pose: Affine3A::from_translation(Vec3::new(x, 0., 0.5)),
            bounds: Some(Aabb {
                center: Vec3A::ZERO,
                half_extents: Vec3A::splat(0.25),
            }),
            layers: Some(RenderLayers::layer(layers)),
            tag: None,
            instances: None,
            no_frustum: false,
            unsupported: false,
        }
    }

    fn caster_frustum() -> Frustum {
        Frustum(ViewFrustum::from_clip_from_world(&Mat4::IDENTITY))
    }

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
        content.observe_caster(entity, Some(caster_at(0., 0)));
        assert_eq!(content.missing_bindings, 1);
        content.observe_material(entity, Some(material));
        assert_eq!(content.missing_bindings, 0);
        content.last_prepared = true;
        content.observe_caster(entity, Some(caster_at(0., 0)));
        content.observe_material(entity, Some(material));
        assert!(content.history.pending.is_empty());
        assert_eq!(content.materials.get(&material.untyped()), Some(&1));
        assert_eq!(content.meshes.get(&mesh), Some(&1));

        content.observe_caster(entity, None);
        content.observe_material::<StandardMaterial>(entity, None);
        assert_eq!(content.missing_bindings, 0);
        assert!(content.materials.is_empty());
        assert!(content.meshes.is_empty());
    }

    #[test]
    fn changed_casters_test_old_and_new_support_and_light_layers() {
        let entity = Entity::PLACEHOLDER.into();
        let mut content = DirectionalCasterContent::default();
        let frustum = caster_frustum();
        let light = RenderLayers::layer(0);
        content.observe_caster(entity, Some(caster_at(20., 0)));
        content.last_prepared = true;
        content.observe_caster(entity, Some(caster_at(25., 0)));
        content.history.finish(2, 2, false);
        assert!(content.history.valid_since(
            1,
            Some((&frustum, None)),
            &light,
            |_, _, _| false,
            None
        ));

        content.observe_caster(entity, Some(caster_at(0., 1)));
        content.history.finish(3, 3, false);
        assert!(content.history.valid_since(
            2,
            Some((&frustum, None)),
            &light,
            |_, _, _| false,
            None
        ));
        let other_light = RenderLayers::layer(1);
        assert!(!content.history.valid_since(
            2,
            Some((&frustum, None)),
            &other_light,
            |_, _, _| false,
            None
        ));

        content.observe_caster(entity, None);
        content.history.finish(4, 4, false);
        assert!(!content.history.valid_since(
            3,
            Some((&frustum, None)),
            &other_light,
            |_, _, _| false,
            None
        ));
        assert!(content.history.valid_since(
            4,
            Some((&frustum, None)),
            &other_light,
            |_, _, _| false,
            None
        ));
        content.history.finish(4 + HISTORY_FRAMES, 4, false);
        assert!(!content.history.valid_since(
            1,
            Some((&frustum, None)),
            &light,
            |_, _, _| false,
            None
        ));
    }

    #[test]
    fn static_group_supplied_union_is_bounded_even_when_color_skips_culling() {
        let mut history = ChangeHistory::default();
        let frustum = caster_frustum();
        let light = RenderLayers::layer(0);
        let mut caster = caster_at(5., 0);
        caster.no_frustum = true;
        assert!(history.push(ChangedOccurrence::new(&caster, OccurrenceChange::Geometry)));
        history.finish(1, 1, false);
        assert!(!history.valid_since(0, Some((&frustum, None)), &light, |_, _, _| false, None));

        let rows: Arc<[Affine3A]> = Arc::new([Affine3A::IDENTITY]);
        caster.instances = Some(Arc::downgrade(&rows));
        assert!(history.push(ChangedOccurrence::new(&caster, OccurrenceChange::Geometry)));
        history.finish(2, 2, false);
        assert!(history.valid_since(1, Some((&frustum, None)), &light, |_, _, _| false, None));

        caster.bounds.as_mut().unwrap().half_extents.x = 9.;
        assert!(history.push(ChangedOccurrence::new(&caster, OccurrenceChange::Geometry)));
        history.finish(3, 3, false);
        assert!(!history.valid_since(2, Some((&frustum, None)), &light, |_, _, _| false, None));
        history.finish(4, 4, true);
        assert!(!history.valid_since(3, Some((&frustum, None)), &light, |_, _, _| false, None));
        assert!(history.valid_since(4, Some((&frustum, None)), &light, |_, _, _| false, None));
    }

    #[test]
    fn only_immutable_mesh_rebinds_can_use_a_physical_writer_proof() {
        let entity = Entity::PLACEHOLDER.into();
        let meshes = Assets::<Mesh>::default();
        let [old_mesh, new_mesh] = core::array::from_fn(|_| meshes.reserve_handle().id());
        let rows: Arc<[Affine3A]> = Arc::new([Affine3A::IDENTITY]);
        let caster = |x, mesh| {
            let mut caster = caster_at(x, 0);
            caster.mesh = mesh;
            caster.instances = Some(Arc::downgrade(&rows));
            caster
        };
        let light = RenderLayers::layer(0);
        let frustum = caster_frustum();
        let spatial = Some((&frustum, None));
        let mut content = DirectionalCasterContent::default();
        let original_material = AssetId::<StandardMaterial>::default();
        content.observe_material(entity, Some(original_material));
        content.observe_caster(entity, Some(caster(0., old_mesh)));
        content.material_inputs.insert(
            original_material.untyped(),
            DirectionalShadowMaterial::standard(&StandardMaterial::default()),
        );
        content.last_prepared = true;
        content.observe_caster(entity, Some(caster(0., new_mesh)));
        assert!(
            content
                .material_inputs
                .contains_key(&original_material.untyped())
        );
        content.history.finish(2, 2, false);

        let proves_rebind = |id, old, new| (id, old, new) == (entity, old_mesh, new_mesh);
        assert!(
            content
                .history
                .valid_since(1, spatial, &light, proves_rebind, None)
        );
        assert!(
            content
                .history
                .valid_since(1, None, &light, proves_rebind, None)
        );
        assert!(
            !content
                .history
                .valid_since(1, spatial, &light, |_, _, _| false, None)
        );

        let material_assets = Assets::<StandardMaterial>::default();
        content.observe_material(entity, Some(material_assets.reserve_handle().id()));
        content.history.finish(3, 3, false);
        assert!(
            !content
                .history
                .valid_since(2, spatial, &light, |_, _, _| true, None)
        );

        content.observe_caster(entity, Some(caster(0.25, old_mesh)));
        content.history.finish(4, 4, false);
        assert!(
            !content
                .history
                .valid_since(3, None, &light, |_, _, _| true, None)
        );
    }

    #[test]
    fn static_span_can_defer_small_rows_but_not_materials_or_a_large_sweep() {
        let entity = Entity::PLACEHOLDER.into();
        let mut content = DirectionalCasterContent::default();
        let light = RenderLayers::layer(0);
        let material = AssetId::<StandardMaterial>::default();
        let before_rows: Arc<[Affine3A]> = Arc::new([Affine3A::IDENTITY]);
        let after_rows: Arc<[Affine3A]> = Arc::new([Affine3A::IDENTITY]);
        let caster = |x, rows| {
            let mut caster = caster_at(x, 0);
            caster.instances = Some(Arc::downgrade(rows));
            caster
        };
        content.observe_material(entity, Some(material));
        content.observe_caster(entity, Some(caster(0., &before_rows)));
        content.material_inputs.insert(
            material.untyped(),
            DirectionalShadowMaterial::standard(&StandardMaterial::default()),
        );
        content.last_prepared = true;
        content.observe_caster(entity, Some(caster(0.1, &after_rows)));
        content.history.finish(2, 2, false);
        let no_rebind = |_, _, _| false;
        assert!(
            content
                .history
                .valid_since(1, None, &light, no_rebind, Some(1.))
        );
        assert!(
            !content
                .history
                .valid_since(1, None, &light, no_rebind, Some(0.5))
        );

        content.observe_caster(entity, Some(caster(9., &after_rows)));
        content.history.finish(3, 3, false);
        assert!(
            !content
                .history
                .valid_since(2, None, &light, no_rebind, Some(1.))
        );

        let materials = Assets::<StandardMaterial>::default();
        content.observe_material(entity, Some(materials.reserve_handle().id()));
        content.history.finish(4, 4, false);
        assert!(
            !content
                .history
                .valid_since(3, None, &light, no_rebind, Some(100.))
        );
    }
}
