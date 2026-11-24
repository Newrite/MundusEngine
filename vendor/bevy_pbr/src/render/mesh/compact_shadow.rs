//! Exact rigid depth streams shared by direct stock shadow views.
use super::*;
use bevy_ecs::entity::EntityHashMap;
use bevy_mesh::VertexBufferLayout;
use bevy_render::{
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    erased_render_asset::ErasedRenderAssets,
};

/// Attribute contract of a certified rigid caster product.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CompactShadowLayout {
    Position,
    PositionUv,
}

impl CompactShadowLayout {
    fn stride(self) -> u64 {
        match self {
            Self::Position => 12,
            Self::PositionUv => 20,
        }
    }
}

/// A selected physical render mesh and the stock surface's depth contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct CompactShadowKey {
    pub mesh: AssetId<Mesh>,
    pub layout: CompactShadowLayout,
}

/// Issued by the owner after attesting the consumed source tier. Counts describe
/// one validated little-endian packed tier, followed by u32 triangle indices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactShadowCertificate {
    pub generation: u64,
    pub product: [u8; 32],
    pub vertices: u32,
    pub indices: u32,
}

impl CompactShadowCertificate {
    fn bytes(self, layout: CompactShadowLayout) -> Option<u64> {
        (self.vertices > 0 && self.indices > 0 && self.indices.is_multiple_of(3))
            .then(|| u64::from(self.vertices) * layout.stride() + u64::from(self.indices) * 4)
    }
}

struct Allocation {
    certificate: CompactShadowCertificate,
    buffer: Buffer,
    charge: DedicatedGpuReservation,
    last_used: u64,
}

type VariantKey = (CachedRenderPipelineId, CompactShadowLayout);

/// Physical submissions in the most recently finished render. Indices include
/// all instances. Each allocation is counted once across lights and eyes.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactShadowStats {
    pub draws: u64,
    pub instances: u64,
    pub indices: u64,
}
#[derive(Default)]
struct Observed {
    demand: HashSet<CompactShadowKey>,
    variants: HashSet<VariantKey>,
    draws: EntityHashMap<[CompactShadowStats; 2]>,
}

/// Render-world owner. A host inserts this resource to enable collection and
/// supplies only current, independently validated streams to upload.
#[derive(Resource)]
pub struct CompactShadowGeometry {
    budget: DedicatedGpuBudget,
    queue: Option<RenderQueue>,
    allocations: HashMap<CompactShadowKey, Allocation>,
    variants: HashMap<VariantKey, Option<CachedRenderPipelineId>>,
    observed: Parallel<Observed>,
    frame: u64,
    demanded: HashSet<CompactShadowKey>,
    stats: [CompactShadowStats; 2],
    draws: EntityHashMap<[CompactShadowStats; 2]>,
    backing_bytes: u64,
}

impl CompactShadowGeometry {
    pub fn new(budget: DedicatedGpuBudget) -> Self {
        Self {
            budget,
            queue: None,
            allocations: default(),
            variants: default(),
            observed: default(),
            frame: 0,
            demanded: default(),
            stats: default(),
            draws: default(),
            backing_bytes: 0,
        }
    }
    pub fn demanded(&self) -> impl Iterator<Item = CompactShadowKey> + '_ {
        self.demanded.iter().copied()
    }
    pub fn stats(&self, layout: CompactShadowLayout) -> CompactShadowStats {
        self.stats[layout as usize]
    }
    pub fn view_stats(&self, view: Entity, layout: CompactShadowLayout) -> CompactShadowStats {
        self.draws
            .get(&view)
            .map(|counts| counts[layout as usize])
            .unwrap_or_default()
    }
    pub fn backing_bytes(&self) -> u64 {
        self.backing_bytes
    }
    pub fn resident(&self, key: CompactShadowKey, certificate: CompactShadowCertificate) -> bool {
        self.allocations
            .get(&key)
            .is_some_and(|a| a.certificate == certificate)
    }
    /// Withdraw one changed or unloaded source. Its charge retires at the queue fence.
    pub fn remove(&mut self, key: CompactShadowKey) {
        if let Some(old) = self.allocations.remove(&key) {
            self.backing_bytes -= old.charge.bytes();
        }
    }

    /// Remove superseded backing before draw encoding. Valid but idle entries
    /// may remain reusable until the shared GPU budget reports pressure.
    pub fn retain_current(
        &mut self,
        mut current: impl FnMut(CompactShadowKey, CompactShadowCertificate) -> bool,
    ) {
        self.allocations.retain(|&key, entry| {
            let keep = current(key, entry.certificate);
            if !keep {
                self.backing_bytes -= entry.charge.bytes();
            }
            keep
        });
    }

    /// The producer validates stream indices, coordinates and recipe identity
    /// before handoff. The render owner checks physical layout and admission.
    pub fn upload(
        &mut self,
        key: CompactShadowKey,
        certificate: CompactShadowCertificate,
        validated_tier_bytes: &[u8],
        device: &RenderDevice,
    ) -> bool {
        if self.resident(key, certificate) {
            return true;
        }
        self.remove(key);
        let Some(size) = certificate.bytes(key.layout) else {
            return false;
        };
        if validated_tier_bytes.len() as u64 != size
            || size > device.limits().max_buffer_size
            || self.budget.pressure() != 0
        {
            return false;
        }
        let Some(mut charge) = self.budget.reserve(size) else {
            return false;
        };
        charge.begin_allocation();
        let buffer = device.create_buffer_with_data(&BufferInitDescriptor {
            label: Some("compact stock shadow geometry"),
            contents: validated_tier_bytes,
            usage: BufferUsages::VERTEX | BufferUsages::INDEX,
        });
        let retired = buffer.clone();
        charge.destroy_after_use(move || retired.destroy());
        charge.confirm();
        self.backing_bytes += size;
        self.allocations.insert(
            key,
            Allocation {
                certificate,
                buffer,
                charge,
                last_used: self.frame,
            },
        );
        true
    }

    pub(super) fn select<'w>(
        &'w self,
        view: Entity,
        effective: AssetId<Mesh>,
        mesh: &RenderMesh,
        item: &Shadow,
        materials: &RenderMaterialInstances,
        prepared: &ErasedRenderAssets<PreparedMaterial>,
        pipelines: &'w PipelineCache,
    ) -> Option<CompactDraw<'w>> {
        let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
            return None;
        };
        if !compatible_static_layout(mesh, mesh) {
            return None;
        }
        let material = materials.mesh_material(item.main_entity())?;
        if material.type_id() != TypeId::of::<StandardMaterial>() {
            return None;
        }
        let material = prepared.get(material)?;
        let layout = match material.properties.alpha_mode {
            AlphaMode::Opaque if opaque_material_binding(
                item.batch_set_key.material_bind_group_index, material.binding.group.0,
            ) => {
                CompactShadowLayout::Position
            }
            AlphaMode::Mask(_)
                if material.standard_shadow_mask().is_some()
                    && item.batch_set_key.material_bind_group_index
                        == Some(material.binding.group.0) =>
            {
                CompactShadowLayout::PositionUv
            }
            _ => return None,
        };
        let stock = item.batch_set_key.pipeline;
        let variant_key = (stock, layout);
        let Some(variant) = self.variants.get(&variant_key) else {
            self.observed.scope(|s| {
                s.variants.insert(variant_key);
            });
            return None;
        };
        let pipeline = pipelines.get_render_pipeline((*variant)?)?;
        let key = CompactShadowKey {
            mesh: effective,
            layout,
        };
        self.observed.scope(|s| {
            s.demand.insert(key);
        });
        let allocation = self.allocations.get(&key)?;
        if count != allocation.certificate.indices {
            return None;
        }
        Some(CompactDraw {
            view,
            stock,
            pipeline,
            allocation,
            layout,
            observed: &self.observed,
        })
    }
}

impl Drop for CompactShadowGeometry {
    fn drop(&mut self) {
        self.allocations.clear();
        if let Some(queue) = &self.queue {
            self.budget.fence_retired(queue);
        }
    }
}

pub(super) struct CompactDraw<'a> {
    view: Entity,
    stock: CachedRenderPipelineId,
    pipeline: &'a RenderPipeline,
    allocation: &'a Allocation,
    layout: CompactShadowLayout,
    observed: &'a Parallel<Observed>,
}
impl<'a> CompactDraw<'a> {
    pub(super) fn draw(&self, pass: &mut TrackedRenderPass<'a>, instances: core::ops::Range<u32>) {
        let allocation = self.allocation;
        let offset = u64::from(allocation.certificate.vertices) * self.layout.stride();
        let count = allocation.certificate.indices;
        pass.set_compatible_pipeline_variant(self.stock, self.pipeline);
        pass.set_vertex_buffer(0, allocation.buffer.slice(..offset));
        pass.set_index_buffer(allocation.buffer.slice(offset..), IndexFormat::Uint32);
        self.observed.scope(|s| {
            let stats = &mut s.draws.entry(self.view).or_default()[self.layout as usize];
            stats.draws += 1;
            stats.instances += instances.len() as u64;
            stats.indices += u64::from(count) * instances.len() as u64;
        });
        pass.draw_indexed(0..count, 0, instances);
    }
}

pub(crate) fn cleanup(
    mut geometry: Option<ResMut<CompactShadowGeometry>>,
    pipelines: Res<PipelineCache>,
    queue: Res<RenderQueue>,
) {
    let Some(owner) = geometry.as_deref_mut() else {
        return;
    };
    // A compact pipeline can first be requested below. Keep the matching queue
    // so replacing the entire owner can fence already submitted backing too.
    owner.queue.get_or_insert_with(|| (*queue).clone());
    owner.frame = owner.frame.saturating_add(1);
    owner.demanded.clear();
    owner.stats = default();
    owner.draws.clear();
    for s in owner.observed.iter_mut() {
        owner.demanded.extend(s.demand.drain());
        for key @ (stock, layout) in s.variants.drain() {
            if pipelines.get_render_pipeline(stock).is_none() {
                continue;
            }
            owner.variants.entry(key).or_insert_with(|| {
                let descriptor = pipelines.get_render_pipeline_descriptor(stock);
                variant_descriptor(descriptor, layout)
                    .map(|descriptor| pipelines.queue_render_pipeline(descriptor))
            });
        }
        for (view, counts) in s.draws.drain() {
            let per_view = owner.draws.entry(view).or_default();
            for (i, here) in counts.into_iter().enumerate() {
                for totals in [&mut owner.stats[i], &mut per_view[i]] {
                    totals.draws += here.draws;
                    totals.instances += here.instances;
                    totals.indices += here.indices;
                }
            }
        }
    }
    for key in &owner.demanded {
        if let Some(entry) = owner.allocations.get_mut(key) {
            entry.last_used = owner.frame;
        }
    }
    let mut pressure = owner.budget.pressure();
    if pressure > 0 {
        let mut oldest: Vec<_> = owner
            .allocations
            .iter()
            .map(|(&key, entry)| (entry.last_used, key))
            .collect();
        oldest.sort_unstable_by_key(|(frame, _)| *frame);
        for (_, key) in oldest {
            if pressure == 0 {
                break;
            }
            let removed = owner.allocations.remove(&key).unwrap().charge.bytes();
            owner.backing_bytes -= removed;
            pressure = pressure.saturating_sub(removed);
        }
    }
    owner.budget.fence_retired(&queue);
}

// StandardMaterial registers a prepass fragment shader even when the compiled
// opaque depth pipeline omits its fragment stage. Its stock tuple can therefore
// still bind the material. Keep that binding and reject a stale material slot.
fn opaque_material_binding(queued: Option<u32>, current: u32) -> bool {
    queued.is_none_or(|group| group == current)
}

fn variant_descriptor(
    stock: &RenderPipelineDescriptor,
    layout: CompactShadowLayout,
) -> Option<RenderPipelineDescriptor> {
    let vertex = &stock.vertex;
    let defs = &vertex.shader_defs;
    if !vertex
        .shader
        .path()?
        .path()
        .ends_with("bevy_pbr/prepass/prepass.wesl")
        || stock.primitive.topology != PrimitiveTopology::TriangleList
        || stock.multisample.alpha_to_coverage_enabled
        || !stock
            .depth_stencil
            .as_ref()
            .is_some_and(|d| d.depth_write_enabled == Some(true))
        || [
            "MORPH_TARGETS",
            "SKINNED",
            "NORMAL_PREPASS",
            "DEFERRED_PREPASS",
            "MOTION_VECTOR_PREPASS",
            "VISIBILITY_RANGE_DITHER",
            "MESHLET_MESH_MATERIAL_PASS",
            "VERTEX_UVS_B",
            "VERTEX_COLORS",
            "VERTEX_POSITIONS_COMPRESSED",
            "VERTEX_UVS_A_COMPRESSED",
        ]
        .iter()
        .any(|&flag| defs.contains(&flag.into()))
        || !defs.contains(&"VERTEX_POSITIONS".into())
    {
        return None;
    }
    let [buffer] = &vertex.buffers[..] else {
        return None;
    };
    if buffer.step_mode != VertexStepMode::Vertex || !valid_attributes(&buffer.attributes, layout) {
        return None;
    }
    let mut variant = stock.clone();
    match layout {
        CompactShadowLayout::Position => {
            if stock.fragment.is_some() || defs.contains(&"MAY_DISCARD".into()) {
                return None;
            }
            variant
                .vertex
                .shader_defs
                .retain(|flag| flag != &"VERTEX_UVS".into() && flag != &"VERTEX_UVS_A".into());
            variant.vertex.buffers[0] = VertexBufferLayout::from_vertex_formats(
                VertexStepMode::Vertex,
                [VertexFormat::Float32x3],
            );
        }
        CompactShadowLayout::PositionUv => {
            let fragment = stock.fragment.as_ref()?;
            if !fragment
                .shader
                .path()?
                .path()
                .ends_with("bevy_pbr/render/pbr_prepass.wesl")
                || !fragment.targets.is_empty()
                || !fragment.shader_defs.contains(&"MAY_DISCARD".into())
                || !fragment.shader_defs.contains(&"VERTEX_UVS_A".into())
                || fragment
                    .shader_defs
                    .contains(&"STANDARD_MATERIAL_BASE_COLOR_UV_B".into())
            {
                return None;
            }
            variant.vertex.buffers[0] = VertexBufferLayout::from_vertex_formats(
                VertexStepMode::Vertex,
                [VertexFormat::Float32x3, VertexFormat::Float32x2],
            );
        }
    }
    variant.label = Some("compact stock shadow prepass".into());
    Some(variant)
}

fn valid_attributes(attrs: &[VertexAttribute], layout: CompactShadowLayout) -> bool {
    let position =
        |a: &VertexAttribute| a.shader_location == 0 && a.format == VertexFormat::Float32x3;
    let uv = |a: &VertexAttribute| a.shader_location == 1 && a.format == VertexFormat::Float32x2;
    attrs.iter().any(position)
        && attrs.iter().all(|a| position(a) || uv(a))
        && (layout == CompactShadowLayout::Position || attrs.iter().any(uv))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_depth_accepts_its_current_stock_material_binding() {
        assert!(opaque_material_binding(None, 7));
        assert!(opaque_material_binding(Some(7), 7));
        assert!(!opaque_material_binding(Some(8), 7));
    }

    #[test]
    fn exact_tier_layout_uses_original_triangles_and_one_aligned_buffer() {
        let certificate = CompactShadowCertificate {
            generation: 1,
            product: [0; 32],
            vertices: 9,
            indices: 12,
        };
        assert_eq!(
            certificate.bytes(CompactShadowLayout::Position),
            Some(9 * 12 + 12 * 4)
        );
        assert_eq!(
            certificate.bytes(CompactShadowLayout::PositionUv),
            Some(9 * 20 + 12 * 4)
        );
        assert_eq!(
            CompactShadowCertificate {
                indices: 11,
                ..certificate
            }
            .bytes(CompactShadowLayout::Position),
            None
        );
        assert_eq!(
            CompactShadowCertificate {
                vertices: 0,
                ..certificate
            }
            .bytes(CompactShadowLayout::PositionUv),
            None
        );
    }

    #[test]
    fn masked_draws_require_actual_uncompressed_uv0_and_any_extra_input_defers_to_stock() {
        let pos = VertexAttribute {
            format: VertexFormat::Float32x3,
            offset: 8,
            shader_location: 0,
        };
        let uv = VertexAttribute {
            format: VertexFormat::Float32x2,
            offset: 24,
            shader_location: 1,
        };
        assert!(valid_attributes(&[pos], CompactShadowLayout::Position));
        assert!(!valid_attributes(&[pos], CompactShadowLayout::PositionUv));
        for layout in [
            CompactShadowLayout::Position,
            CompactShadowLayout::PositionUv,
        ] {
            assert!(valid_attributes(&[uv, pos], layout));
            assert!(!valid_attributes(
                &[
                    pos,
                    uv,
                    VertexAttribute {
                        shader_location: 2,
                        ..uv
                    }
                ],
                layout
            ));
            assert!(!valid_attributes(
                &[
                    pos,
                    VertexAttribute {
                        format: VertexFormat::Unorm16x2,
                        ..uv
                    }
                ],
                layout
            ));
        }
    }
}
