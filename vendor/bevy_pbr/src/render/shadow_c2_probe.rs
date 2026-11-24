//! Diagnostic snapshots of the same direct C2 view before and after queueing.

use super::{
    ExtractedDirectionalLight, LightEntity, ShadowOverlayView, StaticShadowDepthGeneration,
    StaticShadowSeed, ViewLightEntities, ViewShadowBindings,
    directional_shadow_source::linked_planar_camera,
};
use crate::{
    PlanarWaterCapture, PlanarWaterReceiver, opaque_snapshot::planar_shadow_bounds::Footprint,
};
use bevy_app::SubApp;
use bevy_ecs::prelude::*;
use bevy_math::Vec3;
use bevy_render::{Render, RenderSystems, render_phase::DrawCommandCensus};

#[derive(Default, Resource)]
struct Probe(Option<[Stamp; 2]>);

pub(super) struct Stamp {
    camera: Entity,
    primary: Entity,
    role: &'static str,
    revision: u64,
    view: ShadowOverlayView,
    rays: [u32; 3],
}

/// Record direct C2 view identity and issued draw counts for the GPU timing ledger.
pub fn install_c2_shadow_lattice_probe(app: &mut SubApp) {
    app.init_resource::<Probe>()
        .add_systems(Render, prepare.in_set(RenderSystems::PrepareViews));
}

fn prepare(world: &mut World) {
    let pair = (|| {
        let (primary, receiver) = world
            .query::<(Entity, &PlanarWaterReceiver)>()
            .single(world)
            .ok()?;
        let link = receiver.0;
        let mut mirrors = world.query::<(Entity, &PlanarWaterCapture)>();
        let mut linked = mirrors
            .iter(world)
            .filter_map(|(camera, capture)| (capture.0 == link).then_some(camera));
        let mirror = linked.next()?;
        if linked.next().is_some() || !linked_planar_camera(world, primary, mirror) {
            return None;
        }
        let stamp = |camera, owner, role| {
            let texture = world
                .get::<ViewShadowBindings>(camera)?
                .directional_light_depth_texture
                .id();
            let mut views = world
                .get::<ViewLightEntities>(camera)?
                .lights
                .iter()
                .filter_map(|&view| ShadowOverlayView::current(world, view))
                .filter(|view| {
                    view.retained.subview_index == 2
                        && view.retained.auxiliary_entity.map(|entity| entity.id()) == Some(owner)
                        && view.stock_texture == texture
                });
            let view = views.next()?;
            let rays = current_rays(world, view.view)?;
            views.next().is_none().then_some(Stamp {
                camera,
                primary,
                role,
                revision: link.revision,
                view,
                rays,
            })
        };
        let main = stamp(primary, link.eye, "main")?;
        let reflected = stamp(mirror, link.mirror, "mirror")?;
        (main.view.retained.main_entity == reflected.view.retained.main_entity)
            .then_some([main, reflected])
    })();
    world.resource_mut::<Probe>().0 = pair;
}

fn current_rays(world: &World, shadow: Entity) -> Option<[u32; 3]> {
    let LightEntity::Directional { light_entity, .. } = world.get::<LightEntity>(shadow)? else {
        return None;
    };
    let light = world.get::<ExtractedDirectionalLight>(*light_entity)?;
    Some(
        (light.transform.rotation() * Vec3::NEG_Z)
            .to_array()
            .map(f32::to_bits),
    )
}

pub(super) fn current(world: &World, camera: Entity, shadow: Entity) -> Option<&Stamp> {
    let stamp = world
        .get_resource::<Probe>()?
        .0
        .as_ref()?
        .iter()
        .find(|stamp| stamp.camera == camera && stamp.view.view == shadow)?;
    (ShadowOverlayView::current(world, shadow).as_ref() == Some(&stamp.view)
        && current_rays(world, shadow) == Some(stamp.rays)
        && world.get::<PlanarWaterReceiver>(stamp.primary)?.0.revision == stamp.revision
        && world
            .get::<ViewShadowBindings>(camera)?
            .directional_light_depth_texture
            .id()
            == stamp.view.stock_texture
        && (camera == stamp.primary || linked_planar_camera(world, stamp.primary, camera)))
    .then_some(stamp)
}

pub(super) fn record(
    stamp: &Stamp,
    footprint: Footprint,
    seed: Option<(&StaticShadowSeed, StaticShadowDepthGeneration)>,
    commands: &DrawCommandCensus,
) {
    let view = &stamp.view;
    let Some(camera) = view.retained.auxiliary_entity else {
        return;
    };
    let raster = match footprint {
        Footprint::Full => [0, 0, view.size[0], view.size[1]],
        Footprint::Scissor(rect) => rect.to_array(),
        Footprint::ClearOnly => return,
    };
    let source = if seed.is_some() { "packed" } else { "stock" };
    tracing::info!(
        target: "mundus_c2_lattice",
        "c2_lattice_record app_frame={} role={} camera={} size={:?} clip_bits={:?} raster={:?} rays={:?} source={} shadow_view={} retained_light={} revision={} texture={:?} layer={} depth_bias_bits={} normal_bias_bits={} queued_atlas={:?} atlas_revision={} tiles={} covered={} draws={} direct={} indirect={} raw={}",
        view.frame, stamp.role, camera.id().to_bits(), view.size, view.clip_from_world,
        raster, stamp.rays, source, view.view.to_bits(), view.retained.main_entity.id().to_bits(),
        stamp.revision, view.stock_texture, view.layer, view.depth_bias, view.normal_bias,
        seed.map(|(_, generation)| generation.atlas),
        seed.map_or(0, |(_, generation)| generation.revision.get()),
        seed.map_or(0, |(seed, _)| seed.tiles.get()),
        seed.map_or(0, |(seed, _)| seed.covered.len()),
        commands.draws, commands.direct_draws, commands.indexed_indirect_draws, commands.raw_accesses,
    );
}
