//! One-shot native proof of the actual owned cascade layer on the capture frame.
mod cohort_partition;
mod standing;
mod terrain_omission;
pub(crate) mod witnesses;
use super::{
    Candidates, MirrorCamera, ShadowCamera, linked_mirror_camera, scissored_mirror_c3,
    tile_arena::MeshVariantRequest,
};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    ecs::query::QueryState,
    pbr::{
        LATE_SHADOW_PASS, PlanarShadowFootprints, PlanarWaterCapture, ShadowOverlayView,
        ShadowPassTimeProbe, ShadowView, StaticMeshShadowLods, ViewLightEntities,
        ViewShadowBindings, per_view_shadow_pass, shared_shadow_pass,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems,
        camera::ExtractedCamera,
        render_resource::{LoadOp, Operations, StoreOp},
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        sync_world::MainEntity,
        view::ExtractedView,
    },
};
use std::{fs::OpenOptions, io::Write, path::PathBuf};

#[derive(Resource)]
struct Output {
    path: PathBuf,
    scope: Scope,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    MainC2,
    MainC3,
    MirrorC3,
}

impl Scope {
    fn tag(self) -> &'static str {
        match self {
            Self::MainC2 => "c2",
            Self::MainC3 => "c3",
            Self::MirrorC3 => "mirror_c3",
        }
    }

    fn cascade(self) -> u32 {
        if self == Self::MainC2 { 2 } else { 3 }
    }
}

const SPRUCE_CASTER: &str = "coast-spruce-crown";
const OAK_CASTER: &str = "valley-oak-crown";
const MASK_VARIANTS: [MeshVariantRequest; 2] = [
    MeshVariantRequest {
        mesh_id: SPRUCE_CASTER,
        level: 1,
        paired_indices: false,
    },
    MeshVariantRequest {
        mesh_id: OAK_CASTER,
        level: 1,
        paired_indices: true,
    },
];

pub(super) fn arena_mesh_variants() -> &'static [MeshVariantRequest] {
    if std::env::var_os("MUNDUS_C3_DEPTH_PROBE").is_some()
        && std::env::var_os("MUNDUS_C3_VALLEY_STILL_PNG").is_some()
        && std::env::var_os("MUNDUS_C3_MASK_D32").is_some()
    {
        &MASK_VARIANTS
    } else {
        &[]
    }
}

pub(super) fn install_terrain_omission(app: &mut App) {
    terrain_omission::install(app);
}

pub(super) fn install(app: &mut App) {
    let (scope, path, still) =
        if let Some(path) = std::env::var_os("MUNDUS_MIRROR_C3_FINAL_DEPTH_PROBE") {
            let path = PathBuf::from(path);
            if path.extension().and_then(|ext| ext.to_str()) != Some("d32") {
                error!("MUNDUS_MIRROR_C3_FINAL_DEPTH_PROBE requires a .d32 output path");
                return;
            }
            let still = path.with_extension("png");
            (Scope::MirrorC3, path, Some(still))
        } else if let Some(path) = std::env::var_os("MUNDUS_C2_PAIRED_DEPTH_PROBE") {
            (
                Scope::MainC2,
                path.into(),
                std::env::var_os("MUNDUS_C2_PAIRED_STILL_PNG").map(PathBuf::from),
            )
        } else if let Some(path) = std::env::var_os("MUNDUS_C3_DEPTH_PROBE") {
            (
                Scope::MainC3,
                path.into(),
                std::env::var_os("MUNDUS_C3_VALLEY_STILL_PNG").map(PathBuf::from),
            )
        } else if let Some(path) = std::env::var_os("MUNDUS_C3_PLANAR_OPTICS") {
            if std::env::var_os(crate::route::RECEIVER_FIXTURE_ENV).is_none() {
                error!("MUNDUS_C3_PLANAR_OPTICS requires a standing C3 receiver fixture");
                return;
            }
            standing::install(app, PathBuf::from(path).with_extension("png"));
            return;
        } else {
            return;
        };
    if let Some(png) = still {
        standing::install(app, png);
        if scope == Scope::MainC3 {
            cohort_partition::install(app);
        }
    }
    let render = app.sub_app_mut(RenderApp);
    render
        .insert_resource(Output { path, scope })
        .init_resource::<ShadowPassTimeProbe>()
        .add_systems(
            Core3d,
            sample
                .after(per_view_shadow_pass::<LATE_SHADOW_PASS>)
                .after(shared_shadow_pass::<LATE_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
    if scope == Scope::MirrorC3 {
        render.add_systems(
            Render,
            prepare_mirror_timer
                .after(super::PrepareShadowLods)
                .before(RenderSystems::Render),
        );
    } else {
        render.add_systems(
            Render,
            prepare_timer
                .after(super::PrepareShadowLods)
                .before(RenderSystems::Render),
        );
    }
}

fn prepare_timer(
    c: Res<Candidates>,
    choices: Res<StaticMeshShadowLods>,
    output: Res<Output>,
    cameras: Query<(&MainEntity, &ViewLightEntities)>,
    views: Query<&ExtractedView, super::DirectShadow>,
    device: Res<RenderDevice>,
    mut probe: ResMut<ShadowPassTimeProbe>,
) {
    probe.0 = c
        .capture_frame
        .and_then(|_| {
            if output.scope == Scope::MainC3 {
                return choices.prepared_view();
            }
            let (main, sun) = c.camera_sun?;
            let (_, assigned) = cameras.iter().find(|(camera, _)| camera.id() == main)?;
            assigned.lights.iter().copied().find(|&entity| {
                views.get(entity).is_ok_and(|view| {
                    let id = view.retained_view_entity;
                    id.subview_index == 2 && super::owns_cascade(id, main, sun)
                })
            })
        })
        .and_then(|entity| time_probe(&device, entity, output.scope));
}

fn prepare_mirror_timer(
    world: &mut World,
    cameras: &mut QueryState<ShadowCamera<'static>, With<ExtractedCamera>>,
    mirrors: &mut QueryState<MirrorCamera<'static>, With<ExtractedCamera>>,
) {
    let prepared = (|| {
        let c = world.resource::<Candidates>();
        c.capture_frame?;
        let (main, sun) = c.camera_sun?;
        let eye = cameras
            .iter(world)
            .find(|(_, view, _, _)| super::owns_camera(view.retained_view_entity, main))?;
        let mirror = linked_mirror_camera(world, main, eye.0, mirrors)?;
        let (view, _) = scissored_mirror_c3(world, mirror, sun)?;
        time_probe(world.resource::<RenderDevice>(), view.view, Scope::MirrorC3)
    })();
    world.resource_mut::<ShadowPassTimeProbe>().0 = prepared;
}

fn time_probe(
    device: &RenderDevice,
    entity: Entity,
    scope: Scope,
) -> Option<(Entity, wgpu::QuerySet)> {
    if !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
        warn!("{}_depth_probe no hardware timestamp feature", scope.tag());
        return None;
    }
    Some((
        entity,
        device
            .wgpu_device()
            .create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("far cascade early shadow draw"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
    ))
}

pub(super) const STORE: &str = "
@group(0) @binding(0) var source: texture_depth_2d;
@group(0) @binding(1) var<storage,read_write> words: array<u32>;
@compute @workgroup_size(8,8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(source);
    if any(id.xy >= size) { return; }
    words[id.y * size.x + id.x] = bitcast<u32>(textureLoad(source, vec2<i32>(id.xy), 0));
}";

fn sample(
    world: &World,
    eye: ViewQuery<(
        Entity,
        &ExtractedView,
        &ViewShadowBindings,
        Option<&PlanarWaterCapture>,
    )>,
    candidates: Res<Candidates>,
    choices: Res<StaticMeshShadowLods>,
    shadows: Query<(&ShadowView, &ExtractedView)>,
    (output_path, timer, queue): (Res<Output>, Res<ShadowPassTimeProbe>, Res<RenderQueue>),
    mut issued: Local<bool>,
    mut ctx: RenderContext,
) {
    let scope = output_path.scope;
    let cascade = scope.cascade();
    let tag = scope.tag();
    let target = if scope == Scope::MainC3 {
        choices.prepared_view()
    } else {
        timer.0.as_ref().map(|(view, _)| *view)
    };
    let (Some(frame), Some((main, sun)), Some(entity)) =
        (candidates.capture_frame, candidates.camera_sun, target)
    else {
        return;
    };
    let (camera, eye, bindings, mirror) = eye.into_inner();
    if *issued || eye.retained_view_entity.auxiliary_entity.is_some() {
        return;
    }
    let Ok((shadow, light_view)) = shadows.get(entity) else {
        return;
    };
    let retained = light_view.retained_view_entity;
    let owner = eye.retained_view_entity.main_entity.id();
    if !super::owns_cascade(retained, owner, sun) || retained.subview_index != cascade {
        return;
    }
    let Some(depth) = shadow
        .depth_attachment
        .depth_stencil_views
        .depth_only_view()
    else {
        return;
    };
    let tex = &bindings.directional_light_depth_texture;
    let (width, height) = (tex.width(), tex.height());
    let manifest = if scope == Scope::MirrorC3 {
        let Some(mirror) = mirror
            .filter(|capture| capture.0.eye == main && capture.0.mirror == owner && owner != main)
        else {
            return;
        };
        let Some(view) = ShadowOverlayView::current(world, entity) else {
            return;
        };
        let Some(rect) = world
            .get_resource::<PlanarShadowFootprints>()
            .and_then(|footprints| footprints.scissor(entity, view.frame))
        else {
            return;
        };
        if view.stock_texture != tex.id()
            || view.size != [width, height]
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
        Some(serde_json::json!({
            "mesh_frame": frame, "app_frame": view.frame,
            "eye": main.to_bits(), "mirror": owner.to_bits(), "camera": camera.to_bits(),
            "sun": sun.to_bits(), "water_revision": mirror.0.revision,
            "shadow_view": entity.to_bits(), "stock_texture": format!("{:?}", tex.id()),
            "stock_attachment": format!("{:?}", depth.id()), "light_index": view.light_index,
            "cascade": cascade, "layer": view.layer, "size": view.size,
            "clip_from_world_bits": view.clip_from_world, "raster_rect": rect.to_array(),
        }))
    } else if owner == main {
        None
    } else {
        return;
    };
    let size = u64::from(width) * u64::from(height) * 4;
    let device = ctx.render_device().wgpu_device();
    if tex.format() != wgpu::TextureFormat::Depth32Float
        || tex.sample_count() != 1
        || !tex.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || size > device.limits().max_storage_buffer_binding_size
    {
        error!(
            "{tag}_depth_probe unsupported source format={:?} bytes={size}",
            tex.format()
        );
        return;
    }
    *issued = true;
    let matrix = light_view
        .clip_from_world
        .unwrap_or_else(|| {
            light_view.clip_from_view * light_view.world_from_view.to_matrix().inverse()
        })
        .to_cols_array();
    info!(
        "{tag}_depth_probe_issue frame={frame} owner={owner:?} sun={sun:?} view={entity:?} pass={} size={width}x{height} clip_from_world={matrix:?}",
        shadow.pass_name
    );
    let timing = timer
        .0
        .as_ref()
        .filter(|(target, _)| *target == entity)
        .map(|(_, queries)| (queries, queue.get_timestamp_period()));
    read_depth(
        &mut ctx,
        depth,
        [width, height],
        &output_path.path,
        tag,
        frame,
        manifest,
        timing,
    );
    if let Some(partition) = world.get_resource::<cohort_partition::Partition>()
        && let Err(reason) = partition.capture(world, &mut ctx, entity, frame, &output_path.path)
    {
        error!(frame, reason, "C3 cohort partition capture failed");
    }
}

#[allow(clippy::too_many_arguments)]
fn read_depth(
    ctx: &mut RenderContext,
    depth: &wgpu::TextureView,
    [width, height]: [u32; 2],
    path: &std::path::Path,
    tag: &'static str,
    frame: u64,
    manifest: Option<serde_json::Value>,
    timing: Option<(&wgpu::QuerySet, f32)>,
) {
    let size = u64::from(width) * u64::from(height) * 4;
    let device = ctx.render_device().wgpu_device();
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("C3 depth readback"),
        source: wgpu::ShaderSource::Wgsl(STORE.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("C3 depth readback"),
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: default(),
        cache: None,
    });
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("C3 depth readback"),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let out = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let staging = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("C3 depth readback"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(depth),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: out.as_entire_binding(),
            },
        ],
    });
    let timing = timing.map(|(queries, period)| {
        let small = |usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("C3 timestamps"),
                size: 16,
                usage,
                mapped_at_creation: false,
            })
        };
        (
            (queries, period),
            small(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC),
            small(wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ),
        )
    });
    let encoder = ctx.command_encoder();
    if let Some(((queries, period), resolved, times)) = timing {
        encoder.resolve_query_set(queries, 0..2, &resolved, 0);
        encoder.copy_buffer_to_buffer(&resolved, 0, &times, 0, 16);
        let mapped = times.clone();
        encoder.map_buffer_on_submit(&times, wgpu::MapMode::Read, .., move |result| {
            if let Err(error) = result { error!("{tag}_gpu_ns map failed {error}"); return; }
            let Ok(bytes) = mapped.slice(..).get_mapped_range() else {error!("{tag}_gpu_ns invalid range");return;};
            let start = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let end = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            drop(bytes);
            mapped.unmap();
            if start != 0 && end > start {
                info!("{tag}_gpu_ns frame={frame} start={start} end={end} period_ns={period} elapsed_ns={}", (end-start) as f64 * f64::from(period));
            } else { error!("{tag}_gpu_ns invalid ticks {start} {end}"); }
        });
    }
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("C3 depth readback"),
            ..default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
    }
    encoder.copy_buffer_to_buffer(&out, 0, &staging, 0, size);
    let mapped = staging.clone();
    let path = path.to_owned();
    encoder.map_buffer_on_submit(&staging, wgpu::MapMode::Read, .., move |result| {
        if let Err(error) = result {
            error!("{tag}_depth_probe map failed {error}");
            return;
        }
        let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
            error!("{tag}_depth_probe mapped range failed");
            return;
        };
        let result = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| file.write_all(&bytes))
            .and_then(|()| {
                if let Some(manifest) = manifest {
                    let file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path.with_extension("json"))?;
                    serde_json::to_writer_pretty(file, &manifest).map_err(std::io::Error::other)?;
                }
                Ok(())
            });
        drop(bytes);
        mapped.unmap();
        match result {
            Ok(()) => info!(
                "{tag}_depth_probe_saved frame={frame} bytes={size} path={}",
                path.display()
            ),
            Err(error) => error!("{tag}_depth_probe write failed {error}"),
        }
    });
}

#[test]
fn c3_depth_readback_shader_validates() {
    use wgpu::naga::{
        front::wgsl,
        valid::{Capabilities, ValidationFlags, Validator},
    };
    let module = wgsl::parse_str(STORE).unwrap();
    Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .unwrap();
}
