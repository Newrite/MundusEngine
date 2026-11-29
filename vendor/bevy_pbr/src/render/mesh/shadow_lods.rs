use super::*;
use crate::{OpaqueShadowSource, RenderMaterialInstances, StandardMaterial, WarmOpaqueShadowDraw};
use bevy_asset::UntypedAssetId;
use bevy_ecs::entity::EntityHashMap;
use bevy_render::mesh::allocator::MeshBufferSlice;
use bevy_render::render_phase::MeshDrawReceipt;
use core::ops::Range;

/// All physical inputs for one mesh, resolved together before binding a buffer.
pub struct ShadowDrawGeometry<'a> {
    /// Selected render asset.
    pub id: AssetId<Mesh>,
    pub(super) mesh: &'a RenderMesh,
    pub(super) vertex: MeshBufferSlice<'a>,
    pub(super) index: Option<MeshBufferSlice<'a>>,
    pub(super) paired: Option<paired_cards::CardDraw<'a>>,
    pub(super) compact: Option<compact_shadow::CompactDraw<'a>>,
    pub(crate) independent_opaque: bool,
}

pub(crate) struct PreparedShadowGeometry<'a> {
    pub mesh: &'a RenderMesh,
    pub vertex: &'a MeshBufferSlice<'a>,
    pub index_buffer: BufferId,
    pub index_format: IndexFormat,
    pub indices: Range<u32>,
    pub paired_pipeline: Option<(CachedRenderPipelineId, RenderPipelineId)>,
}

struct StockShadowIndices<'a> {
    buffer: &'a Buffer,
    format: IndexFormat,
    range: Range<u32>,
}

enum RigidShadowIndices<'a> {
    Stock(StockShadowIndices<'a>),
    Paired(paired_cards::CardDraw<'a>),
    Compact(compact_shadow::CompactDraw<'a>),
}

/// Buffers resolved at submission time. Slab growth changes the backing but
/// leaves indirect element offsets valid. Compact and paired products own
/// their separate streams and are invalidated by their selection owners.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum DirectionalIndexStream {
    Slab(MeshSlabId),
    Product(BufferId),
}

pub(crate) enum DirectionalGeometry<'a> {
    Mesh {
        vertex: MeshSlabId,
        index: DirectionalIndexStream,
        product: Option<&'a Buffer>,
    },
    Compact {
        buffer: &'a Buffer,
        index_offset: u64,
        kind: compact_shadow::CompactShadowDrawKind,
    },
}

pub(crate) struct DirectionalDraw<'a> {
    pub pipeline: CachedRenderPipelineId,
    pub geometry: DirectionalGeometry<'a>,
    pub format: IndexFormat,
    pub args: DrawIndexedIndirectArgs,
}

pub(crate) struct RigidShadowDraw<'a> {
    id: AssetId<Mesh>,
    independent_opaque: bool,
    vertex: MeshBufferSlice<'a>,
    stride: u64,
    indices: RigidShadowIndices<'a>,
}

impl<'a> RigidShadowDraw<'a> {
    // Mesh IDs identify immutable geometry for the duration of this pass.
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.id == other.id
            && match (&self.indices, &other.indices) {
                (RigidShadowIndices::Compact(a), RigidShadowIndices::Compact(b)) => a.same_draw(b),
                (RigidShadowIndices::Paired(a), RigidShadowIndices::Paired(b)) => {
                    a.cached == b.cached && a.indexed() == b.indexed()
                }
                (RigidShadowIndices::Stock(_), RigidShadowIndices::Stock(_)) => true,
                _ => false,
            }
    }

    pub(crate) fn index_count(&self) -> u32 {
        match &self.indices {
            RigidShadowIndices::Stock(indices) => indices.range.end - indices.range.start,
            RigidShadowIndices::Paired(cards) => cards.indexed().1.len() as u32,
            RigidShadowIndices::Compact(compact) => compact.indices(),
        }
    }

    pub(crate) fn independent_caster(&self, entity: MainEntity, source: AssetId<Mesh>, instances: u32) -> Option<MeshDrawReceipt> {
        self.independent_opaque.then(|| MeshDrawReceipt {
            entity,
            source,
            emitted: self.id,
            index_references: u64::from(self.index_count()) * u64::from(instances),
        })
    }

    pub(crate) fn record(&self, pass: &mut TrackedRenderPass<'a>, instances: Range<u32>) {
        match &self.indices {
            RigidShadowIndices::Stock(indices) => {
                let base = self.bind_vertex(pass);
                indices.record(pass, base, instances);
            }
            RigidShadowIndices::Paired(cards) => {
                let base = self.bind_vertex(pass);
                cards.draw(pass, base, instances);
            }
            RigidShadowIndices::Compact(compact) => compact.draw(pass, instances),
        }
    }

    pub(crate) fn mesh_id(&self) -> AssetId<Mesh> { self.id }

    pub(crate) fn directional_draw(
        &self,
        stock_pipeline: CachedRenderPipelineId,
        allocator: &MeshAllocator,
        rows: Range<u32>,
    ) -> Option<DirectionalDraw<'a>> {
        let mut args = DrawIndexedIndirectArgs {
            index_count: self.index_count(),
            instance_count: rows.end - rows.start,
            first_index: 0,
            base_vertex: 0,
            first_instance: rows.start,
        };
        if let RigidShadowIndices::Compact(compact) = &self.indices {
            let (pipeline, buffer, index_offset, kind) = compact.indirect();
            return Some(DirectionalDraw {
                pipeline, geometry: DirectionalGeometry::Compact { buffer, index_offset, kind },
                format: IndexFormat::Uint32, args,
            });
        }
        let slabs = allocator.mesh_slabs(&self.id)?;
        args.base_vertex = i32::try_from(self.vertex.range.start).ok()?;
        let (pipeline, index, product, format) = match &self.indices {
            RigidShadowIndices::Stock(indices) => {
                args.first_index = indices.range.start;
                (stock_pipeline, DirectionalIndexStream::Slab(slabs.index_slab_id?), None, indices.format)
            }
            RigidShadowIndices::Paired(cards) => {
                let buffer = cards.indirect_buffer();
                (cards.cached, DirectionalIndexStream::Product(buffer.id()), Some(buffer), IndexFormat::Uint32)
            }
            RigidShadowIndices::Compact(_) => unreachable!(),
        };
        Some(DirectionalDraw {
            pipeline, geometry: DirectionalGeometry::Mesh { vertex: slabs.vertex_slab_id, index, product },
            format, args,
        })
    }

    fn bind_vertex(&self, pass: &mut TrackedRenderPass<'a>) -> i32 {
        let (offset, vertices) =
            static_instances::local_vertex_stream(self.vertex.range.clone(), self.stride);
        pass.set_vertex_buffer(0, self.vertex.buffer.slice(offset..));
        vertices.start as i32
    }
}

impl<'a> StockShadowIndices<'a> {
    fn record(&self, pass: &mut TrackedRenderPass<'a>, base_vertex: i32, instances: Range<u32>) {
        pass.set_index_buffer(self.buffer.slice(..), self.format);
        pass.draw_indexed(self.range.clone(), base_vertex, instances);
    }
}

impl<'a> ShadowDrawGeometry<'a> {
    pub(crate) fn record_independent_caster(
        &self,
        pass: &mut TrackedRenderPass<'a>,
        entity: MainEntity,
        source: AssetId<Mesh>,
        indices: u32,
        instances: u32,
    ) {
        if self.independent_opaque {
            pass.record_mesh_draw(MeshDrawReceipt {
                entity,
                source,
                emitted: self.id,
                index_references: u64::from(indices) * u64::from(instances),
            });
        }
    }

    fn is_rigid(&self) -> bool {
        !self.mesh.has_morph_targets()
            && !self.mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
            && !self.mesh.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
    }

    pub(crate) fn rigid_index_count(&self) -> Option<u32> {
        if !self.is_rigid() {
            return None;
        }
        if let Some(compact) = &self.compact { return Some(compact.indices()); }
        let indexed = self.prepared_indexed()?;
        Some(indexed.indices.end - indexed.indices.start)
    }

    pub(crate) fn into_rigid_draw(self) -> Option<RigidShadowDraw<'a>> {
        if !self.is_rigid() {
            return None;
        }
        let indices = if let Some(compact) = self.compact {
            RigidShadowIndices::Compact(compact)
        } else if let Some(cards) = self.paired {
            RigidShadowIndices::Paired(cards)
        } else {
            RigidShadowIndices::Stock(self.stock_indices()?)
        };
        Some(RigidShadowDraw {
            id: self.id,
            independent_opaque: self.independent_opaque,
            vertex: self.vertex,
            stride: self.mesh.layout.0.layout().array_stride,
            indices,
        })
    }

    /// Issue the selected rigid indexed draw. Resolve the complete range before
    /// the caller's binding callback so an unsupported draw can use its tuple.
    pub(crate) fn draw_ready_indexed(
        &self,
        pass: &mut TrackedRenderPass<'a>,
        instances: Range<u32>,
        bind: impl FnOnce(&mut TrackedRenderPass<'a>),
    ) -> bool {
        if let Some(compact) = &self.compact {
            bind(pass);
            compact.draw(pass, instances);
            return true;
        }
        let (offset, vertices) = static_instances::local_vertex_stream(
            self.vertex.range.clone(),
            self.mesh.layout.0.layout().array_stride,
        );
        if let Some(cards) = &self.paired {
            bind(pass);
            pass.set_vertex_buffer(0, self.vertex.buffer.slice(offset..));
            cards.draw(pass, vertices.start as i32, instances);
            return true;
        }
        let Some(indices) = self.stock_indices() else {
            return false;
        };
        bind(pass);
        pass.set_vertex_buffer(0, self.vertex.buffer.slice(offset..));
        indices.record(pass, vertices.start as i32, instances);
        true
    }

    fn stock_indices(&self) -> Option<StockShadowIndices<'a>> {
        let index = self.index.as_ref()?;
        let RenderMeshBufferInfo::Indexed { count, index_format } = self.mesh.buffer_info else {
            return None;
        };
        let end = index.range.start.checked_add(count)?;
        (count > 0 && end <= index.range.end).then_some(StockShadowIndices {
            buffer: index.buffer,
            format: index_format,
            range: index.range.start..end,
        })
    }

    pub(crate) fn get(
        id: AssetId<Mesh>,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<Self> {
        let mesh = meshes.get(id)?;
        let vertex = allocator.mesh_vertex_slice(&id)?;
        let index = match mesh.buffer_info {
            RenderMeshBufferInfo::Indexed { .. } => Some(allocator.mesh_index_slice(&id)?),
            RenderMeshBufferInfo::NonIndexed => None,
        };
        Some(Self {
            id,
            mesh,
            vertex,
            index,
            paired: None,
            compact: None,
            independent_opaque: false,
        })
    }

    pub(crate) fn prepared_indexed(&self) -> Option<PreparedShadowGeometry<'_>> {
        if self.compact.is_some() {
            return None;
        }
        let (index_buffer, index_format, indices, paired_pipeline) =
            if let Some(cards) = &self.paired {
                let (buffer, range, pipeline) = cards.indexed();
                (
                    buffer,
                    IndexFormat::Uint32,
                    range,
                    Some((cards.cached, pipeline)),
                )
            } else {
                let index = self.stock_indices()?;
                (index.buffer.id(), index.format, index.range, None)
            };
        Some(PreparedShadowGeometry {
            mesh: self.mesh,
            vertex: &self.vertex,
            index_buffer,
            index_format,
            indices,
            paired_pipeline,
        })
    }

    pub(crate) fn stock_indexed(
        &self,
    ) -> Option<(&RenderMesh, &MeshBufferSlice<'a>, &MeshBufferSlice<'a>)> {
        if self.paired.is_some() || self.compact.is_some() {
            return None;
        }
        Some((self.mesh, &self.vertex, self.index.as_ref()?))
    }

    /// Physical mesh handle, element count and compact tier of an indexed draw.
    pub(super) fn indexed_submission(&self) -> Option<(AssetId<Mesh>, u32, Option<CompactShadowProductTier>)> {
        if let Some(compact) = &self.compact {
            return Some((compact.mesh, compact.indices(), Some(compact.tier)));
        }
        if let Some(paired) = &self.paired {
            let (_, span, _) = paired.indexed();
            return Some((self.id, span.end - span.start, None));
        }
        match self.mesh.buffer_info {
            RenderMeshBufferInfo::Indexed { count, .. } => Some((self.id, count, None)),
            RenderMeshBufferInfo::NonIndexed => None,
        }
    }

    /// Number of indexed triangles in the compatible alternate.
    pub fn indexed_triangles(&self) -> u64 {
        self.indexed_submission().map_or(0, |(_, count, _)| u64::from(count / 3))
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct ShadowLodTargets {
    pub(crate) meshes: HashMap<AssetId<Mesh>, AssetId<Mesh>>,
    pub(crate) groups: HashMap<MainEntity, ShadowGroupLod>,
    pub(crate) opaque_world_error: Option<f32>,
    singleton_opaque_world_error: Option<f32>,
    pub(crate) opaque_casters: HashMap<AssetId<Mesh>, OpaqueCaster>,
    pub(crate) generated_error: HashMap<AssetId<Mesh>, OpaqueCaster>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct ShadowLodCostInput {
    pub(crate) mesh: Option<AssetId<Mesh>>,
    pub(crate) opaque: Option<AssetId<Mesh>>,
    opaque_caster: Option<OpaqueCaster>,
    generated: Option<OpaqueCaster>,
    pub(crate) family: Option<AuthoredOpaqueShadowFamily>,
    world_error: Option<f32>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct OpaqueCaster {
    target: AssetId<Mesh>,
    world_error: f64,
    source_error: f64,
}

#[derive(Clone, PartialEq)]
pub(crate) struct ShadowGroupLod {
    source: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    target: AssetId<Mesh>,
}

impl ShadowGroupLod {
    pub(crate) fn target(&self) -> AssetId<Mesh> {
        self.target
    }

    fn matches(&self, source: AssetId<Mesh>, material: UntypedAssetId) -> bool {
        self.source == source && self.material.untyped() == material
    }
}

pub(super) fn compatible_static_mesh(
    original: &RenderMesh,
    alternate: &RenderMesh,
    source_count: u32,
    count: u32,
) -> bool {
    count > 0 && count < source_count && compatible_static_layout(original, alternate)
}

pub(crate) fn compatible_static_layout(original: &RenderMesh, alternate: &RenderMesh) -> bool {
    !(original.primitive_topology() != PrimitiveTopology::TriangleList
        || original.layout != alternate.layout
        || original.key_bits.bits() != alternate.key_bits.bits()
        || original.has_morph_targets()
        || alternate.has_morph_targets()
        || original.layout.0.contains(Mesh::ATTRIBUTE_JOINT_INDEX)
        || original.layout.0.contains(Mesh::ATTRIBUTE_JOINT_WEIGHT)
        || !original.layout.0.get_attribute_compression().is_empty())
}

/// Optional direct static geometry choices for the current prepared shadow views.
/// Contains weak IDs only. Rebuild after asset preparation each render frame,
/// before shadow diagnostics and draws read the same immutable resources.
#[derive(Resource, Default)]
pub struct StaticMeshShadowLods {
    directional_selector: bool,
    frame: Option<u32>,
    primary: Option<Entity>,
    view_slots: EntityHashMap<usize>,
    // Reuse target maps by registration slot. View identities belong to the
    // current frame, so new entities do not leave unused maps behind.
    view_targets: Vec<ShadowLodTargets>,
    opaque_families: HashMap<AssetId<Mesh>, AuthoredOpaqueShadowFamily>,
}

/// One authored rigid opaque tier and its optional ready stock allocation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AuthoredOpaqueShadowTier {
    pub level: usize,
    pub mesh: Option<AssetId<Mesh>>,
    pub error: f32,
    pub indices: u32,
}

impl AuthoredOpaqueShadowTier {
    fn fits_singleton(self, source: Self, max_scale: f64, budget: f64) -> bool {
        self.indices < source.indices
            && (f64::from(source.error) + f64::from(self.error)) * max_scale <= budget
    }
}

pub(crate) type AuthoredOpaqueShadowFamily = Arc<[AuthoredOpaqueShadowTier]>;

impl StaticMeshShadowLods {
    /// A directional selector will publish this frame's geometry, possibly
    /// after queueing. A local-light-only installation uses stock directional meshes.
    pub fn register_directional_selector(&mut self) {
        self.directional_selector = true;
    }

    pub(crate) fn queue_candidate(&self, view: Entity, frame: u32, source: AssetId<Mesh>) -> Option<AssetId<Mesh>> {
        if self.directional_selector { self.current_candidate(view, frame, source) } else { Some(source) }
    }

    /// This frame's primary cascade, also used by the paired-card diagnostics.
    pub fn prepared_view(&self) -> Option<Entity> {
        self.primary
    }

    /// Primary view geometry before per-draw material validation.
    pub fn effective_candidate(&self, source: AssetId<Mesh>) -> AssetId<Mesh> {
        self.primary
            .and_then(|view| self.view(view)?.meshes.get(&source).copied())
            .unwrap_or(source)
    }

    /// Discard last frame's eligibility, including when a camera or demand disappears.
    pub fn begin(&mut self, frame: u32, view: Option<Entity>) {
        self.directional_selector |= view.is_some();
        for targets in &mut self.view_targets[..self.view_slots.len()] {
            targets.meshes.clear();
            targets.groups.clear();
            targets.opaque_world_error = None;
            targets.singleton_opaque_world_error = None;
            targets.opaque_casters.clear();
            targets.generated_error.clear();
        }
        self.view_slots.clear();
        self.frame = Some(frame);
        self.primary = view;
        if let Some(view) = view {
            self.add_view(view);
        }
    }

    /// Open this frame if no directional selector has done so already.
    pub fn begin_if_needed(&mut self, frame: u32) {
        if self.frame != Some(frame) {
            self.begin(frame, None);
        }
    }

    pub(crate) fn primary_current(&self, view: Entity, frame: u32) -> bool {
        self.frame == Some(frame) && self.primary == Some(view)
    }

    pub(crate) fn has_receiver_refinement(&self, view: Entity, frame: u32) -> bool {
        self.primary_current(view, frame)
            && self
                .view(view)
                .is_some_and(|targets| !targets.groups.is_empty())
    }

    pub(crate) fn has_alternates(&self, view: Entity, frame: u32) -> bool {
        self.frame == Some(frame)
            && self.view(view).is_some_and(|targets| {
                !targets.meshes.is_empty() || !targets.groups.is_empty()
                    || !targets.opaque_casters.is_empty()
                    || targets.singleton_opaque_world_error.is_some()
            })
    }

    /// Register resident authored tiers from one validated mesh family. The caller
    /// provides the original error in metres and common authored bounds. Tiers
    /// are ordered from coarsest to finest, including possible camera sources.
    pub fn add_opaque_family(&mut self, tiers: &[AuthoredOpaqueShadowTier]) {
        if tiers.len() < 2
            || tiers.iter().any(|tier| {
                !tier.error.is_finite() || tier.error < 0. || tier.indices == 0
                    || tier.mesh.is_some_and(|mesh| self.opaque_families.contains_key(&mesh))
            })
            || !tiers.windows(2).all(|pair| pair[0].level > pair[1].level)
        {
            return;
        }
        let family = Arc::from(tiers);
        for mesh in tiers.iter().filter_map(|tier| tier.mesh) {
            self.opaque_families.insert(mesh, Arc::clone(&family));
        }
    }

    /// Replacing the resident family snapshot is independent of view preparation.
    pub fn clear_opaque_families(&mut self) {
        self.opaque_families.clear();
    }

    /// The maximum world-space error at the physical directional layer's resolution.
    pub fn set_opaque_error(&mut self, view: Entity, max_error_m: f32) {
        if let Some(&slot) = self.view_slots.get(&view)
            && max_error_m.is_finite() && max_error_m > 0.
        {
            self.view_targets[slot].opaque_world_error = Some(max_error_m);
        }
    }

    /// Allow ordinary one-row opaque casters to choose resident authored geometry.
    pub fn set_singleton_opaque_error(&mut self, view: Entity, max_error_m: f32) {
        if let Some(&slot) = self.view_slots.get(&view)
            && max_error_m.is_finite() && max_error_m > 0.
        {
            self.view_targets[slot].singleton_opaque_world_error = Some(max_error_m);
        }
    }

    pub(super) fn has_singleton_opaque_policy(&self, view: Entity, frame: u32) -> bool {
        self.frame == Some(frame)
            && !self.opaque_families.is_empty()
            && self.view(view).is_some_and(|targets| targets.singleton_opaque_world_error.is_some())
    }

    pub(crate) fn has_opaque_policy(&self, view: Entity) -> bool {
        !self.opaque_families.is_empty()
            && self.view(view).is_some_and(|targets| targets.opaque_world_error.is_some())
    }

    pub(crate) fn directional_selection(
        &self, view: Entity,
    ) -> (&ShadowLodTargets, &HashMap<AssetId<Mesh>, AuthoredOpaqueShadowFamily>) {
        static STOCK: std::sync::LazyLock<ShadowLodTargets> =
            std::sync::LazyLock::new(ShadowLodTargets::default);
        static NO_FAMILIES: std::sync::LazyLock<HashMap<AssetId<Mesh>, AuthoredOpaqueShadowFamily>> =
            std::sync::LazyLock::new(HashMap::default);
        let targets = self.view(view).unwrap_or(&STOCK);
        let families = if targets.opaque_world_error.is_some() {
            &self.opaque_families
        } else {
            &NO_FAMILIES
        };
        (targets, families)
    }

    pub(crate) fn directional_cost_input(
        &self,
        view: Entity,
        mesh: AssetId<Mesh>,
    ) -> ShadowLodCostInput {
        let (targets, families) = self.directional_selection(view);
        let opaque_caster = targets.opaque_casters.get(&mesh).cloned();
        ShadowLodCostInput {
            mesh: targets.meshes.get(&mesh).copied(),
            opaque: opaque_caster.as_ref().map(|caster| caster.target),
            opaque_caster,
            generated: targets.generated_error.get(&mesh).cloned(),
            family: families.get(&mesh).cloned(),
            world_error: targets.opaque_world_error,
        }
    }

    pub(crate) fn opaque_family(&self, source: AssetId<Mesh>) -> Option<&AuthoredOpaqueShadowFamily> {
        self.opaque_families.get(&source)
    }

    /// A material-changing caster is drawable only through its position-only
    /// depth pipeline. The stock selection remains available while that tuple warms.
    #[allow(clippy::too_many_arguments)]
    pub fn try_insert_opaque_caster(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        world_error: f64,
        source_error: f64,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        let Some(&slot) = self.view_slots.get(&view) else {
            return false;
        };
        if source == target || !world_error.is_finite() || world_error <= 0.
            || !source_error.is_finite() || source_error < 0.
            || !Self::resident_geometry_ready(target, meshes, allocator)
        {
            return false;
        }
        match self.view_targets[slot].opaque_casters.entry(source) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                entry.insert(OpaqueCaster { target, world_error, source_error });
                true
            }
        }
    }

    pub(crate) fn resolved_opaque_caster(
        &self,
        view: Entity,
        entity: MainEntity,
        source: AssetId<Mesh>,
        material: UntypedAssetId,
        groups: &StaticMeshInstanceBuffers,
    ) -> Option<(AssetId<Mesh>, f64, f64)> {
        let choices = self.view(view)?;
        if choices.groups.contains_key(&entity) {
            return None;
        }
        let caster = choices.opaque_casters.get(&source)?;
        let scale = groups.directional_opaque_scale(entity, source, material)?;
        Some((caster.target, caster.remaining_error(scale)?, scale))
    }

    /// Retain the projected budget already spent reaching the prepared authored tier.
    pub fn set_generated_error(&mut self, view: Entity, source: AssetId<Mesh>, target: AssetId<Mesh>, world_error: f64, source_error: f64) {
        if let Some(&slot) = self.view_slots.get(&view)
            && self.view_targets[slot].meshes.get(&source) == Some(&target)
            && world_error.is_finite() && source_error.is_finite()
        {
            self.view_targets[slot].generated_error.insert(source, OpaqueCaster { target, world_error, source_error });
        }
    }

    pub(crate) fn remaining_generated_error(&self, view: Entity, main: MainEntity, source: AssetId<Mesh>, effective: AssetId<Mesh>, max_scale: f64) -> Option<f64> {
        let choices = self.view(view)?;
        let caster = choices.generated_error.get(&source)?;
        (caster.target == effective && !choices.groups.contains_key(&main))
            .then(|| caster.remaining_error(max_scale)).flatten()
    }

    pub(crate) fn opaque_replacement<'a>(
        &self,
        view: Entity,
        entity: MainEntity,
        source: AssetId<Mesh>,
        material: UntypedAssetId,
        groups: &StaticMeshInstanceBuffers,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<ShadowDrawGeometry<'a>> {
        let choices = self.view(view)?;
        let limit = choices.opaque_world_error?;
        if choices.groups.contains_key(&entity) {
            return None;
        }
        let family = self.opaque_family(source)?;
        let scale = groups.directional_opaque_scale(entity, source, material)?;
        let original = meshes.get(source)?;
        for tier in family.iter() {
            if f64::from(tier.error) * scale > f64::from(limit) {
                continue;
            }
            if let Some(target) = tier.mesh
                && let Some(mut geometry) = ShadowDrawGeometry::get(target, meshes, allocator)
                && compatible_static_layout(original, geometry.mesh)
                && geometry.rigid_index_count().is_some()
            {
                geometry.independent_opaque = true;
                return Some(geometry);
            }
        }
        None
    }

    pub(super) fn opaque_singleton_replacement<'a>(
        &self,
        view: Entity,
        source: AssetId<Mesh>,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
        scale: impl FnOnce() -> Option<f64>,
        compact: impl FnOnce(&RenderMesh, AuthoredOpaqueShadowTier) -> Option<compact_shadow::CompactDraw<'a>>,
    ) -> Option<ShadowDrawGeometry<'a>> {
        let limit = f64::from(self.view(view)?.singleton_opaque_world_error?);
        let family = self.opaque_family(source)?;
        let source_level = family.iter().position(|tier| tier.mesh == Some(source))?;
        if source_level == 0 {
            return None;
        }
        let authored_source = family[source_level];
        let scale = scale().filter(|scale| scale.is_finite() && *scale > 0.0)?;
        let source_mesh = meshes.get(source)?;
        let RenderMeshBufferInfo::Indexed { count: source_count, .. } = source_mesh.buffer_info else {
            return None;
        };
        if source_count != authored_source.indices {
            return None;
        }
        let mut compact = Some(compact);
        for &tier in &family[..source_level] {
            if !tier.fits_singleton(authored_source, scale, limit) {
                continue;
            }
            if let Some(target) = tier.mesh
                && let Some(geometry) = ShadowDrawGeometry::get(target, meshes, allocator)
                && geometry.rigid_index_count() == Some(tier.indices)
                && compatible_static_mesh(source_mesh, geometry.mesh, source_count, tier.indices)
            {
                return Some(geometry);
            }
            // Request one preferred authored tier. A ready finer choice
            // can still cover this draw during preparation or reclamation.
            if let Some(select) = compact.take()
                && let Some(draw) = select(source_mesh, tier)
            {
                let mut geometry = ShadowDrawGeometry::get(source, meshes, allocator)?;
                geometry.compact = Some(draw);
                return Some(geometry);
            }
        }
        None
    }

    /// The early selector sealed this exact view in this frame, including a source fallback.
    pub fn current_candidate(
        &self,
        view: Entity,
        frame: u32,
        source: AssetId<Mesh>,
    ) -> Option<AssetId<Mesh>> {
        if self.frame != Some(frame) {
            return None;
        }
        let targets = self.view(view)?;
        Some(targets.meshes.get(&source).copied().unwrap_or(source))
    }

    /// Register a prepared render view for the frame opened by `begin`.
    pub fn add_view(&mut self, view: Entity) -> bool {
        if self.frame.is_none() {
            return false;
        }
        let slot = self.view_slots.len();
        let Entry::Vacant(entry) = self.view_slots.entry(view) else {
            return false;
        };
        if slot == self.view_targets.len() {
            self.view_targets.push(ShadowLodTargets::default());
        }
        entry.insert(slot);
        true
    }

    fn view(&self, entity: Entity) -> Option<&ShadowLodTargets> {
        let slot = *self.view_slots.get(&entity)?;
        Some(&self.view_targets[slot])
    }

    /// Prepared source and replacement mesh IDs for this shadow view. The draw
    /// still checks the material and physical allocations before binding them.
    pub fn candidates(
        &self,
        view: Entity,
    ) -> impl Iterator<Item = (AssetId<Mesh>, AssetId<Mesh>)> + '_ {
        self.view(view)
            .into_iter()
            .flat_map(|targets| &targets.meshes)
            .map(|(&source, &target)| (source, target))
    }

    /// Register the first compatible resident alternative. The caller supplies
    /// candidates in preference order and certifies their geometric error.
    pub fn try_insert(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        self.insert_geometry(view, source, target, meshes, allocator, false)
    }

    /// Current full indexed vertex/index allocation for an authored rigid source or fallback.
    pub fn resident_geometry_ready(
        id: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        let Some(mesh) = meshes.get(id) else {
            return false;
        };
        let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
            return false;
        };
        compatible_static_layout(mesh, mesh)
            && mesh.vertex_count > 0
            && count > 0
            && allocator
                .mesh_vertex_slice(&id)
                .is_some_and(|s| s.range.len() >= mesh.vertex_count as usize)
            && allocator
                .mesh_index_slice(&id)
                .is_some_and(|s| s.range.len() >= count as usize)
    }

    /// The owning shadow view selected an independently authored tier, which may be finer.
    pub fn try_insert_resident(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        self.insert_geometry(view, source, target, meshes, allocator, true)
    }

    fn insert_geometry(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        independent: bool,
    ) -> bool {
        let Some(&slot) = self.view_slots.get(&view) else {
            return false;
        };
        let Some(original) = meshes.get(source) else {
            return false;
        };
        let Some(alternate) = meshes.get(target) else {
            return false;
        };
        let (
            RenderMeshBufferInfo::Indexed {
                count: source_count,
                ..
            },
            RenderMeshBufferInfo::Indexed { count, .. },
        ) = (&original.buffer_info, &alternate.buffer_info)
        else {
            return false;
        };
        if independent {
            if source == target || !compatible_static_layout(original, alternate) {
                return false;
            }
            if ![source, target]
                .into_iter()
                .all(|id| Self::resident_geometry_ready(id, meshes, allocator))
            {
                return false;
            }
        } else if !compatible_static_mesh(original, alternate, *source_count, *count)
            || [source, target].into_iter().any(|id| {
                allocator.mesh_vertex_slice(&id).is_none()
                    || allocator.mesh_index_slice(&id).is_none()
            })
        {
            return false;
        }
        self.view_targets[slot].meshes.insert(source, target);
        true
    }

    /// Install a ready authored tier for a current direct rigid caster group.
    /// The caller certifies the light-space error and supplies the source
    /// tuple obtained from the prepared model owner.
    pub fn try_insert_caster_group(
        &mut self,
        view: Entity,
        entity: MainEntity,
        source: OpaqueShadowSource,
        target: AssetId<Mesh>,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> bool {
        let Some(&slot) = self.view_slots.get(&view) else {
            return false;
        };
        let Some(original) = meshes.get(source.mesh) else {
            return false;
        };
        let Some(alternate) = meshes.get(target) else {
            return false;
        };
        if source.mesh == target
            || !compatible_static_layout(original, alternate)
            || !Self::resident_geometry_ready(target, meshes, allocator)
        {
            return false;
        }
        self.view_targets[slot].groups.insert(
            entity,
            ShadowGroupLod {
                source: source.mesh,
                material: source.material,
                target,
            },
        );
        true
    }

    /// Refine one current opaque main C3 draw while leaving its broad
    /// fallback intact. The caller certifies local receiver need and tier error.
    pub fn try_insert_opaque_group_refinement(
        &mut self,
        proof: &WarmOpaqueShadowDraw,
        target: AssetId<Mesh>,
        remaining_index_references: u64,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Option<u64> {
        let view = proof.observed_view();
        let draw = proof.observed_draw();
        let &slot = self.view_slots.get(&view.view)?;
        if !self.primary_current(view.view, view.frame)
            || view.retained.subview_index != 3
            || self.view_targets[slot].groups.contains_key(&draw.entity)
            || self.effective_candidate(draw.mesh) != draw.effective_mesh
            || !Self::resident_geometry_ready(target, meshes, allocator)
        {
            return None;
        }
        let original = meshes.get(draw.mesh)?;
        let alternate = meshes.get(target)?;
        let RenderMeshBufferInfo::Indexed { count, .. } = alternate.buffer_info else {
            return None;
        };
        if !compatible_static_layout(original, alternate) {
            return None;
        }
        let extra = refinement_references(
            u32::try_from(draw.indices.len()).ok()?,
            count,
            u32::try_from(draw.instances.len()).ok()?,
            remaining_index_references,
        )?;
        self.view_targets[slot].groups.insert(
            draw.entity,
            ShadowGroupLod {
                source: draw.mesh,
                material: draw.material,
                target,
            },
        );
        Some(extra)
    }

    /// Effective alternate and index count for a ready direct static group.
    /// A custom vertex shader may interpret the original model header differently.
    pub fn replacement<'a>(
        &self,
        view: Entity,
        source: AssetId<Mesh>,
        materials: &RenderMaterialInstances,
        entity: MainEntity,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<ShadowDrawGeometry<'a>> {
        let material = materials.mesh_material(entity)?;
        if material.type_id() != TypeId::of::<StandardMaterial>() {
            return None;
        }
        self.replacement_for_material(view, source, material, entity, meshes, allocator)
    }

    pub(super) fn replacement_for_material<'a>(
        &self,
        view: Entity,
        source: AssetId<Mesh>,
        material: UntypedAssetId,
        entity: MainEntity,
        meshes: &'a RenderAssets<RenderMesh>,
        allocator: &'a MeshAllocator,
    ) -> Option<ShadowDrawGeometry<'a>> {
        let choices = self.view(view)?;
        if let Some(group) = choices.groups.get(&entity)
            && group.matches(source, material)
            && let Some(geometry) = ShadowDrawGeometry::get(group.target, meshes, allocator)
        {
            return Some(geometry);
        }
        ShadowDrawGeometry::get(*choices.meshes.get(&source)?, meshes, allocator)
    }
}

impl OpaqueCaster {
    fn remaining_error(&self, scale: f64) -> Option<f64> {
        let remaining = self.world_error / scale - self.source_error;
        (remaining >= 0.).then_some(remaining)
    }
}

fn refinement_references(
    fallback_indices: u32,
    candidate_indices: u32,
    members: u32,
    remaining: u64,
) -> Option<u64> {
    let added = u64::from(candidate_indices.checked_sub(fallback_indices)?) * u64::from(members);
    (added > 0 && added <= remaining).then_some(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpublished_compact_tier_must_fit_source_error_and_reduce_indices() {
        let source = AuthoredOpaqueShadowTier {
            level: 1,
            mesh: Some(AssetId::default()),
            error: 1.0,
            indices: 90,
        };
        let middle = AuthoredOpaqueShadowTier { level: 2, mesh: None, error: 3.0, indices: 36 };
        let coarse = AuthoredOpaqueShadowTier { level: 3, mesh: None, error: 5.0, indices: 12 };
        assert!(middle.fits_singleton(source, 2.0, 8.0));
        assert!(!coarse.fits_singleton(source, 2.0, 8.0));
        assert!(!AuthoredOpaqueShadowTier { indices: source.indices, ..middle }
            .fits_singleton(source, 2.0, 8.0));

        let mut lods = StaticMeshShadowLods::default();
        let family = [coarse, middle, source];
        lods.add_opaque_family(&family);
        assert_eq!(lods.opaque_family(source.mesh.unwrap()).map(|family| &**family), Some(family.as_slice()));
    }

    #[test]
    fn queue_requires_fresh_directional_choices_only_when_a_selector_owns_them() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let mirror = world.spawn_empty().id();
        let source = AssetId::default();
        let mut lods = StaticMeshShadowLods::default();
        lods.begin_if_needed(7);
        assert_eq!(lods.queue_candidate(eye, 8, source), Some(source));
        lods.register_directional_selector();
        assert_eq!(lods.queue_candidate(eye, 8, source), None);
        lods.begin(8, Some(eye));
        assert_eq!(lods.queue_candidate(eye, 8, source), Some(source));
        assert_eq!(lods.queue_candidate(mirror, 8, source), None);
        // A source-only main C2 is a sealed current choice in its own view.
        let c2 = world.spawn_empty().id();
        assert!(lods.add_view(c2));
        assert_eq!(lods.queue_candidate(c2, 8, source), Some(source));
        assert_eq!(lods.candidates(c2).count(), 0);
        assert_eq!(lods.queue_candidate(mirror, 8, source), None);
        assert_eq!(lods.queue_candidate(c2, 9, source), None);
        assert_eq!(lods.queue_candidate(eye, 9, source), None);
    }

    #[test]
    fn local_group_refinement_requires_the_same_current_source_and_material() {
        let [source, other, target] = [1, 2, 3].map(|id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        });
        let [material, other_material] = [4, 5].map(|id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        });
        let group = ShadowGroupLod {
            source,
            material,
            target,
        };
        assert!(group.matches(source, material.untyped()));
        assert!(!group.matches(other, material.untyped()));
        assert!(!group.matches(source, other_material.untyped()));
    }

    #[test]
    fn receiver_refinement_charges_only_positive_added_indices_for_actual_instances() {
        assert_eq!(refinement_references(12, 18, 4, 24), Some(24));
        assert_eq!(refinement_references(12, 18, 4, 23), None);
        assert_eq!(refinement_references(12, 6, 4, 99), None);
        assert_eq!(refinement_references(12, 12, 4, 99), None);
        assert_eq!(refinement_references(12, 18, 0, 99), None);
    }

    #[test]
    fn prepared_choices_are_view_local_and_reuse_storage_after_frame_turnover() {
        let mut world = World::new();
        let primary = world.spawn_empty().id();
        let extra: [_; 7] = core::array::from_fn(|_| world.spawn_empty().id());
        let mesh = |id| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(id),
        };
        let [source, primary_target, fallback] = [1, 2, 3].map(mesh);
        let mut lods = StaticMeshShadowLods::default();
        assert!(!lods.add_view(primary));
        lods.begin(8, Some(primary));
        assert!(lods.primary_current(primary, 8));
        assert!(!lods.primary_current(primary, 9));
        assert!(!lods.primary_current(extra[6], 8));
        assert!(!lods.add_view(primary));
        let primary_slot = lods.view_slots[&primary];
        lods.view_targets[primary_slot].meshes.insert(source, primary_target);
        for (index, view) in extra.into_iter().enumerate() {
            assert!(lods.add_view(view));
            assert_eq!(lods.current_candidate(view, 8, fallback), Some(fallback));
            let target = mesh(index as u128 + 4);
            let slot = lods.view_slots[&view];
            lods.view_targets[slot].meshes.insert(source, target);
            assert!(!lods.add_view(view));
            assert_eq!(lods.current_candidate(view, 8, source), Some(target));
            assert_eq!(lods.current_candidate(view, 9, source), None);
            assert_eq!(lods.candidates(view).next(), Some((source, target)));
        }
        assert_eq!(lods.prepared_view(), Some(primary));
        assert_eq!(lods.effective_candidate(source), primary_target);
        let mut previous = [primary; 8];
        previous[1..].copy_from_slice(&extra);
        let capacity: Vec<_> = lods
            .view_targets
            .iter()
            .map(|targets| targets.meshes.capacity())
            .collect();
        for frame in 9..=12 {
            lods.begin(frame, None);
            assert_eq!(lods.prepared_view(), None);
            assert_eq!(lods.effective_candidate(source), source);
            for view in previous {
                assert!(world.despawn(view));
                assert_eq!(lods.current_candidate(view, frame, source), None);
                assert_eq!(lods.candidates(view).next(), None);
            }
            previous = core::array::from_fn(|_| world.spawn_empty().id());
            for view in previous {
                assert!(lods.add_view(view));
                assert_eq!(lods.current_candidate(view, frame, source), Some(source));
            }
            assert_eq!(lods.view_slots.len(), previous.len());
            assert_eq!(lods.view_targets.len(), previous.len());
            assert!(
                lods.view_targets
                    .iter()
                    .zip(&capacity)
                    .all(|(targets, &capacity)| targets.meshes.capacity() == capacity)
            );
        }
        lods.begin(13, Some(previous[7]));
        assert!(lods.primary_current(previous[7], 13));
        assert_eq!(
            lods.current_candidate(previous[7], 13, source),
            Some(source)
        );
        for &view in &previous[..7] {
            assert_eq!(lods.candidates(view).next(), None);
        }
    }
}
