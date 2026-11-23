//! Arm the exterior-eye tile comparison only after the current overlay records.

use super::{
    super::{
        tile_atlas_gpu::{TileCapture, TileReceiverArm},
        tile_coverage::WorldBounds,
        tile_group_proofs::CookedGroupProofs,
        tile_optics::{far_receiver_corners, receiver_guard},
        tile_receiver::ReceiverTable,
    },
    Upload, masked,
};
use crate::{
    config::{CookedShadowReceiver, MaskedShadowReplacement},
    geometry::MeshStream,
    stream::Stream,
    texture::TextureStream,
};
use bevy::{
    app::SubApp,
    camera::MainPassResolutionOverride,
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    light::ShadowFilteringMethod,
    pbr::{
        ExtractedDirectionalLight, LightEntity, PrepareStaticMeshInstances, PreparedShadowOverlay,
        Shadow, ShadowBinKey, ShadowOverlayError, ShadowOverlayTarget, ShadowOverlayView,
        StaticMeshInstanceBuffers, StaticMeshInstances, StaticSunTileBindings, ViewLightEntities,
        ViewShadowBindings, check_views_need_specialization, prepare_mesh_view_bind_groups,
        prepare_preprocess_bind_groups,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderStartup, RenderSystems,
        camera::{ExtractedCamera, TemporalJitter},
        diagnostic::RawGpuPassSpans,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{
            BufferInitDescriptor, BufferUsages, CommandEncoderDescriptor, Extent3d, Texture,
            TextureDescriptor, TextureDimension, TextureFormat, TextureId, TextureUsages,
            TextureView, TextureViewDescriptor, TextureViewDimension,
        },
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        view::{ExtractedView, RetainedViewEntity},
    },
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "tile_runtime_stock.rs"]
mod stock;

pub(super) fn install(
    render_app: &mut SubApp,
    policy: CookedShadowReceiver,
    masked_profile: Option<Arc<MaskedShadowReplacement>>,
) {
    let masked = masked_profile.is_some();
    render_app.insert_resource(Optics {
        policy,
        dummy: None,
        eye: None,
        buffers: None,
        overlay: None,
        retiring: None,
        rejected: None,
        claims: CookedGroupProofs::default(),
        masked_profile,
        masked_claims: None,
        capture_views: [None, None],
        capture_atlas: None,
        stock_resolve: None,
        stock_view: None,
        resolve_rigid: std::env::var_os("MUNDUS_STATIC_SUN_RESOLVE_RIGID").as_deref()
            == Some(std::ffi::OsStr::new("1")),
        revoke_for_proof: std::env::var_os("MUNDUS_STATIC_SUN_OPTICAL_REVOKE").as_deref()
            == Some(std::ffi::OsStr::new("1")),
    });
    if policy.replace_stock_c3 {
        render_app.add_systems(RenderStartup, stock::init);
    }
    if masked {
        render_app.add_systems(
            Render,
            prepare_stock
                .after(super::super::PrepareShadowLods)
                .after(super::super::prepare_paired)
                .before(RenderSystems::Render),
        );
    } else {
        render_app.add_systems(
            Render,
            prepare_comparison
                .in_set(RenderSystems::PrepareBindGroups)
                .after(PrepareStaticMeshInstances)
                .after(prepare_preprocess_bind_groups)
                .before(prepare_mesh_view_bind_groups),
        );
    }
    render_app.add_systems(ExtractSchedule, collect_claims.after(super::extract));
    render_app.add_systems(
        Render,
        (
            declare_view_layout
                .after(RenderSystems::ExtractCommands)
                .before(check_views_need_specialization),
            request_retained_phases
                .after(RenderSystems::PhaseSort)
                .before(RenderSystems::PrepareResourcesBatchPhases),
        ),
    );
    render_app.add_systems(
        Core3d,
        record_comparison
            .after(bevy::pbr::per_view_shadow_pass::<{ bevy::pbr::LATE_SHADOW_PASS }>)
            .before(Core3dSystems::MainPass),
    );
}

#[derive(Resource)]
struct Optics {
    policy: CookedShadowReceiver,
    eye: Option<Entity>,
    dummy: Option<StaticSunTileBindings>,
    buffers: Option<TileReceiverArm>,
    overlay: Option<Overlay>,
    retiring: Option<Retiring>,
    rejected: Option<&'static str>,
    claims: CookedGroupProofs,
    masked_profile: Option<Arc<MaskedShadowReplacement>>,
    masked_claims: Option<masked::Claims>,
    resolve_rigid: bool,
    capture_views: [Option<RetainedViewEntity>; 2],
    capture_atlas: Option<(u64, TextureId)>,
    stock_resolve: Option<stock::StockResolve>,
    stock_view: Option<Entity>,
    revoke_for_proof: bool,
}

fn collect_claims(
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    instances: Extract<Query<&StaticMeshInstances>>,
    masked_instances: Extract<Query<(&StaticMeshInstances, &Mesh3d)>>,
    upload: Res<Upload>,
    mut lane: ResMut<Optics>,
) {
    lane.claims.suspend();
    lane.masked_claims = None;
    let (Some(arena), Some(scene), Some(eye), Some(producer)) = (
        &upload.resident,
        &upload.wanted,
        upload.eye,
        &upload.producer,
    ) else {
        return;
    };
    if upload.current_rays.is_none() || upload.current_rays != upload.projected_rays {
        return;
    }
    let space = &scene.placements.space().id;
    let Some(pages) = stream.cooked_shadow_pages(space, scene.room, &scene.placements, eye) else {
        return;
    };
    let spare = u64::from(upload.settings.packet_bytes.get()).saturating_sub(arena.packet_bytes());
    let memory_budget = spare - 2 * capture_bytes(spare) as u64;
    let time_budget = Duration::from_micros(u64::from(lane.policy.membership_budget_us.get()));
    let start = Instant::now();
    if let Some(profile) = &lane.masked_profile {
        lane.masked_claims = scene.masked.as_ref().and_then(|owners| {
            masked::Claims::collect(
                profile,
                owners,
                &pages,
                &geometry,
                &textures,
                &masked_instances,
                arena,
                start + time_budget,
            )
        });
        return;
    }
    lane.claims.publish(
        (producer.identity().0, eye),
        &pages,
        arena,
        &geometry,
        &instances,
        memory_budget,
        time_budget,
    );
    debug!(
        groups = lane.claims.count(),
        elapsed_us = start.elapsed().as_micros() as u64,
        "current cooked sun opaque group proofs"
    );
}

fn capture_bytes(spare_packet_bytes: u64) -> usize {
    // Charge both request views inside the existing spare packet capacity.
    (spare_packet_bytes / 4).min(2 << 20) as usize
}

fn request_retained_phases(world: &mut World) {
    let lane = world.resource::<Optics>();
    let previous = lane.capture_views;
    let inputs = (|| {
        let upload = world.resource::<Upload>();
        if lane.capture_atlas != Some(upload.producer.as_ref()?.identity())
            || upload.current_rays.is_none()
            || upload.current_rays != upload.projected_rays
            || (lane.claims.count() == 0 && lane.masked_claims.is_none())
        {
            return None;
        }
        let (views, _) = directional_pair(world, lane.eye?, upload.eye?, upload.sun?).ok()?;
        let spare = u64::from(upload.settings.packet_bytes.get())
            .saturating_sub(upload.resident.as_ref()?.packet_bytes());
        let bytes = capture_bytes(spare);
        let time = Duration::from_micros(u64::from(lane.policy.prepare_budget_us.get())) / 2;
        let bins = lane
            .claims
            .confirmed_meshes()
            .chain(lane.masked_claims.iter().flat_map(|claims| claims.meshes()))
            .map(|mesh| ShadowBinKey {
                asset_id: mesh.untyped(),
            })
            .collect::<Vec<_>>();
        (!bins.is_empty()).then_some((views, bytes, time, bins))
    })();
    let c3_only = lane.policy.replace_stock_c3;
    let next = inputs.as_ref().map_or([None, None], |(views, ..)| {
        [
            (!c3_only).then_some(views[0].retained),
            Some(views[1].retained),
        ]
    });
    let mut phases = world.resource_mut::<ViewBinnedRenderPhases<Shadow>>();
    for old in previous.into_iter().flatten() {
        if !next.contains(&Some(old))
            && let Some(phase) = phases.get_mut(&old)
        {
            phase.release_direct_capture();
        }
    }
    if let Some((views, bytes, time, bins)) = inputs {
        for view in views
            .into_iter()
            .filter(|view| next.contains(&Some(view.retained)))
        {
            if let Some(phase) = phases.get_mut(&view.retained) {
                phase.request_direct_capture(view.frame, bins.clone(), time, bytes);
            }
        }
    }
    world.resource_mut::<Optics>().capture_views = next;
}

struct Overlay {
    texture: Texture,
    view: TextureView,
}

struct Retiring {
    _overlay: Overlay,
    complete: Arc<AtomicBool>,
}

#[derive(Component)]
struct ReceiverFrame {
    original: Entity,
    frame: u32,
    submission: u64,
    atlas: (u64, TextureId),
    target: Texture,
    passes: [PreparedShadowOverlay; 2],
    arm: TileReceiverArm,
    deadline: Duration,
    revoke_for_proof: bool,
}

fn declare_view_layout(world: &mut World) {
    let mut lane = world.resource_mut::<Optics>();
    let c3_only = lane.policy.replace_stock_c3;
    let old_stock_view = lane.stock_view.take();
    if let Some(old) = old_stock_view
        && let Ok(mut old) = world.get_entity_mut(old)
    {
        old.remove::<(bevy::pbr::EarlyShadowDepthReplacement, stock::StockFrame)>();
    }
    let upload = world.resource::<Upload>();
    let eye = upload.wanted.as_ref().and(upload.eye);
    let mut views = world
        .query_filtered::<(Entity, &ExtractedView, &ShadowFilteringMethod), With<ExtractedCamera>>(
        );
    let selected = views.iter(world).find_map(|(entity, view, filter)| {
        (Some(view.retained_view_entity.main_entity.id()) == eye
            && view.retained_view_entity.auxiliary_entity.is_none()
            && view.retained_view_entity.subview_index == 0
            && (c3_only || matches!(filter, ShadowFilteringMethod::Hardware2x2)))
        .then_some(entity)
    });
    let old = world.resource::<Optics>().eye;
    if let Some(old) = old
        && let Ok(mut old) = world.get_entity_mut(old)
    {
        old.remove::<(ReceiverFrame, StaticSunTileBindings)>();
    }
    world.resource_mut::<Optics>().eye = selected;
    if c3_only {
        return;
    }
    let Some(selected) = selected else {
        return;
    };
    let device = world.resource::<RenderDevice>().clone();
    let binding = {
        let mut lane = world.resource_mut::<Optics>();
        let stub = lane.dummy.get_or_insert_with(|| dummy_binding(&device));
        StaticSunTileBindings {
            table: stub.table.clone(),
            atlas: stub.atlas.clone(),
            overlay: stub.overlay.clone(),
        }
    };
    world.entity_mut(selected).insert(binding);
}

fn dummy_binding(device: &RenderDevice) -> StaticSunTileBindings {
    let depth = device
        .create_texture(&TextureDescriptor {
            label: Some("mundus.lighting/shadow/disabled_comparison"),
            size: Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Depth32Float,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&TextureViewDescriptor {
            dimension: Some(TextureViewDimension::D2Array),
            ..default()
        });
    StaticSunTileBindings {
        table: device.create_buffer_with_data(&BufferInitDescriptor {
            label: Some("mundus.lighting/shadow/receiver_table"),
            contents: &ReceiverTable::disabled_storage(),
            usage: BufferUsages::STORAGE,
        }),
        atlas: depth.clone(),
        overlay: depth,
    }
}

fn prepare_comparison(world: &mut World) {
    let Some(eye) = world.resource::<Optics>().eye else {
        return;
    };
    if world.resource::<Optics>().policy.replace_stock_c3 {
        stock::prepare(world, eye);
        return;
    }
    let outcome = world.resource_scope(|world, mut lane: Mut<Optics>| {
        world.resource_scope(|world, mut upload: Mut<Upload>| {
            prepare_frame(world, &mut lane, &mut upload, eye)
        })
    });
    match outcome {
        Ok((binding, pending)) => {
            world.resource_mut::<Optics>().rejected = None;
            world.entity_mut(eye).insert((binding, pending));
        }
        Err(reason) => {
            let mut lane = world.resource_mut::<Optics>();
            if lane.rejected != Some(reason) {
                lane.rejected = Some(reason);
                info!(
                    reason,
                    "cooked sun optical comparison awaiting current inputs"
                );
            }
        }
    }
}

fn prepare_stock(world: &mut World) {
    if let Some(eye) = world.resource::<Optics>().eye {
        stock::prepare(world, eye);
    }
}

fn prepare_frame(
    world: &World,
    lane: &mut Optics,
    upload: &mut Upload,
    eye: Entity,
) -> Result<(StaticSunTileBindings, ReceiverFrame), &'static str> {
    let started = Instant::now();
    lane.capture_atlas = None;
    let budget = Duration::from_micros(u64::from(lane.policy.prepare_budget_us.get()));
    let queue = world.resource::<RenderQueue>();
    let device = world.resource::<RenderDevice>();
    if upload.current_rays.is_none() || upload.current_rays != upload.projected_rays {
        return Err("sun direction does not match the current atlas");
    }
    let (Some(arena), Some(producer), Some(sun), Some(original)) = (
        upload.resident.as_ref(),
        upload.producer.as_mut(),
        upload.sun,
        upload.eye,
    ) else {
        return Err("physical caster arena or private atlas is pending");
    };
    let (views, light) = directional_pair(world, eye, original, sun)?;
    let stock = &world
        .get::<ViewShadowBindings>(eye)
        .ok_or("stock shadow array is unavailable")?
        .directional_light_depth_texture;
    if views.iter().any(|view| view.stock_texture != stock.id()) {
        return Err("prepared far cascade does not own the current stock layer");
    }
    let bounds = arena.source.placements().space().bounds;
    let bounds = WorldBounds::new(bounds.min.map(f64::from), bounds.max.map(f64::from))
        .ok_or("invalid authored receiver domain")?;
    let grid = arena
        .payloads
        .coverage()
        .grid()
        .ok_or("missing source grid")?;
    let camera = world
        .get::<ExtractedView>(eye)
        .ok_or("missing current eye projection")?;
    let mut clip_from_view = camera.clip_from_view;
    if let Some(jitter) = world.get::<TemporalJitter>(eye) {
        let size = world
            .get::<MainPassResolutionOverride>(eye)
            .map_or(camera.viewport.zw(), |override_size| override_size.0);
        jitter.jitter_projection(&mut clip_from_view, size.as_vec2());
    }
    let config = &light.cascade_shadow_config;
    let corners = far_receiver_corners(
        &config.bounds,
        config.overlap_proportion,
        clip_from_view,
        camera.world_from_view.to_matrix(),
    )
    .ok_or("unsupported receiver projection")?;
    let cascades = light
        .cascades
        .get(&eye)
        .ok_or("missing prepared cascade matrices")?;
    let [_, _, c2, c3] = cascades.as_slice() else {
        return Err("far cascades require the four-cascade view");
    };
    let exact = [c2, c3].into_iter().zip(&views).all(|(prepared, view)| {
        prepared.clip_from_world.to_cols_array().map(f32::to_bits) == view.clip_from_world
    });
    if !exact {
        return Err("prepared view and sun cascade matrices disagree");
    }
    let guard = receiver_guard(
        &corners,
        [c2.texel_size, c3.texel_size],
        light.shadow_normal_bias,
        light.shadow_depth_bias,
    )
    .ok_or("unsupported receiver bias")?;
    let footprint = grid
        .bounded_receiver_footprint(&corners, guard, bounds)
        .ok_or("view footprint lies outside the authored tile projection")?;
    let table_bytes = u64::from(lane.policy.table_bytes.get());
    let atlas = producer.identity();
    let (depth, table) = producer
        .receiver(&footprint, arena, upload.submission, table_bytes as usize)
        .ok_or("guarded receiver footprint contains pending rows")?;
    lane.capture_atlas = Some(atlas);
    let phases = world.resource::<ViewBinnedRenderPhases<Shadow>>();
    let capture_elapsed = views
        .iter()
        .try_fold(Duration::ZERO, |total, view| {
            Some(
                total
                    + phases
                        .get(&view.retained)?
                        .prepared_direct_capture(view.frame)?
                        .elapsed(),
            )
        })
        .ok_or("current direct C2/C3 preparation receipt is unavailable")?;
    let budget = budget
        .checked_sub(capture_elapsed)
        .ok_or("paired direct ranges consumed the CPU preparation allowance")?;
    if started.elapsed() >= budget {
        return Err("receiver table CPU preparation exceeded its time budget");
    }

    if lane.claims.count() == 0 {
        return Err("no current cooked opaque group claims");
    }
    let models = world.resource::<StaticMeshInstanceBuffers>();
    let make_pass = |view: &ShadowOverlayView| {
        PreparedShadowOverlay::prepare_retained(
            world,
            view.view,
            atlas.0,
            budget.checked_sub(started.elapsed())?,
            |entity| lane.claims.claim(models, entity),
        )
    };
    let c2 = make_pass(&views[0])
        .ok_or("C2 live overlay preparation exceeded its time budget or became stale")?;
    let c3 = make_pass(&views[1])
        .ok_or("C3 live overlay preparation exceeded its time budget or became stale")?;
    if started.elapsed() >= budget || c2.view() != &views[0] || c3.view() != &views[1] {
        return Err("current overlay coverage changed while preparing the table");
    }
    if c2.eligible_draw_count() == 0 || c3.eligible_draw_count() == 0 {
        debug!(
            frame = views[0].frame,
            claims = lane.claims.count(),
            proven_opaque_c2 = c2.eligible_draw_count(),
            proven_opaque_c3 = c3.eligible_draw_count(),
            c2 = ?c2.census(),
            c3 = ?c3.census(),
            prepare_us = started.elapsed().as_micros() as u64,
            "cooked sun optical partition leaves a full stock replay"
        );
        return Err("each private layer requires a current physical opaque exclusion");
    }
    let overlay_cap = u64::from(upload.settings.gpu_bytes.get())
        .checked_sub(arena.body_bytes)
        .and_then(|available| available.checked_sub(producer.reserved_bytes()))
        .and_then(|available| available.checked_sub(table_bytes + 160))
        .ok_or("receiver allocation exceeds its arena limit")?;
    let (target, overlay, overlay_bytes) = lane.overlay(device, queue, stock, overlay_cap)?;
    if lane.buffers.is_none() {
        lane.buffers = TileReceiverArm::new(device, table_bytes);
    }
    let arm = lane
        .buffers
        .as_ref()
        .ok_or("receiver table allocation is unsupported")?
        .clone();
    let capture = world
        .contains_resource::<RawGpuPassSpans>()
        .then(|| TileCapture {
            app_frame: views[0].frame,
            camera: original.to_bits(),
        });
    let (binding, upload_receipt) = arm
        .prepare(
            queue,
            depth,
            overlay,
            table,
            views[0].light_index,
            0b1100,
            capture,
        )
        .ok_or("could not bind the bounded receiver table")?;
    let prepare_time = started.elapsed();
    if let Some(receipt) = upload_receipt {
        receipt.report();
    }
    if prepare_time >= budget {
        return Err("receiver binding reached its CPU deadline");
    }
    debug!(frame = views[0].frame, atlas = ?atlas, tiles = footprint.tiles().count(),
        overlay = ?target.id(), overlay_bytes, prepare_us = prepare_time.as_micros() as u64,
        proven_opaque_c2 = c2.eligible_draw_count(), proven_opaque_c3 = c3.eligible_draw_count(),
        c2 = ?c2.census(), c3 = ?c3.census(),
        "prepared dormant cooked sun optical table");
    Ok((
        binding,
        ReceiverFrame {
            original,
            frame: views[0].frame,
            submission: upload.submission,
            atlas,
            target,
            passes: [c2, c3],
            arm,
            deadline: Duration::from_micros(u64::from(lane.policy.overlay_budget_us.get())),
            revoke_for_proof: lane.revoke_for_proof,
        },
    ))
}

fn directional_pair(
    world: &World,
    eye: Entity,
    original: Entity,
    sun: Entity,
) -> Result<([ShadowOverlayView; 2], &ExtractedDirectionalLight), &'static str> {
    let frame = world.resource::<FrameCount>().0;
    let lights = world
        .get::<ViewLightEntities>(eye)
        .ok_or("current view has no prepared directional lights")?;
    let mut found = [None, None];
    let mut light = None;
    for &entity in &lights.lights {
        let Some(view) = ShadowOverlayView::current(world, entity) else {
            continue;
        };
        if view.retained.main_entity.id() != sun
            || view.retained.auxiliary_entity.map(|id| id.id()) != Some(original)
            || view.frame != frame
        {
            continue;
        }
        let Some(LightEntity::Directional {
            light_entity,
            cascade_index,
        }) = world.get::<LightEntity>(entity)
        else {
            continue;
        };
        let Some(index) = cascade_index.checked_sub(2).filter(|&index| index < 2) else {
            continue;
        };
        if found[index].replace(view).is_some() {
            return Err("duplicate prepared far cascade");
        }
        light = world.get::<ExtractedDirectionalLight>(*light_entity);
    }
    let [Some(c2), Some(c3)] = found else {
        return Err("C2 and C3 require the same current direct eye shadow view");
    };
    if c2.light_index != c3.light_index
        || c2.layer.checked_add(1) != Some(c3.layer)
        || c2.stock_texture != c3.stock_texture
        || c2.size != c3.size
    {
        return Err("C2 and C3 physical light or layer identity differs");
    }
    let Some(light) = light.filter(|light| {
        light.shadow_maps_enabled && light.soft_shadow_size.unwrap_or_default() == 0.
    }) else {
        return Err("unsupported light shadow filtering");
    };
    Ok(([c2, c3], light))
}

impl Optics {
    fn overlay(
        &mut self,
        device: &RenderDevice,
        queue: &RenderQueue,
        stock: &Texture,
        capacity: u64,
    ) -> Result<(Texture, TextureView, u64), &'static str> {
        if self
            .retiring
            .as_ref()
            .is_some_and(|entry| entry.complete.load(Ordering::Acquire))
        {
            self.retiring = None;
        }
        let size = stock.size();
        let bytes = u64::from(size.width)
            .checked_mul(u64::from(size.height))
            .and_then(|area| area.checked_mul(u64::from(size.depth_or_array_layers) * 4))
            .filter(|&bytes| {
                bytes <= capacity && bytes <= u64::from(self.policy.overlay_bytes.get())
            })
            .ok_or("private overlay memory limit exceeded")?;
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.texture.size() != size)
        {
            let complete = Arc::new(AtomicBool::new(false));
            let callback = complete.clone();
            self.retiring = Some(Retiring {
                _overlay: self.overlay.take().expect("previous overlay"),
                complete,
            });
            queue.on_submitted_work_done(move || {
                callback.store(true, Ordering::Release);
            });
        }
        if self.retiring.is_some() {
            return Err("previous overlay is still in use");
        }
        let overlay = self.overlay.get_or_insert_with(|| {
            let texture = device.create_texture(&TextureDescriptor {
                label: Some("mundus.lighting/shadow/optical_overlay"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Depth32Float,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&TextureViewDescriptor {
                dimension: Some(TextureViewDimension::D2Array),
                ..default()
            });
            Overlay { texture, view }
        });
        Ok((overlay.texture.clone(), overlay.view.clone(), bytes))
    }
}

fn record_comparison(
    world: &World,
    eye: ViewQuery<(&ExtractedView, Option<&ReceiverFrame>)>,
    mut ctx: RenderContext,
) {
    let (eye, Some(receiver)) = eye.into_inner() else {
        return;
    };
    let upload = world.resource::<Upload>();
    if eye.retained_view_entity.main_entity.id() != receiver.original
        || eye.retained_view_entity.auxiliary_entity.is_some()
        || upload.submission != receiver.submission
        || world.resource::<FrameCount>().0 != receiver.frame
        || upload.current_rays.is_none()
        || upload.current_rays != upload.projected_rays
        || upload.producer.as_ref().map(|producer| producer.identity()) != Some(receiver.atlas)
    {
        return;
    }
    let started = Instant::now();
    let models = world.resource::<StaticMeshInstanceBuffers>();
    let optics = world.resource::<Optics>();
    let claims = &optics.claims;
    let claims_current = || {
        receiver
            .passes
            .iter()
            .flat_map(PreparedShadowOverlay::source_claims)
            .all(|(entity, expected)| {
                started.elapsed() < receiver.deadline
                    && claims.claim(models, entity) == Some(expected)
            })
    };
    if !claims_current() {
        debug!(
            frame = receiver.frame,
            "cooked sun overlay source membership was no longer current"
        );
        return;
    }
    // Exercise the same stale-generation gate after real preflight and before any
    // private draw in the native control. The table still selects nothing.
    let target_generation = if receiver.revoke_for_proof {
        receiver.atlas.0 - 1
    } else {
        receiver.atlas.0
    };
    let device = ctx.render_device().clone();
    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor {
        label: Some("current C2/C3 tile overlay pair"),
    });
    let mut attempted = [0; 2];
    let mut completed = [None, None];
    let stage = (|| {
        for (i, pass) in receiver.passes.iter().enumerate() {
            let remaining = receiver
                .deadline
                .checked_sub(started.elapsed())
                .ok_or(ShadowOverlayError::CpuBudgetExhausted)?;
            let (draws, result) = pass.stage(
                world,
                &device,
                &mut encoder,
                ShadowOverlayTarget {
                    texture: &receiver.target,
                    atlas_generation: target_generation,
                    cpu_budget: remaining,
                    timestamps: None,
                    resolve_rigid: optics.resolve_rigid,
                },
                |_| {},
            );
            attempted[i] = draws;
            let receipt = result?;
            if &receipt.view != pass.view()
                || receipt.atlas_generation != receiver.atlas.0
                || receipt.overlay_texture != receiver.target.id()
                || receipt.view.frame != receiver.frame
            {
                return Err(ShadowOverlayError::StaleViewOrAtlas);
            }
            completed[i] = Some(receipt);
        }
        if !claims_current() {
            return Err(if started.elapsed() >= receiver.deadline {
                ShadowOverlayError::CpuBudgetExhausted
            } else {
                ShadowOverlayError::StaleViewOrAtlas
            });
        }
        receiver.arm.record(&mut encoder);
        if started.elapsed() >= receiver.deadline {
            return Err(ShadowOverlayError::CpuBudgetExhausted);
        }
        Ok(())
    })();
    if let Err(reason) = stage {
        let encode_us = started.elapsed().as_micros() as u64;
        drop(encoder);
        let elapsed_us = started.elapsed().as_micros() as u64;
        debug!(
            frame = receiver.frame,
            expected = receiver.atlas.0,
            observed = target_generation,
            ?reason,
            ?attempted,
            encode_us,
            discard_us = elapsed_us - encode_us,
            elapsed_us,
            "cooked sun optical overlay stayed dormant and discarded its encoder"
        );
        return;
    }
    // These markers bracket exactly the accepted paired encoder in the
    // pending submit. The rejected path writes no raw-query slots.
    let recorder = world
        .contains_resource::<RawGpuPassSpans>()
        .then(|| ctx.diagnostic_recorder())
        .flatten();
    let span = recorder.as_ref().map(|recorder| {
        recorder.job_time_span(
            ctx.command_encoder(),
            "shadow_overlay_pair",
            receiver.atlas.0,
        )
    });
    ctx.add_command_encoder(encoder);
    if let Some(span) = span {
        span.end(ctx.command_encoder());
    }
    for receipt in completed.into_iter().flatten() {
        debug!(frame = receiver.frame, layer = receipt.view.layer, texture = ?receipt.overlay_texture,
            excluded = receipt.excluded, draw_commands = receipt.commands.draws,
            resolve_rigid = optics.resolve_rigid,
            resolved_rigid_draws = receipt.resolved_rigid_draws,
            encode_us = receipt.encode_time.as_micros() as u64, "cooked sun optical overlay layer recorded");
    }
    info!(frame = receiver.frame, submission = receiver.submission, atlas = ?receiver.atlas,
        overlay = ?receiver.target.id(), c2_layer = receiver.passes[0].view().layer,
        c3_layer = receiver.passes[1].view().layer, encode_us = started.elapsed().as_micros() as u64,
        "cooked sun optical C2/C3 selection armed");
}
