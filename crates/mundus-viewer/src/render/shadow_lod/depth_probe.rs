//! One-shot native proof of the actual owned cascade layer on the capture frame.
mod standing;
pub(crate) mod witnesses;
use super::{Candidates, tile_arena::MeshVariantRequest};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems},
    pbr::{
        LATE_SHADOW_PASS, ShadowPassTimeProbe, ShadowView, StaticMeshShadowLods, ViewLightEntities,
        ViewShadowBindings, per_view_shadow_pass, shared_shadow_pass,
    },
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems,
        renderer::{RenderContext, RenderDevice, RenderQueue, ViewQuery},
        sync_world::MainEntity,
        view::ExtractedView,
    },
};
use std::{fs::OpenOptions, io::Write, path::PathBuf};

#[derive(Resource)]
struct Output {
    path: PathBuf,
    cascade: u32,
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

pub(super) fn install(app: &mut App) {
    let c2 = std::env::var_os("MUNDUS_C2_PAIRED_DEPTH_PROBE");
    let cascade = if c2.is_some() { 2 } else { 3 };
    let Some(path) = c2.or_else(|| std::env::var_os("MUNDUS_C3_DEPTH_PROBE")) else {
        return;
    };
    let still = if cascade == 2 {
        "MUNDUS_C2_PAIRED_STILL_PNG"
    } else {
        "MUNDUS_C3_VALLEY_STILL_PNG"
    };
    if let Some(png) = std::env::var_os(still) {
        standing::install(app, png.into());
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(Output {
            path: path.into(),
            cascade,
        })
        .init_resource::<ShadowPassTimeProbe>()
        .add_systems(
            Render,
            prepare_timer
                .after(super::PrepareShadowLods)
                .before(RenderSystems::Render),
        )
        .add_systems(
            Core3d,
            sample
                .after(per_view_shadow_pass::<LATE_SHADOW_PASS>)
                .after(shared_shadow_pass::<LATE_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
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
            if output.cascade == 3 {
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
        .and_then(|entity| {
            if !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
                warn!(
                    "c{}_depth_probe no hardware timestamp feature",
                    output.cascade
                );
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
        });
}

const STORE: &str = "
@group(0) @binding(0) var source: texture_depth_2d;
@group(0) @binding(1) var<storage,read_write> words: array<u32>;
@compute @workgroup_size(8,8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(source);
    if any(id.xy >= size) { return; }
    words[id.y * size.x + id.x] = bitcast<u32>(textureLoad(source, vec2<i32>(id.xy), 0));
}";

fn sample(
    eye: ViewQuery<(&ExtractedView, &ViewShadowBindings)>,
    candidates: Res<Candidates>,
    choices: Res<StaticMeshShadowLods>,
    shadows: Query<(&ShadowView, &ExtractedView)>,
    (output_path, timer, queue): (Res<Output>, Res<ShadowPassTimeProbe>, Res<RenderQueue>),
    mut issued: Local<bool>,
    mut ctx: RenderContext,
) {
    let cascade = output_path.cascade;
    let target = if cascade == 3 {
        choices.prepared_view()
    } else {
        timer.0.as_ref().map(|(view, _)| *view)
    };
    let (Some(frame), Some((main, sun)), Some(entity)) =
        (candidates.capture_frame, candidates.camera_sun, target)
    else {
        return;
    };
    let (eye, bindings) = eye.into_inner();
    if *issued
        || eye.retained_view_entity.main_entity.id() != main
        || eye.retained_view_entity.auxiliary_entity.is_some()
    {
        return;
    }
    let Ok((shadow, light_view)) = shadows.get(entity) else {
        return;
    };
    let retained = light_view.retained_view_entity;
    if !super::owns_cascade(retained, main, sun) || retained.subview_index != cascade {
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
    let size = u64::from(width) * u64::from(height) * 4;
    let device = ctx.render_device().wgpu_device();
    if tex.format() != wgpu::TextureFormat::Depth32Float
        || tex.sample_count() != 1
        || !tex.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || size > device.limits().max_storage_buffer_binding_size
    {
        error!(
            "c{cascade}_depth_probe unsupported source format={:?} bytes={size}",
            tex.format()
        );
        return;
    }
    *issued = true;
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
    let timing = timer
        .0
        .as_ref()
        .filter(|(target, _)| *target == entity)
        .map(|(_, queries)| {
            let small = |usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("C3 timestamps"),
                    size: 16,
                    usage,
                    mapped_at_creation: false,
                })
            };
            (
                queries,
                small(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC),
                small(wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ),
            )
        });
    let encoder = ctx.command_encoder();
    if let Some((queries, resolved, times)) = timing {
        encoder.resolve_query_set(queries, 0..2, &resolved, 0);
        encoder.copy_buffer_to_buffer(&resolved, 0, &times, 0, 16);
        let mapped = times.clone();
        let period = queue.get_timestamp_period();
        encoder.map_buffer_on_submit(&times, wgpu::MapMode::Read, .., move |result| {
            if let Err(error) = result { error!("c{cascade}_gpu_ns map failed {error}"); return; }
            let Ok(bytes) = mapped.slice(..).get_mapped_range() else {error!("c{cascade}_gpu_ns invalid range");return;};
            let start = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let end = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            drop(bytes);
            mapped.unmap();
            if start != 0 && end > start {
                info!("c{cascade}_gpu_ns frame={frame} start={start} end={end} period_ns={period} elapsed_ns={}", (end-start) as f64 * f64::from(period));
            } else { error!("c{cascade}_gpu_ns invalid ticks {start} {end}"); }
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
    let path = output_path.path.clone();
    let matrix = light_view
        .clip_from_world
        .unwrap_or_else(|| {
            light_view.clip_from_view * light_view.world_from_view.to_matrix().inverse()
        })
        .to_cols_array();
    info!(
        "c{cascade}_depth_probe_issue frame={frame} owner={main:?} sun={sun:?} view={entity:?} pass={} size={width}x{height} clip_from_world={matrix:?}",
        shadow.pass_name
    );
    encoder.map_buffer_on_submit(&staging, wgpu::MapMode::Read, .., move |result| {
        if let Err(error) = result {
            error!("c{cascade}_depth_probe map failed {error}");
            return;
        }
        let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
            error!("c{cascade}_depth_probe mapped range failed");
            return;
        };
        let result = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| file.write_all(&bytes));
        drop(bytes);
        mapped.unmap();
        match result {
            Ok(()) => info!(
                "c{cascade}_depth_probe_saved frame={frame} bytes={size} path={}",
                path.display()
            ),
            Err(error) => error!("c{cascade}_depth_probe write failed {error}"),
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
