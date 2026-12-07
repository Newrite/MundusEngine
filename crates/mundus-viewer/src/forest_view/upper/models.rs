//! Coalesced stock model buffers for fully visible authenticated upper tiers.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroU32;
use std::ops::Deref;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use bevy::{
    camera::{
        primitives::Aabb,
        visibility::{ListedVisibilityCandidate, RenderLayers},
    },
    diagnostic::FrameCount,
    light::NotShadowCaster,
    material::OpaqueRendererMethod,
    math::Affine3A,
    pbr::{
        ForestDirectionalAlpha, ForestDirectionalModel, OpaqueShadowSource,
        PrepareStaticMeshInstances, StaticMeshCanonicalRows, StaticMeshInstanceBuffers,
        StaticMeshInstanceRange, StaticMeshInstances, StaticMeshRegionalBinding,
        StaticMeshRowTags,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_resource::{BufferId, TextureId},
        renderer::{RenderDevice, RenderQueue},
        sync_world::RenderEntity,
        texture::GpuImage,
    },
};
use mundus_world::{
    BaseAlpha, Bounds,
    hlod::{HlodNode, node_packet::tier::NodeTierBinding},
};

use crate::{
    forest_tier_startup::visual::ReadyProduct, geometry::MeshStream, stream::Stream,
    texture::TextureStream,
};

use super::{
    BindingMesh, Draw, ForestSpatialPrefetch, ForestTierScope, Layout, Material, UpperLayouts,
};

#[derive(Resource, Default)]
pub(super) struct UpperModels {
    scope: Option<(Entity, ForestTierScope)>,
    pub(super) nodes: BTreeMap<HlodNode, NodeModels>,
}

pub(super) struct NodeModels {
    pub(super) bindings: BTreeMap<NodeTierBinding, Arc<Model>>,
    expected_bindings: usize,
    pub(super) ready: Arc<AtomicBool>,
}

pub(in crate::forest_view) struct Model {
    pub(in crate::forest_view) representative: Entity,
    pub(in crate::forest_view) eye: Entity,
    allocation: Arc<ModelAllocation>,
}

/// One physical model owner. Any direct eye can create its own representative
/// over this storage without preparing or reserving its transforms again.
pub(in crate::forest_view) struct ModelAllocation {
    storage: Entity,
    room: Entity,
    pub(in crate::forest_view) node: HlodNode,
    bounds: Bounds,
    range: StaticMeshInstanceRange,
    mesh: Handle<Mesh>,
    binding: ModelMesh,
    authored_binding: u64,
    material: Handle<StandardMaterial>,
    recipe: Material,
    pub(in crate::forest_view) rows: u32,
    pub(in crate::forest_view) indices_per_instance: u32,
    pick_rows: Box<[(u32, u32)]>,
    pose_bytes: u64,
    gpu_bytes: u64,
    residency: AtomicU8,
    _reservation: crate::memory::Lease,
}

enum ModelMesh {
    Authored(BindingMesh),
    Regional(Arc<ReadyProduct>),
}

#[repr(u8)]
enum ModelResidency {
    Dormant,
    Active,
    Retired,
}

impl Deref for Model {
    type Target = ModelAllocation;

    fn deref(&self) -> &Self::Target {
        &self.allocation
    }
}

impl Model {
    pub(in crate::forest_view) fn selected_rows(
        &self,
        tag: u32,
    ) -> impl Iterator<Item = bevy::pbr::SelectionDepthDraw> + '_ {
        let start = self.pick_rows.partition_point(|(value, _)| *value < tag);
        self.pick_rows[start..].iter().take_while(move |(value, _)| *value == tag)
            .map(|&(_, row)| bevy::pbr::SelectionDepthDraw {
                entity: self.representative,
                row: Some(row),
            })
    }

    pub(in crate::forest_view) fn regional_binding(&self) -> Option<StaticMeshRegionalBinding> {
        Some(StaticMeshRegionalBinding {
            representative: self.representative.into(),
            mesh: self.mesh.id(),
            material: self.material.id(),
            instance_rows: NonZeroU32::new(self.rows)?,
        })
    }
}

impl ModelAllocation {
    pub(in crate::forest_view) fn storage(&self) -> Entity {
        self.storage
    }

    pub(in crate::forest_view) fn binding_receipt(
        &self,
    ) -> (AssetId<Mesh>, AssetId<StandardMaterial>, u64, u64) {
        (
            self.mesh.id(),
            self.material.id(),
            self.pose_bytes,
            self.gpu_bytes,
        )
    }

    pub(in crate::forest_view) fn directional_material(&self) -> Option<AssetId<StandardMaterial>> {
        match self.recipe.alpha {
            BaseAlpha::Opaque {} | BaseAlpha::Mask { .. } => Some(self.material.id()),
            BaseAlpha::Blend { .. } => None,
        }
    }

    pub(in crate::forest_view) fn directional_model(
        &self,
        storage: &StaticMeshInstances,
        image: ModelImage,
    ) -> Option<ForestDirectionalModel> {
        let canonical = self.range.canonical_rows()?.clone();
        let poses = self.range.pose_lifetime();
        if !poses.ptr_eq(&storage.pose_lifetime()) {
            return None;
        }
        let alpha = match (self.recipe.alpha, image) {
            (BaseAlpha::Opaque {}, _) => ForestDirectionalAlpha::Opaque,
            (BaseAlpha::Mask { cutoff }, ModelImage::Texture(image, texture)) => {
                ForestDirectionalAlpha::Mask {
                    image,
                    texture,
                    cutoff_bits: cutoff.to_bits(),
                }
            }
            _ => return None,
        };
        (canonical.row_count() == self.rows).then(|| ForestDirectionalModel {
            authored_binding: self.authored_binding,
            storage: self.storage.into(),
            source: OpaqueShadowSource {
                mesh: self.mesh.id(),
                material: self.material.id(),
                members: self.rows,
            },
            poses: poses.clone(),
            canonical,
            alpha,
        })
    }

    pub(in crate::forest_view) fn deferred_phase(&self) -> usize {
        if self.recipe.alpha.is_opaque() { 2 } else { 3 }
    }

    pub(in crate::forest_view) fn confirmed_image(
        &self,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> Option<ModelImage> {
        self.mesh_current(geometry).then_some(())?;
        material_image(self.recipe, &self.material, textures, materials)
    }

    pub(in crate::forest_view) fn prepared_binding(
        &self,
        image: Option<ModelImage>,
        models: &StaticMeshInstanceBuffers,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        images: &RenderAssets<GpuImage>,
    ) -> Option<(BufferId, u64)> {
        if let ModelImage::Texture(id, gpu) = image?
            && images.get(id)?.texture.id() != gpu
        {
            return None;
        }
        let mesh = self.mesh.id();
        let RenderMeshBufferInfo::Indexed { count, .. } = meshes.get(mesh)?.buffer_info else {
            return None;
        };
        let index = allocator.mesh_index_slice(&mesh)?;
        if count != self.indices_per_instance
            || index.range.start.checked_add(count)? > index.range.end
        {
            return None;
        }
        let (range, buffer, bytes) =
            models.prepared_model_binding(self.storage.into(), mesh, self.material.id())?;
        (range == (0..self.rows) && bytes == self.gpu_bytes).then_some((buffer, bytes))
    }

    pub(in crate::forest_view) fn mesh_current(&self, geometry: &MeshStream) -> bool {
        self.residency.load(Ordering::Acquire) == ModelResidency::Active as u8
            && match &self.binding {
                ModelMesh::Authored(BindingMesh::Far(key)) => geometry
                    .confirmed_forest_geometry(*key)
                    .is_some_and(|mesh| mesh.id() == self.mesh.id()),
                ModelMesh::Authored(BindingMesh::Lower { asset, level }) => {
                    geometry
                        .confirmed_asset(asset, *level)
                        .is_some_and(|mesh| mesh.id() == self.mesh.id())
                        && geometry.resident_forest_stock_mesh(asset, *level, self.mesh.id())
                }
                ModelMesh::Regional(product) => product.current(),
            }
    }

    pub(in crate::forest_view) fn resident_mesh_current(&self, geometry: &MeshStream) -> bool {
        self.residency.load(Ordering::Acquire) != ModelResidency::Retired as u8
            && match &self.binding {
                ModelMesh::Authored(BindingMesh::Far(key)) => geometry
                    .resident_forest_geometry(*key)
                    .is_some_and(|mesh| mesh.id() == self.mesh.id()),
                ModelMesh::Authored(BindingMesh::Lower { asset, level }) => {
                    geometry.resident_forest_stock_mesh(asset, *level, self.mesh.id())
                }
                ModelMesh::Regional(product) => product.current(),
            }
    }

    pub(in crate::forest_view) fn directional_mesh_available(&self, geometry: &MeshStream) -> bool {
        // Actual directional activation can request an upper Far mesh again.
        // The independent ordinary owner still supplies an authored lower tier.
        if let ModelMesh::Authored(BindingMesh::Lower { asset, level }) = &self.binding
            && geometry
                .confirmed_asset(asset, *level)
                .is_none_or(|mesh| mesh.id() != self.mesh.id())
        {
            return false;
        }
        self.resident_mesh_current(geometry)
    }

    pub(in crate::forest_view) fn set_dormant(&self, dormant: bool, commands: &mut Commands) {
        let state = if dormant {
            ModelResidency::Dormant
        } else {
            ModelResidency::Active
        };
        self.residency.store(state as u8, Ordering::Release);
        if let Ok(mut storage) = commands.get_entity(self.storage) {
            if dormant {
                storage.insert(bevy::pbr::DormantStaticMeshInstances);
            } else {
                storage.remove::<bevy::pbr::DormantStaticMeshInstances>();
            }
        }
    }

    #[cfg(feature = "render-debug")]
    pub(in crate::forest_view) fn diagnostic_regional_bounds(&self) -> Option<[[f32; 3]; 2]> {
        self.regional_product()?;
        Some([self.bounds.min, self.bounds.max])
    }

    pub(in crate::forest_view) fn regional_product(&self) -> Option<&ReadyProduct> {
        match &self.binding {
            ModelMesh::Regional(product) => Some(product),
            ModelMesh::Authored(_) => None,
        }
    }

    pub(in crate::forest_view) fn inside(
        &self,
        frustum: &bevy::camera::primitives::Frustum,
    ) -> bool {
        frustum.contains_aabb_identity(&Aabb::from_min_max(
            Vec3::from_array(self.bounds.min),
            Vec3::from_array(self.bounds.max),
        ))
    }

    pub(in crate::forest_view) fn intersects(
        &self,
        frustum: &bevy::camera::primitives::Frustum,
    ) -> bool {
        frustum.intersects_obb_identity(&Aabb::from_min_max(
            Vec3::from_array(self.bounds.min),
            Vec3::from_array(self.bounds.max),
        ))
    }

    pub(in crate::forest_view) fn in_reach(
        &self,
        position: Vec3,
        reach: mundus_world::hlod::selection::HlodDistance,
    ) -> bool {
        mundus_world::hlod::selection::HlodDistance::to_bounds(position.to_array(), self.bounds)
            .is_ok_and(|distance| distance <= reach)
    }

    pub(in crate::forest_view) fn despawn(&self, commands: &mut Commands) {
        self.residency
            .store(ModelResidency::Retired as u8, Ordering::Release);
        if let Ok(mut storage) = commands.get_entity(self.storage) {
            storage.despawn();
        }
    }

    pub(in crate::forest_view) fn for_eye(
        self: &Arc<Self>,
        eye: Entity,
        layers: &RenderLayers,
        commands: &mut Commands,
    ) -> Model {
        self.spawn_for_eye(eye, layers, self.range.for_eye(eye), commands)
    }

    pub(in crate::forest_view) fn color_range(
        &self,
        eye: Entity,
        readdress: impl FnOnce(&StaticMeshCanonicalRows) -> Option<StaticMeshCanonicalRows>,
    ) -> Option<StaticMeshInstanceRange> {
        let rows = readdress(self.range.canonical_rows()?)?;
        self.range.for_eye(eye).with_canonical_rows(rows)
    }

    pub(in crate::forest_view) fn spawn_for_eye(
        self: &Arc<Self>,
        eye: Entity,
        layers: &RenderLayers,
        range: StaticMeshInstanceRange,
        commands: &mut Commands,
    ) -> Model {
        let mut representative = commands.spawn((
            ChildOf(self.room),
            Transform::IDENTITY,
            Visibility::Hidden,
            layers.clone(),
            Aabb::from_min_max(
                Vec3::from_array(self.bounds.min),
                Vec3::from_array(self.bounds.max),
            ),
            Mesh3d(self.mesh.clone()),
            MeshMaterial3d(self.material.clone()),
            ListedVisibilityCandidate,
            range,
        ));
        if self.regional_product().is_some() {
            representative.insert(NotShadowCaster);
        }
        let representative = representative.id();
        Model {
            representative,
            eye,
            allocation: self.clone(),
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::forest_view) enum ModelImage {
    Untextured,
    Texture(AssetId<Image>, TextureId),
}

pub(in crate::forest_view) fn material_image(
    recipe: Material,
    material: impl Into<AssetId<StandardMaterial>>,
    textures: &TextureStream,
    materials: &Assets<StandardMaterial>,
) -> Option<ModelImage> {
    let material = materials.get(material)?;
    let mode = match recipe.alpha {
        BaseAlpha::Opaque {} => AlphaMode::Opaque,
        BaseAlpha::Mask { cutoff } => AlphaMode::Mask(cutoff),
        BaseAlpha::Blend { .. } => return None,
    };
    let [r, g, b] = recipe.color;
    if material.opaque_render_method != OpaqueRendererMethod::Deferred
        || material.alpha_mode != mode
        || material.base_color != Color::srgba(r, g, b, 1.)
    {
        return None;
    }
    let actual = material.base_color_texture.as_ref().map(Handle::id);
    let Some(slot) = recipe.textures.base_color() else {
        return actual.is_none().then_some(ModelImage::Untextured);
    };
    let (image, gpu, _) = textures.confirmed_tail(slot)?;
    (actual == Some(image) && !textures.shadow_tail_bytes_tainted(slot))
        .then_some(ModelImage::Texture(image, gpu))
}

pub(super) fn install(app: &mut App) {
    app.init_resource::<UpperModels>()
        .add_systems(PostUpdate, stage.after(super::observe));
    app.sub_app_mut(RenderApp)
        .init_resource::<ExtractedModels>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            observe_models
                .after(PrepareStaticMeshInstances)
                .in_set(RenderSystems::PrepareBindGroups),
        );
}

pub(super) fn stage(
    layouts: Res<UpperLayouts>,
    mut models: ResMut<UpperModels>,
    mut geometry: ResMut<MeshStream>,
    mut stream: ResMut<Stream>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    textures: Res<TextureStream>,
    cut: Option<Res<super::transaction::UpperCut>>,
    device: Res<RenderDevice>,
    mut commands: Commands,
) {
    let scope = layouts
        .0
        .as_ref()
        .map(|current| (current.eye, current.scope));
    if models.scope != scope {
        for staged in std::mem::take(&mut models.nodes).into_values() {
            retire(staged, &mut commands);
        }
        models.scope = scope;
    }
    let candidates = layouts.0.iter().flat_map(|current| {
        current.layouts.values().filter_map(|entry| {
            let (layout, projected) = entry.as_ref()?;
            let projected = projected.as_ref()?;
            let visible = projected.visibility?;
            (visible.all_inside
                && (projected.prefetch == Some(ForestSpatialPrefetch::Proxy(layout.node))
                    || (projected.stay && models.nodes.contains_key(&layout.node))
                    || cut.as_ref().is_some_and(|cut| cut.retains(layout.node))))
            .then_some(layout)
        })
    });
    let candidates: BTreeMap<_, _> = candidates.map(|layout| (layout.node, layout)).collect();
    models.nodes.retain(|node, staged| {
        if candidates.contains_key(node) {
            staged.bindings.retain(|_, model| {
                if model.mesh_current(&geometry) {
                    return true;
                }
                despawn(model, &mut commands);
                staged.ready.store(false, Ordering::Release);
                false
            });
            true
        } else {
            for model in staged.bindings.values() {
                despawn(model, &mut commands);
            }
            false
        }
    });
    if let Err(error) = geometry.set_upper_forest_geometry_demand(
        candidates
            .values()
            .flat_map(|layout| layout.draws.values().filter_map(|draw| draw.mesh.far_key())),
    ) {
        warn!(%error, "forest upper mesh demand rejected");
        return;
    }
    let Some(current) = &layouts.0 else { return };
    let layers = stream.layers(&current.space);
    let eye = current.eye;
    let scope = current.scope;
    for (node, layout) in candidates {
        let staged = models.nodes.entry(node).or_insert_with(|| NodeModels {
            bindings: BTreeMap::new(),
            expected_bindings: layout.draws.len(),
            ready: Arc::new(AtomicBool::new(false)),
        });
        for (identity, draw) in &layout.draws {
            if staged.bindings.contains_key(identity) {
                continue;
            }
            let Some(mesh) = draw.mesh.confirmed(&geometry).cloned() else {
                continue;
            };
            let material = stream.forest_material(
                draw.material.color,
                draw.material.alpha,
                draw.material.textures,
                &textures,
                &mut materials,
            );
            if material_image(draw.material, &material, &textures, &materials).is_none() {
                continue;
            }
            let Some(model) = stage_binding(
                draw,
                layout,
                scope.room,
                eye,
                &layers,
                identity,
                mesh,
                material,
                &mut stream,
                &device,
                &mut commands,
            ) else {
                return;
            };
            debug!(
                ?node,
                mesh = %identity.mesh,
                storage = ?model.storage,
                rows = model.rows,
                cpu_pose_bytes = model.pose_bytes,
                temporary_pose_bytes = model.pose_bytes,
                gpu_model_bytes = model.gpu_bytes,
                "forest upper model range staged"
            );
            staged.bindings.insert(identity.clone(), Arc::new(model));
            // Building and reserving one whole binding is the budget unit for this pilot.
            return;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stock model binding has exact room, asset and budget owners"
)]
fn stage_binding(
    draw: &Draw,
    layout: &Layout,
    room: Entity,
    eye: Entity,
    layers: &RenderLayers,
    identity: &NodeTierBinding,
    mesh: Handle<Mesh>,
    material: Handle<StandardMaterial>,
    stream: &mut Stream,
    device: &RenderDevice,
    commands: &mut Commands,
) -> Option<Model> {
    let allocation = stage_allocation(
        draw,
        layout,
        room,
        identity,
        mesh,
        material,
        super::draw_requested(),
        None,
        stream,
        device,
        commands,
    )
    .ok()?;
    Some(allocation.for_eye(eye, layers, commands))
}

pub(in crate::forest_view) enum ModelStageError {
    Invalid,
    Admission { gpu: u64, host: u64 },
}

#[expect(
    clippy::too_many_arguments,
    reason = "stock model buffer uses existing room, asset and streaming reservations"
)]
pub(in crate::forest_view) fn stage_allocation(
    draw: &Draw,
    layout: &Layout,
    room: Entity,
    identity: &NodeTierBinding,
    mesh: Handle<Mesh>,
    material: Handle<StandardMaterial>,
    parent_only: bool,
    canonical: Option<StaticMeshCanonicalRows>,
    stream: &mut Stream,
    device: &RenderDevice,
    commands: &mut Commands,
) -> Result<Arc<ModelAllocation>, ModelStageError> {
    let mut hash = DefaultHasher::new();
    (
        &identity.mesh,
        identity.variant_lod,
        identity.mesh_body.digest,
        identity.material,
    )
        .hash(&mut hash);
    let members = stream.editor_pick_enabled(room).then(|| {
        draw.runs.values().flat_map(|run| {
            layout.slabs[run.slab].packet().members()[run.rows.clone()]
                .iter()
                .map(|member| member.id.as_str())
        })
    });
    stage_model(
        ModelSetup {
            room,
            node: layout.node,
            bounds: draw.bounds,
            rows: draw.rows,
            indices_per_instance: identity.indices.get(),
            mesh,
            binding: ModelMesh::Authored(draw.mesh.clone()),
            authored_binding: hash.finish(),
            material,
            recipe: draw.material,
            parent_only,
            canonical,
        },
        stream,
        device,
        commands,
        members,
        |packed| {
            for run in draw.runs.values() {
                if run.binding_rows.start as usize != packed.len() {
                    return None;
                }
                packed.extend(
                    run.poses(&layout.slabs)
                        .iter()
                        .map(|&pose| crate::transform(pose).compute_affine()),
                );
                if run.binding_rows.end as usize != packed.len() {
                    return None;
                }
            }
            Some(())
        },
    )
}

pub(in crate::forest_view) fn stage_regional_allocation(
    node: HlodNode,
    product: Arc<ReadyProduct>,
    room: Entity,
    stream: &mut Stream,
    device: &RenderDevice,
    commands: &mut Commands,
) -> Result<Arc<ModelAllocation>, ModelStageError> {
    let origin = product.origin;
    let bounds = Bounds {
        min: std::array::from_fn(|i| origin[i] + product.bounds.min[i]),
        max: std::array::from_fn(|i| origin[i] + product.bounds.max[i]),
    };
    stage_model(
        ModelSetup {
            room,
            node,
            bounds,
            rows: 1,
            indices_per_instance: product.index_count.get(),
            mesh: product.mesh.clone(),
            material: product.material.clone(),
            recipe: Material {
                color: [1.; 3],
                alpha: BaseAlpha::Opaque {},
                textures: Default::default(),
            },
            binding: ModelMesh::Regional(product),
            authored_binding: 0,
            parent_only: true,
            canonical: None,
        },
        stream,
        device,
        commands,
        None::<std::iter::Empty<&str>>,
        |packed| {
            packed.push(Affine3A::from_translation(Vec3::from_array(origin)));
            Some(())
        },
    )
}

struct ModelSetup {
    room: Entity,
    node: HlodNode,
    bounds: Bounds,
    rows: u32,
    indices_per_instance: u32,
    mesh: Handle<Mesh>,
    binding: ModelMesh,
    authored_binding: u64,
    material: Handle<StandardMaterial>,
    recipe: Material,
    parent_only: bool,
    canonical: Option<StaticMeshCanonicalRows>,
}

fn stage_model<'a>(
    setup: ModelSetup,
    stream: &mut Stream,
    device: &RenderDevice,
    commands: &mut Commands,
    members: Option<impl Iterator<Item = &'a str>>,
    pack: impl FnOnce(&mut Vec<Affine3A>) -> Option<()>,
) -> Result<Arc<ModelAllocation>, ModelStageError> {
    let ModelSetup {
        room,
        node,
        bounds,
        rows,
        indices_per_instance,
        mesh,
        binding,
        authored_binding,
        material,
        recipe,
        parent_only,
        canonical,
    } = setup;
    if rows == 0 || rows > StaticMeshInstances::capacity(device) {
        return Err(ModelStageError::Invalid);
    }
    let pose_bytes = u64::from(rows) * size_of::<Affine3A>() as u64;
    let gpu_bytes = u64::from(rows) * StaticMeshInstances::instance_stride();
    let tag_bytes = if members.is_some() {
        u64::from(rows) * (size_of::<u32>() + size_of::<(u32, u32)>()) as u64
    } else {
        0
    };
    let host_bytes = pose_bytes + tag_bytes;
    let host_peak = host_bytes.checked_mul(2).ok_or(ModelStageError::Invalid)?;
    let denied = || ModelStageError::Admission {
        gpu: gpu_bytes,
        host: host_peak,
    };
    let page = stream.reserve_forest_model_page(rows).ok_or_else(denied)?;
    // The stock owner retains one packed affine allocation for a later binding rewrite.
    let mut reservation = stream.reserve_forest_host(host_peak).ok_or_else(denied)?;
    let mut packed = Vec::with_capacity(rows as usize);
    pack(&mut packed).ok_or(ModelStageError::Invalid)?;
    if packed.len() != rows as usize {
        return Err(ModelStageError::Invalid);
    }
    let instances = StaticMeshInstances::new(packed.into())
        .and_then(|instances| instances.with_reserved_page(page))
        .ok_or(ModelStageError::Invalid)?;
    let mut pick_rows = Vec::new();
    let row_tags = if let Some(members) = members {
        let tags = stream
            .editor_pick_tags_for_members(room, members)
            .ok_or(ModelStageError::Invalid)?;
        pick_rows.extend(tags.iter().copied().enumerate()
            .filter(|&(_, tag)| tag != 0)
            .map(|(row, tag)| (tag, row as u32)));
        pick_rows.sort_unstable();
        Some(StaticMeshRowTags::new(&instances, tags).ok_or(ModelStageError::Invalid)?)
    } else {
        None
    };
    reservation.confirm_upload(host_bytes, 0);
    let storage = commands.spawn_empty().id();
    let Some(range) = StaticMeshInstanceRange::new(
        storage,
        Entity::PLACEHOLDER,
        &instances,
        mesh.id(),
        material.id(),
        0..rows,
    )
    .and_then(|range| match canonical {
        Some(rows) => range.with_canonical_rows(rows),
        None => Some(range),
    }) else {
        commands.entity(storage).despawn();
        return Err(ModelStageError::Invalid);
    };
    let range = if parent_only {
        range.with_parent_only()
    } else {
        range
    };
    commands.entity(storage).insert((
        ChildOf(room),
        Transform::IDENTITY,
        Visibility::Hidden,
        RenderLayers::none(),
        Mesh3d(mesh.clone()),
        MeshMaterial3d(material.clone()),
        instances,
        NotShadowCaster,
    ));
    if let Some(row_tags) = row_tags {
        commands.entity(storage).insert(row_tags);
    }
    Ok(Arc::new(ModelAllocation {
        storage,
        room,
        node,
        bounds,
        range,
        mesh,
        binding,
        authored_binding,
        material,
        recipe,
        rows,
        indices_per_instance,
        pick_rows: pick_rows.into_boxed_slice(),
        pose_bytes,
        gpu_bytes,
        residency: AtomicU8::new(ModelResidency::Active as u8),
        _reservation: reservation,
    }))
}

fn despawn(model: &Model, commands: &mut Commands) {
    super::super::despawn_aliases(commands, &[model.representative], &[model.storage]);
}

fn retire(node: NodeModels, commands: &mut Commands) {
    for model in node.bindings.values() {
        despawn(model, commands);
    }
}

#[derive(Resource, Default)]
pub(super) struct ExtractedModels {
    scope: Option<(Entity, ForestTierScope)>,
    app_frame: u32,
    nodes: BTreeMap<HlodNode, ExtractedNode>,
}

#[derive(Default)]
struct ExtractedNode {
    bindings: BTreeMap<NodeTierBinding, ExtractedBinding>,
    expected_bindings: usize,
    previous: Option<ModelProof>,
    ready: Option<Arc<AtomicBool>>,
}

struct ExtractedBinding {
    model: Arc<Model>,
    image: Option<ModelImage>,
}

impl ExtractedModels {
    pub(super) fn ready_for(&self, eye: Entity, node: HlodNode, expected: &[Arc<Model>]) -> bool {
        self.scope.is_some_and(|(current, _)| current == eye)
            && self.nodes.get(&node).is_some_and(|models| {
                models.previous.is_some()
                    && models.bindings.len() == expected.len()
                    && models
                        .bindings
                        .values()
                        .zip(expected)
                        .all(|(actual, expected)| Arc::ptr_eq(&actual.model, expected))
            })
    }
}

fn extract(
    mut frame: ResMut<ExtractedModels>,
    models: Extract<Res<UpperModels>>,
    app_frame: Extract<Res<FrameCount>>,
    eyes: Extract<Query<&RenderEntity, With<crate::render::MainEye>>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    queue: Res<RenderQueue>,
) {
    frame.app_frame = app_frame.0;
    let scope = models
        .scope
        .and_then(|(eye, scope)| Some((eyes.get(eye).ok()?.id(), scope)));
    if frame.scope != scope {
        let outgoing = std::mem::take(&mut frame.nodes);
        if !outgoing.is_empty() {
            queue.on_submitted_work_done(move || drop(outgoing));
        }
        frame.scope = scope;
    }
    if scope.is_none() {
        return;
    }
    let mut outgoing = Vec::new();
    frame.nodes.retain(|node, extracted| {
        let Some(current) = models.nodes.get(node) else {
            outgoing.extend(
                std::mem::take(&mut extracted.bindings)
                    .into_values()
                    .map(|binding| binding.model),
            );
            return false;
        };
        extracted.bindings.retain(|identity, binding| {
            let keep = current
                .bindings
                .get(identity)
                .is_some_and(|current| Arc::ptr_eq(current, &binding.model));
            if !keep {
                outgoing.push(binding.model.clone());
            }
            keep
        });
        true
    });
    if !outgoing.is_empty() {
        queue.on_submitted_work_done(move || drop(outgoing));
    }
    for (&node, current) in &models.nodes {
        let extracted = frame.nodes.entry(node).or_default();
        extracted.expected_bindings = current.expected_bindings;
        extracted.ready = Some(current.ready.clone());
        for (identity, model) in &current.bindings {
            let image = model.confirmed_image(&geometry, &textures, &materials);
            if let Some(binding) = extracted.bindings.get_mut(identity) {
                binding.image = image;
            } else {
                extracted.bindings.insert(
                    identity.clone(),
                    ExtractedBinding {
                        model: model.clone(),
                        image,
                    },
                );
            }
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ModelProof {
    buffers: BTreeSet<BufferId>,
    bound_rows: u64,
    gpu_bytes: u64,
    cpu_pose_bytes: u64,
    temporary_pose_bytes_peak: u64,
    opaque_indices_if_drawn: u64,
    mask_indices_if_drawn: u64,
}

pub(super) fn observe_models(
    mut frame: ResMut<ExtractedModels>,
    models: Res<StaticMeshInstanceBuffers>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    images: Res<RenderAssets<GpuImage>>,
) {
    let Some((eye, scope)) = frame.scope else {
        return;
    };
    let app_frame = frame.app_frame;
    for (node, current) in &mut frame.nodes {
        let proof = model_proof(current, &models, &meshes, &allocator, &images);
        if let Some(ready) = &current.ready {
            ready.store(proof.is_some(), Ordering::Release);
        }
        if proof != current.previous {
            info!(
                ?eye,
                ?scope,
                ?node,
                app_frame,
                prepared_bindings = proof.as_ref().map_or(0, |ready| ready.buffers.len()),
                model_preparation_only = true,
                ?proof,
                "forest upper coalesced model binding"
            );
            current.previous = proof;
        }
    }
}

fn model_proof(
    node: &ExtractedNode,
    models: &StaticMeshInstanceBuffers,
    meshes: &RenderAssets<RenderMesh>,
    allocator: &MeshAllocator,
    images: &RenderAssets<GpuImage>,
) -> Option<ModelProof> {
    if node.bindings.is_empty() || node.bindings.len() != node.expected_bindings {
        return None;
    }
    let mut proof = ModelProof::default();
    for ExtractedBinding { model, image } in node.bindings.values() {
        let (buffer, bytes) = model.prepared_binding(*image, models, meshes, allocator, images)?;
        if !proof.buffers.insert(buffer) {
            return None;
        }
        proof.bound_rows += u64::from(model.rows);
        proof.gpu_bytes += bytes;
        proof.cpu_pose_bytes += model.pose_bytes;
        proof.temporary_pose_bytes_peak = proof.temporary_pose_bytes_peak.max(model.pose_bytes);
        let references = u64::from(model.rows) * u64::from(model.indices_per_instance);
        if model.recipe.alpha.is_opaque() {
            proof.opaque_indices_if_drawn += references;
        } else {
            proof.mask_indices_if_drawn += references;
        }
    }
    Some(proof)
}
