//! Private selected writer from an actual stock observation to the primary queue offer.

use super::super::{ArenaError, ArenaLimits, TileGrid};
use super::*;
use crate::{
    config::SelectedOpaqueC3,
    render::shadow_lod::{
        PrepareShadowLods,
        tile_arena::{CasterArenaUpload, build_selected_caster_upload},
        tile_payload::ShadowPageSource,
        tile_selected::{SelectedOpaqueCohort, SelectedOpaqueWriter},
    },
    stream::{CookedShadowLease, CookedShadowPages},
};
use bevy::{
    math::Affine3A,
    pbr::{StaticShadowViewOffer, WarmOpaqueShadowDraw},
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use std::sync::{
    Weak,
    atomic::{AtomicBool, Ordering},
};

pub(in super::super) fn install_selected(render: &mut SubApp, target: SelectedOpaqueC3) {
    let skip_warmup = target.skip_warmup;
    render.insert_resource(Selected::new(target));
    if skip_warmup {
        return;
    }
    render
        .add_systems(ExtractSchedule, extract.after(super::super::extract))
        .add_systems(
            Render,
            observe
                .after(PrepareShadowLods)
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

struct DrawAddress {
    ordinal: usize,
    offsets: Arc<[usize]>,
    poses: Weak<[Affine3A]>,
}

struct PageAddress {
    root: Entity,
    lease: Weak<CookedShadowLease>,
    bytes: u64,
    draws: Vec<DrawAddress>,
}

struct Target {
    page: PlacementPageId,
    draw: usize,
    offsets: Arc<[usize]>,
    main: MainEntity,
    render: Entity,
    poses: Weak<[Affine3A]>,
    layers: RenderLayers,
}

#[derive(Resource)]
pub(super) struct Selected {
    config: SelectedOpaqueC3,
    hash: Option<blake3::Hash>,
    pages: Vec<PlacementPageId>,
    addresses: BTreeMap<PlacementPageId, PageAddress>,
    targets: Vec<Target>,
    warm: VecDeque<WarmOpaqueShadowDraw>,
    preparing: Vec<SelectedOpaqueWriter>,
    prepared_bytes: u64,
    writer: Option<Arc<SelectedOpaqueCohort>>,
    job: Option<(Arc<AtomicBool>, Task<Result<CasterArenaUpload, ArenaError>>)>,
    rays: Option<[u32; 3]>,
    valid_submission: Option<u64>,
    previous: Option<ShadowOverlayView>,
    reset: bool,
    offered: Option<Entity>,
    admitted: u32,
    admitted_view: Option<Entity>,
    audited: Option<bool>,
    last: Option<Result<(), &'static str>>,
}

impl Selected {
    fn new(config: SelectedOpaqueC3) -> Self {
        let hash = config
            .ordered_pose_hash
            .as_ref()
            .map(|h| blake3::Hash::from_hex(h).expect("validated writer digest"));
        let pages = config
            .page
            .into_iter()
            .chain(config.pages.iter().copied())
            .collect();
        Self {
            config,
            hash,
            pages,
            addresses: BTreeMap::new(),
            targets: Vec::new(),
            warm: VecDeque::new(),
            preparing: Vec::new(),
            prepared_bytes: 0,
            writer: None,
            job: None,
            rays: None,
            valid_submission: None,
            previous: None,
            reset: false,
            offered: None,
            admitted: 0,
            admitted_view: None,
            audited: None,
            last: None,
        }
    }

    fn may_offer(&self) -> bool {
        self.config.offer
            && self
                .config
                .revoke_after
                .is_none_or(|limit| self.admitted < limit.get())
    }

    fn mark_accepted(&mut self, views: &[Entity]) -> bool {
        self.admitted_view = self.offered.filter(|view| views.contains(view));
        if self.admitted_view.is_none() {
            return false;
        }
        self.admitted = self.admitted.saturating_add(1);
        true
    }

    fn retire(&mut self, upload: &mut Upload) {
        if let Some((cancel, _)) = self.job.take() {
            cancel.store(true, Ordering::Release);
        }
        self.warm.clear();
        self.preparing.clear();
        self.prepared_bytes = 0;
        self.writer = None;
        self.valid_submission = None;
        self.targets.clear();
        self.audited = None;
        self.previous = None;
        self.rays = None;
        self.reset = false;
        upload.retire();
    }

    /// Build the inverse packed member index once per current page lease.
    fn refresh_address(
        &mut self,
        pages: &CookedShadowPages,
        id: PlacementPageId,
        limit: u64,
    ) -> Option<bool> {
        let page = pages.ready_page(id)?;
        let lease = page.lease();
        if self.addresses.get(&id).is_some_and(|a| {
            a.root == page.root()
                && a.lease.ptr_eq(&lease)
                && a.draws.iter().all(|draw| {
                    page.certified_draw(draw.ordinal)
                        .and_then(|c| c.writer.instances.as_ref())
                        .is_some_and(|p| p.ptr_eq(&draw.poses))
                })
        }) {
            return (!self.addresses[&id].draws.is_empty()).then_some(false);
        }
        let mut bytes = self
            .addresses
            .iter()
            .filter(|(page, _)| **page != id)
            .try_fold(0u64, |sum, (_, address)| sum.checked_add(address.bytes))?;
        let previous = bytes;
        let mut candidates = BTreeMap::new();
        let meshes = &pages.placements().source().1.meshes;
        for ordinal in 0..page.certified_draw_count()? {
            let certified = page.certified_draw(ordinal)?;
            let writer = certified.writer;
            if writer.members < 2
                || meshes.get(writer.slot)?.id != self.config.mesh
                || !matches!(writer.alpha, BaseAlpha::Opaque {})
            {
                continue;
            }
            let poses = writer.instances.as_ref()?.upgrade()?;
            if let Some(hash) = self.hash {
                let mut digest = blake3::Hasher::new();
                for pose in poses.iter() {
                    for value in pose.to_cols_array() {
                        digest.update(&value.to_bits().to_le_bytes());
                    }
                }
                if digest.finalize() != hash {
                    continue;
                }
            }
            bytes = bytes
                .checked_add(
                    (size_of::<DrawAddress>()
                        + size_of::<Target>()
                        + size_of::<WarmOpaqueShadowDraw>()) as u64,
                )?
                .checked_add(u64::from(writer.members).checked_mul(size_of::<usize>() as u64)?)?;
            if bytes > limit {
                return None;
            }
            if candidates
                .insert(
                    certified.entity,
                    (ordinal, Vec::new(), Arc::downgrade(&poses)),
                )
                .is_some()
            {
                return None;
            }
        }
        if candidates.is_empty() || self.hash.is_some() && candidates.len() != 1 {
            self.addresses.insert(
                id,
                PageAddress {
                    root: page.root(),
                    lease,
                    bytes: 0,
                    draws: Vec::new(),
                },
            );
            return None;
        }
        let mut offset = 0;
        while let Some(member) = page.member(offset) {
            if let Some((_, offsets, _)) = candidates.get_mut(&member.entity) {
                offsets.push(offset);
            }
            offset += 1;
        }
        let mut draws: Vec<_> = candidates
            .into_values()
            .map(|(ordinal, offsets, poses)| DrawAddress {
                ordinal,
                offsets: Arc::from(offsets),
                poses,
            })
            .collect();
        draws.sort_unstable_by_key(|r| r.ordinal);
        self.addresses.insert(
            id,
            PageAddress {
                root: page.root(),
                lease,
                bytes: bytes - previous,
                draws,
            },
        );
        Some(true)
    }
}

fn extract(
    main: Res<MainWorld>,
    mut state: ResMut<Selected>,
    mut upload: ResMut<Upload>,
    queue: Res<RenderQueue>,
    device: Res<RenderDevice>,
) {
    if state.reset {
        upload.admission.retry_bytes = None;
    }
    if std::mem::take(&mut upload.reset_selected) || state.reset {
        state.retire(&mut upload);
    }
    state.valid_submission = None;
    let Some(scene) = upload.wanted.clone() else {
        state.retire(&mut upload);
        return;
    };
    let check = (|| {
        let eye = upload.eye?;
        let rays = upload.current_rays?;
        let stream = main.get_resource::<Stream>()?;
        let pages = stream.cooked_shadow_pages(
            &scene.placements.space().id,
            scene.room,
            &scene.placements,
            eye,
        )?;
        if !authority::root_current(main.get_entity(scene.room).ok()?, None) {
            return None;
        }
        let layers = stream.layers(&scene.placements.space().id);
        let geometry = main.get_resource::<MeshStream>()?;
        let materials = main.get_resource::<Assets<StandardMaterial>>()?;
        let mut targets = std::mem::take(&mut state.targets);
        targets.clear();
        let policy = upload.settings.raster?.receiver?;
        let slice = Duration::from_micros(u64::from(policy.prepare_budget_us.get()));
        let since = Instant::now();
        for pi in 0..state.pages.len() {
            let id = state.pages[pi];
            if state.refresh_address(&pages, id, u64::from(upload.settings.packet_bytes.get()))? {
                if state.writer.is_some()
                    || !state.warm.is_empty()
                    || !state.preparing.is_empty()
                    || since.elapsed() >= slice
                {
                    return None;
                }
            }
            let address = state.addresses.get(&id)?;
            let page = pages.ready_page(id)?;
            if !authority::root_current(main.get_entity(page.root()).ok()?, Some(scene.room)) {
                return None;
            }
            for entry in &address.draws {
                let ordinal = &entry.ordinal;
                let offsets = &entry.offsets;
                let certified = page.certified_draw(*ordinal)?;
                let entity = main.get_entity(certified.entity).ok()?;
                if entity.contains::<NoFrustumCulling>() {
                    return None;
                }
                let recipe = certified.writer;
                let poses = recipe.instances.clone()?;
                let writer = Writer {
                    page: id,
                    draw: *ordinal,
                    parent: page.root(),
                    material: certified.material,
                    slot: recipe.slot,
                    render: authority::phase_render_entity(entity),
                    pose: recipe.pose,
                    instances: Some(poses.clone()),
                    group_bounds: recipe.group_bounds,
                };
                writer
                    .validate(entity, &layers, certified.mesh, |mesh| {
                        authority::authored_mesh(geometry, recipe.slot, mesh)
                    })
                    .ok()?;
                authority::validate_material(
                    CasterAlpha::Opaque,
                    materials.get(certified.material),
                    |_| None,
                    |_, _| false,
                )
                .ok()?;
                let pair = (MainEntity::from(certified.entity), writer.render);
                if let Some(set) = &state.writer {
                    let active = set.writers.get(targets.len())?;
                    let observed = active.stock().observed_draw();
                    if !Arc::ptr_eq(active.placements(), &scene.placements)
                        || active.address() != (id, page.root(), *ordinal)
                        || !active.assets_current()
                        || active.covered_pair() != pair
                        || !active.stock().matches_pose_owner(&poses)
                        || Some(observed.mesh) != certified.mesh
                        || observed.material != certified.material
                        || state.rays != Some(rays)
                    {
                        return None;
                    }
                }
                targets.push(Target {
                    page: id,
                    draw: *ordinal,
                    offsets: offsets.clone(),
                    main: pair.0,
                    render: pair.1,
                    poses,
                    layers: layers.clone(),
                });
            }
        }
        if targets.is_empty()
            || state
                .writer
                .as_ref()
                .is_some_and(|set| set.writers.len() != targets.len())
        {
            return None;
        }
        state.targets = targets;
        let settings = upload.settings;
        let limit = state
            .addresses
            .values()
            .try_fold(u64::from(settings.packet_bytes.get()), |remaining, page| {
                remaining.checked_sub(page.bytes)
            })?;
        while let Some(stock) = state.warm.pop_front() {
            let target = state.targets.get(state.preparing.len())?;
            let writer = SelectedOpaqueWriter::capture(
                &pages,
                target.page,
                target.draw,
                &target.offsets,
                stock,
                geometry,
                limit,
            )?;
            if state
                .config
                .effective_level
                .is_some_and(|level| writer.page().level != level)
            {
                return None;
            }
            state.prepared_bytes = state.prepared_bytes.checked_add(writer.bytes()?)?;
            if state.prepared_bytes > limit {
                return None;
            }
            state.preparing.push(writer);
            if since.elapsed() >= slice {
                break;
            }
        }
        if upload.admission.retry_bytes.is_none()
            && !state.preparing.is_empty()
            && state.preparing.len() == state.targets.len()
        {
            let active = Arc::new(SelectedOpaqueCohort::new(
                std::mem::take(&mut state.preparing),
                limit,
            )?);
            state.rays = Some(rays);
            state.writer = Some(active.clone());
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = cancel.clone();
            let task = IoTaskPool::get().spawn(async move {
                let source = ShadowPageSource::from_pages(active.placements().clone())?;
                let grid = TileGrid::new(
                    rays.map(f32::from_bits).map(f64::from),
                    settings.texel_meters,
                    128,
                    u64::from(settings.tile_links.get()),
                )
                .map_err(|_| ArenaError::Capacity)?;
                build_selected_caster_upload(
                    &source,
                    active,
                    Arc::new(grid),
                    3,
                    ArenaLimits {
                        body_bytes: u64::from(settings.gpu_bytes.get()),
                        packet_bytes: limit,
                        tile_links: u64::from(settings.tile_links.get()),
                    },
                    &worker_cancel,
                )
            });
            state.job = Some((cancel, task));
        }
        Some(())
    })();
    if check.is_none() {
        upload.admission.retry_bytes = None;
        state.retire(&mut upload);
        return;
    }
    state.valid_submission = Some(upload.submission);
    if upload.retiring.is_some() {
        return;
    }
    if let Some((_, task)) = &mut state.job
        && let Some(result) = block_on(poll_once(task))
    {
        state.job = None;
        match result {
            Ok(plan) => {
                info!(pages=?state.pages,draws=state.targets.len(),poses=plan.pose_count,body=plan.body_bytes,
                    "selected opaque C3 upload prepared");
                if upload.admit_arena(&device, &queue, plan) {
                    upload.projected_rays = state.rays;
                }
            }
            Err(error) => warn!(?error, "selected opaque C3 upload rejected"),
        }
    }
}

fn current_view(
    world: &mut World,
    upload: &Upload,
    target: &Target,
) -> Option<(Entity, ShadowOverlayView)> {
    let camera = super::camera(world, upload.eye?)?;
    Some((
        camera,
        super::c3(world, camera, upload.sun?, &target.layers)?,
    ))
}

fn observe(world: &mut World) {
    world.resource_scope(|world, mut mode: Mut<Selected>| {
        world.resource_scope(|world, upload: Mut<Upload>| observe_view(world, &mut mode, &upload));
    });
}

fn observe_view(world: &mut World, mode: &mut Selected, upload: &Upload) {
    let Some(first) = mode.targets.first() else {
        return;
    };
    let Some((_, view)) = current_view(world, upload, first) else {
        return;
    };
    if let Some(cohort) = &mode.writer {
        let admitted = mode.admitted_view.is_some();
        if mode.audited != Some(admitted)
            && let Some(phase) = world.get_resource::<bevy::render::render_phase::ViewBinnedRenderPhases<bevy::pbr::Shadow>>()
                .and_then(|phases| phases.get(&view.retained)) {
            let mut present_count = 0;
            for writer in &cohort.writers {
                let draw = writer.stock().observed_draw();
                let bin = bevy::pbr::ShadowBinKey { asset_id: draw.mesh.untyped() };
                let present = phase.queued_batch(draw.entity)
                    .and_then(|batch| phase.unbatchable_meshes.get(&(batch.clone(), bin)))
                    .is_some_and(|group| group.entities.get(&draw.entity) == Some(&draw.render_entity));
                present_count += usize::from(present);
                if cohort.writers.len() == 1 {
                    info!(frame=view.frame, submission=upload.submission, admitted, present, page=?writer.address().0,
                          draw=writer.address().2, members=draw.instances.len(), indices=draw.indices.len(),
                          "selected opaque C3 prepared stock bin");
                }
            }
            if cohort.writers.len() > 1 {
                info!(frame=view.frame, submission=upload.submission, admitted, present_count, writers=cohort.writers.len(),
                      "selected opaque C3 prepared stock cohort");
            }
            mode.audited = Some(admitted);
        }
        return;
    }
    if mode.reset {
        return;
    }
    let stable = mode.previous.as_ref().is_some_and(|last| {
        ShadowOverlayView {
            frame: view.frame,
            ..last.clone()
        } == view
    });
    if !stable
        || mode
            .config
            .clip_from_world_bits
            .is_some_and(|clip| clip != view.clip_from_world)
    {
        mode.preparing.clear();
        mode.prepared_bytes = 0;
        mode.warm.clear();
        mode.previous = Some(view);
        return;
    }
    let started = Instant::now();
    let Some(policy) = upload.settings.raster.and_then(|r| r.receiver) else {
        return;
    };
    let budget = Duration::from_micros(u64::from(policy.prepare_budget_us.get()));
    while let Some(target) = mode.targets.get(mode.preparing.len() + mode.warm.len()) {
        let Some(warm) = WarmOpaqueShadowDraw::capture_entity(
            world,
            &view,
            target.main,
            target.render,
            target.poses.clone(),
        ) else {
            break;
        };
        if mode.targets.len() == 1 {
            let draw = warm.observed_draw();
            info!(frame=view.frame, main=draw.entity.id().to_bits(), render=draw.render_entity.to_bits(), instances=draw.instances.len(),
                  indices=draw.indices.len(), source=?draw.mesh, effective=?draw.effective_mesh, "selected opaque C3 stock item observed");
        }
        mode.warm.push_back(warm);
        if started.elapsed() >= budget {
            break;
        }
    }
    mode.previous = Some(view);
}

pub(super) fn offer(
    world: &mut World,
    started: Instant,
) -> Result<StaticShadowViewOffer, &'static str> {
    world.resource_scope(|world, mut state: Mut<Selected>| {
        state.offered = None;
        let result = world.resource_scope(|world, mut upload: Mut<Upload>| {
            world.resource_scope(|world, mut early: Mut<Early>| {
                seed(world, &mut state, &mut upload, &mut early, started)
            })
        });
        let status = result.as_ref().map(|_| ()).map_err(|reason| *reason);
        if state.last != Some(status) {
            info!(?status, "selected opaque C3 prequeue");
            state.last = Some(status);
        }
        result
    })
}

fn seed(
    world: &mut World,
    state: &mut Selected,
    upload: &mut Upload,
    early: &mut Early,
    started: Instant,
) -> Result<StaticShadowViewOffer, &'static str> {
    if state.valid_submission != Some(upload.submission) {
        return Err("current packed writer is unavailable");
    }
    let target = state.targets.first().ok_or("target is unavailable")?;
    let (camera, view) =
        current_view(world, upload, target).ok_or("physical primary C3 is unavailable")?;
    let writer = state
        .writer
        .as_ref()
        .ok_or("waiting for an observed stock item")?;
    if writer
        .writers
        .iter()
        .any(|w| w.stock().current(world, &view).is_none())
    {
        state.reset = true;
        return Err("stock rows, selection or view changed");
    }
    if !state.may_offer() {
        return Err("selected proof is holding stock");
    }
    if upload.current_rays.is_none() || upload.current_rays != upload.projected_rays {
        return Err("private raster sun is pending");
    }
    if !world
        .resource::<RenderDevice>()
        .features()
        .contains(wgpu::Features::DEPTH_CLIP_CONTROL)
    {
        return Err("hardware directional unclipped depth is unavailable");
    }
    let settings = upload.settings;
    let submission = upload.submission;
    let rays = upload.projected_rays.ok_or("sun is unavailable")?;
    let arena = upload
        .resident
        .as_ref()
        .ok_or("selected GPU arena is pending")?;
    let producer = upload
        .producer
        .as_mut()
        .ok_or("selected atlas producer is pending")?;
    let policy = early.policy;
    let bytes = arena
        .body_bytes
        .saturating_add(producer.reserved_bytes())
        .saturating_add(early_receiver_buffer_bytes(policy.table_bytes.get()));
    if bytes > u64::from(settings.gpu_bytes.get()) {
        return Err("selected GPU grant is insufficient");
    }
    let grid = arena
        .payloads
        .coverage()
        .grid()
        .ok_or("selected light grid is missing")?;
    let clip = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
    let (footprint, inverse) = grid
        .stock_layer_footprint(clip, view.size, writer.pages.bounds)
        .ok_or("selected C3 texel lattice differs")?;
    let tiles = u32::try_from(footprint.tiles().count())
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or("empty or oversized selected footprint")?;
    let (revision, atlas) = producer.identity();
    let (depth, table) = producer
        .selected_receiver(
            arena,
            writer,
            &footprint,
            submission,
            policy.table_bytes.get() as usize,
        )
        .ok_or("selected atlas has uncovered or unpublished tiles")?;
    let pipeline = early
        .pipeline
        .as_ref()
        .ok_or("selected resolve pipeline is missing")?;
    let resolve = early.resolve[0]
        .as_mut()
        .ok_or("selected primary resolve buffer is missing")?;
    let inputs = resolve.bind(world, pipeline, atlas, &depth, table, inverse, view.size);
    if started.elapsed() > Duration::from_micros(u64::from(policy.prepare_budget_us.get())) {
        return Err("selected resolve exceeded its CPU grant");
    }
    state.offered = Some(view.view);
    let generation = StaticShadowDepthGeneration {
        revision: NonZeroU64::new(revision).ok_or("invalid selected atlas revision")?,
        atlas,
        rays,
    };
    Ok(StaticShadowViewOffer {
        camera,
        generation,
        seed: StaticShadowSeed {
            view,
            covered: writer.covered.clone(),
            pipeline: pipeline.clone(),
            inputs,
            tiles,
        },
    })
}

pub(super) fn record_admission(world: &mut World, views: &[Entity]) {
    let Some(mut state) = world.get_resource_mut::<Selected>() else {
        return;
    };
    if state.mark_accepted(views) {
        if state.admitted == 1 {
            let writer = state.writer.as_ref().expect("offered writer");
            if writer.writers.len() == 1 {
                let member = &writer.writers[0];
                let d = member.stock().observed_draw();
                info!(page=?member.address().0,draw=member.address().2,source=?d.mesh,effective=?d.effective_mesh,
                    main=d.entity.id().to_bits(),render=d.render_entity.to_bits(),members=d.instances.len(),indices=d.indices.len(),
                    hash=state.config.ordered_pose_hash.as_deref().unwrap_or(""),"selected opaque C3 primary stock omission offered");
            } else {
                let members: usize = writer
                    .writers
                    .iter()
                    .map(|w| w.stock().observed_draw().instances.len())
                    .sum();
                info!(pages=?state.pages,writers=writer.writers.len(),members,level=writer.pages.level,indices_per_instance=writer.pages.index_count,
                    "selected opaque C3 primary stock cohort offered");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_selected_view_admission_advances_forced_stock_restoration() {
        let mut state = Selected::new(
            serde_json::from_value(serde_json::json!({
                "page":{"cell":[29,6],"shard":0},"mesh":"oak","ordered_pose_hash":"00".repeat(32),
                "offer":true,"revoke_after":2,"gpu_bytes":10485760
            }))
            .unwrap(),
        );
        let mut world = World::new();
        let primary = world.spawn_empty().id();
        let mirror = world.spawn_empty().id();
        state.offered = Some(primary);
        assert!(!state.mark_accepted(&[mirror]));
        assert!(state.may_offer());
        assert!(state.mark_accepted(&[mirror, primary]));
        assert!(state.may_offer());
        assert!(state.mark_accepted(&[primary]));
        assert!(!state.may_offer());
        state.offered = None;
        assert!(!state.mark_accepted(&[primary, mirror]));
        assert_eq!(state.admitted, 2);
    }
}
