//! Rigid depth streams shared by direct stock shadow views.
use super::*;
mod local;
use bevy_ecs::entity::EntityHashMap;
use bevy_mesh::VertexBufferLayout;
use bevy_render::{
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    erased_render_asset::ErasedRenderAssets,
};
pub use local::{
    LocalShadowGeometry, PrepareLocalShadowGeometry, PreparedLocalShadowGeometry,
    ReadyCompactShadow,
};

/// Attribute contract of a certified rigid caster product.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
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

/// Which tier to read from the verified product for a physical render source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CompactShadowTier {
    /// The tier consumed by the stock render mesh.
    Exact,
    /// Another authored tier of the same asset, certified against the same source.
    Authored(usize),
    /// A generated opaque tier selected against the physical light's error allowance.
    Generated,
}

/// Actual tier in immutable caster backing. Exact requests resolve to an authored tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CompactShadowProductTier {
    Authored(usize),
    Generated,
}

/// A selected physical render source and the stock surface's depth contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct CompactShadowKey {
    pub mesh: AssetId<Mesh>,
    pub tier: CompactShadowTier,
    pub layout: CompactShadowLayout,
}

/// Issued by the owner after attesting the consumed source tier. Counts describe
/// one validated little-endian packed tier, followed by u32 triangle indices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactShadowCertificate {
    pub generation: u64,
    pub product: [u8; 32],
    pub tier: CompactShadowProductTier,
    pub vertices: u32,
    pub indices: u32,
}

impl CompactShadowCertificate {
    fn bytes(self, layout: CompactShadowLayout) -> Option<u64> {
        (self.vertices > 0 && self.indices > 0 && self.indices.is_multiple_of(3))
            .then(|| u64::from(self.vertices) * layout.stride() + u64::from(self.indices) * 4)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
struct BackingKey {
    product: [u8; 32],
    tier: CompactShadowProductTier,
    layout: CompactShadowLayout,
}

impl CompactShadowKey {
    fn backing(self, certificate: CompactShadowCertificate) -> Option<BackingKey> {
        match (self.tier, certificate.tier) {
            (CompactShadowTier::Exact, CompactShadowProductTier::Authored(_)) => {}
            (CompactShadowTier::Authored(wanted), CompactShadowProductTier::Authored(actual))
                if wanted == actual => {}
            (CompactShadowTier::Generated, CompactShadowProductTier::Generated)
                if self.layout == CompactShadowLayout::Position => {}
            _ => return None,
        }
        certificate.bytes(self.layout)?;
        Some(BackingKey {
            product: certificate.product,
            tier: certificate.tier,
            layout: self.layout,
        })
    }
}

struct Allocation {
    vertices: u32,
    indices: u32,
    buffer: Buffer,
    charge: DedicatedGpuReservation,
    last_used: u64,
}

/// Counts and certified source-space error are available before GPU residency.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeneratedCasterTier {
    pub generation: u64,
    pub product: [u8; 32],
    pub vertices: u32,
    pub indices: u32,
    pub surface_error: f32,
    /// Sampled silhouette error applies only to the last directional cascade.
    pub far_only: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum CompactVariant {
    SameMaterial(CompactShadowLayout),
    OpaqueCaster,
}

type VariantKey = (CachedRenderPipelineId, CompactVariant);

/// Physical submissions in the most recently finished render. Indices include
/// all instances. Each allocation is counted once across lights and eyes.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactShadowStats {
    pub draws: u64,
    pub instances: u64,
    pub indices: u64,
    pub generated_draws: u64,
    pub generated_indices: u64,
    /// Actual opaque alternates recorded through a stock masked command.
    pub opaque_alternate_draws: u64,
}
impl CompactShadowStats {
    fn accumulate(&mut self, other: Self) {
        self.draws += other.draws;
        self.instances += other.instances;
        self.indices += other.indices;
        self.generated_draws += other.generated_draws;
        self.generated_indices += other.generated_indices;
        self.opaque_alternate_draws += other.opaque_alternate_draws;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CompactShadowDrawKind {
    pub layout: CompactShadowLayout,
    pub generated: bool,
    pub opaque_alternate: bool,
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
    // A live alias authorizes a draw. Immutable backing can survive source revocation
    // and is reusable for a newly attested alias under the same physical key.
    aliases: HashMap<CompactShadowKey, CompactShadowCertificate>,
    generated: HashMap<AssetId<Mesh>, GeneratedCasterTier>,
    directional_errors: EntityHashMap<(f64, bool)>,
    allocations: HashMap<BackingKey, Allocation>,
    variants: HashMap<VariantKey, Option<CachedRenderPipelineId>>,
    observed: Parallel<Observed>,
    frame: u64,
    demanded: HashSet<CompactShadowKey>,
    local: local::LocalGeometry,
    stats: [CompactShadowStats; 2],
    draws: EntityHashMap<[CompactShadowStats; 2]>,
    backing_bytes: u64,
    selection_changes: HashSet<AssetId<Mesh>>,
}

impl CompactShadowGeometry {
    pub(super) fn select_authored_opaque<'w>(
        &'w self,
        view: Entity,
        mesh: AssetId<Mesh>,
        source: &RenderMesh,
        batch: &ShadowBatchSetKey,
        material: &PreparedMaterial,
        pipelines: &'w PipelineCache,
        tier: super::AuthoredOpaqueShadowTier,
    ) -> Option<CompactDraw<'w>> {
        let key = CompactShadowKey {
            mesh,
            tier: CompactShadowTier::Authored(tier.level),
            layout: CompactShadowLayout::Position,
        };
        let (ready, draw) = self.resolve(
            view,
            mesh,
            Some((mesh, key.tier)),
            source,
            batch,
            material,
            pipelines,
            |candidate| {
                if candidate == key {
                    self.demand_directional([key]);
                }
            },
        )?;
        (ready.key == key && ready.certificate.indices == tier.indices).then_some(draw)
    }

    pub fn new(budget: DedicatedGpuBudget) -> Self {
        Self {
            budget,
            queue: None,
            aliases: default(),
            generated: default(),
            directional_errors: default(),
            allocations: default(),
            variants: default(),
            observed: default(),
            frame: 0,
            demanded: default(),
            local: default(),
            stats: default(),
            draws: default(),
            backing_bytes: 0,
            selection_changes: default(),
        }
    }
    pub(crate) fn prepared_variant(
        &self,
        stock: CachedRenderPipelineId,
        layout: CompactShadowLayout,
    ) -> Option<CachedRenderPipelineId> {
        self.variants
            .get(&(stock, CompactVariant::SameMaterial(layout)))
            .copied()
            .flatten()
    }

    pub(crate) fn prepared_opaque_caster_variant(
        &self,
        stock: CachedRenderPipelineId,
    ) -> Option<CachedRenderPipelineId> {
        self.variants
            .get(&(stock, CompactVariant::OpaqueCaster))
            .copied()
            .flatten()
    }

    pub fn demanded(&self) -> impl Iterator<Item = CompactShadowKey> + '_ {
        self.demanded
            .iter()
            .chain(self.local.demand.difference(&self.demanded))
            .copied()
    }
    pub(crate) fn demand_directional(&self, keys: impl IntoIterator<Item = CompactShadowKey>) {
        self.observed.scope(|state| state.demand.extend(keys));
    }

    pub(crate) fn record_directional_draws(&self, view: Entity, counts: [CompactShadowStats; 2]) {
        if counts.iter().all(|stats| stats.draws == 0) {
            return;
        }
        self.observed.scope(|state| {
            for (total, current) in state.draws.entry(view).or_default().iter_mut().zip(counts) {
                total.accumulate(current);
            }
        });
    }

    pub(crate) fn drain_directional_selection_changes(
        &mut self, changed: &mut HashSet<AssetId<Mesh>>,
    ) {
        changed.clear();
        core::mem::swap(&mut self.selection_changes, changed);
    }

    pub(crate) fn generated_directional_meshes(&self) -> impl Iterator<Item = AssetId<Mesh>> + '_ {
        self.generated.keys().copied()
    }

    pub(crate) fn directional_error(&self, view: Entity) -> Option<(f64, bool)> {
        self.directional_errors.get(&view).copied()
    }

    pub(crate) fn directional_cost_geometry(
        &self,
        mesh: AssetId<Mesh>,
    ) -> (
        Option<GeneratedCasterTier>,
        [Option<CompactShadowCertificate>; 2],
    ) {
        let backing = [CompactShadowTier::Exact, CompactShadowTier::Generated].map(|tier| {
            let key = CompactShadowKey {
                mesh,
                tier,
                layout: CompactShadowLayout::Position,
            };
            let &certificate = self.aliases.get(&key)?;
            self.allocations.get(&key.backing(certificate)?)?;
            Some(certificate)
        });
        (self.generated_tier(mesh), backing)
    }

    pub(crate) fn ready_directional_pipelines<'a>(
        &'a self, pipelines: &'a PipelineCache,
    ) -> impl Iterator<Item = (CachedRenderPipelineId, RenderPipelineId)> + 'a {
        self.variants.values().filter_map(move |&cached| {
            let cached = cached?;
            Some((cached, pipelines.get_render_pipeline(cached)?.id()))
        })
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
        self.aliases.get(&key) == Some(&certificate)
    }

    /// Release authority for this source handle. The immutable content can be
    /// reused under a separately attested alias until shared pressure retires it.
    pub fn remove(&mut self, key: CompactShadowKey) {
        if self.aliases.remove(&key).is_some() {
            self.selection_changes.insert(key.mesh);
        }
    }

    /// Revoke changed source generations before draw encoding.
    pub fn retain_current(&mut self, mut current: impl FnMut(AssetId<Mesh>, u64) -> bool) {
        self.aliases.retain(|key, cert| {
            let keep = current(key.mesh, cert.generation);
            if !keep { self.selection_changes.insert(key.mesh); }
            keep
        });
        self.generated.retain(|&mesh, tier| {
            let keep = current(mesh, tier.generation);
            if !keep { self.selection_changes.insert(mesh); }
            keep
        });
    }

    pub fn record_generated_tier(&mut self, mesh: AssetId<Mesh>, tier: GeneratedCasterTier) {
        if tier.vertices > 0
            && tier.indices > 0
            && tier.indices.is_multiple_of(3)
            && tier.surface_error.is_finite()
            && tier.surface_error >= 0.
        {
            if self.generated.insert(mesh, tier) != Some(tier) {
                self.selection_changes.insert(mesh);
            }
        }
    }

    pub fn generated_tier(&self, mesh: AssetId<Mesh>) -> Option<GeneratedCasterTier> {
        self.generated.get(&mesh).copied()
    }

    pub fn directional_errors(&mut self, errors: impl IntoIterator<Item = (Entity, f64, bool)>) {
        self.directional_errors.clear();
        self.directional_errors.extend(errors.into_iter().map(|(view, error, far)| (view, (error, far))));
    }

    fn generated_preference(
        &self,
        mesh: AssetId<Mesh>,
        error_limit: f64,
    ) -> Option<CompactShadowTier> {
        let tier = self.generated_tier(mesh)?;
        (!tier.far_only && f64::from(tier.surface_error) <= error_limit).then_some(CompactShadowTier::Generated)
    }

    fn directional_preference(
        &self,
        view: Entity,
        mesh: AssetId<Mesh>,
        groups: &StaticMeshInstanceBuffers,
        main: MainEntity,
        lods: Option<&StaticMeshShadowLods>,
    ) -> Option<(AssetId<Mesh>, CompactShadowTier)> {
        let &(world_error, far) = self.directional_errors.get(&view)?;
        let tier = self.generated_tier(mesh)?;
        let (source, max_scale) = groups.directional_shadow_group(main)?;
        let budget = world_error / max_scale;
        let local_error = if source.mesh == mesh {
            budget
        } else if tier.far_only {
            budget.min(lods?.remaining_generated_error(view, main, source.mesh, mesh, max_scale)?)
        } else {
            return None;
        };
        ((!tier.far_only || far) && f64::from(tier.surface_error) <= local_error)
            .then_some((mesh, CompactShadowTier::Generated))
    }

    /// Exact-geometry consumers keep the live draw when it uses a distinct
    /// generated tier. Match the same current variant, caster and allocation.
    pub(crate) fn draws_generated_directional(
        &self,
        view: Entity,
        geometry: &ShadowDrawGeometry<'_>,
        item: &Shadow,
        groups: &StaticMeshInstanceBuffers,
        material: &PreparedMaterial,
        pipelines: &PipelineCache,
        lods: Option<&StaticMeshShadowLods>,
    ) -> bool {
        self.ready_generated_indices(view, geometry.id, geometry.mesh, item.main_entity(),
            &item.batch_set_key, groups, material, pipelines, lods).is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ready_generated_indices(
        &self,
        view: Entity,
        effective: AssetId<Mesh>,
        mesh: &RenderMesh,
        main: MainEntity,
        batch: &ShadowBatchSetKey,
        groups: &StaticMeshInstanceBuffers,
        material: &PreparedMaterial,
        pipelines: &PipelineCache,
        lods: Option<&StaticMeshShadowLods>,
    ) -> Option<u32> {
        let preferred = self.directional_preference(view, effective, groups, main, lods)?;
        let layout = CompactShadowLayout::Position;
        let key = CompactShadowKey {
            mesh: effective,
            tier: preferred.1,
            layout,
        };
        if !self.aliases.contains_key(&key)
            || self
                .prepared_variant(batch.pipeline, layout)
                .is_none()
        {
            return None;
        }
        self.resolve(
            view,
            effective,
            Some(preferred),
            mesh,
            batch,
            material,
            pipelines,
            |_| {},
        )
        .and_then(|(ready, _)| (ready.key == key).then_some(ready.certificate.indices))
    }

    /// Attest another handle to an already admitted identical recipe, tier and layout.
    pub fn share(&mut self, key: CompactShadowKey, certificate: CompactShadowCertificate) -> bool {
        let backing = key.backing(certificate);
        if backing
            .and_then(|id| self.allocations.get(&id))
            .is_some_and(|entry| {
                entry.vertices == certificate.vertices && entry.indices == certificate.indices
            })
        {
            if self.aliases.insert(key, certificate) != Some(certificate) {
                self.selection_changes.insert(key.mesh);
            }
            return true;
        }
        self.remove(key);
        false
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
        if self.share(key, certificate) {
            return true;
        }
        let Some(backing) = key.backing(certificate) else {
            return false;
        };
        // Inconsistent counts for an identical immutable recipe never replace its valid backing.
        if self.allocations.contains_key(&backing) {
            return false;
        }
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
        self.selection_changes.insert(key.mesh);
        self.aliases.insert(key, certificate);
        self.allocations.insert(
            backing,
            Allocation {
                vertices: certificate.vertices,
                indices: certificate.indices,
                buffer,
                charge,
                last_used: self.frame,
            },
        );
        true
    }

    fn resolve<'w>(
        &'w self,
        view: Entity,
        effective: AssetId<Mesh>,
        preferred: Option<(AssetId<Mesh>, CompactShadowTier)>,
        mesh: &RenderMesh,
        batch: &ShadowBatchSetKey,
        material: &PreparedMaterial,
        pipelines: &'w PipelineCache,
        demand: impl FnMut(CompactShadowKey),
    ) -> Option<(ReadyCompactShadow, CompactDraw<'w>)> {
        let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
            return None;
        };
        if !compatible_static_layout(mesh, mesh) {
            return None;
        }
        let layout = match material.properties.alpha_mode {
            AlphaMode::Opaque
                if opaque_material_binding(
                    batch.material_bind_group_index,
                    material.binding.group.0,
                ) =>
            {
                CompactShadowLayout::Position
            }
            AlphaMode::Mask(_)
                if material.standard_shadow_mask().is_some()
                    && batch.material_bind_group_index == Some(material.binding.group.0) =>
            {
                CompactShadowLayout::PositionUv
            }
            _ => return None,
        };
        let stock = batch.pipeline;
        let cached = self.variant_or_request(stock, CompactVariant::SameMaterial(layout))?;
        let pipeline = pipelines.get_render_pipeline(cached)?;
        let exact = CompactShadowKey {
            mesh: effective,
            layout,
            tier: CompactShadowTier::Exact,
        };
        let preferred = preferred.filter(|(_, tier)| {
            *tier != CompactShadowTier::Generated || layout == CompactShadowLayout::Position
        });
        let (key, cert, allocation) = choose_tier(exact, preferred, demand, |key| {
            let &cert = self.aliases.get(&key)?;
            if key.tier == CompactShadowTier::Exact && cert.indices != count {
                return None;
            }
            if key.tier == CompactShadowTier::Generated {
                let tier = self.generated_tier(key.mesh)?;
                if (cert.generation, cert.product, cert.vertices, cert.indices)
                    != (tier.generation, tier.product, tier.vertices, tier.indices)
                {
                    return None;
                }
            }
            let allocation = self.allocations.get(&key.backing(cert)?)?;
            Some((key, cert, allocation))
        })?;
        let ready = ReadyCompactShadow {
            key,
            certificate: cert,
            cached,
            pipeline: pipeline.id(),
            buffer: allocation.buffer.id(),
        };
        Some((ready, self.draw(view, stock, ready, pipeline, allocation)))
    }

    fn variant_or_request(
        &self,
        stock: CachedRenderPipelineId,
        variant: CompactVariant,
    ) -> Option<CachedRenderPipelineId> {
        let key = (stock, variant);
        if let Some(&cached) = self.variants.get(&key) {
            cached
        } else {
            self.observed.scope(|s| {
                s.variants.insert(key);
            });
            None
        }
    }

    pub(super) fn select_opaque_caster<'w>(
        &'w self,
        view: Entity,
        target: AssetId<Mesh>,
        mesh: &RenderMesh,
        batch: &ShadowBatchSetKey,
        material: &PreparedMaterial,
        pipelines: &'w PipelineCache,
        allowance: (f64, f64),
        demand: impl FnMut(CompactShadowKey),
    ) -> Option<CompactDraw<'w>> {
        let preferred = self.opaque_caster_preference(view, target, allowance);
        let (ready, pipeline, allocation) = self.resolve_opaque_caster(
            target, mesh, batch, material, pipelines, true, preferred, demand,
        )?;
        let mut draw = self.draw(view, batch.pipeline, ready, pipeline, allocation);
        draw.opaque_alternate = true;
        Some(draw)
    }

    pub(crate) fn ready_opaque_caster_indices(
        &self,
        view: Entity,
        target: AssetId<Mesh>,
        mesh: &RenderMesh,
        batch: &ShadowBatchSetKey,
        material: &PreparedMaterial,
        pipelines: &PipelineCache,
        allowance: (f64, f64),
    ) -> Option<u32> {
        let preferred = self.opaque_caster_preference(view, target, allowance);
        let (ready, _, _) = self.resolve_opaque_caster(
            target, mesh, batch, material, pipelines, false, preferred, |_| {},
        )?;
        Some(ready.certificate.indices)
    }

    fn opaque_caster_preference(
        &self,
        view: Entity,
        target: AssetId<Mesh>,
        (local_error, scale): (f64, f64),
    ) -> Option<CompactShadowTier> {
        let &(world_error, far) = self.directional_errors.get(&view)?;
        let tier = self.generated_tier(target)?;
        (far && f64::from(tier.surface_error) <= local_error.min(world_error / scale))
            .then_some(CompactShadowTier::Generated)
    }

    fn resolve_opaque_caster<'w>(
        &'w self,
        target: AssetId<Mesh>,
        mesh: &RenderMesh,
        batch: &ShadowBatchSetKey,
        material: &PreparedMaterial,
        pipelines: &'w PipelineCache,
        observe: bool,
        preferred: Option<CompactShadowTier>,
        demand: impl FnMut(CompactShadowKey),
    ) -> Option<(ReadyCompactShadow, &'w RenderPipeline, &'w Allocation)> {
        if material.standard_shadow_mask().is_none()
            || batch.material_bind_group_index != Some(material.binding.group.0)
            || !compatible_static_layout(mesh, mesh)
        {
            return None;
        }
        let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info else {
            return None;
        };
        let cached = if observe {
            self.variant_or_request(batch.pipeline, CompactVariant::OpaqueCaster)?
        } else {
            self.prepared_opaque_caster_variant(batch.pipeline)?
        };
        let pipeline = pipelines.get_render_pipeline(cached)?;
        let exact = CompactShadowKey {
            mesh: target,
            tier: CompactShadowTier::Exact,
            layout: CompactShadowLayout::Position,
        };
        let (key, certificate, allocation) = choose_tier(exact, preferred.map(|tier| (target, tier)), demand, |key| {
            let &certificate = self.aliases.get(&key)?;
            if key.tier == CompactShadowTier::Exact && certificate.indices != count {
                return None;
            }
            if key.tier == CompactShadowTier::Generated {
                let tier = self.generated_tier(target)?;
                if (certificate.generation, certificate.product, certificate.vertices, certificate.indices)
                    != (tier.generation, tier.product, tier.vertices, tier.indices)
                {
                    return None;
                }
            }
            let allocation = self.allocations.get(&key.backing(certificate)?)?;
            Some((key, certificate, allocation))
        })?;
        let ready = ReadyCompactShadow {
            key,
            certificate,
            cached,
            pipeline: pipeline.id(),
            buffer: allocation.buffer.id(),
        };
        Some((ready, pipeline, allocation))
    }

    pub(super) fn select<'w>(
        &'w self,
        view: Entity,
        effective: AssetId<Mesh>,
        mesh: &RenderMesh,
        item: &Shadow,
        groups: Option<&StaticMeshInstanceBuffers>,
        material: &PreparedMaterial,
        pipelines: &'w PipelineCache,
        lods: Option<&StaticMeshShadowLods>,
        demand: impl FnMut(CompactShadowKey),
    ) -> Option<CompactDraw<'w>> {
        let preferred = groups.and_then(|groups| {
            self.directional_preference(view, effective, groups, item.main_entity(), lods)
        });
        let (_, draw) = self.resolve(
            view,
            effective,
            preferred,
            mesh,
            &item.batch_set_key,
            material,
            pipelines,
            demand,
        )?;
        Some(draw)
    }

    fn ready_allocation(&self, ready: ReadyCompactShadow) -> Option<&Allocation> {
        if self.aliases.get(&ready.key) != Some(&ready.certificate) {
            return None;
        }
        let allocation = self
            .allocations
            .get(&ready.key.backing(ready.certificate)?)?;
        (allocation.buffer.id() == ready.buffer).then_some(allocation)
    }

    fn bind<'w>(
        &'w self,
        view: Entity,
        stock: CachedRenderPipelineId,
        ready: ReadyCompactShadow,
        pipelines: &'w PipelineCache,
    ) -> Option<CompactDraw<'w>> {
        let allocation = self.ready_allocation(ready)?;
        let pipeline = pipelines.get_render_pipeline(ready.cached)?;
        if pipeline.id() != ready.pipeline {
            return None;
        }
        Some(self.draw(view, stock, ready, pipeline, allocation))
    }

    fn draw<'w>(
        &'w self,
        view: Entity,
        stock: CachedRenderPipelineId,
        ready: ReadyCompactShadow,
        pipeline: &'w RenderPipeline,
        allocation: &'w Allocation,
    ) -> CompactDraw<'w> {
        CompactDraw {
            mesh: ready.key.mesh,
            tier: ready.certificate.tier,
            view,
            stock,
            cached: ready.cached,
            pipeline,
            allocation,
            layout: ready.key.layout,
            observed: &self.observed,
            opaque_alternate: false,
        }
    }
}

// Request the preferred tier first. While it prepares, use an already admitted
// exact compact fallback or the caller's current full geometry. A cold fallback
// does not compete with the preferred tier for preparation.
fn choose_tier<T>(
    exact: CompactShadowKey,
    preferred: Option<(AssetId<Mesh>, CompactShadowTier)>,
    mut demand: impl FnMut(CompactShadowKey),
    mut ready: impl FnMut(CompactShadowKey) -> Option<T>,
) -> Option<T> {
    let desired = preferred.map_or(exact, |(mesh, tier)| CompactShadowKey {
        mesh,
        layout: exact.layout,
        tier,
    });
    demand(desired);
    if let Some(draw) = ready(desired) {
        return Some(draw);
    }
    if desired == exact {
        return None;
    }
    let fallback = ready(exact)?;
    demand(exact);
    Some(fallback)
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
    pub(super) mesh: AssetId<Mesh>,
    pub(super) tier: CompactShadowProductTier,
    view: Entity,
    stock: CachedRenderPipelineId,
    cached: CachedRenderPipelineId,
    pipeline: &'a RenderPipeline,
    allocation: &'a Allocation,
    layout: CompactShadowLayout,
    observed: &'a Parallel<Observed>,
    opaque_alternate: bool,
}
impl<'a> CompactDraw<'a> {
    pub(super) fn same_draw(&self, other: &Self) -> bool {
        self.mesh == other.mesh && self.tier == other.tier && self.layout == other.layout
            && self.pipeline.id() == other.pipeline.id() && core::ptr::eq(self.allocation, other.allocation)
    }

    #[cfg(feature = "render-debug")]
    pub(super) fn product_tier(&self) -> CompactShadowProductTier {
        self.tier
    }

    pub(super) fn indices(&self) -> u32 {
        self.allocation.indices
    }

    pub(super) fn indirect(&self) -> (CachedRenderPipelineId, &'a Buffer, u64, CompactShadowDrawKind) {
        let offset = u64::from(self.allocation.vertices) * self.layout.stride();
        let kind = CompactShadowDrawKind {
            layout: self.layout,
            generated: self.tier == CompactShadowProductTier::Generated,
            opaque_alternate: self.opaque_alternate,
        };
        (self.cached, &self.allocation.buffer, offset, kind)
    }

    pub(super) fn draw(&self, pass: &mut TrackedRenderPass<'a>, instances: core::ops::Range<u32>) {
        let allocation = self.allocation;
        let offset = u64::from(allocation.vertices) * self.layout.stride();
        let count = allocation.indices;
        pass.set_compatible_pipeline_variant(self.stock, self.pipeline);
        pass.set_vertex_buffer(0, allocation.buffer.slice(..offset));
        pass.set_index_buffer(allocation.buffer.slice(offset..), IndexFormat::Uint32);
        self.observed.scope(|s| {
            let stats = &mut s.draws.entry(self.view).or_default()[self.layout as usize];
            let indices = u64::from(count) * instances.len() as u64;
            stats.draws += 1;
            stats.instances += instances.len() as u64;
            stats.indices += indices;
            stats.opaque_alternate_draws += u64::from(self.opaque_alternate);
            if self.tier == CompactShadowProductTier::Generated {
                stats.generated_draws += 1;
                stats.generated_indices += indices;
            }
        });
        pass.draw_indexed(0..count, 0, instances);
    }
}

pub(crate) fn cleanup(
    mut geometry: Option<ResMut<CompactShadowGeometry>>,
    pipelines: Res<PipelineCache>,
    queue: Res<RenderQueue>,
    frame: Res<bevy_diagnostic::FrameCount>,
    directional: Query<(&crate::LightEntity, &ExtractedView)>,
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
        for key @ (stock, variant) in s.variants.drain() {
            if pipelines.get_render_pipeline(stock).is_none() {
                continue;
            }
            owner.variants.entry(key).or_insert_with(|| {
                let descriptor = pipelines.get_render_pipeline_descriptor(stock);
                variant_descriptor(descriptor, variant)
                    .map(|descriptor| pipelines.queue_render_pipeline(descriptor))
            });
        }
        for (view, counts) in s.draws.drain() {
            let per_view = owner.draws.entry(view).or_default();
            for (i, here) in counts.into_iter().enumerate() {
                for totals in [&mut owner.stats[i], &mut per_view[i]] {
                    totals.accumulate(here);
                }
            }
        }
    }
    if frame.0.is_multiple_of(8)
        && tracing::enabled!(target: "bevy_pbr::compact_shadow", tracing::Level::DEBUG)
    {
        for (&view, [opaque, masked]) in &owner.draws {
            if let Ok((crate::LightEntity::Directional { cascade_index, .. }, extracted)) = directional.get(view)
                && *cascade_index >= 2
            {
                tracing::debug!(target: "bevy_pbr::compact_shadow",
                    frame = frame.0, shadow_view = ?view, eye = ?extracted.retained_view_entity.auxiliary_entity,
                    cascade = *cascade_index, opaque_draws = opaque.draws, opaque_indices = opaque.indices,
                    masked_draws = masked.draws, masked_indices = masked.indices,
                    opaque_alternate_draws = opaque.opaque_alternate_draws,
                    generated_draws = opaque.generated_draws, generated_indices = opaque.generated_indices,
                    "submitted directional compact casters");
            }
        }
    }
    for key in owner.demanded.iter().chain(&owner.local.demand) {
        if let Some(&cert) = owner.aliases.get(key)
            && let Some(id) = key.backing(cert)
            && let Some(entry) = owner.allocations.get_mut(&id)
        {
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
        // Remove every logical alias for the retired buffers in one pass.
        let allocations = &owner.allocations;
        owner.aliases.retain(|&key, cert| {
            let keep = key.backing(*cert).is_some_and(|id| allocations.contains_key(&id));
            if !keep { owner.selection_changes.insert(key.mesh); }
            keep
        });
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
    mode: CompactVariant,
) -> Option<RenderPipelineDescriptor> {
    let layout = match mode {
        CompactVariant::SameMaterial(layout) => layout,
        CompactVariant::OpaqueCaster => CompactShadowLayout::Position,
    };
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
            match mode {
                CompactVariant::SameMaterial(_)
                    if stock.fragment.is_some() || defs.contains(&"MAY_DISCARD".into()) =>
                {
                    return None;
                }
                CompactVariant::OpaqueCaster => {
                    checked_mask_fragment(stock)?;
                    variant.fragment = None;
                }
                _ => {}
            }
            variant
                .vertex
                .shader_defs
                .retain(|flag| {
                    !["VERTEX_UVS", "VERTEX_UVS_A", "MAY_DISCARD"]
                        .into_iter()
                        .any(|discard| flag == &discard.into())
                });
            // Hardware without depth clip control still needs the stock prepass's
            // fragment depth write. The depth-only shader has no material sample.
            if mode == CompactVariant::OpaqueCaster
                && defs.contains(&"UNCLIPPED_DEPTH_ORTHO_EMULATION".into())
            {
                variant.fragment = Some(FragmentState {
                    shader: vertex.shader.clone(),
                    shader_defs: variant.vertex.shader_defs.clone(),
                    ..default()
                });
            }
            variant.vertex.buffers[0] = VertexBufferLayout::from_vertex_formats(
                VertexStepMode::Vertex,
                [VertexFormat::Float32x3],
            );
        }
        CompactShadowLayout::PositionUv => {
            checked_mask_fragment(stock)?;
            variant.vertex.buffers[0] = VertexBufferLayout::from_vertex_formats(
                VertexStepMode::Vertex,
                [VertexFormat::Float32x3, VertexFormat::Float32x2],
            );
        }
    }
    variant.label = Some("compact stock shadow prepass".into());
    Some(variant)
}

fn checked_mask_fragment(stock: &RenderPipelineDescriptor) -> Option<()> {
    let fragment = stock.fragment.as_ref()?;
    (fragment
        .shader
        .path()?
        .path()
        .ends_with("bevy_pbr/render/pbr_prepass.wesl")
        && fragment.targets.is_empty()
        && fragment.shader_defs.contains(&"MAY_DISCARD".into())
        && fragment.shader_defs.contains(&"VERTEX_UVS_A".into())
        && !fragment.shader_defs.contains(&"STANDARD_MATERIAL_BASE_COLOR_UV_B".into()))
        .then_some(())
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
    fn aliases_share_only_the_same_recipe_tier_and_layout() {
        let [first, second] = [1, 2].map(|id| AssetId::Uuid {
            uuid: Uuid::from_u128(id),
        });
        let exact = CompactShadowKey {
            mesh: first,
            layout: CompactShadowLayout::Position,
            tier: CompactShadowTier::Exact,
        };
        let alternate = CompactShadowKey {
            mesh: second,
            tier: CompactShadowTier::Authored(2),
            ..exact
        };
        let cert = CompactShadowCertificate {
            generation: 1,
            product: [1; 32],
            tier: CompactShadowProductTier::Authored(2),
            vertices: 3,
            indices: 3,
        };
        let refreshed = CompactShadowCertificate {
            generation: 7,
            ..cert
        };
        let id = exact.backing(cert).unwrap();
        assert_eq!(alternate.backing(refreshed), Some(id));
        assert_eq!(
            alternate.backing(CompactShadowCertificate {
                tier: CompactShadowProductTier::Authored(1),
                ..cert
            }),
            None
        );
        assert_ne!(
            exact.backing(CompactShadowCertificate {
                tier: CompactShadowProductTier::Authored(1),
                ..cert
            }),
            Some(id)
        );
        assert_ne!(
            exact.backing(CompactShadowCertificate {
                product: [2; 32],
                ..cert
            }),
            Some(id)
        );
        assert_ne!(
            CompactShadowKey {
                layout: CompactShadowLayout::PositionUv,
                ..exact
            }
            .backing(cert),
            Some(id)
        );
        let mut owner = CompactShadowGeometry::new(DedicatedGpuBudget::new(|_| None, || 0));
        owner.aliases.insert(exact, cert);
        owner.aliases.insert(alternate, refreshed);
        owner.retain_current(|mesh, generation| mesh == second && generation == 7);
        assert!(!owner.resident(exact, cert));
        assert!(owner.resident(alternate, refreshed));
        assert!(!owner.resident(alternate, cert));
    }

    #[test]
    fn requested_authored_tier_precedes_ready_exact_fallback() {
        let [source, fallback] = [1, 2].map(|id| AssetId::Uuid {
            uuid: Uuid::from_u128(id),
        });
        let exact = CompactShadowKey {
            mesh: fallback,
            layout: CompactShadowLayout::PositionUv,
            tier: CompactShadowTier::Exact,
        };
        let authored = CompactShadowKey {
            mesh: source,
            tier: CompactShadowTier::Authored(1),
            ..exact
        };
        for (available, expected, requests) in [
            (vec![], None, vec![authored]),
            (vec![exact], Some(exact), vec![authored, exact]),
            (vec![exact, authored], Some(authored), vec![authored]),
        ] {
            let mut demanded = Vec::new();
            let selected = choose_tier(
                exact,
                Some((source, CompactShadowTier::Authored(1))),
                |key| demanded.push(key),
                |key| available.contains(&key).then_some(key),
            );
            assert_eq!(selected, expected);
            assert_eq!(demanded, requests);
        }
    }

    #[test]
    fn generated_tier_requires_certified_opaque_backing_and_current_error() {
        let mesh = AssetId::default();
        let key = CompactShadowKey {
            mesh,
            layout: CompactShadowLayout::Position,
            tier: CompactShadowTier::Generated,
        };
        let cert = CompactShadowCertificate {
            generation: 2,
            product: [0; 32],
            tier: CompactShadowProductTier::Generated,
            vertices: 6,
            indices: 12,
        };
        assert!(key.backing(cert).is_some());
        assert!(
            CompactShadowKey {
                tier: CompactShadowTier::Exact,
                ..key
            }
            .backing(cert)
            .is_none()
        );
        assert!(
            CompactShadowKey {
                layout: CompactShadowLayout::PositionUv,
                ..key
            }
            .backing(cert)
            .is_none()
        );
        let mut owner = CompactShadowGeometry::new(DedicatedGpuBudget::new(|_| None, || 0));
        owner.record_generated_tier(
            mesh,
            GeneratedCasterTier {
                generation: cert.generation,
                product: cert.product,
                vertices: cert.vertices,
                indices: cert.indices,
                surface_error: 0.125,
                far_only: false,
            },
        );
        assert_eq!(owner.generated_preference(mesh, 0.124), None);
        assert_eq!(owner.generated_preference(mesh, 0.125), Some(key.tier));
        owner.retain_current(|_, generation| generation == 3);
        assert_eq!(owner.generated_preference(mesh, 0.125), None);
    }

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
            tier: CompactShadowProductTier::Authored(0),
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
