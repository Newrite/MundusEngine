//! Captures the ordinary packed directional C2 pass, its commands, and physical depth.
//! Run with `dx12|vulkan counted|direct-sequence|ordinary-direct [--validation-off]`.

use bevy::{
    app::PluginsState,
    camera::{RenderTarget, ScalingMode, primitives::Aabb, visibility::NoAutoAabb},
    core_pipeline::{Core3d, Core3dSystems},
    light::{CascadeShadowConfigBuilder, DirectionalLightShadowMap},
    math::Affine3A,
    pbr::{
        DirectionalPackedDrawProbe, DirectionalPackedDrawReceipt, DirectionalPackedSubmission,
        EARLY_SHADOW_PASS, ShadowOverlayView, StaticGpuSceneBudget, StaticMeshInstances,
        ViewLightEntities, ViewShadowBindings, per_view_shadow_pass,
    },
    prelude::*,
    render::{
        RenderApp, RenderPlugin,
        dedicated_memory::{DedicatedGpuBudget, DedicatedGpuLease},
        pipelined_rendering::PipelinedRenderingPlugin,
        renderer::{RenderAdapterInfo, RenderContext, RenderDevice, ViewQuery},
        settings::WgpuSettings,
        view::{ExtractedView, NoIndirectDrawing},
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use serde_json::json;
use std::{
    error::Error,
    sync::{Arc, Mutex},
    time::Duration,
};

const SIDE: u32 = 128;
const CASCADE: u32 = 2;
const DEPTH_BYTES: u64 = SIDE as u64 * SIDE as u64 * 4;
const CENTERS: [Vec3; 4] = [
    Vec3::new(-3., 0., 4.),
    Vec3::new(-1., 0., 5.),
    Vec3::new(1., 0., 6.),
    Vec3::new(3., 0., 7.),
];
const CASES: [(&str, u8); 5] = [
    ("dense", 0b1101),
    ("sparse", 0b1010),
    ("empty", 0),
    ("repopulated", 0b0101),
    ("singleton", 0b1000),
];

type Samples = Arc<Mutex<Option<Result<Sample, String>>>>;

#[derive(Resource)]
struct Capture {
    eye: Entity,
    sun: Entity,
    require_packed: bool,
    pending: Mutex<bool>,
    result: Samples,
}

struct Sample {
    receipt: DirectionalPackedDrawReceipt,
    coordinates: [[u32; 2]; 4],
    expected_depths: [f32; 4],
    raw_depths: [u32; 4],
    raw_arguments: Vec<u32>,
}

struct Lease;
impl DedicatedGpuLease for Lease {
    fn confirm(&mut self) {}
    fn retire(&mut self) {}
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let usage = "usage: packed_directional_identity dx12|vulkan counted|direct-sequence|ordinary-direct [--validation-off]";
    let [backend, method, options @ ..] = args.as_slice() else {
        return Err(usage.into());
    };
    let backends = match backend.as_str() {
        "dx12" => wgpu::Backends::DX12,
        "vulkan" => wgpu::Backends::VULKAN,
        _ => return Err(usage.into()),
    };
    let method = match method.as_str() {
        "counted" => Some(DirectionalPackedSubmission::Counted),
        "direct-sequence" => Some(DirectionalPackedSubmission::DirectSequence),
        "ordinary-direct" => None,
        _ => return Err(usage.into()),
    };
    if (std::env::var("MUNDUS_STATIC_GPU_SCENE").as_deref() == Ok("direct")) != method.is_none() {
        return Err(
            "set MUNDUS_STATIC_GPU_SCENE=direct only for the ordinary-direct control".into(),
        );
    }
    let indirect_validation = match options {
        [] => true,
        [arg] if arg == "--validation-off" => false,
        _ => return Err(usage.into()),
    };
    let mut settings = WgpuSettings {
        backends: Some(backends),
        ..default()
    };
    settings
        .instance_flags
        .insert(wgpu::InstanceFlags::VALIDATION);
    settings.instance_flags.set(
        wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL,
        indirect_validation,
    );
    let flags = settings.instance_flags;
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: ExitCondition::DontExit,
                ..default()
            })
            .set(RenderPlugin {
                render_creation: settings.into(),
                synchronous_pipeline_compilation: true,
                ..default()
            })
            .disable::<WinitPlugin>()
            .disable::<PipelinedRenderingPlugin>(),
    );
    app.insert_resource(DirectionalLightShadowMap {
        size: SIDE as usize,
    });
    let (eye, sun, owners) = setup(app.world_mut());
    let result = Samples::default();
    app.sub_app_mut(RenderApp)
        .insert_resource(DirectionalPackedDrawProbe::new(eye, sun, CASCADE))
        .insert_resource(Capture {
            eye,
            sun,
            require_packed: method.is_some(),
            pending: Mutex::new(false),
            result: result.clone(),
        })
        .insert_resource(StaticGpuSceneBudget(Arc::new(DedicatedGpuBudget::new(
            |bytes| {
                (bytes <= 4 * 1024 * 1024).then(|| Box::new(Lease) as Box<dyn DedicatedGpuLease>)
            },
            || 0,
        ))))
        .add_systems(
            Core3d,
            capture
                .after(per_view_shadow_pass::<EARLY_SHADOW_PASS>)
                .before(Core3dSystems::MainPass),
        );
    while app.plugins_state() == PluginsState::Adding {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
    let render = app.sub_app(RenderApp).world();
    let adapter = render.resource::<RenderAdapterInfo>();
    let device = render.resource::<RenderDevice>();
    println!(
        "{}",
        json!({
            "adapter": adapter.name, "backend": format!("{:?}", adapter.backend),
            "vendor": adapter.vendor, "device": adapter.device,
            "driver": adapter.driver, "driver_info": adapter.driver_info,
            "instance_flags": format!("{flags:?}"), "enabled_features": format!("{:?}", device.features()),
            "expected_multi_command_method": method.map_or_else(|| "OrdinaryDirect".to_owned(), |method| format!("{method:?}")),
            "cascade": CASCADE,
        })
    );
    let mut passed = true;
    for (name, mask) in CASES {
        for (index, owner) in owners.into_iter().enumerate() {
            let visible = mask & (1 << index) != 0;
            *app.world_mut().get_mut::<Visibility>(owner).unwrap() = if visible {
                Visibility::Visible
            } else {
                Visibility::Hidden
            };
        }
        for _ in 0..8 {
            app.update();
        }
        {
            let capture = app.sub_app(RenderApp).world().resource::<Capture>();
            *capture.pending.lock().unwrap() = true;
        }
        app.update();
        app.sub_app(RenderApp)
            .world()
            .resource::<RenderDevice>()
            .wgpu_device()
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(10)),
            })?;
        let sample = result
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| format!("no physical directional shadow capture for {name}"))??;
        passed &= report(name, mask, method, sample);
    }
    if !passed {
        return Err(
            "packed directional shadow identities or physical commands disagree with the oracle"
                .into(),
        );
    }
    Ok(())
}

fn setup(world: &mut World) -> (Entity, Entity, [Entity; 4]) {
    let target = world
        .resource_mut::<Assets<Image>>()
        .add(Image::new_target_texture(
            SIDE,
            SIDE,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
        ));
    let eye = world
        .spawn((
            Camera3d::default(),
            RenderTarget::Image(target.into()),
            NoIndirectDrawing,
            Msaa::Off,
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: 8.,
                },
                far: 40.,
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_xyz(0., 0., 12.),
        ))
        .id();
    let sun = world
        .spawn((
            DirectionalLight {
                shadow_maps_enabled: true,
                shadow_depth_bias: 0.,
                shadow_normal_bias: 0.,
                ..default()
            },
            CascadeShadowConfigBuilder {
                num_cascades: 4,
                first_cascade_far_bound: 1.,
                maximum_distance: 30.,
                ..default()
            }
            .build(),
            Transform::IDENTITY,
        ))
        .id();
    let mesh = world
        .resource_mut::<Assets<Mesh>>()
        .add(Rectangle::new(0.85, 1.));
    let material = world
        .resource_mut::<Assets<StandardMaterial>>()
        .add(StandardMaterial {
            cull_mode: None,
            ..default()
        });
    let mut groups = CENTERS.map(|point| {
        StaticMeshInstances::new(Arc::new([Affine3A::from_translation(point)])).unwrap()
    });
    StaticMeshInstances::assign_pages(groups.iter_mut(), 4);
    let mut groups = groups.into_iter();
    let owners = std::array::from_fn(|index| {
        let group = groups.next().unwrap();
        let row = index as u32;
        assert_eq!(group.instance_range(), row..row + 1);
        assert_eq!(group.page_instance_count(), 4);
        let center = CENTERS[index];
        let half = Vec3::new(0.425, 0.5, 0.01);
        world
            .spawn((
                Mesh3d(mesh.clone()),
                MeshMaterial3d(material.clone()),
                group,
                NoAutoAabb,
                Aabb::from_min_max(center - half, center + half),
            ))
            .id()
    });
    (eye, sun, owners)
}

fn capture(
    world: &World,
    eye: ViewQuery<(&ExtractedView, &ViewLightEntities, &ViewShadowBindings)>,
    mut context: RenderContext,
) {
    let capture = world.resource::<Capture>();
    let (eye, lights, bindings) = eye.into_inner();
    if eye.retained_view_entity.main_entity.id() != capture.eye
        || !std::mem::take(&mut *capture.pending.lock().unwrap())
    {
        return;
    }
    let Some(view) = lights.lights.iter().find_map(|&entity| {
        ShadowOverlayView::current(world, entity).filter(|view| {
            view.retained.main_entity.id() == capture.sun && view.retained.subview_index == CASCADE
        })
    }) else {
        *capture.result.lock().unwrap() = Some(Err("no physical C2 view".into()));
        return;
    };
    let receipt = world
        .resource::<DirectionalPackedDrawProbe>()
        .take()
        .filter(|receipt| receipt.view == view.view && receipt.frame == view.frame);
    if receipt.is_some() != capture.require_packed {
        *capture.result.lock().unwrap() = Some(Err(format!(
            "ordinary C2 frame {} packed path observed {}, wanted {}",
            view.frame,
            receipt.is_some(),
            capture.require_packed,
        )));
        return;
    }
    let receipt = receipt.unwrap_or_else(|| DirectionalPackedDrawReceipt {
        view: view.view,
        frame: view.frame,
        runs: Vec::new(),
        arguments: None,
    });
    let depth = &bindings.directional_light_depth_texture;
    assert_eq!(depth.id(), view.stock_texture);
    assert_eq!(view.size, [SIDE; 2]);
    let clip_from_world = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
    let points = CENTERS.map(|point| clip_from_world.project_point3(point));
    let expected_depths = points.map(|point| point.z);
    assert!(
        expected_depths
            .iter()
            .all(|depth| (0.01..0.99).contains(depth))
    );
    let coordinates = points.map(|point| {
        let pixel = (Vec2::new(point.x, -point.y) * 0.5 + Vec2::splat(0.5)) * SIDE as f32;
        assert!(pixel.min_element() >= 0. && pixel.max_element() < SIDE as f32);
        pixel.as_uvec2().to_array()
    });
    let layer = depth.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2),
        aspect: wgpu::TextureAspect::DepthOnly,
        base_array_layer: view.layer,
        array_layer_count: Some(1),
        ..default()
    });
    copy_depth(
        &mut context,
        &layer,
        receipt,
        coordinates,
        expected_depths,
        capture.result.clone(),
    );
}

fn copy_depth(
    context: &mut RenderContext,
    layer: &wgpu::TextureView,
    receipt: DirectionalPackedDrawReceipt,
    coordinates: [[u32; 2]; 4],
    expected_depths: [f32; 4],
    result: Samples,
) {
    let device = context.render_device().wgpu_device();
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("read the ordinary directional layer"),
        source: wgpu::ShaderSource::Wgsl(
            "
            @group(0) @binding(0) var source: texture_depth_2d;
            @group(0) @binding(1) var<storage, read_write> words: array<u32>;
            @compute @workgroup_size(8, 8)
            fn read(@builtin(global_invocation_id) id: vec3<u32>) {
                let size = textureDimensions(source);
                if all(id.xy < size) {
                    let value = textureLoad(source, vec2<i32>(id.xy), 0);
                    words[id.y * size.x + id.x] = bitcast<u32>(value);
                }
            }
        "
            .into(),
        ),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("read the ordinary directional layer"),
        layout: None,
        module: &shader,
        entry_point: Some("read"),
        compilation_options: default(),
        cache: None,
    });
    let plane = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("directional depth words"),
        size: DEPTH_BYTES,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("directional capture"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(layer),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: plane.as_entire_binding(),
            },
        ],
    });
    let arguments_size = receipt.arguments.as_ref().map_or(0, |(_, size)| *size);
    let mapped = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("directional depth and indirect arguments"),
        size: DEPTH_BYTES + arguments_size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(SIDE.div_ceil(8), SIDE.div_ceil(8), 1);
    }
    encoder.copy_buffer_to_buffer(&plane, 0, &mapped, 0, DEPTH_BYTES);
    if let Some((buffer, size)) = &receipt.arguments {
        encoder.copy_buffer_to_buffer(buffer, 0, &mapped, DEPTH_BYTES, *size);
    }
    let source = mapped.clone();
    encoder.map_buffer_on_submit(&mapped, wgpu::MapMode::Read, .., move |mapped| {
        let read = || {
            mapped.map_err(|error| error.to_string())?;
            let bytes = source
                .slice(..)
                .get_mapped_range()
                .map_err(|error| error.to_string())?;
            let raw_depths = coordinates.map(|[x, y]| {
                let i = ((y * SIDE + x) * 4) as usize;
                u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap())
            });
            let raw_arguments = bytes[DEPTH_BYTES as usize..]
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect();
            drop(bytes);
            source.unmap();
            Ok(Sample {
                receipt,
                coordinates,
                expected_depths,
                raw_depths,
                raw_arguments,
            })
        };
        *result.lock().unwrap() = Some(read());
    });
}

fn report(
    name: &str,
    mask: u8,
    method: Option<DirectionalPackedSubmission>,
    sample: Sample,
) -> bool {
    let depths = sample.raw_depths.map(f32::from_bits);
    let expected = std::array::from_fn::<_, 4, _>(|index| {
        if mask & (1 << index) != 0 {
            sample.expected_depths[index]
        } else {
            0.
        }
    });
    let depth_matches = depths
        .into_iter()
        .zip(expected)
        .all(|(got, want)| (got - want).abs() < 0.002);
    let mut expected_rows = Vec::<[u32; 2]>::new();
    for row in 0..4 {
        if mask & (1 << row) != 0 {
            if let Some(prior) = expected_rows
                .last_mut()
                .filter(|prior| prior[0] + prior[1] == row)
            {
                prior[1] += 1;
            } else {
                expected_rows.push([row, 1]);
            }
        }
    }
    let method = method.map(|multi| {
        if expected_rows.len() == 1 {
            DirectionalPackedSubmission::Direct
        } else {
            multi
        }
    });
    let mut packed_matches = (method.is_none() || expected_rows.is_empty())
        && sample.receipt.runs.is_empty()
        && sample.raw_arguments.is_empty();
    if let [run] = sample.receipt.runs.as_slice() {
        let shape = run.commands.first().is_some_and(|first| {
            first[0] > 0
                && run
                    .commands
                    .iter()
                    .all(|cmd| [cmd[0], cmd[2], cmd[3]] == [first[0], first[2], first[3]])
        });
        let rows: Vec<_> = run
            .commands
            .iter()
            .map(|command| [command[4], command[1]])
            .collect();
        let encoded_words: Vec<_> = run.commands.iter().flatten().copied().collect();
        let buffer_matches = match method {
            Some(DirectionalPackedSubmission::Counted) => {
                run.count_offset == Some(0)
                    && sample.raw_arguments.first() == Some(&(run.commands.len() as u32))
                    && sample.raw_arguments[1..] == encoded_words
            }
            Some(
                DirectionalPackedSubmission::Direct | DirectionalPackedSubmission::DirectSequence,
            ) => run.count_offset.is_none() && sample.raw_arguments.is_empty(),
            _ => false,
        };
        packed_matches =
            shape && rows == expected_rows && Some(run.submission) == method && buffer_matches;
    }
    let runs: Vec<_> = sample
        .receipt
        .runs
        .iter()
        .map(|run| {
            json!({
                "method": format!("{:?}", run.submission), "count_offset_bytes": run.count_offset,
                "commands": run.commands,
            })
        })
        .collect();
    println!(
        "{}",
        json!({
            "case": name, "frame": sample.receipt.frame, "view": format!("{:?}", sample.receipt.view),
            "coordinates": sample.coordinates, "actual_depth_bits": sample.raw_depths,
            "actual_depths": depths, "expected_depths": expected, "depth_matches": depth_matches,
            "raw_packed_words": sample.raw_arguments, "runs": runs, "expected_first_instance_and_count": expected_rows,
            "packed_path_observed": method.is_some(), "packed_matches": packed_matches,
        })
    );
    depth_matches && packed_matches
}
