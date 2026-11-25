//! An optional immutable static seed for a mixed *physical* local shadow layer.
use super::*;
use crate::{CORE_3D_SHADOW_MAP_FORMAT, Shadow, ShadowView};
use bevy_ecs::entity::EntityHashMap;
use bevy_render::{
    dedicated_memory::{DedicatedGpuBudget, DedicatedGpuReservation},
    diagnostic::{RawGpuPassSpans, RecordDiagnostics},
    render_phase::{BinnedRenderPhase, PreparedBinnedItemKind},
    render_resource::*,
    renderer::{RenderContext, RenderDevice, RenderQueue},
};
use core::sync::atomic::AtomicBool;
use std::{collections::BTreeSet, num::NonZeroU64, sync::OnceLock};

#[derive(Clone, PartialEq)]
struct Stamp {
    texture: TextureId,
    layer: u32,
    projection: Projection,
    roster: Roster,
}

#[derive(Clone)]
struct Roster(Arc<()>);
impl PartialEq for Roster {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

struct Seed {
    texture: TextureId,
    view: TextureView,
    group: BindGroup,
    complete: AtomicBool,
    frame: u32,
    _charge: DedicatedGpuReservation,
}

struct Entry {
    stamp: Stamp,
    last_frame: u32,
    seed: Option<Arc<Seed>>,
    receipt: Option<MixedLocalShadowReceipt>,
}

#[derive(Default)]
struct Bank {
    entries: EntityHashMap<Entry>,
    // Only actual allocations are indexed for eviction.
    oldest: BTreeSet<(u32, Entity)>,
    work: Work,
}

#[derive(Default)]
struct Work {
    frame: Option<u32>,
    texels: u64,
    triangles: u64,
}

struct WorkClaim {
    frame: u32,
    texels: u64,
    triangles: u64,
}

impl Work {
    fn claim(
        &mut self,
        frame: u32,
        texels: u64,
        triangles: u64,
        limits: [u64; 2],
    ) -> Option<WorkClaim> {
        if self.frame != Some(frame) {
            *self = Self {
                frame: Some(frame),
                ..Default::default()
            };
        }
        if texels > limits[0].saturating_sub(self.texels)
            || triangles > limits[1].saturating_sub(self.triangles)
        {
            return None;
        }
        self.texels += texels;
        self.triangles += triangles;
        Some(WorkClaim {
            frame,
            texels,
            triangles,
        })
    }

    fn refund(&mut self, claim: WorkClaim) {
        if self.frame == Some(claim.frame) {
            self.texels -= claim.texels;
            self.triangles -= claim.triangles;
        }
    }
}

/// Proof of the actual commands recorded in the final stock layer, after a successful residual.
#[derive(Clone, Copy, Debug)]
pub struct MixedLocalShadowReceipt {
    pub frame: u32,
    pub texture: TextureId,
    pub layer: u32,
    pub producer_frame: u32,
    pub seed_texture: TextureId,
    pub seed_bytes: u64,
    pub built: bool,
    pub groups: usize,
    pub static_triangles: u64,
    pub residual_items: u64,
    pub residual_draws: u64,
    pub restored_rect: [u32; 4],
    pub residual_rect: Option<[u32; 4]>,
    pub residual_bounds_cpu_ns: u64,
}

/// Installed only with a measured/calibration policy. The stock depth allocation stays pinned
/// independently. An allocation here requires a reclaimable permit from the same physical pool.
#[derive(Resource)]
pub struct MixedLocalShadowSeeds {
    memory: DedicatedGpuBudget,
    min_triangles_per_megapixel: NonZeroU64,
    limits: [u64; 2],
    bank: Mutex<Bank>,
    demand: AtomicBool,
    pipeline: OnceLock<RenderPipeline>,
}

enum Selection {
    Live,
    Build(WorkClaim),
    Reuse(Arc<Seed>),
}

impl Bank {
    fn remove(&mut self, view: Entity) {
        if let Some(old) = self.entries.remove(&view) {
            self.oldest.remove(&(old.last_frame, view));
        }
    }

    fn select(
        &mut self,
        view: Entity,
        frame: u32,
        stamp: Stamp,
        work: [u64; 2],
        limits: [u64; 2],
    ) -> Selection {
        if self
            .entries
            .get(&view)
            .is_none_or(|entry| entry.stamp != stamp)
        {
            self.remove(view);
            self.entries.insert(
                view,
                Entry {
                    stamp,
                    last_frame: frame,
                    seed: None,
                    receipt: None,
                },
            );
            return Selection::Live;
        }
        let entry = self.entries.get_mut(&view).unwrap();
        let previous = core::mem::replace(&mut entry.last_frame, frame);
        entry.receipt = None;
        if let Some(seed) = &entry.seed {
            self.oldest.remove(&(previous, view));
            self.oldest.insert((frame, view));
            return if seed.complete.load(Ordering::Acquire) {
                Selection::Reuse(seed.clone())
            } else {
                Selection::Live
            };
        }
        if previous.wrapping_add(1) != frame {
            return Selection::Live;
        }
        self.work
            .claim(frame, work[0], work[1], limits)
            .map_or(Selection::Live, Selection::Build)
    }

    fn release_pressure(&mut self, mut bytes: u64) {
        while bytes != 0 {
            let Some((_, view)) = self.oldest.pop_first() else {
                break;
            };
            if let Some(seed) = self
                .entries
                .get_mut(&view)
                .and_then(|entry| entry.seed.take())
            {
                bytes = bytes.saturating_sub(seed._charge.bytes());
            }
        }
    }
}

impl MixedLocalShadowSeeds {
    pub fn new(
        memory: DedicatedGpuBudget,
        min_triangles_per_megapixel: NonZeroU64,
        update_texels: NonZeroU64,
        update_triangles: NonZeroU64,
    ) -> Self {
        Self {
            memory,
            min_triangles_per_megapixel,
            limits: [update_texels.get(), update_triangles.get()],
            bank: Default::default(),
            demand: Default::default(),
            pipeline: Default::default(),
        }
    }

    /// Withdraw a seed before an explicitly requested cold observation. Normal update grants still apply.
    pub fn request_build(&self, view: Entity) {
        let mut bank = self.bank.lock().unwrap();
        if let Some(entry) = bank.entries.get_mut(&view) {
            let last = entry.last_frame;
            entry.seed.take();
            bank.oldest.remove(&(last, view));
        }
    }

    pub fn receipt(&self, view: Entity, frame: u32) -> Option<MixedLocalShadowReceipt> {
        self.bank
            .lock()
            .unwrap()
            .entries
            .get(&view)?
            .receipt
            .filter(|receipt| receipt.frame == frame)
    }

    pub fn prepare_pipeline(owner: Res<Self>, device: Res<RenderDevice>) {
        if owner.demand.load(Ordering::Relaxed) {
            owner.pipeline.get_or_init(|| resolve_pipeline(&device));
        }
    }

    pub fn cleanup(
        owner: Res<Self>,
        mut removed: RemovedComponents<StockLocalDepth>,
        queue: Res<RenderQueue>,
    ) {
        let mut bank = owner.bank.lock().unwrap();
        for entity in removed.read() {
            bank.remove(entity);
        }
        bank.release_pressure(owner.memory.pressure());
        drop(bank);
        owner.memory.fence_retired(&queue);
    }

    fn allocate(
        &self,
        device: &RenderDevice,
        pipeline: &RenderPipeline,
        size: [u32; 2],
        frame: u32,
    ) -> Option<Arc<Seed>> {
        if self.memory.pressure() != 0 {
            return None;
        }
        let mut charge = self
            .memory
            .reserve(u64::from(size[0]) * u64::from(size[1]) * 4)?;
        charge.begin_allocation();
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("mixed local static depth"),
            size: Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: CORE_3D_SHADOW_MAP_FORMAT,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&TextureViewDescriptor::default());
        let group = device
            .wgpu_device()
            .create_bind_group(&BindGroupDescriptor {
                label: Some("mixed local depth resolve"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&view),
                }],
            })
            .into();
        let texture_id = texture.id();
        charge.destroy_after_use(move || texture.destroy());
        charge.confirm();
        Some(Arc::new(Seed {
            texture: texture_id,
            view,
            group,
            frame,
            complete: Default::default(),
            _charge: charge,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &self,
        world: &World,
        entity: Entity,
        shadow: &ShadowView,
        view: &ExtractedView,
        stock: &StockLocalDepth,
        occlusion: bool,
        phase: &BinnedRenderPhase<Shadow>,
        previous: Option<MixedWrite>,
        ctx: &mut RenderContext,
    ) -> bool {
        let frame = world.resource::<FrameCount>().0;
        let Some(inputs) = world
            .get_resource::<CompactShadowGeometry>()
            .and_then(|owner| owner.mixed_layer(frame, entity))
        else {
            return false;
        };
        let texels = u64::from(view.viewport.z) * u64::from(view.viewport.w);
        if u128::from(inputs.triangles) * 1_048_576
            < u128::from(texels) * u128::from(self.min_triangles_per_megapixel.get())
        {
            return false;
        }
        let Some(projection) = StockLocalDepth::projection(world, entity, view, occlusion) else {
            return false;
        };
        self.demand.store(true, Ordering::Relaxed);
        let stamp = Stamp {
            texture: stock.texture,
            layer: stock.layer,
            projection,
            roster: Roster(inputs.revision.clone()),
        };
        let Some(pipeline) = self.pipeline.get() else {
            return false;
        };
        let selection = self.bank.lock().unwrap().select(
            entity,
            frame,
            stamp,
            [texels, inputs.triangles],
            self.limits,
        );
        let (seed, built) = match selection {
            Selection::Live => return false,
            Selection::Reuse(seed) => (seed, false),
            Selection::Build(claim) => {
                let Some(seed) = self.allocate(
                    ctx.render_device(),
                    pipeline,
                    [view.viewport.z, view.viewport.w],
                    frame,
                ) else {
                    self.bank.lock().unwrap().work.refund(claim);
                    return false;
                };
                let label = format!("{}_mixed_static_build", shadow.pass_name);
                let counts = render_subset(
                    world,
                    ctx,
                    entity,
                    phase,
                    &label,
                    RenderPassDepthStencilAttachment {
                        view: &seed.view,
                        depth_ops: Some(Operations {
                            load: LoadOp::Clear(0.),
                            store: StoreOp::Store,
                        }),
                        stencil_ops: None,
                    },
                    None,
                );
                let expected = inputs.members as u64;
                if !counts.is_some_and(|(items, commands)| {
                    items.issued_success == expected
                        && commands.direct_draws == expected
                        && commands.draws == expected
                }) || inputs.issued.load(Ordering::Relaxed) as u64 != expected
                {
                    return false;
                }
                let mut bank = self.bank.lock().unwrap();
                bank.entries.get_mut(&entity).unwrap().seed = Some(seed.clone());
                bank.oldest.insert((frame, entity));
                drop(bank);
                let done = seed.clone();
                ctx.command_encoder()
                    .on_submitted_work_done(move || done.complete.store(true, Ordering::Release));
                (seed, true)
            }
        };
        let mut target = shadow.depth_attachment.get_attachment(StoreOp::Store);
        let Some(ops) = target.depth_ops.as_mut() else {
            return false;
        };
        let full = [0, 0, view.viewport.z, view.viewport.w];
        let bounds_started = bevy_platform::time::Instant::now();
        let residual_rect = footprint::residual_rect(world, entity, view, phase);
        let residual_bounds_cpu_ns = bounds_started
            .elapsed()
            .as_nanos()
            .try_into()
            .unwrap_or(u64::MAX);
        let restore = Resolve {
            pipeline,
            seed: &seed.group,
            scissor: previous.and_then(|write| write.restore_rect(frame, seed.texture, full)),
            full,
        };
        ops.load = if restore.scissor.is_some() {
            LoadOp::Load
        } else {
            LoadOp::Clear(0.)
        };
        let Some((items, commands)) = render_subset(
            world,
            ctx,
            entity,
            phase,
            &shadow.pass_name,
            target,
            Some(restore),
        ) else {
            return false;
        };
        if items.issued_success == 0 || commands.draws == 0 {
            return false;
        }
        self.bank
            .lock()
            .unwrap()
            .entries
            .get_mut(&entity)
            .unwrap()
            .receipt = Some(MixedLocalShadowReceipt {
            frame,
            texture: stock.texture,
            layer: stock.layer,
            producer_frame: seed.frame,
            seed_texture: seed.texture,
            seed_bytes: seed._charge.bytes(),
            built,
            groups: inputs.members,
            static_triangles: inputs.triangles,
            residual_items: items.issued_success,
            residual_draws: commands.draws,
            restored_rect: restore.scissor.unwrap_or(full),
            residual_rect,
            residual_bounds_cpu_ns,
        });
        stock.raster(
            frame,
            None,
            residual_rect.map(|residual| MixedWrite {
                frame,
                seed: seed.texture,
                residual,
            }),
        );
        true
    }
}

impl MixedWrite {
    fn restore_rect(self, frame: u32, seed: TextureId, full: [u32; 4]) -> Option<[u32; 4]> {
        let [x, y, width, height] = self.residual;
        (self.frame.wrapping_add(1) == frame
            && self.seed == seed
            && self.residual != full
            && width > 0
            && height > 0
            && x.checked_add(width)? <= full[2]
            && y.checked_add(height)? <= full[3])
            .then_some(self.residual)
    }
}

#[derive(Clone, Copy)]
struct Resolve<'a> {
    pipeline: &'a RenderPipeline,
    seed: &'a BindGroup,
    scissor: Option<[u32; 4]>,
    full: [u32; 4],
}

fn render_subset(
    world: &World,
    ctx: &mut RenderContext,
    entity: Entity,
    phase: &BinnedRenderPhase<Shadow>,
    label: &str,
    target: RenderPassDepthStencilAttachment<'_>,
    resolve: Option<Resolve<'_>>,
) -> Option<(PreparedDrawOutcomes, DrawCommandCensus)> {
    let diagnostics = (cfg!(feature = "trace") || world.contains_resource::<RawGpuPassSpans>())
        .then(|| ctx.diagnostic_recorder())
        .flatten();
    let mut pass = ctx.begin_tracked_render_pass(RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[],
        depth_stencil_attachment: Some(target),
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let span = diagnostics
        .as_deref()
        .map(|d| d.pass_span(&mut pass, label.to_owned()));
    if let Some(restore) = resolve {
        pass.set_render_pipeline(restore.pipeline);
        pass.set_bind_group(0, restore.seed, &[]);
        if let Some([x, y, width, height]) = restore.scissor {
            pass.set_scissor_rect(x, y, width, height);
        }
        pass.draw(0..3, 0..1);
        if restore.scissor.is_some() {
            let [x, y, width, height] = restore.full;
            pass.set_scissor_rect(x, y, width, height);
        }
    }
    pass.start_draw_census();
    let mut items = PreparedDrawOutcomes::default();
    let result = phase.render_observed_if(&mut pass, world, entity, &mut items, |_, kind| {
        (kind == PreparedBinnedItemKind::NonMesh) == resolve.is_none()
    });
    let counts = pass.end_draw_census()?;
    if let Some(span) = span {
        span.end(&mut pass);
    }
    (result.is_ok() && recorded_all(&items, &counts)).then_some((items, counts))
}

fn resolve_pipeline(device: &RenderDevice) -> RenderPipeline {
    let shader = device.create_and_validate_shader_module(ShaderModuleDescriptor {
        label: Some("mixed local static depth resolve"),
        source: ShaderSource::Wgsl(include_str!("mixed.wgsl").into()),
    });
    device.create_render_pipeline(&RawRenderPipelineDescriptor {
        label: Some("mixed local static depth resolve"),
        layout: None,
        vertex: RawVertexState {
            module: &shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: Some(DepthStencilState {
            format: CORE_3D_SHADOW_MAP_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: Some(RawFragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[],
        }),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_restore_requires_the_previous_physical_write_and_same_seed() {
        let seed = TextureId::new();
        let full = [0, 0, 64, 64];
        let write = MixedWrite {
            frame: 7,
            seed,
            residual: [14, 19, 5, 6],
        };
        assert_eq!(write.restore_rect(8, seed, full), Some([14, 19, 5, 6]));
        assert_eq!(write.restore_rect(9, seed, full), None);
        assert_eq!(write.restore_rect(8, TextureId::new(), full), None);
        assert_eq!(
            MixedWrite {
                residual: full,
                ..write
            }
            .restore_rect(8, seed, full),
            None
        );
        assert_eq!(
            MixedWrite {
                residual: [63, 1, 2, 1],
                ..write
            }
            .restore_rect(8, seed, full),
            None
        );
        let stock = StockLocalDepth::new(TextureId::new(), 4);
        stock.raster(7, None, Some(write));
        assert!(stock.take_mixed_write().is_some());
        assert!(stock.take_mixed_write().is_none());
        stock.raster(7, None, Some(write));
        stock.raster(8, None, None);
        assert!(stock.take_mixed_write().is_none());
    }

    #[test]
    fn mixed_seed_requires_stable_inputs_and_charges_shared_update_work_once() {
        let mut world = World::new();
        let light = world.spawn_empty().id();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let projection = Projection {
            retained: RetainedViewEntity::new(light.into(), None, 4),
            world_from_view: [0; 16],
            clip_from_view: [0; 16],
            viewport: [0, 0, 32, 32],
            layers: RenderLayers::default(),
        };
        let mut stamp = Stamp {
            projection,
            texture: TextureId::new(),
            layer: 4,
            roster: Roster(Arc::new(())),
        };
        let mut bank = Bank::default();
        let select = |bank: &mut Bank, view, frame, stamp: &Stamp| {
            bank.select(view, frame, stamp.clone(), [1024, 80], [2048, 100])
        };
        assert!(matches!(select(&mut bank, a, 10, &stamp), Selection::Live));
        assert!(matches!(select(&mut bank, b, 10, &stamp), Selection::Live));
        assert!(matches!(
            select(&mut bank, a, 11, &stamp),
            Selection::Build(_)
        ));
        assert!(matches!(select(&mut bank, b, 11, &stamp), Selection::Live));
        assert!(matches!(
            select(&mut bank, b, 12, &stamp),
            Selection::Build(_)
        ));
        stamp.projection.world_from_view[0] += 1;
        assert!(matches!(select(&mut bank, b, 13, &stamp), Selection::Live));
        stamp.roster = Roster(Arc::new(()));
        assert!(matches!(select(&mut bank, b, 14, &stamp), Selection::Live));
        stamp.texture = TextureId::new();
        assert!(matches!(select(&mut bank, b, 15, &stamp), Selection::Live));
        bank.remove(b);
        assert!(!bank.entries.contains_key(&b));
    }

    #[test]
    fn denied_seed_returns_only_its_own_frame_work_to_smaller_seeds() {
        let mut work = Work::default();
        let limits = [100, 200];
        let _encoded = work.claim(10, 10, 20, limits).unwrap();
        let denied = work.claim(10, 90, 180, limits).unwrap();
        assert!(work.claim(10, 30, 60, limits).is_none());
        work.refund(denied);
        let smaller = work.claim(10, 30, 60, limits).unwrap();
        assert_eq!((work.texels, work.triangles), (40, 80));

        let _next_frame = work.claim(11, 5, 15, limits).unwrap();
        work.refund(smaller);
        assert_eq!((work.texels, work.triangles), (5, 15));
    }

    #[test]
    fn mixed_seed_refuses_unproved_groups_and_incomplete_residual_commands() {
        let mut inputs = LayerInputs::default();
        inputs.begin(8, None);
        inputs.allow_mixed();
        inputs.visit();
        inputs.members = 1;
        assert!(!inputs.mixed());
        inputs.finish();
        assert!(inputs.mixed());
        inputs.visit();
        assert!(!inputs.mixed());
        inputs.members = 2;
        inputs.reject();
        assert!(!inputs.mixed());
        let mut outcome = PreparedDrawOutcomes {
            issued_success: 1,
            ..Default::default()
        };
        let mut commands = DrawCommandCensus::default();
        commands.draws = 1;
        assert!(recorded_all(&outcome, &commands));
        outcome.skipped = 1;
        assert!(!recorded_all(&outcome, &commands));
        outcome.skipped = 0;
        commands.raw_accesses = 1;
        assert!(!recorded_all(&outcome, &commands));
    }
}
