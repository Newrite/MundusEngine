//! Optional index-only geometry for stock, two-sided, rigid alpha-mask shadow cards.
use super::*;
use bevy_material::RenderPhaseType;
use bevy_render::render_resource::{Buffer, BufferInitDescriptor, BufferUsages, RenderPipeline};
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

/// Provenance of one immutable alternate index stream, within its source mesh ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairedIndexCertificate {
    /// Allocation generation that supplied the validated source geometry.
    pub generation: u64,
    /// Number of indices in the alternate stream.
    pub count: u32,
    /// Digest of the little-endian index stream.
    pub digest: [u8; 32],
}

impl PairedIndexCertificate {
    fn bytes(self) -> u64 {
        u64::from(self.count) * size_of::<u32>() as u64
    }
}

/// A current certificate with optional upload input.
pub struct PairedIndexSource {
    /// Identity retained by an already uploaded GPU index buffer.
    pub certificate: PairedIndexCertificate,
    /// Available CPU indices for uploading a missing buffer.
    pub indices: Option<Arc<[u32]>>,
}

/// Prepared inputs for one direct directional shadow view.
pub struct PairedShadowView<'a> {
    /// Physical shadow view owned by the current main camera or linked mirror.
    pub entity: Entity,
    /// Effective meshes selected in this view, with sources supplied separately.
    pub sources: &'a HashSet<AssetId<Mesh>>,
    /// Stock pipeline descriptors used by the matching phase bins.
    pub pipelines: &'a HashSet<CachedRenderPipelineId>,
}

#[derive(Default)]
struct DirectCards {
    view: Option<Entity>,
    counts: HashMap<AssetId<Mesh>, Measurement>,
}

struct IndexAllocation {
    certificate: PairedIndexCertificate,
    buffer: Buffer,
}

#[derive(Default)]
struct IndexBudget {
    required: HashMap<AssetId<Mesh>, PairedIndexCertificate>,
    free: u64,
}

impl IndexBudget {
    fn require(
        &mut self,
        id: AssetId<Mesh>,
        source: &PairedIndexSource,
        cached: Option<PairedIndexCertificate>,
        limit: u64,
    ) -> bool {
        let certificate = source.certificate;
        if let Some(&required) = self.required.get(&id) {
            return required == certificate;
        }
        let bytes = certificate.bytes();
        if bytes == 0
            || bytes > limit
            || (cached != Some(certificate)
                && source
                    .indices
                    .as_ref()
                    .is_none_or(|indices| indices.len() != certificate.count as usize))
            || !self.reserve(bytes)
        {
            return false;
        }
        self.required.insert(id, certificate);
        true
    }

    fn keep_cached(&mut self, id: AssetId<Mesh>, certificate: PairedIndexCertificate) -> bool {
        if let Some(&required) = self.required.get(&id) {
            required == certificate
        } else {
            self.reserve(certificate.bytes())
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
    queue_candidates: Option<HashSet<(RetainedViewEntity, AssetId<Mesh>)>>,
    category_c2_candidates: HashMap<(RetainedViewEntity, AssetId<Mesh>), PairedIndexCertificate>,
    primary_bind_at_draw: bool,
    primary: Option<(Entity, AssetId<Mesh>)>,
    direct: [DirectCards; 3],
    indices: HashMap<AssetId<Mesh>, IndexAllocation>,
    index_budget: IndexBudget,
    variants: HashMap<CachedRenderPipelineId, Variant>,
    measure: Option<u64>,
    measure_main_c2: Option<u64>,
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
    /// Declare the complete possible ownership before queueing. The late phase
    /// narrows these nominations to ready binaries, buffers, and current bins.
    pub fn declare_queue_candidates(
        &mut self,
        candidates: impl IntoIterator<Item = (RetainedViewEntity, AssetId<Mesh>)>,
    ) {
        let set = self.queue_candidates.get_or_insert_with(Default::default);
        set.clear();
        set.extend(candidates);
    }

    /// Current extracted certificates for the independently enabled category.
    pub fn declare_category_c2_candidates(
        &mut self,
        candidates: impl IntoIterator<
            Item = (RetainedViewEntity, AssetId<Mesh>, PairedIndexCertificate),
        >,
    ) {
        self.category_c2_candidates.clear();
        self.category_c2_candidates.extend(
            candidates
                .into_iter()
                .map(|(view, mesh, cert)| ((view, mesh), cert)),
        );
    }

    /// Conservative stock index cost for a current C2 nomination. Draw-time
    /// residency and mask rejection can only restore the larger exact draw.
    pub fn category_c2_stock_index_floor(
        &self,
        view: RetainedViewEntity,
        mesh: AssetId<Mesh>,
        stock_indices: u32,
    ) -> Option<u32> {
        let certificate = self.category_c2_candidates.get(&(view, mesh))?;
        (view.subview_index == 2
            && certificate.count > 0
            && certificate.count.is_multiple_of(3)
            && u64::from(stock_indices) == u64::from(certificate.count) * 2)
            .then_some(certificate.count)
    }

    pub(crate) fn may_own_at_draw(&self, view: RetainedViewEntity, mesh: AssetId<Mesh>) -> bool {
        self.queue_candidates
            .as_ref()
            .is_none_or(|set| set.contains(&(view, mesh)))
    }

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

    pub(crate) fn observes(&self, view: Entity) -> bool {
        (self.measure.is_some() && self.primary.is_some_and(|(owner, _)| owner == view))
            || ((self.measure.is_some() || self.measure_main_c2.is_some())
                && self.direct.iter().any(|cards| cards.view == Some(view)))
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
        resident: impl Fn(AssetId<Mesh>, PairedIndexCertificate) -> bool,
        frame: Option<u64>,
    ) {
        self.primary = None;
        for cards in &mut self.direct {
            cards.view = None;
            cards.counts.clear();
        }
        self.indices
            .retain(|id, old| resident(*id, old.certificate));
        self.measure = frame;
        self.measure_main_c2 = None;
        if frame.is_some() {
            self.counts = Measurement::default();
        }
    }

    /// Count actual main C2 submissions without timing each draw.
    pub fn measure_main_c2(&mut self, frame: Option<u64>) {
        self.measure_main_c2 = frame;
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

    /// Preserve existing C3 admission when the category offers additional C2
    /// sources. Keep idle resident buffers in the space left by current draws.
    pub fn prepare_cascades(
        &mut self,
        primary: Option<AssetId<Mesh>>,
        views: [Option<PairedShadowView<'_>>; 3],
        sources: &HashMap<AssetId<Mesh>, PairedIndexSource>,
        (cache, device): (&PipelineCache, &RenderDevice),
        max_bytes: u64,
        optional_c2_category: bool,
    ) {
        let budget = &mut self.index_budget;
        budget.free = max_bytes;
        let limit = device.limits().max_buffer_size;
        let admit = |budget: &mut IndexBudget, id| {
            sources.get(&id).is_some_and(|source| {
                let cached = self
                    .indices
                    .get(&id)
                    .map(|allocation| allocation.certificate);
                budget.require(id, source, cached, limit)
            })
        };
        if let Some((_, staged)) = self.primary
            && (primary != Some(staged) || !admit(budget, staged))
        {
            self.primary = None;
        }
        let order = if optional_c2_category {
            [1, 2, 0]
        } else {
            [0, 1, 2]
        };
        for scope in order {
            let Some(view) = &views[scope] else { continue };
            for &id in view.sources {
                if admit(budget, id) {
                    self.direct[scope].counts.insert(id, Measurement::default());
                }
            }
            if !self.direct[scope].counts.is_empty() {
                self.direct[scope].view = Some(view.entity);
            }
        }
        self.indices
            .retain(|id, old| budget.keep_cached(*id, old.certificate));
        for (id, certificate) in budget.required.drain() {
            self.indices.entry(id).or_insert_with(|| {
                let indices = sources[&id]
                    .indices
                    .as_deref()
                    .expect("admitted upload input");
                let buffer = device.create_buffer_with_data(&BufferInitDescriptor {
                    label: Some("paired rigid shadow card indices"),
                    contents: bytemuck::cast_slice(indices),
                    usage: BufferUsages::INDEX,
                });
                IndexAllocation {
                    certificate,
                    buffer,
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
        self.direct_measurements(
            self.measure,
            match cascade {
                2 => self.direct.first(),
                3 => self.direct.get(1),
                _ => None,
            },
        )
    }

    /// Physical indexed commands issued for each source in the linked mirror C3.
    pub fn mirror_measurements(
        &self,
    ) -> impl Iterator<Item = (u64, Entity, AssetId<Mesh>, u64, u64, u64, u64)> + '_ {
        self.direct_measurements(self.measure, self.direct.get(2))
    }

    pub fn main_c2_measurements(
        &self,
    ) -> impl Iterator<Item = (u64, Entity, AssetId<Mesh>, u64, u64, u64, u64)> + '_ {
        self.direct_measurements(self.measure_main_c2, self.direct.first())
    }

    fn direct_measurements<'a>(
        &'a self,
        frame: Option<u64>,
        cards: Option<&'a DirectCards>,
    ) -> impl Iterator<Item = (u64, Entity, AssetId<Mesh>, u64, u64, u64, u64)> + 'a {
        frame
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
                        allocation.certificate.bytes(),
                    ))
                })
            })
    }

    fn scope(&self, view: Entity, effective: AssetId<Mesh>) -> Option<(&Measurement, bool)> {
        if self.primary == Some((view, effective)) {
            Some((&self.counts, false))
        } else {
            let cards = self.direct.iter().find(|cards| cards.view == Some(view))?;
            Some((cards.counts.get(&effective)?, true))
        }
    }

    pub(crate) fn directional_selection(
        &self, view: Entity, cache: &PipelineCache,
    ) -> (
        Vec<(AssetId<Mesh>, BufferId)>,
        Vec<(CachedRenderPipelineId, RenderPipelineId)>,
    ) {
        let indices = self.indices.iter().filter_map(|(&id, allocation)| {
            self.owns(view, id).then_some((id, allocation.buffer.id()))
        }).collect();
        let pipelines = self.variants.values().filter_map(|variant| {
            Some((variant.cached, cache.get_render_pipeline(variant.cached)?.id()))
        }).collect();
        (indices, pipelines)
    }

    pub(super) fn owns(&self, view: Entity, effective: AssetId<Mesh>) -> bool {
        self.scope(view, effective).is_some()
    }

    pub(crate) fn directional_index_input(
        &self,
        view: Entity,
        mesh: AssetId<Mesh>,
    ) -> Option<(BufferId, u32, bool)> {
        let (_, strict) = self.scope(view, mesh)?;
        let allocation = self.indices.get(&mesh)?;
        Some((allocation.buffer.id(), allocation.certificate.count, strict))
    }

    pub(super) fn draw<'w>(
        &'w self,
        view: Entity,
        effective: AssetId<Mesh>,
        item: &Shadow,
        prepared: &PreparedMaterial,
        cache: &'w PipelineCache,
    ) -> Option<CardDraw<'w>> {
        let (counts, strict) = self.scope(view, effective)?;
        if !matches!(
            item.extra_index(),
            PhaseItemExtraIndex::None | PhaseItemExtraIndex::DynamicOffset(_)
        ) {
            return None;
        }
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
        let timed = self.measure.is_some();
        let measure =
            timed || (self.measure_main_c2.is_some() && self.direct[0].view == Some(view));
        Some(CardDraw {
            indices: &allocation.buffer,
            count: allocation.certificate.count,
            stock: item.batch_set_key.pipeline,
            cached,
            pipeline: cache.get_render_pipeline(cached)?,
            measure: measure.then_some((counts, timed)),
        })
    }
}

pub(super) struct CardDraw<'a> {
    indices: &'a Buffer,
    count: u32,
    stock: CachedRenderPipelineId,
    pub(super) cached: CachedRenderPipelineId,
    pipeline: &'a RenderPipeline,
    measure: Option<(&'a Measurement, bool)>,
}

impl<'a> CardDraw<'a> {
    pub(super) fn indexed(&self) -> (BufferId, Range<u32>, RenderPipelineId) {
        (self.indices.id(), 0..self.count, self.pipeline.id())
    }
    pub(super) fn indirect_buffer(&self) -> &'a Buffer {
        self.indices
    }

    pub(super) fn draw(&self, pass: &mut TrackedRenderPass<'a>, base: i32, instances: Range<u32>) {
        let start = self.measure.and_then(|(_, timed)| timed.then(Instant::now));
        let count = instances.len() as u64;
        pass.set_compatible_pipeline_variant(self.stock, self.pipeline);
        pass.set_index_buffer(self.indices.slice(..), IndexFormat::Uint32);
        pass.draw_indexed(0..self.count, base, instances);
        if let Some((measure, _)) = self.measure {
            measure.draws.fetch_add(1, Ordering::Relaxed);
            measure
                .triangles
                .fetch_add(u64::from(self.count / 3) * count, Ordering::Relaxed);
            if let Some(start) = start {
                measure
                    .ns
                    .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_declared_meshes_in_the_same_physical_view_wait_for_late_cards() {
        let mut world = World::new();
        let sun = world.spawn_empty().id().into();
        let eye = world.spawn_empty().id().into();
        let mirror = world.spawn_empty().id().into();
        let c2 = RetainedViewEntity::new(sun, Some(eye), 2);
        let c3 = RetainedViewEntity::new(sun, Some(eye), 3);
        let reflected = RetainedViewEntity::new(sun, Some(mirror), 3);
        let mesh = AssetId::default();
        let other = AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(42),
        };
        let mut cards = PairedShadowCards::default();
        assert!(cards.may_own_at_draw(c2, mesh));
        cards.declare_queue_candidates([(c2, mesh), (reflected, other)]);
        assert!(cards.may_own_at_draw(c2, mesh));
        assert!(cards.may_own_at_draw(reflected, other));
        assert!(!cards.may_own_at_draw(c3, mesh));
        assert!(!cards.may_own_at_draw(c2, other));
        cards.declare_queue_candidates([]);
        assert!(!cards.may_own_at_draw(c2, mesh));
    }

    #[test]
    fn category_c2_stock_floor_requires_current_effective_count_and_view() {
        let mut world = World::new();
        let sun = world.spawn_empty().id().into();
        let eye = world.spawn_empty().id().into();
        let c2 = RetainedViewEntity::new(sun, Some(eye), 2);
        let c3 = RetainedViewEntity::new(sun, Some(eye), 3);
        let coarse = AssetId::default();
        let fine = AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(17),
        };
        let cert = PairedIndexCertificate {
            generation: 4,
            count: 12,
            digest: [6; 32],
        };
        let mut cards = PairedShadowCards::default();
        cards.declare_category_c2_candidates([(c2, coarse, cert)]);
        assert_eq!(
            cards.category_c2_stock_index_floor(c2, coarse, 24),
            Some(12)
        );
        assert_eq!(cards.category_c2_stock_index_floor(c2, coarse, 30), None);
        assert_eq!(cards.category_c2_stock_index_floor(c2, fine, 24), None);
        assert_eq!(cards.category_c2_stock_index_floor(c3, coarse, 24), None);
        cards.declare_category_c2_candidates([]);
        assert_eq!(cards.category_c2_stock_index_floor(c2, coarse, 24), None);
    }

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
        let certificate = PairedIndexCertificate {
            generation: 2,
            count: 3,
            digest: [1; 32],
        };
        let mut current = PairedIndexSource {
            certificate,
            indices: Some(Arc::from([0, 1, 2])),
        };
        let stale = PairedIndexSource {
            certificate: PairedIndexCertificate {
                generation: 1,
                ..certificate
            },
            indices: Some(Arc::from([0, 1, 2])),
        };
        let payload = Arc::downgrade(current.indices.as_ref().unwrap());
        let mut budget = IndexBudget {
            required: HashMap::default(),
            free: 24,
        };
        assert!(budget.require(id(1), &current, None, 24));
        assert!(budget.require(id(1), &current, None, 24));
        assert!(!budget.require(id(1), &stale, None, 24));
        assert!(!budget.keep_cached(id(1), stale.certificate));
        assert!(budget.keep_cached(id(2), certificate));
        assert!(budget.keep_cached(id(1), certificate));
        assert!(!budget.keep_cached(id(3), certificate));
        assert_eq!(budget.free, 0);

        drop(current.indices.take());
        assert!(
            payload.upgrade().is_none(),
            "the GPU budget must not retain upload input"
        );
        budget.required.clear();
        budget.free = 24;
        assert!(!budget.require(id(1), &current, None, 24));
        assert!(!budget.require(id(1), &current, Some(stale.certificate), 24));
        let changed_bytes = PairedIndexCertificate {
            digest: [2; 32],
            ..certificate
        };
        assert!(!budget.require(id(1), &current, Some(changed_bytes), 24));
        assert!(budget.require(id(1), &current, Some(certificate), 24));
        assert_eq!(budget.free, 12);
    }
}
