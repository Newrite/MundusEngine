//! One-shot physical main and linked-mirror C3 readback on a snap-turn hold.
use super::{Candidates, DepthOutput, MirrorCamera, ShadowCamera, SnapStockC3, read_depth};
use crate::{
    render::viewport_depth::hdr_roi::{self, HdrRoi, SnapFrame},
    route::TerrainFlightRoute,
};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    ecs::query::QueryState,
    pbr::{
        LATE_SHADOW_PASS, PlanarShadowFootprints, ShadowOverlayView, ShadowView,
        StaticMeshShadowLods, ViewShadowBindings, per_view_shadow_pass, shared_shadow_pass,
        static_shadow_depth_queued,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        camera::ExtractedCamera,
        render_resource::{LoadOp, Operations, StoreOp},
        renderer::{RenderContext, ViewQuery},
    },
};
use std::{env, path::PathBuf, time::Duration};

#[derive(Resource)]
struct Probe {
    directory: PathBuf,
    hold: u32,
    after: Duration,
    baked: bool,
    current_row: Option<(u64, Duration)>,
    pair: Option<Pair>,
}

struct Pair {
    flight_row: u64,
    elapsed: Duration,
    eye: Entity,
    mirror: Entity,
    sun: Entity,
    stock_control: bool,
    c2_baked: Option<bool>,
    views: [Target; 2],
}

struct Target {
    camera: Entity,
    view: ShadowOverlayView,
    rect: UVec4,
}

pub(super) fn install(app: &mut App) -> bool {
    let Some(directory) = env::var_os("MUNDUS_C3_SNAP_DEPTH_PAIR") else {
        return false;
    };
    let hold = env::var("MUNDUS_C3_SNAP_DEPTH_HOLD")
        .ok()
        .and_then(|value| value.parse::<u32>().ok());
    let after = env::var("MUNDUS_C3_SNAP_DEPTH_AFTER_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    let baked = match env::var("MUNDUS_C3_SNAP_DEPTH_SOURCE").as_deref() {
        Ok("stock") => Some(false),
        Ok("baked") => Some(true),
        _ => None,
    };
    let (Some(hold @ 1..=6), Some(after @ 0..=58), Some(baked)) = (hold, after, baked) else {
        error!(
            "snap C3 probe requires a hold number from 1 to 6, an offset of 0 to 58 seconds, and stock or baked source"
        );
        return true;
    };
    let directory = PathBuf::from(directory);
    if !directory.is_dir() {
        error!("MUNDUS_C3_SNAP_DEPTH_PAIR requires an existing output directory");
        return true;
    }
    let stock_control = env::var("MUNDUS_C3_SNAP_RESTORED_STOCK").as_deref() == Ok("1");
    if stock_control && baked {
        error!("restored stock control requires the stock C3 capture source");
        return true;
    }
    hdr_roi::install(app);
    let render = app.sub_app_mut(RenderApp);
    if stock_control {
        render.init_resource::<SnapStockC3>();
    }
    render
        .insert_resource(Probe {
            directory,
            hold,
            after: Duration::from_secs(after),
            baked,
            current_row: None,
            pair: None,
        })
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            prepare
                .after(super::super::PrepareShadowLods)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Core3d,
            sample
                .after(per_view_shadow_pass::<LATE_SHADOW_PASS>)
                .after(shared_shadow_pass::<LATE_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
    true
}

fn extract(route: Extract<Option<Res<TerrainFlightRoute>>>, mut probe: ResMut<Probe>) {
    probe.current_row = route
        .as_ref()
        .and_then(|route| route.snap_depth_row(probe.hold, probe.after));
}

fn prepare(
    world: &mut World,
    cameras: &mut QueryState<ShadowCamera<'static>, With<ExtractedCamera>>,
    mirrors: &mut QueryState<MirrorCamera<'static>, With<ExtractedCamera>>,
) {
    let probe = world.resource::<Probe>();
    let Some((flight_row, elapsed)) = probe.current_row.filter(|_| probe.pair.is_none()) else {
        return;
    };
    let Some((eye, sun)) = world.resource::<Candidates>().camera_sun else {
        return;
    };
    let prepared_main = world.resource::<StaticMeshShadowLods>().prepared_view();
    let Some(main) = prepared_main.and_then(|entity| ShadowOverlayView::current(world, entity))
    else {
        return;
    };
    let Some((camera, _, lights, _)) = cameras
        .iter(world)
        .find(|(_, view, _, _)| super::super::owns_camera(view.retained_view_entity, eye))
    else {
        return;
    };
    if !lights.lights.contains(&main.view)
        || main.retained.subview_index != 3
        || !super::super::owns_cascade(main.retained, eye, sun)
    {
        return;
    }
    let Some(linked) = super::super::linked_mirror_camera(world, eye, camera, mirrors) else {
        return;
    };
    let (mirror_camera, mirror_owner) = (linked.0, linked.1.retained_view_entity.main_entity.id());
    let Some((mirror, scissor)) = super::super::scissored_mirror_c3(world, linked, sun) else {
        return;
    };
    let stock_control = world.get_resource::<SnapStockC3>();
    if main.frame != mirror.frame
        || main.view == mirror.view
        || static_shadow_depth_queued(world, &main) != probe.baked
        || static_shadow_depth_queued(world, &mirror) != probe.baked
        || stock_control.is_some_and(|control| control.eligible_frame != Some(main.frame))
        || (world.contains_resource::<HdrRoi>() && !main.frame.is_multiple_of(8))
    {
        return;
    }
    let stock_control = stock_control.is_some();
    let mut c2 = lights.lights.iter().filter_map(|&entity| {
        let view = ShadowOverlayView::current(world, entity)?;
        (view.retained.subview_index == 2
            && view.retained.main_entity.id() == sun
            && view.retained.auxiliary_entity == main.retained.auxiliary_entity)
            .then_some(view)
    });
    let c2_baked = c2
        .next()
        .filter(|_| c2.next().is_none())
        .map(|view| static_shadow_depth_queued(world, &view));
    let hdr_frame = SnapFrame {
        eye,
        camera,
        flight_row,
        app_frame: main.frame,
        shadows: [main.view, mirror.view],
        baked: probe.baked,
    };
    if let Some(mut hdr) = world.get_resource_mut::<HdrRoi>() {
        hdr.arm(hdr_frame);
    }
    let [width, height] = main.size;
    world.resource_mut::<Probe>().pair = Some(Pair {
        flight_row,
        elapsed,
        eye,
        mirror: mirror_owner,
        sun,
        stock_control,
        c2_baked,
        views: [
            Target {
                camera,
                view: main,
                rect: UVec4::new(0, 0, width, height),
            },
            Target {
                camera: mirror_camera,
                view: mirror,
                rect: scissor,
            },
        ],
    });
}

fn sample(
    world: &World,
    eye: ViewQuery<(Entity, &ViewShadowBindings)>,
    probe: Res<Probe>,
    shadows: Query<&ShadowView>,
    mut issued: Local<[bool; 2]>,
    mut ctx: RenderContext,
) {
    let Some(pair) = &probe.pair else {
        return;
    };
    let (camera, bindings) = eye.into_inner();
    let Some((index, target)) = pair
        .views
        .iter()
        .enumerate()
        .find(|(_, target)| target.camera == camera)
    else {
        return;
    };
    let view = &target.view;
    if issued[index]
        || ShadowOverlayView::current(world, view.view).as_ref() != Some(view)
        || static_shadow_depth_queued(world, view) != probe.baked
        || index == 1
            && world
                .get_resource::<PlanarShadowFootprints>()
                .and_then(|footprints| footprints.scissor(view.view, view.frame))
                != Some(target.rect)
    {
        return;
    }
    let Ok(shadow) = shadows.get(view.view) else {
        return;
    };
    let Some(depth) = shadow
        .depth_attachment
        .depth_stencil_views
        .depth_only_view()
    else {
        return;
    };
    let texture = &bindings.directional_light_depth_texture;
    let bytes = u64::from(view.size[0]) * u64::from(view.size[1]) * 4;
    if texture.id() != view.stock_texture
        || [texture.width(), texture.height()] != view.size
        || texture.format() != wgpu::TextureFormat::Depth32Float
        || texture.sample_count() != 1
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || bytes
            > ctx
                .render_device()
                .wgpu_device()
                .limits()
                .max_storage_buffer_binding_size
        || !matches!(
            shadow
                .depth_attachment
                .get_attachment(StoreOp::Discard)
                .depth_ops,
            Some(Operations {
                load: LoadOp::Load,
                ..
            })
        )
    {
        return;
    }
    let file = ["main", "mirror"][index];
    let tag = ["snap_main_c3", "snap_mirror_c3"][index];
    let manifest = serde_json::json!({
        "flight_row": pair.flight_row,
        "app_frame": view.frame,
        "hold": probe.hold,
        "hold_elapsed_ms": pair.elapsed.as_millis(),
        "baked": probe.baked,
        "restored_stock_control": pair.stock_control,
        "primary_c2_baked": pair.c2_baked,
        "eye": pair.eye.to_bits(),
        "mirror": pair.mirror.to_bits(),
        "camera": camera.to_bits(),
        "sun": pair.sun.to_bits(),
        "shadow_view": view.view.to_bits(),
        "stock_texture": format!("{:?}", texture.id()),
        "stock_attachment": format!("{:?}", depth.id()),
        "layer": view.layer,
        "light_index": view.light_index,
        "cascade": 3,
        "size": view.size,
        "clip_from_world_bits": view.clip_from_world,
        "depth_bias_bits": view.depth_bias,
        "normal_bias_bits": view.normal_bias,
        "raster_rect": target.rect.to_array(),
    });
    issued[index] = true;
    info!(
        role = file,
        app_frame = view.frame,
        flight_row = pair.flight_row,
        baked = probe.baked,
        "snap C3 physical depth probe issued"
    );
    read_depth(
        &mut ctx,
        depth,
        view.size,
        DepthOutput {
            path: probe.directory.join(format!("{file}.d32")),
            tag,
            frame: u64::from(view.frame),
            manifest: Some(manifest),
        },
    );
    if let Some(hdr) = world.get_resource::<HdrRoi>() {
        hdr.depth_encoded(view.frame, view.view);
    }
}
