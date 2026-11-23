//! Optional index-only geometry for stock, two-sided, rigid alpha-mask shadow cards.
use super::*;
use bevy_material::RenderPhaseType;
use bevy_render::{
    erased_render_asset::ErasedRenderAssets,
    render_resource::{Buffer, BufferInitDescriptor, BufferUsages, RenderPipeline},
};
use core::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

#[derive(Default)]
struct Measurement {
    draws: AtomicU64,
    triangles: AtomicU64,
    ns: AtomicU64,
}

struct Variant {
    cached: CachedRenderPipelineId,
    accepts_uv0: bool,
}

/// Prepared inputs for one direct directional shadow view.
pub struct PairedShadowView<'a> {
    /// Physical shadow view owned by the current main camera or linked mirror.
    pub entity: Entity,
    /// Exact index streams keyed by the effective resident mesh.
    pub sources: &'a HashMap<AssetId<Mesh>, Arc<[u32]>>,
    /// Stock pipeline descriptors used by the matching phase bins.
    pub pipelines: &'a HashSet<CachedRenderPipelineId>,
}

#[derive(Default)]
struct DirectCards {
    view: Option<Entity>,
    counts: HashMap<AssetId<Mesh>, Measurement>,
}

struct IndexAllocation {
    source: Arc<[u32]>,
    buffer: Buffer,
    count: u32,
}

#[derive(Default)]
struct IndexBudget {
    required: HashMap<AssetId<Mesh>, (Arc<[u32]>, u32)>,
    free: u64,
}

impl IndexBudget {
    fn require(&mut self, id: AssetId<Mesh>, source: &Arc<[u32]>, limit: u64) -> bool {
        if let Some((required, _)) = self.required.get(&id) {
            return Arc::ptr_eq(required, source);
        }
        let Ok(count) = u32::try_from(source.len()) else {
            return false;
        };
        let bytes = u64::from(count) * 4;
        if bytes == 0 || bytes > limit || !self.reserve(bytes) {
            return false;
        }
        self.required.insert(id, (Arc::clone(source), count));
        true
    }

    fn keep_cached(&mut self, id: AssetId<Mesh>, source: &Arc<[u32]>) -> bool {
        if let Some((required, _)) = self.required.get(&id) {
            Arc::ptr_eq(required, source)
        } else {
            self.reserve(core::mem::size_of_val(source.as_ref()) as u64)
        }
    }

    fn reserve(&mut self, bytes: u64) -> bool {
        let Some(free) = self.free.checked_sub(bytes) else {
            return false;
        };
        self.free = free;
        true
    }
}

/// Frame-local selections backed by immutable, source-identified GPU index buffers.
#[derive(Resource, Default)]
pub struct PairedShadowCards {
    primary_bind_at_draw: bool,
    primary: Option<(Entity, AssetId<Mesh>)>,
    direct: [DirectCards; 3],
    indices: HashMap<AssetId<Mesh>, IndexAllocation>,
    index_budget: IndexBudget,
    variants: HashMap<CachedRenderPipelineId, Variant>,
    measure: Option<u64>,
    counts: Measurement,
}

fn qualifies(desc: &RenderPipelineDescriptor) -> bool {
    let Some(fragment) = &desc.fragment else {
        return false;
    };
    let stock = |shader: &Handle<Shader>, suffix: &str| {
        shader.path().is_some_and(|p| p.path().ends_with(suffix))
    };
    desc.primitive.topology == PrimitiveTopology::TriangleList
        && desc.primitive.cull_mode == Some(Face::Back)
        && desc
            .depth_stencil
            .as_ref()
            .is_some_and(|d| d.depth_write_enabled == Some(true))
        && fragment.targets.is_empty()
        && !desc.multisample.alpha_to_coverage_enabled
        && stock(&desc.vertex.shader, "bevy_pbr/prepass/prepass.wesl")
        && stock(&fragment.shader, "bevy_pbr/render/pbr_prepass.wesl")
        && fragment.shader_defs.contains(&"MAY_DISCARD".into())
        && ![
            "MORPH_TARGETS",
            "SKINNED",
            "NORMAL_PREPASS",
            "DEFERRED_PREPASS",
            "MOTION_VECTOR_PREPASS",
            "VISIBILITY_RANGE_DITHER",
            "MESHLET_MESH_MATERIAL_PASS",
        ]
        .iter()
        .any(|&key| {
            desc.vertex.shader_defs.contains(&key.into())
                || fragment.shader_defs.contains(&key.into())
        })
}

impl PairedShadowCards {
    /// Cached alternate used by the paired card draw when it is ready.
    pub fn cached_variant(&self, stock: CachedRenderPipelineId) -> Option<CachedRenderPipelineId> {
        Some(self.variants.get(&stock)?.cached)
    }

    pub(crate) fn stock_mask_pipeline(descriptor: &RenderPipelineDescriptor) -> bool {
        qualifies(descriptor)
    }
    /// Choose whether to defer pipeline binding in the primary C3 view.
    pub fn new(primary_bind_at_draw: bool) -> Self {
        Self {
            primary_bind_at_draw,
            ..Default::default()
        }
    }

    pub(crate) fn defers_pipeline(&self, view: Entity) -> bool {
        // A rejected alternate in an admitted direct view leaves the stock
        // pipeline pending for that item's draw.
        self.direct.iter().any(|cards| cards.view == Some(view))
            || (self.primary_bind_at_draw && self.primary.is_some_and(|(owner, _)| owner == view))
    }

    /// Reset draw eligibility and retire allocations without a current resident certificate.
    pub fn begin(
        &mut self,
        resident: impl Fn(AssetId<Mesh>, &Arc<[u32]>) -> bool,
        frame: Option<u64>,
    ) {
        self.primary = None;
        for cards in &mut self.direct {
            cards.view = None;
            cards.counts.clear();
        }
        self.indices.retain(|id, old| resident(*id, &old.source));
        self.measure = frame;
        if frame.is_some() {
            self.counts = Measurement::default();
        }
    }

    /// Stage the legacy C3 candidate and compile variants of its stock commands.
    pub fn prepare_primary(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        pipelines: impl Iterator<Item = CachedRenderPipelineId>,
        cache: &PipelineCache,
    ) {
        self.primary = Some((view, source));
        self.prepare_variants(pipelines, cache, self.measure);
    }

    /// Reserve legacy main C3, main C2, expanded main C3, and mirror C3 in that
    /// order. Keep idle resident buffers in the space left by current draws.
    pub fn prepare_cascades(
        &mut self,
        primary: Option<&(AssetId<Mesh>, Arc<[u32]>)>,
        views: [Option<PairedShadowView<'_>>; 3],
        (cache, device): (&PipelineCache, &RenderDevice),
        max_bytes: u64,
    ) {
        let budget = &mut self.index_budget;
        budget.free = max_bytes;
        let limit = device.limits().max_buffer_size;
        if let Some((_, staged)) = self.primary
            && !primary
                .is_some_and(|(id, indices)| *id == staged && budget.require(*id, indices, limit))
        {
            self.primary = None;
        }
        for (scope, view) in views.iter().enumerate() {
            let Some(view) = view else { continue };
            for (&id, indices) in view.sources {
                if budget.require(id, indices, limit) {
                    self.direct[scope].counts.insert(id, Measurement::default());
                }
            }
            if !self.direct[scope].counts.is_empty() {
                self.direct[scope].view = Some(view.entity);
            }
        }
        self.indices
            .retain(|id, old| budget.keep_cached(*id, &old.source));
        for (id, (source, count)) in budget.required.drain() {
            self.indices.entry(id).or_insert_with(|| {
                let buffer = device.create_buffer_with_data(&BufferInitDescriptor {
                    label: Some("paired rigid shadow card indices"),
                    contents: bytemuck::cast_slice(source.as_ref()),
                    usage: BufferUsages::INDEX,
                });
                IndexAllocation {
                    source,
                    buffer,
                    count,
                }
            });
        }
        for (scope, view) in views.into_iter().enumerate() {
            if let Some(view) = view
                && self.direct[scope].view.is_some()
            {
                self.prepare_variants(view.pipelines.iter().copied(), cache, None);
            }
        }
    }

    /// The existing single-source C3 selection takes priority for that source.
    pub fn legacy_source(&self, view: Entity) -> Option<AssetId<Mesh>> {
        self.primary
            .filter(|&(owner, _)| owner == view)
            .map(|(_, source)| source)
    }

    fn prepare_variants(
        &mut self,
        pipelines: impl Iterator<Item = CachedRenderPipelineId>,
        cache: &PipelineCache,
        primary_frame: Option<u64>,
    ) {
        let mut logged = HashSet::<CachedRenderPipelineId>::default();
        for id in pipelines {
            if let Some(frame) = primary_frame
                && logged.insert(id)
            {
                if cache.get_render_pipeline(id).is_none() {
                    tracing::info!("c3_card_pipeline frame={frame} stock={id:?} compiled=false");
                    continue;
                }
                let desc = cache.get_render_pipeline_descriptor(id);
                tracing::info!(
                    "c3_card_pipeline frame={frame} stock={id:?} compiled={} qualifies={} alternate_ready={} vertex={:?} fragment={:?} cull={:?} vertex_defs={:?} fragment_defs={:?} target_count={:?}",
                    cache.get_render_pipeline(id).is_some(),
                    qualifies(desc),
                    self.variants
                        .get(&id)
                        .is_some_and(|v| cache.get_render_pipeline(v.cached).is_some()),
                    desc.vertex.shader.path(),
                    desc.fragment.as_ref().and_then(|f| f.shader.path()),
                    desc.primitive.cull_mode,
                    desc.vertex.shader_defs,
                    desc.fragment.as_ref().map(|f| &f.shader_defs),
                    desc.fragment.as_ref().map(|f| f.targets.len())
                );
            }
            if self.variants.contains_key(&id) || cache.get_render_pipeline(id).is_none() {
                continue;
            }
            let original = cache.get_render_pipeline_descriptor(id);
            if !qualifies(original) {
                continue;
            }
            let mut variant = original.clone();
            variant.primitive.cull_mode = None;
            variant.label = Some("paired_mask_shadow_pipeline".into());
            let accepts_uv0 = original.fragment.as_ref().is_some_and(|fragment| {
                fragment.shader_defs.contains(&"VERTEX_UVS_A".into())
                    && !fragment
                        .shader_defs
                        .contains(&"STANDARD_MATERIAL_BASE_COLOR_UV_B".into())
            });
            self.variants.insert(
                id,
                Variant {
                    cached: cache.queue_render_pipeline(variant),
                    accepts_uv0,
                },
            );
        }
    }

    /// Number of successful alternate draws, indexed triangles, and CPU command
    /// encoding nanoseconds. Only measured on specifically requested frames.
    pub fn measurement(&self) -> Option<(u64, u64, u64, u64)> {
        Some((
            self.measure?,
            self.counts.draws.load(Ordering::Relaxed),
            self.counts.triangles.load(Ordering::Relaxed),
            self.counts.ns.load(Ordering::Relaxed),
        ))
    }

    /// Physical indexed commands issued for each source in main C2 or C3.
    pub fn cascade_measurements(
        &self,
        cascade: u32,
    ) -> impl Iterator<Item = (u64, Entity, AssetId<Mesh>, u64, u64, u64, u64)> + '_ {
        self.direct_measurements(match cascade {
            2 => self.direct.first(),
            3 => self.direct.get(1),
            _ => None,
        })
    }

    /// Physical indexed commands issued for each source in the linked mirror C3.
    pub fn mirror_measurements(
        &self,
    ) -> impl Iterator<Item = (u64, Entity, AssetId<Mesh>, u64, u64, u64, u64)> + '_ {
        self.direct_measurements(self.direct.get(2))
    }

    fn direct_measurements<'a>(
        &'a self,
        cards: Option<&'a DirectCards>,
    ) -> impl Iterator<Item = (u64, Entity, AssetId<Mesh>, u64, u64, u64, u64)> + 'a {
        self.measure
            .zip(cards)
            .into_iter()
            .flat_map(move |(frame, cards)| {
                cards.counts.iter().filter_map(move |(source, counts)| {
                    let allocation = self.indices.get(source)?;
                    Some((
                        frame,
                        cards.view?,
                        *source,
                        counts.draws.load(Ordering::Relaxed),
                        counts.triangles.load(Ordering::Relaxed),
                        counts.ns.load(Ordering::Relaxed),
                        u64::from(allocation.count) * 4,
                    ))
                })
            })
    }

    pub(super) fn draw<'w>(
        &'w self,
        view: Entity,
        effective: AssetId<Mesh>,
        item: &Shadow,
        materials: &RenderMaterialInstances,
        prepared: &ErasedRenderAssets<PreparedMaterial>,
        cache: &'w PipelineCache,
    ) -> Option<CardDraw<'w>> {
        let (counts, strict) = if self.primary == Some((view, effective)) {
            (&self.counts, false)
        } else {
            let cards = self.direct.iter().find(|cards| cards.view == Some(view))?;
            (cards.counts.get(&effective)?, true)
        };
        if !matches!(
            item.extra_index(),
            PhaseItemExtraIndex::None | PhaseItemExtraIndex::DynamicOffset(_)
        ) {
            return None;
        }
        let material = materials.mesh_material(item.main_entity())?;
        if material.type_id() != TypeId::of::<StandardMaterial>() {
            return None;
        }
        let prepared = prepared.get(material)?;
        let variant = self.variants.get(&item.batch_set_key.pipeline)?;
        if !matches!(
            prepared.properties.render_phase_type,
            RenderPhaseType::AlphaMask
        ) || (strict
            && (!variant.accepts_uv0
                || prepared.standard_shadow_mask().is_none()
                || item.batch_set_key.material_bind_group_index != Some(prepared.binding.group.0)))
        {
            return None;
        }
        let allocation = self.indices.get(&effective)?;
        let cached = variant.cached;
        Some(CardDraw {
            indices: &allocation.buffer,
            count: allocation.count,
            stock: item.batch_set_key.pipeline,
            cached,
            pipeline: cache.get_render_pipeline(cached)?,
            measure: self.measure.map(|_| counts),
        })
    }
}

pub(super) struct CardDraw<'a> {
    indices: &'a Buffer,
    count: u32,
    stock: CachedRenderPipelineId,
    pub(super) cached: CachedRenderPipelineId,
    pipeline: &'a RenderPipeline,
    measure: Option<&'a Measurement>,
}

impl<'a> CardDraw<'a> {
    pub(super) fn indexed(&self) -> (BufferId, Range<u32>, RenderPipelineId) {
        (self.indices.id(), 0..self.count, self.pipeline.id())
    }
    pub(super) fn draw(&self, pass: &mut TrackedRenderPass<'a>, base: i32, instances: Range<u32>) {
        let start = self.measure.map(|_| Instant::now());
        let count = instances.len() as u64;
        pass.set_compatible_pipeline_variant(self.stock, self.pipeline);
        pass.set_index_buffer(self.indices.slice(..), IndexFormat::Uint32);
        pass.draw_indexed(0..self.count, base, instances);
        if let (Some(measure), Some(start)) = (self.measure, start) {
            measure.draws.fetch_add(1, Ordering::Relaxed);
            measure
                .triangles
                .fetch_add(u64::from(self.count / 3) * count, Ordering::Relaxed);
            measure
                .ns
                .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_scopes_defer_only_their_views_and_leave_legacy_c3_policy_available() {
        let mut world = World::new();
        let primary = world.spawn_empty().id();
        let c2 = world.spawn_empty().id();
        let mirror = world.spawn_empty().id();
        let unrelated = world.spawn_empty().id();
        let source = AssetId::default();
        for primary_bind_at_draw in [false, true] {
            let mut cards = PairedShadowCards::new(primary_bind_at_draw);
            cards.primary = Some((primary, source));
            cards.direct[0].view = Some(c2);
            cards.direct[0]
                .counts
                .insert(source, Measurement::default());
            assert_eq!(cards.defers_pipeline(primary), primary_bind_at_draw);
            assert!(cards.defers_pipeline(c2));
            assert!(!cards.defers_pipeline(mirror));
            assert!(!cards.defers_pipeline(unrelated));
            assert_eq!(cards.legacy_source(primary), Some(source));
            assert_eq!(cards.legacy_source(c2), None);
            cards.direct[1].view = Some(primary);
            cards.direct[1]
                .counts
                .insert(source, Measurement::default());
            assert!(cards.defers_pipeline(primary));
            cards.direct[2].view = Some(mirror);
            assert!(cards.defers_pipeline(mirror));
            assert!(!cards.defers_pipeline(unrelated));
            cards.begin(|id, _| id == source, Some(1));
            assert!(!cards.defers_pipeline(primary));
            assert!(!cards.defers_pipeline(c2));
            assert!(!cards.defers_pipeline(mirror));
            assert!(cards.direct[0].counts.is_empty());
            assert!(cards.direct[1].counts.is_empty());
            assert_eq!(cards.cascade_measurements(2).count(), 0);
            assert_eq!(cards.cascade_measurements(3).count(), 0);
        }
    }

    #[test]
    fn current_sources_take_priority_over_idle_buffers_with_exact_identity() {
        let id = |n| AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(n),
        };
        let current = Arc::<[u32]>::from([0, 1, 2]);
        let stale = Arc::<[u32]>::from([0, 2, 1]);
        let mut budget = IndexBudget {
            required: HashMap::default(),
            free: 24,
        };
        assert!(budget.require(id(1), &current, 24));
        assert!(budget.require(id(1), &current, 24));
        assert!(!budget.require(id(1), &stale, 24));
        assert!(!budget.keep_cached(id(1), &stale));
        assert!(budget.keep_cached(id(2), &current));
        assert!(budget.keep_cached(id(1), &current));
        assert!(!budget.keep_cached(id(3), &current));
        assert_eq!(budget.free, 0);
    }
}
