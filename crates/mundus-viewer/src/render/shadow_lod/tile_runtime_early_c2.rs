//! Compose independent current C2 recipients with the existing C3 receiver plans.

use super::{
    C2Restore, C3Recipients, C3Views, Early, Offer, Restore, SourceGeneration, WorldBounds, camera,
    cascade,
};
use crate::render::shadow_lod::tile_restore::{C2Eye, C2View};
use bevy::{
    camera::visibility::RenderLayers,
    diagnostic::FrameCount,
    pbr::{
        ExtractedDirectionalLight, LightEntity, StaticShadowDepthGeneration, StaticShadowSeed,
        StaticShadowViewOffer, linked_planar_shadow_camera, offer_static_shadow_depths,
        validate_static_shadow_c3_pair,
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
) -> Result<C3Recipients, &'static str> {
    let c2 = world.contains_resource::<C2Restore>().then(|| {
        world.resource_scope(|world, mut early: Mut<Early>| {
            world.resource_scope(|world, mut c2: Mut<C2Restore>| {
                let started = c2.0.c2_mirror_enabled().then(Instant::now);
                let main = prepare(world, &mut early, &mut c2.0, C2Eye::Primary, started);
                let mirror = started.map(|started| {
                    prepare(world, &mut early, &mut c2.0, C2Eye::Mirror, Some(started))
                });
                [Some(main), mirror]
            })
        })
    });
    let mut views = Vec::with_capacity(4);
    let mut primary = None;
    let restored = c3
        .as_ref()
        .is_ok_and(|offer| matches!(offer.views, C3Views::Restored { .. }));
    let mut c3_status = c3.and_then(
        |Offer {
             generation,
             camera,
             views: sources,
         }| {
            let (main, mirror, check_geometry) = match sources {
                C3Views::Live { main, mirror } => {
                    if !validate_static_shadow_c3_pair(
                        world,
                        generation,
                        camera,
                        &main,
                        mirror.as_ref(),
                    ) {
                        return Err("current physical shadow owner refused the atlas");
                    }
                    (
                        Some(main),
                        mirror,
                        selected.is_some()
                            || c2.is_some()
                            || world.contains_resource::<bevy::pbr::StaticShadowCasterScales>(),
                    )
                }
                C3Views::Restored { main, mirror } => (main, mirror, true),
            };
            primary = Some(camera);
            let proof = world.resource::<Early>();
            let geometry = |seed: &StaticShadowSeed| {
                !check_geometry || super::whole_geometry_current(world, proof, &seed.view)
            };
            let mirror = mirror.filter(|(_, seed)| geometry(seed));
            let mirror_view = mirror.as_ref().map(|(_, seed)| seed.view.view);
            let main = main.filter(|seed| selected.is_none() && geometry(seed));
            let main_view = main.as_ref().map(|seed| seed.view.view);
            for (camera, seed) in [main.map(|seed| (camera, seed)), mirror]
                .into_iter()
                .flatten()
            {
                views.push(StaticShadowViewOffer {
                    camera,
                    generation,
                    seed,
                });
            }
            Ok((main_view, mirror_view))
        },
    );
    if let Some(selected) = selected {
        let mirror = c3_status.as_ref().ok().and_then(|(_, mirror)| *mirror);
        c3_status = selected
            .and_then(|candidate| {
                if primary.is_some_and(|camera| camera != candidate.camera) {
                    return Err("selected and restored C3 eyes disagree");
                }
                primary = Some(candidate.camera);
                let view = candidate.seed.view.view;
                views.push(candidate);
                Ok((Some(view), mirror))
            })
            .or_else(|reason| {
                mirror
                    .filter(|_| restored)
                    .map(|v| (None, Some(v)))
                    .ok_or(reason)
            });
    }
    let c2_status = c2.map(|candidates| {
        candidates.map(|candidate| {
            candidate.map(|result| {
                result.and_then(|(eye, candidate)| {
                    if primary.is_some_and(|camera| camera != eye) {
                        return Err("current C2 and C3 primary cameras disagree");
                    }
                    primary = Some(eye);
                    let view = candidate.seed.view.view;
                    views.push(candidate);
                    Ok(view)
                })
            })
        })
    });
    let accepted = primary.map_or_else(Vec::new, |camera| {
        offer_static_shadow_depths(world, camera, views)
    });
    if let Some(results) = c2_status {
        let c2_status = results.map(|result| {
            result.map(|result| {
                result.and_then(|view| {
                    accepted
                        .contains(&view)
                        .then_some(())
                        .ok_or("current physical C2 view refused the atlas")
                })
            })
        });
        report(world, c2_status);
    }
    super::selected::record_admission(world, &accepted);
    c3_status.and_then(|(main, mirror)| {
        c3_recipients(main, mirror, &accepted)
            .filter(|status| restored || status.primary)
            .ok_or("current physical shadow owner refused the atlas")
    })
}

fn c3_recipients(
    main: Option<Entity>,
    mirror: Option<Entity>,
    accepted: &[Entity],
) -> Option<C3Recipients> {
    let primary = main.is_some_and(|v| accepted.contains(&v));
    let mirror = mirror.is_some_and(|v| accepted.contains(&v));
    (primary || mirror).then_some(C3Recipients { primary, mirror })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_c3_receipts_count_only_exact_accepted_shadow_views() {
        let mut world = World::new();
        let primary = world.spawn_empty().id();
        let mirror = world.spawn_empty().id();
        let c2 = world.spawn_empty().id();
        let recipients = |accepted: &[Entity]| {
            c3_recipients(Some(primary), Some(mirror), accepted)
                .map(|status| (status.primary, status.mirror))
        };
        assert_eq!(recipients(&[c2]), None);
        assert_eq!(recipients(&[c2, mirror]), Some((false, true)));
        assert_eq!(recipients(&[primary]), Some((true, false)));
        assert_eq!(recipients(&[primary, c2, mirror]), Some((true, true)));
    }
}

fn prepare(
    world: &mut World,
    early: &mut Early,
    c2: &mut Restore,
    role: C2Eye,
    shared_start: Option<Instant>,
) -> Result<(Entity, StaticShadowViewOffer), &'static str> {
    let policy = early.policy;
    let budget = Duration::from_micros(u64::from(policy.prepare_budget_us.get()));
    if shared_start.is_some_and(|started| started.elapsed() >= budget) {
        return Err("C2 lookup exceeded its preparation deadline");
    }
    let c3 = world.resource::<Restore>();
    let certified = c3
        .proof_source()
        .ok_or("common C3 writer source is unavailable")?;
    let wanted = c2.c2_proof_source().ok_or("C2 packed atlas is pending")?;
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
    let primary = self::camera(world, eye).ok_or("current primary C2 camera is unavailable")?;
    let camera = match role {
        C2Eye::Primary => primary,
        C2Eye::Mirror => linked_planar_shadow_camera(world, primary)
            .ok_or("current linked mirror C2 camera is unavailable")?,
    };
    let shadow = cascade(world, camera, sun, &early.room_layers, 2)
        .ok_or("current C2 stock view is unavailable")?;
    if matches!(role, C2Eye::Mirror)
        && (world.get::<RenderLayers>(camera) != Some(&early.room_layers)
            || !world
                .get::<RenderLayers>(shadow.view)
                .is_some_and(|layers| layers.intersection(&early.room_layers) == early.room_layers))
    {
        return Err("current mirror C2 layers do not contain the certified room");
    }
    if !super::whole_geometry_current(world, early, &shadow) {
        return Err("C2 atlas differs from the current shadow geometry or fallback");
    }
    let current = C2View { camera, shadow };
    let Some(LightEntity::Directional { light_entity, .. }) =
        world.get::<LightEntity>(current.shadow.view)
    else {
        return Err("current C2 physical light is unavailable");
    };
    let light = world
        .get::<ExtractedDirectionalLight>(*light_entity)
        .ok_or("current C2 sun is unavailable")?;
    let main = world
        .resource::<Restore>()
        .ready(eye, sun, light)
        .ok_or("C3 source no longer matches the current sun")?;
    let active = c2
        .ready_c2((role, &current), light)
        .ok_or("current C2 packed footprint is not resident")?;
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
    let resolve = early.c2_resolve[role.index()]
        .as_mut()
        .ok_or("C2 depth resolve buffers are unavailable")?;
    let started = shared_start.unwrap_or_else(Instant::now);
    let view = &current.shadow;
    let clip = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
    let (footprint, inverse) = grid
        .stock_layer_footprint(clip, view.size, bounds)
        .ok_or("current C2 stock lattice differs from the packed grid")?;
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
            (role, &current),
            submission,
            policy.table_bytes.get() as usize,
        )
        .ok_or("current C2 lookup exceeds coverage or storage grants")?;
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
        return Err("C2 lookup exceeded its preparation deadline");
    }
    Ok((
        primary,
        StaticShadowViewOffer {
            camera,
            generation,
            seed: StaticShadowSeed {
                view: current.shadow,
                covered: early.casters.clone(),
                pipeline: pipeline.clone(),
                inputs,
                tiles,
            },
        },
    ))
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

fn report(world: &mut World, c2: [Option<Result<(), &'static str>>; 2]) {
    let measured = world.contains_resource::<RawGpuPassSpans>();
    let frame = world.resource::<FrameCount>().0;
    let mut early = world.resource_mut::<Early>();
    for (index, (old, new)) in early.c2_last_result.iter_mut().zip(c2).enumerate() {
        if *old == new {
            continue;
        }
        match (index, new) {
            (0, Some(Ok(()))) => info!(frame, "selected packed primary C2 depth before queue"),
            (0, Some(Err(reason))) => info!(
                frame,
                reason, "packed primary C2 retained stock before queue"
            ),
            (_, Some(Ok(()))) => info!(frame, "selected packed mirror C2 depth before queue"),
            (_, Some(Err(reason))) => info!(
                frame,
                reason, "packed mirror C2 retained stock before queue"
            ),
            (_, None) => {}
        };
        *old = new;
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
            .iter_mut()
            .flatten()
            .map(|buffer| buffer.take_upload_bytes())
            .sum::<u64>();
        if c2_resolve + c3_resolve != 0 {
            let retained_table_bytes = early
                .resolve
                .iter()
                .chain(&early.c2_resolve)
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
