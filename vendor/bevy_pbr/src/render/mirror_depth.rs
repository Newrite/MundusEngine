//! Retained, private copies of qualified direct mirror shadow layers.
//! The stock receiver always samples the ordinary array after the current mirror has written it.
use crate::{
    CORE_3D_SHADOW_MAP_FORMAT, ExtractedDirectionalLight, LightEntity, OpaqueShadowDraw,
    PlanarWaterCapture, PlanarWaterLink, PrepassPipeline, PrepassViewBindGroup, Shadow,
    ShadowOverlayView, StaticMeshInstanceBuffers, ViewShadowBindings,
    opaque_snapshot::planar_shadow_bounds::Footprint,
};
use bevy_camera::visibility::RenderLayers;
use bevy_ecs::{entity::ContainsEntity, prelude::*};
use bevy_render::{
    RenderApp,
    camera::ExtractedCamera,
    diagnostic::RecordDiagnostics,
    extract_component::ExtractComponent,
    mesh::allocator::MeshAllocator,
    render_asset::RenderAssets,
    render_phase::{
        BinnedRenderPhase, DrawCommandCensus, PhaseItem, PreparedBinnedItemKind,
        PreparedDrawOutcomes,
    },
    render_resource::*,
    renderer::RenderContext,
    texture::GpuImage,
    view::ExtractedView,
};
use std::any::TypeId;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
mod census;
pub(super) use census::observe_stock;

pub(crate) type MirrorView<'a> = (
    Entity,
    &'a PlanarWaterCapture,
    &'a PlanarDepthRetention,
    &'a ViewShadowBindings,
    &'a ExtractedView,
    &'a ExtractedCamera,
    Option<&'a RenderLayers>,
);

/// Private memory limit for this camera's two far directional shadow layers.
#[derive(Component, Clone, ExtractComponent)]
#[extract_app(RenderApp)]
pub struct PlanarDepthRetention {
    limit: u64,
    max_copy_ns: u64,
    estimated_ns_per_kib: u32,
    census: Option<Census>,
    bank: Arc<Mutex<Bank>>,
}

#[derive(Clone, Copy)]
struct Census {
    after: Instant,
    budget: Duration,
    receiver_material: (TypeId, &'static str),
}

impl PlanarDepthRetention {
    pub fn new(max_bytes: u64, max_copy_us: u32, estimated_ns_per_kib: u32) -> Self {
        Self {
            limit: max_bytes,
            max_copy_ns: u64::from(max_copy_us) * 1000,
            estimated_ns_per_kib,
            census: None,
            bank: Default::default(),
        }
    }

    /// Preserve the physical pool across camera recreation or configuration changes.
    pub fn rebudget(&self, max_bytes: u64, max_copy_us: u32, estimated_ns_per_kib: u32) -> Self {
        let mut policy = Self::new(max_bytes, max_copy_us, estimated_ns_per_kib);
        policy.bank = self.bank.clone();
        let mut bank = policy.bank.lock().unwrap();
        bank.census_done = [false; 2];
        for layer in bank.layers.iter_mut().flatten() {
            layer.stamp = None;
        }
        drop(bank);
        policy
    }

    /// Revoke stored content immediately. Release storage once its last submitted use finishes.
    pub fn retire(&self) {
        let mut bank = self.bank.lock().unwrap();
        for slot in &mut bank.layers {
            if let Some(layer) = slot {
                layer.stamp = None;
                if layer.complete.load(Ordering::Acquire) >= layer.generation {
                    *slot = None;
                }
            }
        }
    }

    /// Record one bounded census per far cascade and classify its current mirror queue.
    pub fn with_census<M: crate::Material>(mut self, delay: Duration, budget: Duration) -> Self {
        self.census = Instant::now().checked_add(delay).map(|after| Census {
            after,
            budget,
            receiver_material: (TypeId::of::<M>(), core::any::type_name::<M>()),
        });
        self
    }

    pub fn counts(&self) -> MirrorDepthCounts {
        self.bank.lock().unwrap().counts
    }

    pub(crate) fn receiver_census_budget(&self) -> Option<Duration> {
        let census = self.census?;
        (Instant::now() >= census.after && !self.bank.try_lock().ok()?.census_done[0])
            .then_some(census.budget)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MirrorDepthCounts {
    pub qualified: u64,
    pub unsupported: u64,
    pub budget_denied: u64,
    pub captures: [u64; 2],
    pub restores: [u64; 2],
    /// Producing and consuming render frames of the most recently encoded restore.
    pub last_restore: [Option<(u32, u32)>; 2],
}

#[derive(Default)]
struct Bank {
    layers: [Option<Layer>; 2],
    counts: MirrorDepthCounts,
    census_done: [bool; 2],
    copies: CopyAdmission,
}

#[derive(Default)]
struct CopyAdmission {
    frame: Option<u32>,
    spent_ns: u64,
}

impl CopyAdmission {
    fn reserve(&mut self, frame: u32, bytes: u64, ns_per_kib: u32, limit_ns: u64) -> bool {
        if self.frame != Some(frame) {
            self.frame = Some(frame);
            self.spent_ns = 0;
        }
        let cost = bytes.div_ceil(1024).saturating_mul(u64::from(ns_per_kib));
        if cost == 0 || cost > limit_ns.saturating_sub(self.spent_ns) {
            return false;
        }
        self.spent_ns += cost;
        true
    }
}

impl Bank {
    fn trim_oversize(&mut self, limit: u64) {
        for slot in &mut self.layers {
            let Some(layer) = slot else { continue };
            if layer.bytes() <= limit / 2 {
                continue;
            }
            layer.stamp = None;
            if layer.complete.load(Ordering::Acquire) >= layer.generation {
                *slot = None;
            }
        }
    }
}

struct Layer {
    texture: Texture,
    stock: TextureId,
    stamp: Option<Stamp>,
    generation: u64,
    captured: u64,
    complete: Arc<AtomicU64>,
}

#[derive(PartialEq)]
struct Stamp {
    producer: LayerProducer,
    link: PlanarWaterLink,
    target: TextureId,
    mirror: [u32; 16],
    projection: [u32; 16],
    viewport: [u32; 4],
    layers: Option<RenderLayers>,
    sun: [u32; 16],
    texel_size: u32,
    far_bound: u32,
    cascade_overlap: u32,
    rect: [u32; 4],
    mesh_generation: u64,
    draw: OpaqueShadowDraw,
    model: ModelGeneration,
}

struct LayerProducer(ShadowOverlayView);

impl PartialEq for LayerProducer {
    fn eq(&self, other: &Self) -> bool {
        // The comparison ignores only recording time. Each receipt retains its actual frame.
        self.0
            == ShadowOverlayView {
                frame: self.0.frame,
                ..other.0.clone()
            }
    }
}

// The strong reference prevents address recycling while a depth snapshot is alive.
struct ModelGeneration(Arc<()>);
impl PartialEq for ModelGeneration {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub(super) struct Candidate<'a> {
    owner: &'a PlanarDepthRetention,
    stock: &'a Texture,
    slot: usize,
    frame: u32,
    stamp: Stamp,
}

pub(super) fn candidate<'a>(
    world: &World,
    entity: Entity,
    mirror: MirrorView<'a>,
    phase: &BinnedRenderPhase<Shadow>,
    footprint: Footprint,
) -> Option<Candidate<'a>> {
    let (camera_entity, capture, owner, bindings, camera, target_camera, layers) = mirror;
    let view = ShadowOverlayView::current(world, entity)?;
    let frame = view.frame;
    let slot = view.retained.subview_index.checked_sub(2)? as usize;
    let stock = &bindings.directional_light_depth_texture;
    let stamp = (|| {
        let link = capture.0;
        let retained = camera.retained_view_entity;
        let target = world
            .get_resource::<RenderAssets<GpuImage>>()?
            .get(link.mirror_target)?
            .texture
            .id();
        let expected_target = crate::WaterEyeTarget::Image(link.mirror_target);
        if link.eye == link.mirror
            || link.eye_target == expected_target
            || crate::opaque_snapshot::eye_target(target_camera) != Some(expected_target)
        {
            return None;
        }
        if view.retained.auxiliary_entity != Some(retained.main_entity)
            || retained.main_entity.id() != link.mirror
            || retained.auxiliary_entity.is_some()
            || !link.plane_height.is_finite()
            || stock.id() != view.stock_texture
            || !stock
                .usage()
                .contains(TextureUsages::COPY_SRC | TextureUsages::COPY_DST)
            || [stock.width(), stock.height()] != view.size
            || u64::from(stock.width()) * u64::from(stock.height()) * 8 > owner.limit
        {
            return None;
        }
        let rect = match footprint {
            Footprint::Full => [0, 0, view.size[0], view.size[1]],
            Footprint::ClearOnly => return None,
            Footprint::Scissor(r) => r.to_array(),
        };
        let item = phase.sole_unbatchable_item()?;
        let draw = qualified_draw(world, &view, &item, PreparedBinnedItemKind::Unbatchable)?;
        let token = world
            .get_resource::<StaticMeshInstanceBuffers>()?
            .depth_generation(item.main_entity())?;
        let LightEntity::Directional { light_entity, .. } = world.get::<LightEntity>(entity)?
        else {
            return None;
        };
        let light = world.get::<ExtractedDirectionalLight>(*light_entity)?;
        let cascade_index = view.retained.subview_index as usize;
        let texel_size = light
            .cascades
            .get(&camera_entity)?
            .get(cascade_index)?
            .texel_size * bindings.directional_texel_scale;
        let far_bound = *light.cascade_shadow_config.bounds.get(cascade_index)?;
        let overlap = light.cascade_shadow_config.overlap_proportion;
        if !texel_size.is_finite()
            || texel_size <= 0.
            || !far_bound.is_finite()
            || !overlap.is_finite()
        {
            return None;
        }
        let mesh_generation = world
            .get_resource::<MeshAllocator>()?
            .content_generation()?;
        Some(Stamp {
            producer: LayerProducer(view),
            texel_size: texel_size.to_bits(),
            far_bound: far_bound.to_bits(),
            cascade_overlap: overlap.to_bits(),
            link,
            target,
            draw,
            mesh_generation,
            model: ModelGeneration(token),
            rect,
            mirror: camera
                .world_from_view
                .to_matrix()
                .to_cols_array()
                .map(f32::to_bits),
            projection: camera.clip_from_view.to_cols_array().map(f32::to_bits),
            viewport: camera.viewport.to_array(),
            layers: layers.cloned(),
            sun: light
                .transform
                .to_matrix()
                .to_cols_array()
                .map(f32::to_bits),
        })
    })();
    let mut bank = owner.bank.lock().unwrap();
    bank.trim_oversize(owner.limit);
    let Some(stamp) = stamp else {
        bank.counts.unsupported += 1;
        if let Some(layer) = &mut bank.layers[slot] {
            layer.stamp = None;
        }
        return None;
    };
    bank.counts.qualified += 1;
    Some(Candidate {
        owner,
        stock,
        slot,
        frame,
        stamp,
    })
}

fn qualified_draw(
    world: &World,
    view: &ShadowOverlayView,
    item: &Shadow,
    kind: PreparedBinnedItemKind,
) -> Option<OpaqueShadowDraw> {
    let models = world.get_resource::<StaticMeshInstanceBuffers>()?;
    let source = models.depth_source(item.main_entity())?;
    let draw = OpaqueShadowDraw::resolved(world, view, item, kind, source)?;
    let pipeline = world
        .get_resource::<PipelineCache>()?
        .get_render_pipeline_descriptor(draw.cached_pipeline);
    // The stock tuple can bind StandardMaterial for its registered prepass
    // fragment shader. With no fragment stage the stock vertex shader reads
    // no material data. Keep the actual bind group in the resolved draw stamp.
    if pipeline.fragment.is_some()
        || pipeline.vertex.shader
            != world
                .get_resource::<PrepassPipeline>()?
                .default_prepass_shader
        || world
            .get_resource::<PrepassViewBindGroup>()?
            .no_motion_vectors
            .is_none()
    {
        return None;
    }
    Some(draw)
}

impl Candidate<'_> {
    fn admit_copy(&self, bank: &mut Bank) -> bool {
        let bytes = u64::from(self.stock.width()) * u64::from(self.stock.height()) * 4;
        let admitted = bank.copies.reserve(
            self.frame,
            bytes,
            self.owner.estimated_ns_per_kib,
            self.owner.max_copy_ns,
        );
        if !admitted {
            bank.counts.budget_denied += 1;
        }
        admitted
    }

    pub fn restore(&self, ctx: &mut RenderContext) -> Option<u32> {
        let mut bank = self.owner.bank.lock().unwrap();
        let Some(layer) = &bank.layers[self.slot] else {
            return None;
        };
        if layer.stamp.as_ref() != Some(&self.stamp)
            || layer.captured == 0
            || layer.complete.load(Ordering::Acquire) < layer.captured
        {
            return None;
        }
        let produced = layer.stamp.as_ref().unwrap().producer.0.frame;
        if !self.admit_copy(&mut bank) {
            return None;
        }
        bank.layers[self.slot].as_mut().unwrap().copy(
            ctx,
            self.stock,
            self.stamp.producer.0.layer,
            false,
        );
        bank.counts.restores[self.slot] += 1;
        bank.counts.last_restore[self.slot] = Some((produced, self.frame));
        Some(produced)
    }

    pub fn capture(
        self,
        ctx: &mut RenderContext,
        successful: bool,
        items: &PreparedDrawOutcomes,
        draws: &DrawCommandCensus,
    ) {
        if !successful
            || items.issued_success != 1
            || draws.draws != 1
            || draws.direct_draws != 1
            || draws.raw_accesses != 0
            || items.skipped != 0
            || items.untracked != 0
            || items.missing != 0
            || items.failed != 0
            || items.unreported != 0
            || items.success_without_draw != 0
        {
            if let Some(layer) = &mut self.owner.bank.lock().unwrap().layers[self.slot] {
                layer.stamp = None;
            }
            return;
        }
        let mut bank = self.owner.bank.lock().unwrap();
        let slot = &mut bank.layers[self.slot];
        if let Some(layer) = slot {
            if layer.complete.load(Ordering::Acquire) < layer.generation {
                return;
            }
            if layer.stock != self.stock.id() {
                *slot = None;
            }
        }
        if !self.admit_copy(&mut bank) {
            return;
        }
        // A preceding larger allocation in the other slot may still be in flight.
        let other_bytes = bank.layers[1 - self.slot].as_ref().map_or(0, Layer::bytes);
        let bytes = u64::from(self.stock.width()) * u64::from(self.stock.height()) * 4;
        if other_bytes > self.owner.limit.saturating_sub(bytes) {
            return;
        }
        let layer = bank.layers[self.slot].get_or_insert_with(|| Layer {
            stock: self.stock.id(),
            texture: ctx.render_device().create_texture(&TextureDescriptor {
                label: Some("mundus.lighting/reflection/private_shadow_depth"),
                size: Extent3d {
                    width: self.stock.width(),
                    height: self.stock.height(),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: CORE_3D_SHADOW_MAP_FORMAT,
                usage: TextureUsages::COPY_SRC | TextureUsages::COPY_DST,
                view_formats: &[],
            }),
            stamp: None,
            generation: 0,
            captured: 0,
            complete: Default::default(),
        });
        layer.copy(ctx, self.stock, self.stamp.producer.0.layer, true);
        layer.captured = layer.generation;
        layer.stamp = Some(self.stamp);
        bank.counts.captures[self.slot] += 1;
    }
}

impl Layer {
    fn bytes(&self) -> u64 {
        u64::from(self.texture.width()) * u64::from(self.texture.height()) * 4
    }

    fn copy(&mut self, ctx: &mut RenderContext, stock: &Texture, layer: u32, capture: bool) {
        let stock = TexelCopyTextureInfo {
            origin: Origin3d {
                x: 0,
                y: 0,
                z: layer,
            },
            aspect: TextureAspect::DepthOnly,
            ..stock.as_image_copy()
        };
        let private = TexelCopyTextureInfo {
            aspect: TextureAspect::DepthOnly,
            ..self.texture.as_image_copy()
        };
        let (from, to, name) = if capture {
            (stock, private, "mirror_depth_capture")
        } else {
            (private, stock, "mirror_depth_restore")
        };
        let diagnostics = ctx.diagnostic_recorder();
        let encoder = ctx.command_encoder();
        let diagnostics = diagnostics.as_deref();
        let span = diagnostics.time_span(encoder, name);
        encoder.copy_texture_to_texture(from, to, self.texture.size());
        span.end(encoder);
        self.generation = self
            .generation
            .checked_add(1)
            .expect("mirror depth queue serial exhausted");
        let serial = self.generation;
        let complete = self.complete.clone();
        encoder.on_submitted_work_done(move || {
            complete.fetch_max(serial, Ordering::Release);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_far_cascades_share_one_copy_budget_per_render_frame() {
        let mut budget = CopyAdmission::default();
        let bytes = 2048 * 2048 * 4;
        assert!(budget.reserve(7, bytes, 8, 200_000));
        assert!(!budget.reserve(7, bytes, 8, 200_000));
        assert!(budget.reserve(8, bytes, 8, 200_000));
        assert!(!budget.reserve(8, bytes, 0, 200_000));
        assert!(!budget.reserve(8, u64::MAX, u32::MAX, 200_000));
    }
}
