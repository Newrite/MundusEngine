//! Compose a primary C2 seed with the established C3 receiver pair.

use super::{C2Restore, Early, Offer, Restore, SourceGeneration, WorldBounds, camera, cascade};
use bevy::{
    diagnostic::FrameCount,
    pbr::{
        ExtractedDirectionalLight, LightEntity, StaticShadowDepthGeneration, StaticShadowSeed,
        StaticShadowViewOffer, offer_static_shadow_depths, validate_static_shadow_c3_pair,
    },
    prelude::*,
    render::{diagnostic::RawGpuPassSpans, renderer::RenderDevice},
};
use mundus_world::shadow_atlas::AtlasIdentity;
use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) fn offer(
    world: &mut World,
    c3: Result<Offer, &'static str>,
    selected: Option<Result<StaticShadowViewOffer, &'static str>>,
) -> Result<bool, &'static str> {
    let c2 = world.contains_resource::<C2Restore>().then(|| {
        world.resource_scope(|world, mut early: Mut<Early>| {
            world.resource_scope(|world, mut c2: Mut<C2Restore>| {
                prepare(world, &mut early, &mut c2.0)
            })
        })
    });
    let mut views = Vec::with_capacity(3);
    let mut primary = None;
    let mut c3_status = c3.and_then(|(generation, camera, seed, mirror)| {
        if !validate_static_shadow_c3_pair(world, generation, camera, &seed, mirror.as_ref()) {
            return Err("current physical shadow owner refused the atlas");
        }
        primary = Some(camera);
        let main_view = seed.view.view;
        let mirror_view = mirror.as_ref().map(|(_, seed)| seed.view.view);
        let main = selected.is_none().then_some((camera, seed));
        for (camera, seed) in [main, mirror].into_iter().flatten() {
            views.push(StaticShadowViewOffer {
                camera,
                generation,
                seed,
            });
        }
        Ok((main_view, mirror_view))
    });
    if let Some(selected) = selected {
        let mirror = c3_status.as_ref().ok().and_then(|(_, mirror)| *mirror);
        c3_status = selected.and_then(|candidate| {
            if primary.is_some_and(|camera| camera != candidate.camera) {
                return Err("selected and restored C3 eyes disagree");
            }
            primary = Some(candidate.camera);
            let view = candidate.seed.view.view;
            views.push(candidate);
            Ok((view, mirror))
        });
    }
    let c2_status = c2.map(|result| {
        result.and_then(|candidate| {
            if primary.is_some_and(|camera| camera != candidate.camera) {
                return Err("current C2 and C3 primary cameras disagree");
            }
            primary = Some(candidate.camera);
            let view = candidate.seed.view.view;
            views.push(candidate);
            Ok(view)
        })
    });
    let accepted = primary.map_or_else(Vec::new, |camera| {
        offer_static_shadow_depths(world, camera, views)
    });
    if let Some(result) = c2_status {
        let c2_status = result.and_then(|view| {
            accepted
                .contains(&view)
                .then_some(())
                .ok_or("current physical primary C2 view refused the atlas")
        });
        report(world, c2_status);
    }
    super::selected::record_admission(world, &accepted);
    c3_status.and_then(|(main, mirror)| {
        (accepted.contains(&main) && mirror.is_none_or(|mirror| accepted.contains(&mirror)))
            .then_some(mirror.is_some())
            .ok_or("current physical shadow owner refused the atlas")
    })
}

fn prepare(
    world: &mut World,
    early: &mut Early,
    c2: &mut Restore,
) -> Result<StaticShadowViewOffer, &'static str> {
    let c3 = world.resource::<Restore>();
    let certified = c3
        .proof_source()
        .ok_or("common C3 writer source is unavailable")?;
    let wanted = c2
        .c2_proof_source()
        .ok_or("primary C2 packed atlas is pending")?;
    let placements = certified.caster.source.placements();
    if wanted.eye != certified.eye
        || wanted.sun != certified.sun
        || wanted.room != certified.room
        || !Arc::ptr_eq(placements, wanted.caster.source.placements())
        || certified.caster.mesh_slots != wanted.caster.mesh_slots
        || certified.caster.alpha_slots != wanted.caster.alpha_slots
    {
        return Err("C2 and C3 caster certificates do not share an authored writer domain");
    }
    if !early.authority.current(placements, wanted.room)
        || early.source != Some((SourceGeneration::Restored(certified.texture), wanted.room))
        || !early.membership_current
    {
        return Err("common current authored writer membership is unavailable");
    }
    if let Some(reason) = early.asset_wait.or(early.member_wait).or(early.stock_wait) {
        return Err(reason);
    }
    if !world
        .resource::<RenderDevice>()
        .features()
        .contains(wgpu::Features::DEPTH_CLIP_CONTROL)
    {
        return Err("complete source requires hardware directional unclipped depth");
    }
    let eye = wanted.eye;
    let sun = wanted.sun;
    let bounds = placements.space().bounds;
    let bounds = WorldBounds::new(bounds.min.map(f64::from), bounds.max.map(f64::from))
        .ok_or("invalid authored receiver domain")?;
    let camera = self::camera(world, eye).ok_or("current primary C2 camera is unavailable")?;
    let view = cascade(world, camera, sun, &early.room_layers, 2)
        .ok_or("current primary C2 stock view is unavailable")?;
    let Some(LightEntity::Directional { light_entity, .. }) = world.get::<LightEntity>(view.view)
    else {
        return Err("current primary C2 physical light is unavailable");
    };
    let light = world
        .get::<ExtractedDirectionalLight>(*light_entity)
        .ok_or("current primary C2 sun is unavailable")?;
    let main = world
        .resource::<Restore>()
        .ready(eye, sun, light)
        .ok_or("C3 source no longer matches the current sun")?;
    let active = c2
        .ready_c2(eye, sun, light, view.frame)
        .ok_or("current primary C2 packed footprint is not resident")?;
    if main.key.texture == active.key.texture || !same_raster(main.identity, active.identity) {
        return Err("C2 and C3 physical source identities disagree");
    }
    let key = active.key;
    let generation = StaticShadowDepthGeneration {
        atlas: key.texture,
        revision: key.revision.ok_or("current C2 atlas revision is invalid")?,
        rays: active.identity.raster_sun_bits,
    };
    let grid = active.grid.clone();
    let pipeline = early
        .pipeline
        .as_ref()
        .ok_or("C2 depth resolve pipeline is unavailable")?;
    let resolve = early
        .c2_resolve
        .as_mut()
        .ok_or("C2 depth resolve buffers are unavailable")?;
    let policy = early.policy;
    let started = Instant::now();
    let budget = Duration::from_micros(u64::from(policy.prepare_budget_us.get()));
    let clip = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
    let (footprint, inverse) = grid
        .stock_layer_footprint(clip, view.size, bounds)
        .ok_or("current primary C2 stock lattice differs from the packed grid")?;
    let tiles = NonZeroU32::new(
        u32::try_from(footprint.tiles().count()).map_err(|_| "C2 footprint overflow")?,
    )
    .ok_or("empty C2 lookup grid")?;
    let submission = early.restored_submission;
    early.c2_reader = Some((key, submission));
    let (depth, table) = c2
        .receiver_c2(
            key,
            light,
            &footprint,
            view.frame,
            submission,
            policy.table_bytes.get() as usize,
        )
        .ok_or("current primary C2 lookup exceeds coverage or storage grants")?;
    let inputs = resolve.bind(
        world,
        pipeline,
        key.texture,
        &depth,
        table,
        inverse,
        view.size,
    );
    if started.elapsed() >= budget {
        return Err("primary C2 lookup exceeded its preparation deadline");
    }
    Ok(StaticShadowViewOffer {
        camera,
        generation,
        seed: StaticShadowSeed {
            view,
            covered: early.casters.clone(),
            pipeline: pipeline.clone(),
            inputs,
            tiles,
        },
    })
}

fn same_raster(c3: &AtlasIdentity, c2: &AtlasIdentity) -> bool {
    c3.packed_input == c2.packed_input
        && c3.world == c2.world
        && c3.space == c2.space
        && c3.raster_sun_bits == c2.raster_sun_bits
        && c3.policy == c2.policy
        && c3.grid.basis_bits == c2.grid.basis_bits
        && c3.grid.core_texels == c2.grid.core_texels
        && c3.grid.apron_texels == c2.grid.apron_texels
        && c3.grid.texel_meters_bits != c2.grid.texel_meters_bits
        && c3.depth_format == c2.depth_format
        && c3.depth_convention == c2.depth_convention
        && c3.producer_version == c2.producer_version
}

fn report(world: &mut World, c2: Result<(), &'static str>) {
    let measured = world.contains_resource::<RawGpuPassSpans>();
    let frame = world.resource::<FrameCount>().0;
    let mut early = world.resource_mut::<Early>();
    if early.c2_last_result != Some(c2) {
        match c2 {
            Ok(()) => info!(frame, "selected packed primary C2 depth before queue"),
            Err(reason) => info!(
                frame,
                reason, "packed primary C2 retained stock before queue"
            ),
        }
        early.c2_last_result = Some(c2);
    }
    if measured {
        let c3_resolve = early
            .resolve
            .iter_mut()
            .flatten()
            .map(|buffer| buffer.take_upload_bytes())
            .sum::<u64>();
        let c2_resolve = early
            .c2_resolve
            .as_mut()
            .map_or(0, |buffer| buffer.take_upload_bytes());
        if c2_resolve + c3_resolve != 0 {
            let retained_table_bytes = early
                .resolve
                .iter()
                .chain(std::iter::once(&early.c2_resolve))
                .flatten()
                .filter_map(|resolve| resolve.previous_table.as_ref())
                .map(|table| table.bytes().len() as u64)
                .sum::<u64>();
            info!(
                frame,
                c2_resolve,
                c3_resolve,
                total_resolve_upload_bytes = c2_resolve + c3_resolve,
                retained_table_bytes,
                "composed packed shadow resolve buffers written"
            );
        }
    }
}
