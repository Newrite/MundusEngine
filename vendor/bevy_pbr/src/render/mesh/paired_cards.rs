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

// The four commands and their order are the stock material prepass bindings.
type ShadowBindings = (
    SetPrepassViewBindGroup<0>,
    SetPrepassViewEmptyBindGroup<1>,
    SetMeshBindGroup<2>,
    SetMaterialBindGroup<3>,
);

/// Draw the material shadow with its stock bind groups and dynamic offsets. A
/// certified variant differs only by cull mode, so the pipeline may be bound
/// after those groups and before the indexed draw. The fallback belongs to
/// this item and never survives a skipped command.
pub struct DrawMaterialShadow;

fn bind_or_defer<T>(stock: T, defer: bool, bind: impl FnOnce(T)) -> Option<T> {
    if defer {
        Some(stock)
    } else {
        bind(stock);
        None
    }
}

impl RenderCommand<Shadow> for DrawMaterialShadow {
    type Param = (
        SRes<PipelineCache>,
        <ShadowBindings as RenderCommand<Shadow>>::Param,
        <DrawShadowMesh as RenderCommand<Shadow>>::Param,
    );
    type ViewQuery = (
        <ShadowBindings as RenderCommand<Shadow>>::ViewQuery,
        <DrawShadowMesh as RenderCommand<Shadow>>::ViewQuery,
    );
    type ItemQuery = <ShadowBindings as RenderCommand<Shadow>>::ItemQuery;

    fn render<'w>(
        item: &Shadow,
        (bindings_view, (view, preprocess)): ROQueryItem<'w, '_, Self::ViewQuery>,
        entity: Option<ROQueryItem<'w, '_, Self::ItemQuery>>,
        (cache, bindings, geometry): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let cache = cache.into_inner();
        let Some(stock) = cache.get_render_pipeline(item.cached_pipeline()) else {
            return RenderCommandResult::Skip;
        };
        let defer = geometry
            .3
            .as_ref()
            .is_some_and(|cards| cards.defers_stock(view, item, geometry.1.as_deref()));
        let fallback = bind_or_defer(stock, defer, |pipeline| pass.set_render_pipeline(pipeline));
        match ShadowBindings::render(item, bindings_view, entity, bindings, pass) {
            RenderCommandResult::Success => {
                DrawShadowMesh::render_with_stock(item, view, preprocess, geometry, pass, fallback)
            }
            other => other,
        }
    }
}

#[derive(Default)]
struct Measurement {
    draws: AtomicU64,
    triangles: AtomicU64,
    ns: AtomicU64,
}

/// Frame-local selection backed by one immutable, source-identified GPU index buffer.
#[derive(Resource, Default)]
pub struct PairedShadowCards {
    bind_at_draw: bool,
    active: Option<(Entity, AssetId<Mesh>)>,
    index: Option<(AssetId<Mesh>, Buffer, u32)>,
    variants: HashMap<CachedRenderPipelineId, CachedRenderPipelineId>,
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
    /// Enable late stock binding only for this frame's supported paired shadow view and bins.
    pub fn new(bind_at_draw: bool) -> Self {
        Self {
            bind_at_draw,
            ..Default::default()
        }
    }

    pub(super) fn defers_stock(
        &self,
        view: Entity,
        item: &Shadow,
        lods: Option<&StaticMeshShadowLods>,
    ) -> bool {
        if !self.bind_at_draw {
            return false;
        }
        let Some((owner, target)) = self.active else {
            return false;
        };
        if view != owner || item.bin_key.asset_id.type_id() != TypeId::of::<Mesh>() {
            return false;
        }
        let source = item.bin_key.asset_id.typed::<Mesh>();
        (source == target || lods.is_some_and(|l| l.effective_candidate(source) == target))
            && self.variants.contains_key(&item.cached_pipeline())
    }

    /// Revoke the old selection on every frame. An absent source retires its allocation.
    pub fn begin(&mut self, source: Option<AssetId<Mesh>>, frame: Option<u64>) {
        self.active = None;
        if self.index.as_ref().is_some_and(|i| Some(i.0) != source) {
            self.index = None;
        }
        self.measure = frame;
        if frame.is_some() {
            self.counts = Measurement::default();
        }
    }

    /// Install one certified index set and compile variants of the stock commands
    /// present for this candidate. Queueing never replaces the original phase item.
    pub fn prepare(
        &mut self,
        view: Entity,
        source: AssetId<Mesh>,
        indices: &[u32],
        pipelines: impl Iterator<Item = CachedRenderPipelineId>,
        cache: &PipelineCache,
        device: &RenderDevice,
    ) {
        if indices.is_empty() {
            return;
        }
        if self.index.is_none() {
            let Ok(count) = u32::try_from(indices.len()) else {
                return;
            };
            let buffer = device.create_buffer_with_data(&BufferInitDescriptor {
                label: Some("paired rigid shadow card indices"),
                contents: bytemuck::cast_slice(indices),
                usage: BufferUsages::INDEX,
            });
            self.index = Some((source, buffer, count));
        }
        self.active = Some((view, source));
        let mut logged = HashSet::<CachedRenderPipelineId>::default();
        for id in pipelines {
            if let Some(frame) = self.measure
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
                        .is_some_and(|&v| cache.get_render_pipeline(v).is_some()),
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
            self.variants
                .insert(id, cache.queue_render_pipeline(variant));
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

    pub(super) fn draw<'w>(
        &'w self,
        view: Entity,
        effective: AssetId<Mesh>,
        item: &Shadow,
        materials: &RenderMaterialInstances,
        prepared: &ErasedRenderAssets<PreparedMaterial>,
        cache: &'w PipelineCache,
    ) -> Option<CardDraw<'w>> {
        if self.active != Some((view, effective))
            || !matches!(
                item.extra_index(),
                PhaseItemExtraIndex::None | PhaseItemExtraIndex::DynamicOffset(_)
            )
        {
            return None;
        }
        let material = materials.mesh_material(item.main_entity())?;
        if material.type_id() != TypeId::of::<StandardMaterial>()
            || !matches!(
                prepared.get(material)?.properties.render_phase_type,
                RenderPhaseType::AlphaMask
            )
        {
            return None;
        }
        let (id, indices, count) = self.index.as_ref()?;
        if *id != effective {
            return None;
        }
        Some(CardDraw {
            indices,
            count: *count,
            pipeline: cache
                .get_render_pipeline(*self.variants.get(&item.batch_set_key.pipeline)?)?,
            measure: self.measure.map(|_| &self.counts),
        })
    }
}

pub(super) struct CardDraw<'a> {
    indices: &'a Buffer,
    count: u32,
    pipeline: &'a RenderPipeline,
    measure: Option<&'a Measurement>,
}

impl<'a> CardDraw<'a> {
    pub(super) fn draw(&self, pass: &mut TrackedRenderPass<'a>, base: i32, instances: Range<u32>) {
        let start = self.measure.map(|_| Instant::now());
        let count = instances.len() as u64;
        pass.set_render_pipeline(self.pipeline);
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
    use super::bind_or_defer;

    #[test]
    fn paired_neighbors_bind_once_and_fallback_uses_the_current_items_stock() {
        // Bind groups and offsets have already passed through the stock commands
        // when the geometry selects paired, ordinary, or skips its draw entirely.
        fn encode(late: bool) -> (Vec<u8>, Vec<(u8, u32)>) {
            let mut binds = Vec::new();
            let mut draws = Vec::new();
            let mut current = None;
            let mut set = |p| {
                if current != Some(p) {
                    binds.push(p);
                    current = Some(p);
                }
            };
            for (stock, eligible_bin, issued, offset) in [
                (1, true, Some(true), 0),
                (1, true, Some(true), 256),
                (2, true, None, 512),
                (3, true, Some(false), 768),
                (4, false, Some(false), 1024),
            ] {
                let held = bind_or_defer(stock, late && eligible_bin, &mut set);
                if let Some(paired) = issued {
                    let actual = if paired { 10 + stock } else { stock };
                    if paired {
                        set(actual);
                    } else if let Some(fallback) = held {
                        assert_eq!(fallback, actual);
                        set(fallback);
                    }
                    draws.push((actual, offset));
                }
            }
            (binds, draws)
        }
        let (old, old_draws) = encode(false);
        let (new, new_draws) = encode(true);
        assert_eq!(old, [1, 11, 1, 11, 2, 3, 4]);
        assert_eq!(new, [11, 3, 4]);
        assert_eq!(old_draws, new_draws);
        assert_eq!(new_draws, [(11, 0), (11, 256), (3, 768), (4, 1024)]);
    }
}
