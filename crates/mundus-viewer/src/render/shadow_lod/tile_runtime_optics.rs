//! Arm the exterior-eye tile comparison only after the current overlay records.

use super::{
    super::{
        tile_atlas_gpu::TileReceiverArm,
        tile_coverage::WorldBounds,
        tile_optics::{far_receiver_corners, receiver_guard},
        tile_payload::{CasterAlpha, CasterGeometry},
        tile_receiver::ReceiverTable,
    },
    Upload,
};
use crate::{config::CookedShadowReceiver, geometry::MeshStream, stream::Stream};
use bevy::{
    app::SubApp,
    camera::MainPassResolutionOverride,
    core_pipeline::{Core3d, Core3dSystems},
    diagnostic::FrameCount,
    light::ShadowFilteringMethod,
    pbr::{
        ExtractedDirectionalLight, LightEntity, OpaqueShadowSource, PrepareStaticMeshInstances,
        PreparedShadowOverlay, ShadowOverlayTarget, ShadowOverlayView, StaticMeshInstances,
        StaticSunTileBindings, ViewLightEntities, ViewShadowBindings,
        check_views_need_specialization, prepare_mesh_view_bind_groups,
        prepare_preprocess_bind_groups,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderSystems,
        camera::{ExtractedCamera, TemporalJitter},
        render_resource::{
            BufferInitDescriptor, BufferUsages, Extent3d, Face, Texture, TextureDescriptor,
            TextureDimension, TextureFormat, TextureId, TextureUsages, TextureView,
            TextureViewDescriptor, TextureViewDimension,
        },
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        sync_world::MainEntityHashMap,
        view::ExtractedView,
    },
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) fn install(render_app: &mut SubApp, policy: CookedShadowReceiver) {
    render_app.insert_resource(Optics {
        policy,
        dummy: None,
        eye: None,
        buffers: None,
        overlay: None,
        retiring: None,
        rejected: None,
        claims: MainEntityHashMap::default(),
        revoke_for_proof: std::env::var_os("MUNDUS_STATIC_SUN_OPTICAL_REVOKE").as_deref()
            == Some(std::ffi::OsStr::new("1")),
    });
    render_app.add_systems(ExtractSchedule, collect_claims.after(super::extract));
    render_app.add_systems(
        Render,
        (
            declare_view_layout
                .after(RenderSystems::ExtractCommands)
                .before(check_views_need_specialization),
            prepare_comparison
                .in_set(RenderSystems::PrepareBindGroups)
                .after(PrepareStaticMeshInstances)
                .after(prepare_preprocess_bind_groups)
                .before(prepare_mesh_view_bind_groups),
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
    claims: MainEntityHashMap<OpaqueShadowSource>,
    revoke_for_proof: bool,
}

struct GroupClaim {
    source: OpaqueShadowSource,
    count: u32,
    complete: bool,
}

fn collect_claims(
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    instances: Extract<Query<(&GlobalTransform, &StaticMeshInstances)>>,
    upload: Res<Upload>,
    mut lane: ResMut<Optics>,
) {
    lane.claims.clear();
    let (Some(arena), Some(scene), Some(eye)) = (&upload.resident, &upload.wanted, upload.eye)
    else {
        return;
    };
    if upload.producer.is_none()
        || upload.current_rays.is_none()
        || upload.current_rays != upload.projected_rays
    {
        return;
    }
    let space = &scene.placements.space().id;
    let Some(pages) = stream.cooked_shadow_pages(space, scene.room, &scene.placements, eye) else {
        return;
    };
    let start = Instant::now();
    let budget = Duration::from_micros(u64::from(lane.policy.membership_budget_us.get()));
    for page in pages {
        if start.elapsed() >= budget {
            break;
        }
        let Some(packet) = arena.payloads.current_payload(page) else {
            continue;
        };
        let Some(members) =
            stream.cooked_shadow_members(space, scene.room, &scene.placements, page, eye)
        else {
            continue;
        };
        let mut groups = MainEntityHashMap::<GroupClaim>::default();
        for item in members {
            if start.elapsed() >= budget {
                break;
            }
            let Some(mesh) = item.mesh else {
                continue;
            };
            if item.num_members < 2 {
                continue;
            }
            let claim = groups
                .entry(item.entity.into())
                .or_insert_with(|| GroupClaim {
                    source: OpaqueShadowSource {
                        mesh,
                        material: item.material,
                        members: item.num_members,
                    },
                    count: 0,
                    complete: true,
                });
            if !claim.complete {
                continue;
            }
            claim.complete = (|| {
                let (key, pose) = packet.caster(item.ordinal)?;
                let CasterGeometry::Mesh(slot) = key.geometry else {
                    return None;
                };
                let (tier, selected) = geometry.selected(slot)?;
                let material = materials.get(item.material)?;
                let (group, poses) = instances.get(item.entity).ok()?;
                let affine = crate::transform(pose).compute_affine();
                (key.alpha == CasterAlpha::Opaque
                    && claim.source.mesh == mesh
                    && claim.source.material == item.material
                    && claim.source.members == item.num_members
                    && selected.id() == mesh
                    && tier.level == 0
                    && pose == item.record.pose
                    && material.alpha_mode == AlphaMode::Opaque
                    && material.cull_mode == Some(Face::Back)
                    && !material.double_sided
                    && group.to_matrix() == Mat4::IDENTITY
                    && affine.matrix3.determinant() > 0.
                    && poses.transforms().len() == item.num_members as usize
                    && poses.transforms().get(claim.count as usize) == Some(&affine))
                .then_some(())
            })()
            .is_some();
            claim.count += 1;
        }
        lane.claims
            .extend(groups.into_iter().filter_map(|(entity, claim)| {
                (claim.complete && claim.count == claim.source.members)
                    .then_some((entity, claim.source))
            }));
    }
    debug!(
        groups = lane.claims.len(),
        elapsed_us = start.elapsed().as_micros() as u64,
        "current cooked sun opaque group proofs"
    );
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
    let upload = world.resource::<Upload>();
    let eye = upload.wanted.as_ref().and(upload.eye);
    let mut views = world
        .query_filtered::<(Entity, &ExtractedView, &ShadowFilteringMethod), With<ExtractedCamera>>(
        );
    let selected = views.iter(world).find_map(|(entity, view, filter)| {
        (Some(view.retained_view_entity.main_entity.id()) == eye
            && view.retained_view_entity.auxiliary_entity.is_none()
            && view.retained_view_entity.subview_index == 0
            && matches!(filter, ShadowFilteringMethod::Hardware2x2))
        .then_some(entity)
    });
    let old = world.resource::<Optics>().eye;
    if let Some(old) = old
        && let Ok(mut old) = world.get_entity_mut(old)
    {
        old.remove::<(ReceiverFrame, StaticSunTileBindings)>();
    }
    world.resource_mut::<Optics>().eye = selected;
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

fn prepare_frame(
    world: &World,
    lane: &mut Optics,
    upload: &mut Upload,
    eye: Entity,
) -> Result<(StaticSunTileBindings, ReceiverFrame), &'static str> {
    let started = Instant::now();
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
    if started.elapsed() >= budget {
        return Err("receiver table CPU preparation exceeded its time budget");
    }

    if lane.claims.is_empty() {
        return Err("no current cooked opaque group claims");
    }
    let make_pass = |view: &ShadowOverlayView| {
        PreparedShadowOverlay::prepare(
            world,
            view.view,
            atlas.0,
            budget.checked_sub(started.elapsed())?,
            |entity| lane.claims.get(&entity).copied(),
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
            claims = lane.claims.len(),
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
    let binding = arm
        .prepare(queue, depth, overlay, table, views[0].light_index, 0b1100)
        .ok_or("could not bind the bounded receiver table")?;
    if started.elapsed() >= budget {
        return Err("receiver binding reached its CPU deadline");
    }
    debug!(frame = views[0].frame, atlas = ?atlas, tiles = footprint.tiles().count(),
        overlay = ?target.id(), overlay_bytes, prepare_us = started.elapsed().as_micros() as u64,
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
    // Exercise the same stale-generation gate after real preflight and before any
    // private draw in the native control. The table still selects nothing.
    let target_generation = if receiver.revoke_for_proof {
        receiver.atlas.0 - 1
    } else {
        receiver.atlas.0
    };
    for pass in &receiver.passes {
        let Some(remaining) = receiver.deadline.checked_sub(started.elapsed()) else {
            return;
        };
        let result = pass.encode(
            world,
            &mut ctx,
            ShadowOverlayTarget {
                texture: &receiver.target,
                atlas_generation: target_generation,
                cpu_budget: remaining,
                timestamps: None,
            },
            |_| {},
        );
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(reason) => {
                debug!(
                    frame = receiver.frame,
                    expected = receiver.atlas.0,
                    observed = target_generation,
                    ?reason,
                    "cooked sun optical overlay stayed dormant"
                );
                return;
            }
        };
        if &receipt.view != pass.view()
            || receipt.atlas_generation != receiver.atlas.0
            || receipt.overlay_texture != receiver.target.id()
            || receipt.view.frame != receiver.frame
        {
            return;
        }
        debug!(frame = receiver.frame, layer = receipt.view.layer, texture = ?receipt.overlay_texture,
            excluded = receipt.excluded, draw_commands = receipt.commands.draws,
            encode_us = receipt.encode_time.as_micros() as u64, "cooked sun optical overlay layer recorded");
    }
    if started.elapsed() >= receiver.deadline {
        return;
    }
    receiver.arm.record(&mut ctx);
    info!(frame = receiver.frame, submission = receiver.submission, atlas = ?receiver.atlas,
        overlay = ?receiver.target.id(), c2_layer = receiver.passes[0].view().layer,
        c3_layer = receiver.passes[1].view().layer, encode_us = started.elapsed().as_micros() as u64,
        "cooked sun optical C2/C3 selection armed");
}
