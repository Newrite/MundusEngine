use super::hdr::HdrInputs;
use bevy::{
    anti_alias::dlss::{Dlss, DlssPerfQualityMode},
    camera::MainPassResolutionOverride,
    core_pipeline::{Core3d, Core3dSystems, prepass::ViewPrepassTextures},
    diagnostic::FrameCount,
    light::VolumetricFog,
    pbr::{SunVolumetricFog, VolumetricFogPostPass},
    prelude::*,
    render::{
        RenderApp,
        camera::{ExtractedCamera, MipBias, TemporalJitter},
        diagnostic::RecordDiagnostics,
        renderer::{RenderContext, ViewQuery},
        view::{ExtractedView, RetainedViewEntity, ViewDepthStencilTexture, ViewTarget},
    },
    tasks::AsyncComputeTaskPool,
};
use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU8, Ordering},
};
use wgpu::util::DeviceExt;

const MAX_PIXELS: u64 = 65_536;
const PIXEL_BYTES: u64 = 24;

#[derive(Clone, Copy)]
struct Region {
    min: UVec2,
    size: UVec2,
}

impl Region {
    fn parse(value: &str) -> Option<Self> {
        let mut values = value.split(',');
        let mut next = || values.next()?.trim().parse::<u32>().ok();
        let min = UVec2::new(next()?, next()?);
        let max = UVec2::new(next()?, next()?);
        if values.next().is_some() || !max.cmpgt(min).all() {
            return None;
        }
        let size = max - min;
        (u64::from(size.x) * u64::from(size.y) <= MAX_PIXELS).then_some(Self { min, size })
    }

    fn bounds(self) -> [u32; 4] {
        let max = self.min + self.size;
        [self.min.x, self.min.y, max.x, max.y]
    }

    fn bytes(self) -> u64 {
        u64::from(self.size.x) * u64::from(self.size.y) * PIXEL_BYTES
    }

    fn uniform(self) -> [u8; 16] {
        let mut data = [0; 16];
        for (destination, value) in
            data.chunks_exact_mut(4)
                .zip([self.min.x, self.min.y, self.size.x, self.size.y])
        {
            destination.copy_from_slice(&value.to_le_bytes());
        }
        data
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SnapFrame {
    pub eye: Entity,
    pub camera: Entity,
    pub flight_row: u64,
    pub app_frame: u32,
    pub shadows: [Entity; 2],
    pub baked: bool,
}

/// One opt-in readback owned by the current paired physical C3 witness.
#[derive(Resource)]
pub(crate) struct HdrRoi {
    output: PathBuf,
    region: Region,
    frame: Option<SnapFrame>,
    encoded_depths: AtomicU8,
}

impl HdrRoi {
    pub(crate) fn arm(&mut self, frame: SnapFrame) {
        self.frame = Some(frame);
        self.encoded_depths.store(0, Ordering::Relaxed);
    }

    pub(crate) fn depth_encoded(&self, frame: u32, shadow: Entity) {
        if let Some(armed) = self.frame.filter(|armed| armed.app_frame == frame)
            && let Some(index) = armed.shadows.iter().position(|&view| view == shadow)
        {
            self.encoded_depths.fetch_or(1 << index, Ordering::Release);
        }
    }
}

pub(crate) fn install(app: &mut App) {
    let Some(output) = std::env::var_os("MUNDUS_C3_PRE_DLAA_HDR") else {
        return;
    };
    let output = PathBuf::from(output);
    let region = std::env::var("MUNDUS_C3_PRE_DLAA_ROI")
        .ok()
        .and_then(|value| Region::parse(&value));
    let Some(region) = region else {
        error!(
            "MUNDUS_C3_PRE_DLAA_ROI must specify x0,y0,x1,y1 for a nonempty ROI of at most {MAX_PIXELS} pixels"
        );
        return;
    };
    if output.file_name().is_none() {
        error!("MUNDUS_C3_PRE_DLAA_HDR must name the evidence file stem");
        return;
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(HdrRoi {
            output,
            region,
            frame: None,
            encoded_depths: AtomicU8::new(0),
        })
        .add_systems(
            Core3d,
            sample
                .after(Core3dSystems::MainPass)
                .after(VolumetricFogPostPass)
                .before(Core3dSystems::EarlyPostProcess),
        );
}

type SampleView = (
    Entity,
    &'static ExtractedView,
    &'static ExtractedCamera,
    &'static ViewTarget,
    &'static ViewDepthStencilTexture,
    &'static ViewPrepassTextures,
    &'static MainPassResolutionOverride,
    &'static TemporalJitter,
    &'static MipBias,
    &'static Dlss,
    Has<VolumetricFog>,
    Option<&'static SunVolumetricFog>,
);

#[derive(Serialize)]
struct Receipt {
    version: u32,
    format: &'static str,
    roi: [u32; 4],
    viewport: [u32; 4],
    render_size: [u32; 2],
    flight_row: u64,
    app_frame: u32,
    eye: u64,
    camera: u64,
    main_shadow_view: u64,
    mirror_shadow_view: u64,
    baked: bool,
    render_frame: u32,
    dlss_mode: &'static str,
    history_reset: bool,
    native_dlaa_phase: u32,
    jitter_bits: [u32; 2],
    exposure_bits: u32,
    mip_bias_bits: u32,
    shadow_filter: Option<String>,
    after_volumetric_fog: bool,
    volumetric_fog_component: bool,
    sun_fog_resolution: Option<String>,
    world_from_view_bits: [u32; 16],
    unjittered_projection_bits: [u32; 16],
    jittered_clip_from_world_bits: [u32; 16],
}

fn sample(
    view: ViewQuery<SampleView>,
    frame: Res<FrameCount>,
    hdr: HdrInputs,
    request: Res<HdrRoi>,
    mut issued: Local<bool>,
    mut ctx: RenderContext,
) {
    let Some(armed) = request.frame else { return };
    if *issued || frame.0 != armed.app_frame {
        return;
    }
    let (entity, view, camera, target, depth, prepass, resolution, jitter, mip, dlss, fog, sun_fog) =
        view.into_inner();
    if entity != armed.camera
        || view.retained_view_entity != RetainedViewEntity::new(armed.eye.into(), None, 0)
        || request.encoded_depths.load(Ordering::Acquire) != 0b11
    {
        return;
    }
    *issued = true;
    let region = request.region;
    let source = (|| {
        let size = view.viewport.zw();
        let origin = view.viewport.xy();
        let color = target.main_texture();
        let depth_texture = depth.texture();
        let prepass_depth = &prepass.depth.as_ref()?.texture.texture;
        let bound = |texture: &bevy::render::render_resource::Texture, format| {
            texture.format() == format
                && texture.size() == color.size()
                && texture.dimension() == wgpu::TextureDimension::D2
                && texture.depth_or_array_layers() == 1
                && texture.sample_count() == 1
                && texture
                    .usage()
                    .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        };
        if !camera.hdr
            || dlss.perf_quality_mode != DlssPerfQualityMode::Dlaa
            || dlss.reset
            || resolution.0 != size
            || !jitter.offset.is_finite()
            || !camera.exposure.is_finite()
            || !mip.0.is_finite()
            || !region.min.cmpge(origin).all()
            || !(region.min - origin + region.size).cmple(size).all()
            || !(region.min + region.size)
                .cmple(UVec2::new(color.width(), color.height()))
                .all()
            || !bound(color, wgpu::TextureFormat::Rgba16Float)
            || !bound(depth_texture, wgpu::TextureFormat::Depth32Float)
            || !bound(prepass_depth, wgpu::TextureFormat::Depth32Float)
        {
            return None;
        }
        let world_from_view = view.world_from_view.to_matrix();
        let mut projection = view.clip_from_view;
        jitter.jitter_projection(&mut projection, size.as_vec2());
        let clip_from_world = projection * world_from_view.inverse();
        if !world_from_view.is_finite() || !clip_from_world.is_finite() {
            return None;
        }
        Some((
            depth.attachment.depth_stencil_views().depth_only_view()?,
            prepass.depth_only_view()?,
            Receipt {
                version: 2,
                format: "row-major-le-f32-rgba-main-d32-prepass-d32",
                roi: region.bounds(),
                viewport: view.viewport.to_array(),
                render_size: size.to_array(),
                flight_row: armed.flight_row,
                app_frame: armed.app_frame,
                eye: armed.eye.to_bits(),
                camera: armed.camera.to_bits(),
                main_shadow_view: armed.shadows[0].to_bits(),
                mirror_shadow_view: armed.shadows[1].to_bits(),
                baked: armed.baked,
                render_frame: frame.0,
                dlss_mode: "DLAA",
                history_reset: dlss.reset,
                // dlss_wgpu uses eight Halton phases at native render resolution.
                native_dlaa_phase: frame.0 % 8,
                jitter_bits: jitter.offset.to_array().map(f32::to_bits),
                exposure_bits: camera.exposure.to_bits(),
                mip_bias_bits: mip.0.to_bits(),
                shadow_filter: hdr
                    .raster_shadow_filter(view.retained_view_entity)
                    .map(|filter| format!("{filter:?}")),
                after_volumetric_fog: true,
                volumetric_fog_component: fog,
                sun_fog_resolution: sun_fog.map(|settings| format!("{:?}", settings.resolution)),
                world_from_view_bits: world_from_view.to_cols_array().map(f32::to_bits),
                unjittered_projection_bits: view.clip_from_view.to_cols_array().map(f32::to_bits),
                jittered_clip_from_world_bits: clip_from_world.to_cols_array().map(f32::to_bits),
            },
        ))
    })();
    let Some((depth_view, prepass_view, receipt)) = source else {
        error!(
            "c3_pre_dlaa_hdr unsupported attachment, native temporal state or ROI at flight_row={} app_frame={}",
            armed.flight_row, armed.app_frame
        );
        return;
    };
    encode(
        &mut ctx,
        target.main_texture_view(),
        depth_view,
        prepass_view,
        region,
        receipt,
        request.output.clone(),
    );
}

fn encode(
    ctx: &mut RenderContext,
    color: &wgpu::TextureView,
    depth: &wgpu::TextureView,
    prepass: &wgpu::TextureView,
    region: Region,
    receipt: Receipt,
    path: PathBuf,
) {
    let label = Some("c3_snap_pre_dlaa_hdr_roi");
    let device = ctx.render_device().wgpu_device();
    let bytes = region.bytes();
    let limits = device.limits();
    if bytes > limits.max_storage_buffer_binding_size || bytes > limits.max_buffer_size {
        error!("c3_pre_dlaa_hdr ROI exceeds the current GPU readback limits: {bytes} bytes");
        return;
    }
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label,
        source: wgpu::ShaderSource::Wgsl(include_str!("hdr_roi.wgsl").into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label,
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: default(),
        cache: None,
    });
    let extent = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label,
        contents: &region.uniform(),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label,
            size: bytes,
            usage,
            mapped_at_creation: false,
        })
    };
    let output = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
    let staging = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(color),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(depth),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(prepass),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: extent.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let diagnostics = ctx.diagnostic_recorder();
    let encoder = ctx.command_encoder();
    {
        let mut pass =
            encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label, ..default() });
        let span = diagnostics
            .as_deref()
            .map(|recorder| recorder.pass_span(&mut pass, "c3_snap_pre_dlaa_hdr_roi"));
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(region.size.x.div_ceil(8), region.size.y.div_ceil(8), 1);
        if let Some(span) = span {
            span.end(&mut pass);
        }
    }
    encoder.copy_buffer_to_buffer(&output, 0, &staging, 0, bytes);
    let mapped = staging.clone();
    encoder.map_buffer_on_submit(&staging, wgpu::MapMode::Read, .., move |result| {
        let raw = result.ok().and_then(|()| {
            let value = mapped.slice(..).get_mapped_range().ok().map(|plane| plane.to_vec());
            mapped.unmap();
            value
        });
        let Some(raw) = raw else {
            error!("c3_pre_dlaa_hdr could not map the submitted ROI");
            return;
        };
        AsyncComputeTaskPool::get().spawn(async move {
            let data = path.with_extension("rgba-depth.f32");
            let meta = path.with_extension("json");
            let saved = (|| {
                write_new(&data, &raw)?;
                write_new(&meta, &serde_json::to_vec_pretty(&receipt)?)?;
                Ok::<_, io::Error>(())
            })();
            match saved {
                Ok(()) => info!(
                    "c3_pre_dlaa_hdr_saved flight_row={} app_frame={} render_frame={} phase={} data={} receipt={}",
                    receipt.flight_row, receipt.app_frame, receipt.render_frame, receipt.native_dlaa_phase,
                    data.display(), meta.display()
                ),
                Err(error) => error!("c3_pre_dlaa_hdr save failed {error}"),
            }
        }).detach();
    });
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)
}

#[test]
fn hdr_roi_requires_both_current_shadow_readbacks() {
    let mut world = World::new();
    let eye = world.spawn_empty().id();
    let camera = world.spawn_empty().id();
    let main = world.spawn_empty().id();
    let mirror = world.spawn_empty().id();
    let mut request = HdrRoi {
        output: PathBuf::new(),
        region: Region::parse("0,0,1,1").unwrap(),
        frame: None,
        encoded_depths: AtomicU8::new(0),
    };
    request.arm(SnapFrame {
        eye,
        camera,
        shadows: [main, mirror],
        flight_row: 8,
        app_frame: 8,
        baked: true,
    });
    request.depth_encoded(7, mirror);
    request.depth_encoded(8, eye);
    request.depth_encoded(8, main);
    request.depth_encoded(8, main);
    assert_eq!(request.encoded_depths.load(Ordering::Acquire), 0b01);
    request.depth_encoded(8, mirror);
    assert_eq!(request.encoded_depths.load(Ordering::Acquire), 0b11);
}
