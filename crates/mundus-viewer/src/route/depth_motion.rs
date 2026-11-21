//! Sample actual Core3d inputs after the last prepass on the Portal Lab proof route.
use super::{Route, Step};
use crate::{Pilot, render::Surface};
use bevy::{
    core_pipeline::{Core3d, Core3dSystems, prepass::ViewPrepassTextures},
    prelude::*,
    render::{
        ExtractSchedule, MainWorld, RenderApp,
        renderer::{RenderContext, ViewQuery},
        view::{ExtractedView, ViewDepthStencilTexture},
    },
};
use std::collections::HashSet;

pub(super) fn install(app: &mut App) {
    app.add_systems(PostStartup, enable_sampling);
    app.sub_app_mut(RenderApp)
        .init_resource::<Stage>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Core3d,
            sample
                .after(Core3dSystems::Prepass)
                .before(Core3dSystems::MainPass),
        );
}

fn enable_sampling(surface: Res<Surface>, mut cameras: Query<&mut Camera3d>) {
    for camera in [surface.main_camera, surface.portal_camera] {
        if let Ok(mut camera) = cameras.get_mut(camera) {
            camera.depth_texture_usages = (wgpu::TextureUsages::from(camera.depth_texture_usages)
                | wgpu::TextureUsages::TEXTURE_BINDING)
                .into();
        }
    }
}

#[derive(Resource, Default)]
struct Stage(Option<(Step, u32, u32, [Entity; 2])>);

fn extract(main: Res<MainWorld>, mut stage: ResMut<Stage>) {
    stage.0 = main
        .get_resource::<Route>()
        .zip(main.get_resource::<Surface>())
        .zip(main.get_resource::<Pilot>())
        .map(|((route, surface), pilot)| {
            (
                route.step,
                route.frames,
                pilot.crossings,
                [surface.main_camera, surface.portal_camera],
            )
        });
}

struct Sampler {
    pipeline: wgpu::ComputePipeline,
    absent_motion: wgpu::TextureView,
    absent_id: wgpu::TextureView,
}

impl Sampler {
    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("route depth motion proof"),
            source: wgpu::ShaderSource::Wgsl(include_str!("depth_motion.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("route depth motion proof"),
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: default(),
            cache: None,
        });
        let absent_view = |format| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("route proof absent attachment"),
                    size: wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&default())
        };
        Self {
            pipeline,
            absent_motion: absent_view(wgpu::TextureFormat::Rg16Float),
            absent_id: absent_view(wgpu::TextureFormat::R8Uint),
        }
    }
}

#[derive(Default)]
struct Sampling {
    sampler: Option<Sampler>,
    issued: HashSet<(Entity, Step, u32, bool, bool)>,
}

fn sample(
    view: ViewQuery<(
        Entity,
        &ExtractedView,
        &ViewDepthStencilTexture,
        &ViewPrepassTextures,
    )>,
    #[cfg(feature = "dlaa")] dlaa: Query<&bevy::anti_alias::dlss::Dlss>,
    stage: Res<Stage>,
    mut state: Local<Sampling>,
    mut context: RenderContext,
) {
    let Some((step, frame, crossings, owners)) = stage.0 else {
        return;
    };
    let (_render_entity, view, raw, textures) = view.into_inner();
    let owner = view.retained_view_entity.main_entity.id();
    let Some(eye) = owners.iter().position(|&e| e == owner) else {
        return;
    };
    if view.retained_view_entity.auxiliary_entity.is_some() {
        return;
    }
    #[cfg(feature = "dlaa")]
    let reset = dlaa.get(_render_entity).is_ok_and(|d| d.reset);
    #[cfg(not(feature = "dlaa"))]
    let reset = false;
    let key = (owner, step, crossings, frame >= 5, reset);
    if state.issued.contains(&key) {
        return;
    }
    let Some(scene) = raw.attachment.depth_stencil_views().depth_only_view() else {
        return;
    };
    let Some(copy) = textures.depth_only_view() else {
        return;
    };
    let size = textures.size;
    if raw.texture().width() != size.width
        || raw.texture().height() != size.height
        || raw.texture().sample_count() != 1
        || !raw
            .texture()
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
    {
        return;
    }
    let motion = textures.motion_vectors_view();
    let id = textures
        .deferred_lighting_pass_id
        .as_ref()
        .map(|a| &a.texture.default_view);
    let (has_motion, has_id) = (motion.is_some(), id.is_some());
    state.issued.insert(key);
    let device = context.render_device().wgpu_device();
    let sampler = state.sampler.get_or_insert_with(|| Sampler::new(device));
    const BYTES: u64 = 32 * 24 * 24;
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("route depth motion samples"),
            size: BYTES,
            usage,
            mapped_at_creation: false,
        })
    };
    let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let texture = |binding, view| wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    };
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("route depth motion inputs"),
        layout: &sampler.pipeline.get_bind_group_layout(0),
        entries: &[
            texture(0, scene),
            texture(1, copy),
            texture(2, motion.map_or(&sampler.absent_motion, |v| &**v)),
            texture(3, id.map_or(&sampler.absent_id, |v| &**v)),
            wgpu::BindGroupEntry {
                binding: 4,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let encoder = context.command_encoder();
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("route depth motion proof"),
            ..default()
        });
        pass.set_pipeline(&sampler.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(4, 3, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, BYTES);
    let mapped = readback.clone();
    encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, .., move |result| {
        if let Err(error) = result {
            warn!("route_depth_motion_map_failed {error}");
            return;
        }
        let Ok(bytes) = mapped.slice(..).get_mapped_range() else {
            warn!("route_depth_motion_map_failed range");
            return;
        };
        let Counts { samples, occupied, deferred, different, invalid, moving, moving_deferred, peak } = measure(&bytes);
        drop(bytes);
        mapped.unmap();
        info!(
            "route_depth_motion eye={eye} step={step:?} frame={frame} crossings={crossings} reset={reset} size={}x{} motion={has_motion} id={has_id} samples={samples} occupied={occupied} deferred={deferred} depth_diff={different} invalid={invalid} moving={moving} moving_deferred={moving_deferred} peak={peak:.7}",
            size.width, size.height
        );
    });
}

#[derive(Default)]
struct Counts {
    samples: u32,
    occupied: u32,
    deferred: u32,
    different: u32,
    invalid: u32,
    moving: u32,
    moving_deferred: u32,
    peak: f32,
}

fn measure(bytes: &[u8]) -> Counts {
    let mut out = Counts::default();
    for pixel in bytes.as_chunks::<24>().0 {
        let f32_at = |i: usize| f32::from_le_bytes(pixel[i..i + 4].try_into().unwrap());
        let (depth, copy, vx, vy) = (f32_at(0), f32_at(4), f32_at(8), f32_at(12));
        let deferred = u32::from_le_bytes(pixel[16..20].try_into().unwrap()) != 0;
        out.samples += 1;
        out.different += u32::from(depth.to_bits() != copy.to_bits());
        out.invalid += u32::from(
            !(0.0..=1.0).contains(&depth)
                || !(0.0..=1.0).contains(&copy)
                || !vx.is_finite()
                || !vy.is_finite()
                || (deferred && depth == 0.0),
        );
        if depth > 0.0 {
            let speed = vx.abs().max(vy.abs());
            out.occupied += 1;
            out.deferred += u32::from(deferred);
            out.moving += u32::from(speed > 0.0001);
            out.moving_deferred += u32::from(deferred && speed > 0.0001);
            out.peak = out.peak.max(speed);
        }
    }
    out
}

#[test]
fn depth_motion_counts_keep_bad_depth_and_velocity_visible() {
    let bytes: Vec<_> = [
        [
            0.5f32.to_bits(),
            0.5f32.to_bits(),
            0.25f32.to_bits(),
            0,
            1,
            0,
        ],
        [0, 0.5f32.to_bits(), f32::NAN.to_bits(), 0, 1, 0],
    ]
    .into_iter()
    .flatten()
    .flat_map(u32::to_le_bytes)
    .collect();
    let counts = measure(&bytes);
    assert_eq!(
        (counts.samples, counts.occupied, counts.moving_deferred),
        (2, 1, 1)
    );
    assert_eq!((counts.different, counts.invalid), (1, 1));
    assert_eq!(counts.peak, 0.25);
}
