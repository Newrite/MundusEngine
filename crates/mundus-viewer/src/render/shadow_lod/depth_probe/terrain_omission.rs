//! Retain a completed stock terrain proof only while its physical inputs match.
mod snapshot;

use crate::{
    geometry::{
        MeshStream,
        shadow::{CookedMeshBounds, enable_cooked_bounds},
    },
    render::shadow_lod::{Candidates, PrepareShadowLods, prepare_paired},
    terrain::TerrainStream,
    texture::TextureStream,
};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    math::{Affine3A, DMat4, DVec3, DVec4},
    pbr::{
        LATE_SHADOW_PASS, OpaqueShadowDraw, Shadow, ShadowBatchSetKey, ShadowBinKey,
        ShadowDepthSeedDraws, ShadowDepthSeedOmissions, ShadowDepthSeedProof, ShadowDepthSeedWork,
        ShadowOverlayView, StaticMeshInstanceBuffers, StaticMeshShadowLods, TerrainDepthMember,
        per_view_shadow_pass, shared_shadow_pass, static_shadow_depth_queued,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        diagnostic::RecordDiagnostics,
        mesh::allocator::MeshAllocator,
        render_phase::{
            BinnedRenderPhase, DepthSeedReplayError, DrawOutcome, PhaseItem,
            PreparedBinnedItemKind, ViewBinnedRenderPhases,
        },
        renderer::{RenderContext, RenderDevice, ViewQuery},
        sync_world::{MainEntity, MainEntityHashMap},
        view::ExtractedView,
    },
    tasks::AsyncComputeTaskPool,
};
use bevy_wilderness::streamed::StreamedTerrainPlugin;
use mundus_world::Bounds;
use snapshot::{Collection, CollectionStatus};
use std::{
    collections::HashMap,
    mem::size_of,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const COLD_ATTEMPTS: u8 = 2;
const SETTLE: Duration = Duration::from_millis(500);
const SEED_CPU: Duration = Duration::from_millis(2);
const PREPARE_CPU: Duration = Duration::from_millis(4);
const SEED_BYTES: usize = 1 << 20;
const SEED_INDICES: u64 = 1 << 20;

#[derive(Resource, Default)]
struct Runtime {
    settled: bool,
    tiers: HashMap<AssetId<Mesh>, CookedMeshBounds>,
    stable: Option<(Anchor, Instant)>,
    attempts: u8,
    cold: Option<Cold>,
    retiring: Option<Arc<AtomicBool>>,
    revoke_capture: bool,
    reject_prefix_capture: bool,
    trace_each_frame: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Anchor {
    view: ShadowOverlayView,
    mesh_generation: u64,
}

impl Anchor {
    fn new(world: &World, mut view: ShadowOverlayView) -> Option<Self> {
        view.frame = 0;
        Some(Self {
            view,
            mesh_generation: world
                .get_resource::<MeshAllocator>()?
                .content_generation()?,
        })
    }
}

struct Cold {
    anchor: Anchor,
    frame: u32,
    issued: AtomicBool,
    invalidated: bool,
    cancelled: Arc<AtomicBool>,
    capture: Option<Arc<OnceLock<Result<Arc<SeedDepth>, ColdFailure>>>>,
    collection: Collection,
    result: Arc<OnceLock<Result<Arc<Proof>, ColdFailure>>>,
}

impl Cold {
    fn in_flight(&self) -> bool {
        match &self.capture {
            Some(capture) => self.issued.load(Ordering::Acquire) && capture.get().is_none(),
            None => self.result.get().is_none(),
        }
    }

    fn seed(&self) -> Option<&Arc<SeedDepth>> {
        self.capture.as_ref()?.get()?.as_ref().ok()
    }
}

struct SeedDepth {
    seed: Seed,
    clip: DMat4,
    pyramid: MinimumDepth,
}

#[derive(Debug)]
enum ColdFailure {
    SeedUnavailable,
    Failed(&'static str),
}

impl From<&'static str> for ColdFailure {
    fn from(reason: &'static str) -> Self {
        Self::Failed(reason)
    }
}

#[derive(Debug)]
enum SeedReplayMismatch {
    Prefix(DepthSeedReplayError),
    MissingCensus,
    CommandTotals,
    DeadlineAfterPrefix,
}

struct Seed {
    indices: u64,
    ordinals: Vec<u64>,
    members: MainEntityHashMap<TerrainDepthMember>,
}

struct Proof {
    seed: MainEntityHashMap<TerrainDepthMember>,
    groups: MainEntityHashMap<GroupReceipt>,
}

fn index_work(draw: &OpaqueShadowDraw) -> u64 {
    draw.indices.len() as u64 * draw.instances.len() as u64
}

struct GroupReceipt {
    batch_set: ShadowBatchSetKey,
    bin: ShadowBinKey,
    draw: OpaqueShadowDraw,
    poses: Weak<[Affine3A]>,
    source: CookedMeshBounds,
    effective: CookedMeshBounds,
}

impl ShadowDepthSeedProof for Proof {
    fn omitted_indices(&self, draws: &ShadowDepthSeedDraws<'_>, item: &Shadow) -> Option<u64> {
        let entity = item.main_entity();
        let group = self.groups.get(&entity)?;
        if item.batch_set_key != group.batch_set
            || item.bin_key != group.bin
            || !group.source.is_current()
            || !group.effective.is_current()
        {
            return None;
        }
        let source = draws.source(entity, &group.poses)?;
        (draws.opaque(item, source).as_ref() == Some(&group.draw)).then(|| index_work(&group.draw))
    }
}

struct Candidate {
    entity: MainEntity,
    receipt: GroupReceipt,
    poses: Arc<[Affine3A]>,
    bounds: Bounds,
}

pub(super) fn install(app: &mut App) {
    info!("enabled steady main C3 terrain omission from VFS policy");
    StreamedTerrainPlugin::enable_planar_bounds(app);
    enable_cooked_bounds(app);
    app.sub_app_mut(RenderApp)
        .insert_resource(Runtime {
            revoke_capture: std::env::var_os("MUNDUS_C3_TERRAIN_OMISSION_REVOKE").as_deref()
                == Some("1".as_ref()),
            reject_prefix_capture: std::env::var_os("MUNDUS_C3_TERRAIN_OMISSION_REJECT_PREFIX")
                .as_deref()
                == Some("1".as_ref()),
            trace_each_frame: std::env::var_os("MUNDUS_C3_TERRAIN_OMISSION_TRACE").as_deref()
                == Some("1".as_ref()),
            ..default()
        })
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            prepare
                .after(PrepareShadowLods)
                .after(prepare_paired)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Core3d,
            record_cold
                .after(per_view_shadow_pass::<LATE_SHADOW_PASS>)
                .after(shared_shadow_pass::<LATE_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
}

fn view(world: &World, (main, sun): (Entity, Entity)) -> Option<ShadowOverlayView> {
    let entity = world.resource::<StaticMeshShadowLods>().prepared_view()?;
    let view = ShadowOverlayView::current(world, entity)?;
    (super::super::owned_fourth_cascade(view.retained, main, sun)
        && !static_shadow_depth_queued(world, &view))
    .then_some(view)
}

fn depth_target(
    device: &RenderDevice,
    [width, height]: [u32; 2],
) -> Result<
    (
        bevy::render::render_resource::Texture,
        wgpu::Buffer,
        wgpu::Extent3d,
        u32,
    ),
    &'static str,
> {
    let extent = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let stride = width
        .checked_mul(4)
        .ok_or("invalid width")?
        .div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        .checked_mul(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        .ok_or("invalid row stride")?;
    let bytes = u64::from(height) * u64::from(stride);
    if bytes > 16 << 20 || bytes > device.limits().max_buffer_size {
        return Err("terrain readback exceeds its one-layer allowance");
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("private C3 terrain depth"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let staging = device.wgpu_device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("private C3 terrain readback"),
        size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    Ok((texture, staging, extent, stride))
}

fn extract(
    meshes: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    terrain: Extract<Res<TerrainStream>>,
    mut state: ResMut<Runtime>,
) {
    state.settled = meshes.settled() && textures.settled() && terrain.settled();
    state.tiers.clear();
    state.tiers.extend(meshes.cooked_shadow_bounds());
}

fn prepare(world: &mut World) {
    world.remove_resource::<ShadowDepthSeedOmissions>();
    let candidates = world.resource::<Candidates>();
    let captured = candidates.capture_frame.is_some();
    let Some((view, anchor)) = candidates
        .camera_sun
        .and_then(|owner| view(world, owner))
        .and_then(|view| Anchor::new(world, view.clone()).map(|anchor| (view, anchor)))
    else {
        world.resource_mut::<Runtime>().invalidate_cold();
        return;
    };
    let plan = world.resource_scope(|world, mut state: Mut<Runtime>| {
        state.prepare(world, view, anchor, captured)
    });
    if let Some(plan) = plan {
        world.insert_resource(plan);
    }
}

impl Runtime {
    fn invalidate_cold(&mut self) {
        self.stable = None;
        self.attempts = 0;
        if let Some(cold) = &mut self.cold {
            cold.cancelled.store(true, Ordering::Release);
            if cold.in_flight() {
                cold.invalidated = true;
            } else {
                self.retire_cold();
            }
        }
    }

    fn retire_cold(&mut self) {
        let Some(cold) = self.cold.take() else {
            return;
        };
        if cold.seed().is_some()
            || cold.result.get().is_some_and(Result::is_ok)
            || cold.collection.has_payload()
        {
            let retired = Arc::new(AtomicBool::new(false));
            self.retiring = Some(retired.clone());
            AsyncComputeTaskPool::get()
                .spawn(async move {
                    drop(cold);
                    retired.store(true, Ordering::Release);
                })
                .detach();
        }
    }

    fn miss_snapshot(&mut self, frame: u32) {
        if let Some(cold) = &mut self.cold
            && cold.result.get().is_none()
            && cold.seed().is_some()
            && cold.collection.miss() == CollectionStatus::Unavailable
        {
            self.abandon_snapshot(frame, "missing current terrain preparation");
        }
    }

    fn abandon_snapshot(&mut self, frame: u32, reason: &'static str) {
        info!(frame, reason, "C3 terrain snapshot abandoned");
        self.attempts = COLD_ATTEMPTS;
        self.retire_cold();
    }

    fn cold_for_frame(&mut self, anchor: Anchor, frame: u32, now: Instant) -> Option<&Cold> {
        if !self.settled {
            self.invalidate_cold();
            return None;
        }
        if self
            .stable
            .as_ref()
            .is_none_or(|(current, _)| current != &anchor)
        {
            self.invalidate_cold();
            self.stable = Some((anchor.clone(), now));
        }
        if let Some(cold) = &self.cold {
            let missed = cold.frame != frame && !cold.issued.load(Ordering::Acquire);
            let seed_unavailable = matches!(
                cold.capture.as_ref().and_then(|capture| capture.get()),
                Some(Err(ColdFailure::SeedUnavailable))
            );
            if (cold.invalidated && !cold.in_flight()) || missed || seed_unavailable {
                self.retire_cold();
            }
        }
        if self
            .retiring
            .as_ref()
            .is_some_and(|retired| !retired.load(Ordering::Acquire))
        {
            return None;
        }
        self.retiring = None;
        if now.duration_since(self.stable.as_ref()?.1) < SETTLE {
            return None;
        }
        if self.cold.is_none() && self.attempts < COLD_ATTEMPTS {
            self.attempts += 1;
            self.cold = Some(Cold {
                anchor: anchor.clone(),
                frame,
                issued: AtomicBool::new(false),
                invalidated: false,
                cancelled: Arc::default(),
                capture: Some(Arc::default()),
                collection: Collection::default(),
                result: Arc::default(),
            });
        }
        self.cold
            .as_ref()
            .filter(|cold| !cold.invalidated && cold.anchor == anchor)
    }

    fn prepare(
        &mut self,
        world: &World,
        view: ShadowOverlayView,
        anchor: Anchor,
        captured: bool,
    ) -> Option<ShadowDepthSeedOmissions> {
        let start = Instant::now();
        self.cold_for_frame(anchor, view.frame, start)?;
        let cold = self.cold.as_mut()?;
        let reference = match cold.result.get() {
            Some(result) => &result.as_ref().ok()?.seed,
            None => &cold.seed()?.seed.members,
        };
        let Some(mut seed) =
            phase(world, &view).and_then(|phase| read_seed(world, phase, start, PREPARE_CPU))
        else {
            self.miss_snapshot(view.frame);
            return None;
        };
        if seed.members != *reference {
            self.invalidate_cold();
            return None;
        }
        if start.elapsed() >= PREPARE_CPU {
            self.miss_snapshot(view.frame);
            return None;
        }
        let Some(result) = cold.result.get() else {
            match cold.collection.advance() {
                CollectionStatus::Pending => {
                    return Some(ShadowDepthSeedOmissions {
                        view,
                        seed: seed.ordinals,
                        work: cold.collection.observe(),
                        trace_each_frame: false,
                    });
                }
                CollectionStatus::Complete => start_classification(cold, view.frame),
                CollectionStatus::Unavailable => {
                    self.abandon_snapshot(view.frame, "missing ordinary terrain prefix");
                }
            }
            return None;
        };
        let proof = result.as_ref().ok()?.clone();
        if proof.groups.is_empty() {
            return None;
        }
        let draws = proof.groups.len();
        let prepare_us = start.elapsed().as_micros() as u64;
        if captured && self.reject_prefix_capture {
            // An outstanding ordinal forces the real phase prefix gate to
            // decline the plan while keeping every stock command intact.
            seed.ordinals.push(u64::MAX);
            info!(
                frame = view.frame,
                draws, prepare_us, "stock C3 terrain omission prefix receipt withheld"
            );
        }
        if captured || view.frame.is_multiple_of(60) {
            info!(
                frame = view.frame,
                draws, prepare_us, "prepared C3 terrain omissions"
            );
        }
        Some(ShadowDepthSeedOmissions {
            view,
            seed: seed.ordinals,
            work: ShadowDepthSeedWork::Omit {
                proof,
                revoke: captured && self.revoke_capture,
            },
            trace_each_frame: self.trace_each_frame,
        })
    }
}

fn phase<'a>(world: &'a World, view: &ShadowOverlayView) -> Option<&'a BinnedRenderPhase<Shadow>> {
    world
        .get_resource::<ViewBinnedRenderPhases<Shadow>>()?
        .get(&view.retained)
}

fn read_seed(
    world: &World,
    phase: &BinnedRenderPhase<Shadow>,
    start: Instant,
    limit: Duration,
) -> Option<Seed> {
    let mut seed = Seed {
        indices: 0,
        ordinals: Vec::new(),
        members: MainEntityHashMap::default(),
    };
    let mut ordinal = 0_u64;
    let mut invalid = false;
    phase
        .visit_prepared::<core::convert::Infallible>(world, |item, kind| {
            if kind != PreparedBinnedItemKind::Batchable || start.elapsed() >= limit {
                return Ok(false);
            }
            let current = ordinal;
            ordinal += 1;
            if let Some(bin) = phase
                .batchable_meshes
                .get(&(item.batch_set_key.clone(), item.bin_key.clone()))
                && item.batch_range().len() == bin.entities().len()
                && !bin.entities().is_empty()
                && let Some(bytes) = (bin.entities().len() + seed.members.len())
                    .checked_mul(size_of::<TerrainDepthMember>() * 3)
                && bytes <= SEED_BYTES
                && let Some(members) = bin
                    .entities()
                    .keys()
                    .map(|&entity| {
                        TerrainDepthMember::current(world, &item, entity)
                            .map(|member| (entity, member))
                    })
                    .collect::<Option<Vec<_>>>()
            {
                seed.ordinals.push(current);
                for (entity, member) in members {
                    seed.indices += u64::from(member.indices());
                    if seed.indices > SEED_INDICES || seed.members.insert(entity, member).is_some()
                    {
                        invalid = true;
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        })
        .unwrap();
    (!invalid && !seed.ordinals.is_empty() && start.elapsed() < limit).then_some(seed)
}

fn record_cold(world: &World, eye: ViewQuery<&ExtractedView>, mut ctx: RenderContext) {
    let state = world.resource::<Runtime>();
    let Some(cold) = &state.cold else { return };
    let owner = world.resource::<Candidates>().camera_sun;
    let Some(view) = owner.and_then(|owner| view(world, owner)) else {
        return;
    };
    let eye = eye.into_inner().retained_view_entity;
    if cold.invalidated
        || view.frame != cold.frame
        || eye.auxiliary_entity.is_some()
        || Some(eye.main_entity) != view.retained.auxiliary_entity
    {
        return;
    }
    if cold.issued.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(capture) = &cold.capture else { return };
    if let Err(reason) = issue_seed(
        world,
        view,
        &mut ctx,
        capture.clone(),
        cold.cancelled.clone(),
    ) {
        let message = match &reason {
            ColdFailure::SeedUnavailable => "missing current terrain phase or seed",
            ColdFailure::Failed(message) => message,
        };
        info!(
            frame = cold.frame,
            reason = message,
            "C3 terrain omission cold proof declined"
        );
        let _ = capture.set(Err(reason));
    }
}

fn capture_candidate(
    world: &World,
    draws: &ShadowDepthSeedDraws<'_>,
    item: &Shadow,
) -> Option<Candidate> {
    let state = world.get_resource::<Runtime>()?;
    let models = world.get_resource::<StaticMeshInstanceBuffers>()?;
    let entity = item.main_entity();
    let (source, poses) = models.shadow_group(entity)?;
    let draw = draws.opaque(item, source)?;
    let tier = state.tiers.get(&draw.effective_mesh)?;
    let bounds = tier.bounds()?;
    let source = state.tiers.get(&source.mesh)?;
    if !source.same_asset(tier) || !source.is_current() {
        return None;
    }
    Some(Candidate {
        entity,
        receipt: GroupReceipt {
            batch_set: item.batch_set_key.clone(),
            bin: item.bin_key.clone(),
            draw,
            poses: Arc::downgrade(&poses),
            source: source.clone(),
            effective: tier.clone(),
        },
        poses,
        bounds,
    })
}

fn issue_seed(
    world: &World,
    view: ShadowOverlayView,
    ctx: &mut RenderContext,
    result: Arc<OnceLock<Result<Arc<SeedDepth>, ColdFailure>>>,
    cancelled: Arc<AtomicBool>,
) -> Result<(), ColdFailure> {
    let start = Instant::now();
    let phase = phase(world, &view).ok_or(ColdFailure::SeedUnavailable)?;
    let seed = read_seed(world, phase, start, SEED_CPU).ok_or(ColdFailure::SeedUnavailable)?;
    // This also checks that the depth projection is unjittered.
    ShadowDepthSeedDraws::new(world, &view).ok_or(ColdFailure::SeedUnavailable)?;
    let [width, height] = view.size;
    if width != height || !width.is_power_of_two() {
        return Err(ColdFailure::Failed(
            "expected a square power-of-two physical depth layer",
        ));
    }
    let clip = DMat4::from_cols_array(
        &view
            .clip_from_world
            .map(|bits| f64::from(f32::from_bits(bits))),
    );
    if !clip.is_finite() || clip.row(3) != DVec4::W {
        return Err(ColdFailure::Failed(
            "expected a current orthographic projection",
        ));
    }
    let (target, staging, extent, stride) = depth_target(ctx.render_device(), view.size)?;
    let texture_view = target.create_view(&default());
    let diagnostic = ctx.diagnostic_recorder();
    let (replay, counts) = {
        let mut pass = ctx.begin_tracked_render_pass(wgpu::RenderPassDescriptor {
            label: Some("C3 terrain omission seed"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &texture_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..default()
        });
        let span = diagnostic
            .as_deref()
            .map(|recorder| recorder.pass_span(&mut pass, "shadow_c3_terrain_omission_seed"));
        pass.start_draw_census();
        let replay = phase.replay_depth_seed(&mut pass, world, view.view, &seed.ordinals, || {
            start.elapsed() < SEED_CPU
        });
        let counts = pass.end_draw_census();
        if let Some(span) = span {
            span.end(&mut pass);
        }
        (replay, counts)
    };
    let expected_draws = seed.ordinals.len() as u64;
    let capture_us = start.elapsed().as_micros() as u64;
    let mismatch = match (replay, &counts) {
        (Err(error), _) => Some(SeedReplayMismatch::Prefix(error)),
        (Ok(()), None) => Some(SeedReplayMismatch::MissingCensus),
        (Ok(()), Some(counts))
            if counts.draws != expected_draws
                || counts.direct_draws != expected_draws
                || counts.raw_accesses != 0 =>
        {
            Some(SeedReplayMismatch::CommandTotals)
        }
        (Ok(()), Some(_)) if start.elapsed() >= SEED_CPU => {
            Some(SeedReplayMismatch::DeadlineAfterPrefix)
        }
        _ => None,
    };
    if let Some(mismatch) = mismatch {
        info!(
            frame = view.frame,
            expected_draws,
            actual_draws = ?counts.as_ref().map(|counts| counts.draws),
            direct_draws = ?counts.as_ref().map(|counts| counts.direct_draws),
            raw_accesses = ?counts.as_ref().map(|counts| counts.raw_accesses),
            last_required = ?seed.ordinals.last(),
            first_mismatch = ?mismatch,
            capture_us,
            "C3 terrain seed replay declined"
        );
        let reason = match mismatch {
            SeedReplayMismatch::Prefix(DepthSeedReplayError::DrawStatus {
                outcome: DrawOutcome::Skipped,
                ..
            }) => ColdFailure::SeedUnavailable,
            _ => ColdFailure::Failed("terrain seed replay did not prove its command prefix"),
        };
        // Even a rejected pass may have encoded depth commands. Keep its
        // ticket pending until the submitted texture is safe to retire.
        ctx.command_encoder().on_submitted_work_done(move || {
            drop(target);
            let _ = result.set(Err(reason));
        });
        return Ok(());
    }
    let encoder = ctx.command_encoder();
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::DepthOnly,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(height),
            },
        },
        extent,
    );
    let mapped = staging.clone();
    let frame = view.frame;
    info!(
        frame,
        draws = seed.ordinals.len(),
        seed_indices = seed.indices,
        capture_us = start.elapsed().as_micros() as u64,
        "recorded stock C3 terrain omission seed"
    );
    encoder.map_buffer_on_submit(&staging, wgpu::MapMode::Read, .., move |status| {
        if status.is_err() {
            let _ = result.set(Err(ColdFailure::Failed("terrain seed readback failed")));
            return;
        }
        AsyncComputeTaskPool::get()
            .spawn(async move {
                let worker = Instant::now();
                if cancelled.load(Ordering::Acquire) {
                    mapped.unmap();
                    let _ =
                        result.set(Err(ColdFailure::Failed("terrain seed epoch was cancelled")));
                    return;
                }
                let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
                    mapped.unmap();
                    let _ = result.set(Err(ColdFailure::Failed("terrain seed map unavailable")));
                    return;
                };
                let depth = bytes
                    .chunks_exact(stride as usize)
                    .flat_map(|row| {
                        row[..width as usize * 4]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .copied()
                            .map(f32::from_le_bytes)
                    })
                    .collect::<Vec<_>>();
                drop(bytes);
                mapped.unmap();
                drop(mapped);
                let readback_decode_us = worker.elapsed().as_micros() as u64;
                let output = MinimumDepth::new(width as usize, depth)
                    .map(|pyramid| {
                        Arc::new(SeedDepth {
                            seed,
                            clip,
                            pyramid,
                        })
                    })
                    .ok_or(ColdFailure::Failed("invalid terrain seed D32"));
                info!(
                    frame,
                    readback_decode_us,
                    worker_us = worker.elapsed().as_micros() as u64,
                    "prepared current C3 terrain omission seed"
                );
                let _ = result.set(output);
            })
            .detach();
    });
    Ok(())
}

fn start_classification(cold: &mut Cold, frame: u32) {
    let Some(depth) = cold.seed().cloned() else {
        return;
    };
    cold.capture = None;
    let seed_frame = cold.frame;
    let batches = std::mem::take(&mut cold.collection).finish(seed_frame, frame);
    let cancelled = cold.cancelled.clone();
    let result = cold.result.clone();
    AsyncComputeTaskPool::get()
        .spawn(async move {
            let worker = Instant::now();
            let output = complete_proof(&depth, batches, &cancelled);
            drop(depth);
            if let Ok(proof) = &output {
                let indices: u64 = proof
                    .groups
                    .values()
                    .map(|candidate| index_work(&candidate.draw))
                    .sum();
                info!(
                    frame = seed_frame,
                    input_frame = frame,
                    draws = proof.groups.len(),
                    indices,
                    worker_us = worker.elapsed().as_micros() as u64,
                    "completed stock C3 terrain omission proof"
                );
            }
            let _ = result.set(output.map(Arc::new).map_err(ColdFailure::Failed));
        })
        .detach();
}

fn complete_proof(
    depth: &SeedDepth,
    batches: Vec<Vec<Candidate>>,
    cancelled: &AtomicBool,
) -> Result<Proof, &'static str> {
    let mut groups = MainEntityHashMap::default();
    for batch in batches {
        if cancelled.load(Ordering::Acquire) {
            return Err("terrain proof epoch was cancelled");
        }
        for candidate in batch {
            if candidate.receipt.source.is_current()
                && candidate.receipt.effective.is_current()
                && candidate.poses.iter().all(|pose| {
                    let Some((rect, closest)) =
                        project(*pose, candidate.bounds, depth.clip, depth.pyramid.size)
                    else {
                        return false;
                    };
                    depth.pyramid.minimum(rect) > closest
                })
            {
                // A changed phase can reorder groups between slices. Each
                // captured proof is independent and rechecked at application.
                groups.insert(candidate.entity, candidate.receipt);
            }
        }
    }
    Ok(Proof {
        seed: depth.seed.members.clone(),
        groups,
    })
}

struct MinimumDepth {
    size: usize,
    mips: Vec<Vec<f32>>,
}

impl MinimumDepth {
    fn new(size: usize, depth: Vec<f32>) -> Option<Self> {
        if !size.is_power_of_two()
            || depth.len() != size.checked_mul(size)?
            || depth.iter().any(|value| !(0. ..=1.).contains(value))
            || depth.iter().all(|value| *value == 0.)
        {
            return None;
        }
        let mut mips = vec![depth];
        let mut width = size;
        while width > 1 {
            let last = mips.last()?;
            let half = width / 2;
            let mut level = Vec::with_capacity(half * half);
            for row in last.chunks_exact(width * 2) {
                for x in (0..width).step_by(2) {
                    level.push(
                        row[x]
                            .min(row[x + 1])
                            .min(row[x + width])
                            .min(row[x + width + 1]),
                    );
                }
            }
            mips.push(level);
            width = half;
        }
        Some(Self { size, mips })
    }

    fn minimum(&self, [x0, y0, x1, y1]: [usize; 4]) -> f64 {
        let power = (x1 - x0 + 1).max(y1 - y0 + 1).ilog2();
        let width = self.size >> power;
        let mip = &self.mips[power as usize];
        let mut minimum = 1_f32;
        for y in (y0 >> power)..=(y1 >> power) {
            for x in (x0 >> power)..=(x1 >> power) {
                minimum = minimum.min(mip[y * width + x]);
            }
        }
        f64::from(minimum)
    }
}

fn project(pose: Affine3A, bounds: Bounds, clip: DMat4, size: usize) -> Option<([usize; 4], f64)> {
    let min = DVec3::from_array(bounds.min.map(f64::from));
    let max = DVec3::from_array(bounds.max.map(f64::from));
    let center = (min + max) * 0.5;
    let radius = (max - min) * 0.5;
    let axes = [
        pose.matrix3.x_axis.as_dvec3(),
        pose.matrix3.y_axis.as_dvec3(),
        pose.matrix3.z_axis.as_dvec3(),
    ];
    let t = pose.translation.as_dvec3();
    let world_center = t + axes[0] * center.x + axes[1] * center.y + axes[2] * center.z;
    let world_radius =
        axes[0].abs() * radius.x + axes[1].abs() * radius.y + axes[2].abs() * radius.z;
    let magnitude = center.abs() + radius;
    let epsilon = 32. * f64::from(f32::EPSILON);
    let world_error = epsilon
        * (t.abs()
            + axes[0].abs() * magnitude.x
            + axes[1].abs() * magnitude.y
            + axes[2].abs() * magnitude.z
            + DVec3::ONE);

    let [x, y, z] = [0, 1, 2].map(|i| {
        let clip_row = clip.row(i);
        let row = clip_row.truncate();
        let point = row.dot(world_center) + clip_row.w;
        let span = row.dot(axes[0]).abs() * radius.x
            + row.dot(axes[1]).abs() * radius.y
            + row.dot(axes[2]).abs() * radius.z;
        let error = row.abs().dot(world_error)
            + epsilon
                * (row
                    .abs()
                    .dot(world_center.abs() + world_radius + world_error)
                    + clip_row.w.abs()
                    + 1.);
        [point - span - error, point + span + error]
    });
    if !x.into_iter().chain(y).chain(z).all(f64::is_finite)
        || x[0] > 1.
        || x[1] < -1.
        || y[0] > 1.
        || y[1] < -1.
    {
        return None;
    }
    let half = size as f64 * 0.5;
    let pixel = |value: f64| value.clamp(0., size as f64 - 1.) as usize;
    let rect = [
        pixel(((x[0] + 1.) * half - 1.).floor()),
        pixel(((1. - y[1]) * half - 1.).floor()),
        pixel(((x[1] + 1.) * half + 1.).ceil()),
        pixel(((1. - y[0]) * half + 1.).ceil()),
    ];
    Some((rect, z[1].clamp(0., 1.)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::math::Vec3;

    fn anchor() -> Anchor {
        use bevy::render::{render_resource::TextureId, view::RetainedViewEntity};

        let entity = Entity::PLACEHOLDER;
        Anchor {
            view: ShadowOverlayView {
                view: entity,
                retained: RetainedViewEntity::new(entity.into(), Some(entity.into()), 3),
                frame: 0,
                stock_texture: TextureId::new(),
                layer: 3,
                light_index: 0,
                size: [2048; 2],
                clip_from_world: [0; 16],
                depth_bias: 0,
                normal_bias: 0,
            },
            mesh_generation: 0,
        }
    }

    #[test]
    fn missed_render_and_unready_seed_get_only_one_retry_per_stable_epoch() {
        let mut state = Runtime {
            settled: true,
            ..default()
        };
        let anchor = anchor();
        let now = Instant::now();
        assert!(state.cold_for_frame(anchor.clone(), 1, now).is_none());

        let ready = now + SETTLE;
        assert_eq!(
            state
                .cold_for_frame(anchor.clone(), 2, ready)
                .unwrap()
                .frame,
            2
        );
        let retry = state.cold_for_frame(anchor.clone(), 3, ready).unwrap();
        assert_eq!(retry.frame, 3);
        retry.issued.store(true, Ordering::Release);
        assert!(
            retry
                .capture
                .as_ref()
                .unwrap()
                .set(Err(ColdFailure::SeedUnavailable))
                .is_ok()
        );
        assert!(state.cold_for_frame(anchor, 4, ready).is_none());
        assert_eq!(state.attempts, COLD_ATTEMPTS);
        assert!(state.cold.is_none());
    }

    #[test]
    fn same_anchor_settle_transition_waits_for_invalidated_work_to_drain() {
        let mut state = Runtime {
            settled: true,
            ..default()
        };
        let anchor = anchor();
        let now = Instant::now();
        assert!(state.cold_for_frame(anchor.clone(), 1, now).is_none());
        let first = state
            .cold_for_frame(anchor.clone(), 2, now + SETTLE)
            .unwrap();
        first.issued.store(true, Ordering::Release);
        let stale = first.capture.as_ref().unwrap().clone();

        state.settled = false;
        assert!(
            state
                .cold_for_frame(anchor.clone(), 3, now + SETTLE)
                .is_none()
        );
        state.settled = true;
        assert!(
            state
                .cold_for_frame(anchor.clone(), 4, now + SETTLE)
                .is_none()
        );
        assert!(
            state
                .cold_for_frame(anchor.clone(), 5, now + SETTLE * 2)
                .is_none()
        );
        assert!(
            stale
                .set(Err(ColdFailure::Failed("test seed drained")))
                .is_ok()
        );
        let fresh = state.cold_for_frame(anchor, 6, now + SETTLE * 2).unwrap();
        assert_eq!(fresh.frame, 6);
        assert!(!Arc::ptr_eq(fresh.capture.as_ref().unwrap(), &stale));
        assert_eq!(state.attempts, 1);
    }

    #[test]
    fn missing_prepare_retires_a_retained_seed_and_snapshot() {
        AsyncComputeTaskPool::get_or_init(bevy::tasks::TaskPool::new);
        let mut state = Runtime {
            settled: true,
            ..default()
        };
        let anchor = anchor();
        let now = Instant::now();
        assert!(
            state
                .cold_for_frame(anchor.clone(), 1, now - SETTLE)
                .is_none()
        );
        let cold = state.cold_for_frame(anchor.clone(), 2, now).unwrap();
        cold.issued.store(true, Ordering::Release);
        assert!(
            cold.capture
                .as_ref()
                .unwrap()
                .set(Ok(Arc::new(SeedDepth {
                    seed: Seed {
                        indices: 3,
                        ordinals: vec![0],
                        members: MainEntityHashMap::default(),
                    },
                    clip: DMat4::IDENTITY,
                    pyramid: MinimumDepth::new(1, vec![0.5]).unwrap(),
                })))
                .is_ok()
        );
        let _ = state.cold.as_mut().unwrap().collection.observe();
        let world = World::new();
        let mut view = anchor.view.clone();
        view.frame = 3;
        assert!(
            state
                .prepare(&world, view.clone(), anchor.clone(), false)
                .is_none()
        );
        assert!(state.cold.as_ref().unwrap().seed().is_some());
        view.frame = 4;
        assert!(state.prepare(&world, view, anchor, false).is_none());
        assert!(state.cold.is_none());
        assert!(state.retiring.is_some());
        assert_eq!(state.attempts, COLD_ATTEMPTS);
    }

    #[test]
    fn minimum_includes_holes_and_projected_nearest_depth() {
        let bounds = Bounds {
            min: [0.; 3],
            max: [0.01; 3],
        };
        let behind = Affine3A::from_translation(Vec3::new(0., 0., 0.2));
        let front = Affine3A::from_translation(Vec3::new(0., 0., 0.95));
        let expected =
            [behind, front].map(|pose| project(pose, bounds, DMat4::IDENTITY, 8).unwrap());
        let mut data = vec![0.8; 64];
        let solid = MinimumDepth::new(8, data.clone()).unwrap();
        assert!(solid.minimum(expected[0].0) > expected[0].1);
        assert!(solid.minimum(expected[1].0) <= expected[1].1);
        data[4 * 8 + 4] = 0.;
        let hole = MinimumDepth::new(8, data).unwrap();
        assert_eq!(hole.minimum(expected[0].0), 0.);
    }
}
