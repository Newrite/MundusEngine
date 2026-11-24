//! Private selected writer from an actual stock observation to the primary queue offer.

use super::super::{ArenaError, ArenaLimits, ArenaUploader, TileGrid};
use super::*;
use crate::{
    config::SelectedOpaqueC3,
    render::shadow_lod::{
        PrepareShadowLods,
        tile_arena::{CasterArenaUpload, build_selected_caster_upload},
        tile_payload::ShadowPageSource,
        tile_selected::SelectedOpaqueWriter,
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
    render
        .insert_resource(Selected::new(target))
        .add_systems(ExtractSchedule, extract.after(super::super::extract))
        .add_systems(
            Render,
            observe
                .after(PrepareShadowLods)
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

struct Address {
    root: Entity,
    lease: Weak<CookedShadowLease>,
    ordinal: Option<usize>,
    poses: Option<Weak<[Affine3A]>>,
}

struct Target {
    main: MainEntity,
    render: Entity,
    poses: Weak<[Affine3A]>,
    layers: RenderLayers,
}

#[derive(Resource)]
pub(super) struct Selected {
    config: SelectedOpaqueC3,
    hash: blake3::Hash,
    address: Option<Address>,
    target: Option<Target>,
    warm: Option<WarmOpaqueShadowDraw>,
    writer: Option<Arc<SelectedOpaqueWriter>>,
    covered: Arc<CoveredShadowCasters>,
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
        let hash =
            blake3::Hash::from_hex(&config.ordered_pose_hash).expect("validated writer digest");
        Self {
            config,
            hash,
            address: None,
            target: None,
            warm: None,
            writer: None,
            covered: Arc::default(),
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

    fn retire(&mut self, upload: &mut Upload, queue: &RenderQueue) {
        if let Some((cancel, _)) = self.job.take() {
            cancel.store(true, Ordering::Release);
        }
        self.warm = None;
        self.writer = None;
        self.covered = Arc::default();
        self.valid_submission = None;
        self.target = None;
        self.audited = None;
        self.previous = None;
        self.rays = None;
        self.reset = false;
        upload.retire(queue);
    }

    fn select_address(&mut self, pages: &CookedShadowPages) -> Option<usize> {
        let page = pages.ready_page(self.config.page)?;
        let lease = page.lease();
        if let Some(address) = &self.address
            && address.root == page.root()
            && address.lease.ptr_eq(&lease)
        {
            let ordinal = address.ordinal?;
            let current = page.certified_draw(ordinal)?.writer.instances.as_ref()?;
            if address.poses.as_ref()?.ptr_eq(current) {
                return Some(ordinal);
            }
        }
        let meshes = &pages.placements().source().1.meshes;
        let mut found = None;
        for ordinal in 0..page.certified_draw_count()? {
            let writer = page.certified_draw(ordinal)?.writer;
            if meshes.get(writer.slot)?.id != self.config.mesh
                || !matches!(writer.alpha, BaseAlpha::Opaque {})
            {
                continue;
            }
            let Some(poses) = writer.instances.as_ref().and_then(Weak::upgrade) else {
                continue;
            };
            let mut hash = blake3::Hasher::new();
            for pose in poses.iter() {
                for value in pose.to_cols_array() {
                    hash.update(&value.to_bits().to_le_bytes());
                }
            }
            if hash.finalize() == self.hash {
                if found.is_some() {
                    found = None;
                    break;
                }
                found = Some((ordinal, Arc::downgrade(&poses)));
            }
        }
        self.address = Some(Address {
            root: page.root(),
            lease,
            ordinal: found.as_ref().map(|f| f.0),
            poses: found.map(|f| f.1),
        });
        self.address.as_ref()?.ordinal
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
        state.retire(&mut upload, &queue);
    }
    state.valid_submission = None;
    let Some(scene) = upload.wanted.clone() else {
        state.retire(&mut upload, &queue);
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
        let ordinal = state.select_address(&pages)?;
        let page = pages.ready_page(state.config.page)?;
        let certified = page.certified_draw(ordinal)?;
        if !authority::root_current(main.get_entity(scene.room).ok()?, None)
            || !authority::root_current(main.get_entity(page.root()).ok()?, Some(scene.room))
        {
            return None;
        }
        let layers = stream.layers(&scene.placements.space().id);
        let geometry = main.get_resource::<MeshStream>()?;
        let entity = main.get_entity(certified.entity).ok()?;
        if entity.contains::<NoFrustumCulling>() {
            return None;
        }
        let recipe = certified.writer;
        let poses = recipe.instances.clone()?;
        let writer = Writer {
            page: state.config.page,
            draw: ordinal,
            parent: page.root(),
            material: certified.material,
            slot: recipe.slot,
            render: authority::phase_render_entity(entity),
            pose: recipe.pose,
            instances: Some(poses.clone()),
            group_bounds: recipe.group_bounds,
        };
        writer
            .validate(entity, &layers, certified.mesh, |id| {
                authority::authored_mesh(geometry, recipe.slot, id)
            })
            .ok()?;
        authority::validate_material(
            CasterAlpha::Opaque,
            main.get_resource::<Assets<StandardMaterial>>()?
                .get(certified.material),
            |_| None,
            |_, _| false,
        )
        .ok()?;
        let pair = (MainEntity::from(certified.entity), writer.render);
        if let Some(active) = &state.writer {
            let observed = active.stock().observed_draw();
            if !Arc::ptr_eq(active.placements(), &scene.placements)
                || active.address() != (state.config.page, page.root(), ordinal)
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
        state.target = Some(Target {
            main: pair.0,
            render: pair.1,
            poses,
            layers,
        });
        if let Some(stock) = state.warm.take() {
            let settings = upload.settings;
            let active = Arc::new(SelectedOpaqueWriter::capture(
                &pages,
                state.config.page,
                ordinal,
                stock,
                geometry,
                u64::from(settings.packet_bytes.get()),
            )?);
            let mut covered = CoveredShadowCasters::default();
            let (main, render) = active.covered_pair();
            covered.insert(main, render);
            state.covered = Arc::new(covered);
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
                        packet_bytes: u64::from(settings.packet_bytes.get()),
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
        state.retire(&mut upload, &queue);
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
                info!(page=?state.config.page,draw=?state.address.as_ref().and_then(|a|a.ordinal),poses=plan.pose_count,body=plan.body_bytes,
                    "selected opaque C3 upload prepared");
                upload.pending = ArenaUploader::new(&device, plan);
                upload.projected_rays = state.rays;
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
        if let Some(writer) = &mode.writer {
            let admitted = mode.admitted_view.is_some();
            if mode.audited != Some(admitted) {
                let audited = world.resource_scope(|world, upload: Mut<Upload>| {
                    let (_, view) = current_view(world,&upload,mode.target.as_ref()?)?;
                    let draw = writer.stock().observed_draw();
                    let phase = world.get_resource::<bevy::render::render_phase::ViewBinnedRenderPhases<bevy::pbr::Shadow>>()?.get(&view.retained)?;
                    let present = phase.unbatchable_meshes.iter().any(|((_,bin), group)| {
                        bin.asset_id == draw.mesh.untyped() && group.entities.get(&draw.entity) == Some(&draw.render_entity)
                    });
                    info!(frame=view.frame,submission=upload.submission,admitted,present,
                        page=?mode.config.page,draw=writer.address().2,members=draw.instances.len(),indices=draw.indices.len(),
                        "selected opaque C3 prepared stock bin");
                    Some(())
                });
                if audited.is_some() { mode.audited=Some(admitted); }
            }
        }
        if mode.warm.is_some() || mode.writer.is_some() || mode.reset {
            return;
        }
        world.resource_scope(|world, upload: Mut<Upload>| {
            let Some(target) = &mode.target else { return };
            let Some((_, view)) = current_view(world, &upload, target) else {
                return;
            };
            if mode.config.clip_from_world_bits.is_some_and(|clip| clip != view.clip_from_world) {
                mode.previous = None;
                return;
            }
            let stable = mode.previous.as_ref().is_some_and(|last| {
                ShadowOverlayView {
                    frame: view.frame,
                    ..last.clone()
                } == view
            });
            let observed = stable
                .then(|| {
                    WarmOpaqueShadowDraw::capture_entity(
                        world,
                        &view,
                        target.main,
                        target.render,
                        target.poses.clone(),
                    )
                })
                .flatten();
            if let Some(warm) = &observed {
                let draw = warm.observed_draw();
                info!(frame=view.frame, main=draw.entity.id().to_bits(), render=draw.render_entity.to_bits(),
                    instances=draw.instances.len(), indices=draw.indices.len(), source=?draw.mesh, effective=?draw.effective_mesh,
                    "selected opaque C3 stock item observed");
            }
            mode.previous = Some(view);
            mode.warm = observed;
        });
    });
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
    let target = state.target.as_ref().ok_or("target is unavailable")?;
    let (camera, view) =
        current_view(world, upload, target).ok_or("physical primary C3 is unavailable")?;
    let writer = state
        .writer
        .as_ref()
        .ok_or("waiting for an observed stock item")?;
    if writer.stock().current(world, &view).is_none() {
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
        .stock_layer_footprint(clip, view.size, writer.page().bounds)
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
            covered: state.covered.clone(),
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
            let d = writer.stock().observed_draw();
            info!(page=?state.config.page,draw=writer.address().2, source=?d.mesh,effective=?d.effective_mesh,
                main=d.entity.id().to_bits(),render=d.render_entity.to_bits(),members=d.instances.len(),indices=d.indices.len(),
                hash=%state.config.ordered_pose_hash,"selected opaque C3 primary stock omission offered");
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
