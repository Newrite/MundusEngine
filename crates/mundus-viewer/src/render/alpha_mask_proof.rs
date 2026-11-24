//! Sparse native samples of the primary deferred alpha-mask pass.

use super::Surface;
use crate::{route::TerrainFlightRoute, stream::forest_projection::receipts};
use bevy::{
    core_pipeline::{
        core_3d::CORE_3D_DEPTH_FORMAT,
        deferred::{DEFERRED_PREPASS_FORMAT, EarlyDeferredMaskProbe},
        prepass::ViewPrepassTextures,
    },
    diagnostic::FrameCount,
    pbr::{DeferredMaskCoverageCohort, deferred_mask_coverage_cohort},
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp, RenderStartup,
        occlusion_culling::OcclusionCulling,
        renderer::{RenderAdapterInfo, RenderContext, RenderDevice},
        view::{ExtractedView, NoIndirectDrawing},
    },
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

const SAMPLES_ENV: &str = "MUNDUS_ALPHA_MASK_SAMPLES";
const MAX_SAMPLES: usize = 128;
const PROBE: &str = "primary deferred alpha-mask proof";
const READBACK_BYTES: u64 = 16;
const COVERAGE_OFFSET: u64 = 8;
// One 8×8 reduction workgroup covers 2×2 image pixels per lane.
const TILE_WIDTH: u32 = 16;
static FOOTPRINT_SAMPLES: OnceLock<BTreeSet<u64>> = OnceLock::new();

pub(crate) fn forest_alpha_sample(app_frame: u32) -> bool {
    FOOTPRINT_SAMPLES
        .get()
        .is_some_and(|samples| samples.contains(&u64::from(app_frame)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Clock {
    AppFrame,
    FlightRow,
}

struct Selection {
    clock: Clock,
    requested: BTreeSet<u64>,
}

impl Selection {
    fn parse(spec: &str) -> io::Result<Self> {
        fn invalid() -> io::Error {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{SAMPLES_ENV} expects app:FRAME,FRAME or flight:ROW,ROW with at most {MAX_SAMPLES} distinct samples"
                ),
            )
        }
        let (clock, samples) = spec.split_once(':').ok_or_else(invalid)?;
        let clock = match clock {
            "app" => Clock::AppFrame,
            "flight" => Clock::FlightRow,
            _ => return Err(invalid()),
        };
        let mut requested = BTreeSet::new();
        for sample in samples.split(',') {
            let sample: u64 = sample.parse().map_err(|_| invalid())?;
            if (clock == Clock::AppFrame && u32::try_from(sample).is_err())
                || !requested.insert(sample)
                || requested.len() > MAX_SAMPLES
            {
                return Err(invalid());
            }
        }
        Ok(Self { clock, requested })
    }
}

#[derive(Clone, Copy)]
struct RenderCut {
    sample: u64,
    app_frame: u32,
    flight_row: Option<u64>,
    main_camera: Entity,
}

#[derive(Default)]
struct Progress {
    active: Option<u64>,
    samples: BTreeMap<u64, Sample>,
}

#[derive(Resource)]
struct Request {
    clock: Clock,
    requested: BTreeSet<u64>,
    cut: Option<RenderCut>,
    progress: Arc<Mutex<Progress>>,
}

pub(crate) struct Output {
    path: PathBuf,
    selection: Selection,
    progress: Arc<Mutex<Progress>>,
}

pub(crate) fn install(
    app: &mut App,
    evidence: Option<&Path>,
    timing: bool,
) -> Result<Option<Output>, Box<dyn std::error::Error>> {
    let footprint = receipts::alpha_calibration_enabled();
    let Some(spec) = std::env::var_os(SAMPLES_ENV) else {
        if footprint {
            return Err("alpha footprint calibration requires MUNDUS_ALPHA_MASK_SAMPLES".into());
        }
        return Ok(None);
    };
    if footprint && receipts::requested().is_none() {
        return Err(
            "alpha footprint calibration requires MUNDUS_FOREST_FOOTPRINT_CPU=width:x:z".into(),
        );
    }
    let spec = spec
        .to_str()
        .ok_or("alpha-mask sample specification must be UTF-8")?;
    let selection = Selection::parse(spec)?;
    if footprint {
        if selection.clock != Clock::AppFrame {
            return Err("alpha footprint calibration selects app frames".into());
        }
        let _ = FOOTPRINT_SAMPLES.set(selection.requested.clone());
    }
    if timing {
        return Err("alpha-mask proof requires a separate run from quiet GPU timing".into());
    }
    if selection.clock == Clock::FlightRow && !app.world().contains_resource::<TerrainFlightRoute>()
    {
        return Err("alpha-mask flight samples require a terrain flight route".into());
    }
    let evidence = evidence.ok_or("alpha-mask proof requires a viewer evidence directory")?;
    let progress = Arc::new(Mutex::new(Progress::default()));
    app.sub_app_mut(RenderApp)
        .insert_resource(Request {
            clock: selection.clock,
            requested: selection.requested.clone(),
            cut: None,
            progress: progress.clone(),
        })
        .insert_resource(EarlyDeferredMaskProbe { begin, finish })
        .add_systems(ExtractSchedule, extract)
        .add_systems(RenderStartup, prepare);
    Ok(Some(Output {
        path: evidence.join("main-alpha-mask-proof.json"),
        selection,
        progress,
    }))
}

impl Output {
    pub(crate) fn save(self) -> io::Result<()> {
        #[derive(Serialize)]
        struct Report {
            clock: Clock,
            pass: &'static str,
            samples: Vec<Sample>,
        }
        let mut progress = self.progress.lock().expect("alpha-mask proof state");
        let samples = self
            .selection
            .requested
            .into_iter()
            .map(|request| {
                progress.samples.remove(&request).unwrap_or_else(|| Sample {
                    request,
                    fragment_status: "primary_deferred_pass_unobserved",
                    coverage_status: "unobserved",
                    ..default()
                })
            })
            .collect();
        let report = Report {
            clock: self.selection.clock,
            pass: "primary early AlphaMask3dDeferred",
            samples,
        };
        let mut output = BufWriter::new(File::create(self.path)?);
        serde_json::to_writer_pretty(&mut output, &report)?;
        writeln!(output)?;
        output.flush()
    }
}

fn extract(
    frame: Extract<Res<FrameCount>>,
    route: Extract<Option<Res<TerrainFlightRoute>>>,
    surface: Extract<Option<Res<Surface>>>,
    mut request: ResMut<Request>,
) {
    let flight_row = route.as_deref().map(TerrainFlightRoute::recorded_rows);
    let sample = match request.clock {
        Clock::AppFrame => Some(u64::from(frame.0)),
        Clock::FlightRow => flight_row,
    };
    request.cut = sample
        .filter(|sample| request.requested.contains(sample))
        .zip(surface.as_deref())
        .map(|(sample, surface)| RenderCut {
            sample,
            app_frame: frame.0,
            flight_row,
            main_camera: surface.main_camera,
        });
}

#[derive(Resource)]
struct Gpu {
    statistics: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    reduction: wgpu::ComputePipeline,
    counter: wgpu::Buffer,
}

fn prepare(adapter: Res<RenderAdapterInfo>, device: Res<RenderDevice>, mut commands: Commands) {
    let device = device.wgpu_device();
    // The selected-statistic resolve layout is verified for the native Vulkan lane.
    if adapter.backend != wgpu::Backend::Vulkan
        || !device
            .features()
            .contains(wgpu::Features::PIPELINE_STATISTICS_QUERY)
    {
        return;
    }
    let statistics = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some(PROBE),
        ty: wgpu::QueryType::PipelineStatistics(
            wgpu::PipelineStatisticsTypes::FRAGMENT_SHADER_INVOCATIONS,
        ),
        count: 1,
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(PROBE),
        source: wgpu::ShaderSource::Wgsl(include_str!("alpha_mask_proof/reduce.wgsl").into()),
    });
    let reduction = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(PROBE),
        layout: None,
        module: &module,
        entry_point: Some("reduce"),
        compilation_options: default(),
        cache: None,
    });
    let buffer = |size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(PROBE),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    use wgpu::BufferUsages as Usage;
    commands.insert_resource(Gpu {
        statistics,
        reduction,
        resolve: buffer(COVERAGE_OFFSET, Usage::QUERY_RESOLVE | Usage::COPY_SRC),
        readback: buffer(READBACK_BYTES, Usage::MAP_READ | Usage::COPY_DST),
        counter: buffer(4, Usage::STORAGE | Usage::COPY_DST | Usage::COPY_SRC),
    });
}

fn begin<'w>(
    world: &'w World,
    render_eye: Entity,
    view: &ExtractedView,
) -> Option<&'w wgpu::QuerySet> {
    let request = world.get_resource::<Request>()?;
    let cut = request.cut?;
    let retained = view.retained_view_entity;
    if retained.main_entity.id() != cut.main_camera
        || retained.auxiliary_entity.is_some()
        || retained.subview_index != 0
    {
        return None;
    }

    let mut progress = request.progress.lock().expect("alpha-mask proof state");
    if progress.samples.contains_key(&cut.sample) {
        return None;
    }
    let mut sample = Sample {
        request: cut.sample,
        app_frame: Some(cut.app_frame),
        flight_row: cut.flight_row,
        main_camera: Some(cut.main_camera.to_bits()),
        render_eye: Some(render_eye.to_bits()),
        world_from_view: Some(view.world_from_view.to_matrix().to_cols_array()),
        clip_from_view: Some(view.clip_from_view.to_cols_array()),
        viewport: receipts::alpha_calibration_enabled().then(|| view.viewport.to_array()),
        coverage_status: "unobserved",
        ..default()
    };
    let gpu = world.get_resource::<Gpu>();
    let invalid = if progress.active.is_some() {
        Some("previous_readback_busy")
    } else if world.get::<OcclusionCulling>(render_eye).is_some()
        && world.get::<NoIndirectDrawing>(render_eye).is_none()
    {
        Some("late_deferred_pass_active")
    } else if gpu.is_none() {
        Some("vulkan_pipeline_statistics_unavailable")
    } else {
        None
    };
    if let Some(reason) = invalid {
        sample.fragment_status = reason;
        progress.samples.insert(cut.sample, sample);
        return None;
    }
    sample.fragment_status = "readback_pending_at_exit";
    progress.active = Some(cut.sample);
    progress.samples.insert(cut.sample, sample);
    gpu.map(|gpu| &gpu.statistics)
}

fn finish(
    world: &World,
    render_eye: Entity,
    view: &ExtractedView,
    textures: &ViewPrepassTextures,
    mask_succeeded: bool,
    attachments: Result<(), &'static str>,
    ctx: &mut RenderContext<'_, '_>,
) {
    let request = world.resource::<Request>();
    let cut = request.cut.expect("sampled alpha-mask frame");
    let gpu = world.resource::<Gpu>();
    let mut sample = {
        let progress = request.progress.lock().expect("alpha-mask proof state");
        progress.samples[&cut.sample].clone()
    };
    if !mask_succeeded {
        sample.fragment_status = "partial_mask_deferred_phase";
        complete(&request.progress, sample);
        return;
    }
    let covered = attachments
        .and_then(|()| encode_coverage(world, gpu, render_eye, view, textures, ctx, &mut sample));
    if let Err(reason) = covered {
        sample.coverage_status = reason;
    }
    let encoder = ctx.command_encoder();
    encoder.resolve_query_set(&gpu.statistics, 0..1, &gpu.resolve, 0);
    encoder.copy_buffer_to_buffer(&gpu.resolve, 0, &gpu.readback, 0, Some(COVERAGE_OFFSET));
    if covered.is_ok() {
        encoder.copy_buffer_to_buffer(&gpu.counter, 0, &gpu.readback, COVERAGE_OFFSET, Some(4));
    }
    let progress = request.progress.clone();
    let readback = gpu.readback.clone();
    // Queue callback belongs to this exact command buffer, not to the next
    // render frame or to an asynchronously delivered count from another eye.
    encoder.map_buffer_on_submit(&gpu.readback, wgpu::MapMode::Read, .., move |mapped| {
        let result = mapped.map_err(|_| "readback_map_error").and_then(|()| {
            let result = read_counts(&readback, covered.is_ok(), &mut sample);
            readback.unmap();
            result
        });
        if let Err(reason) = result {
            sample.fragment_status = reason;
        }
        complete(&progress, sample);
    });
}

fn complete(progress: &Mutex<Progress>, sample: Sample) {
    let mut progress = progress.lock().expect("alpha-mask proof state");
    if progress.active == Some(sample.request) {
        progress.active = None;
        progress.samples.insert(sample.request, sample);
    }
}

fn read_counts(
    readback: &wgpu::Buffer,
    covered: bool,
    sample: &mut Sample,
) -> Result<(), &'static str> {
    let bytes = readback
        .slice(..)
        .get_mapped_range()
        .map_err(|_| "readback_range_error")?;
    let words: &[u8; READBACK_BYTES as usize] =
        bytes.as_ref().try_into().map_err(|_| "readback_length")?;
    let invocations = u64::from_le_bytes(*words.first_chunk().expect("query result bytes"));
    sample.fragment_shader_invocations = Some(invocations);
    sample.fragment_status = "mapped";
    if covered {
        let pixels = u32::from_le_bytes(
            *words[COVERAGE_OFFSET as usize..]
                .first_chunk()
                .expect("coverage result bytes"),
        );
        if sample.viewport_pixels.is_none_or(|max| pixels > max) {
            sample.coverage_status = "readback_count_out_of_bounds";
        } else {
            sample.unique_visible_marked_mask_pixels = Some(pixels);
            let complete = sample
                .cohort
                .as_ref()
                .is_some_and(|cohort| cohort.whole_mask_phase);
            sample.coverage_status = if complete { "mapped" } else { "marked_subset" };
            if complete && pixels > 0 {
                sample.fragment_invocations_per_visible_mask_pixel =
                    Some(invocations as f64 / f64::from(pixels));
            }
        }
    }
    Ok(())
}

fn encode_coverage(
    world: &World,
    gpu: &Gpu,
    render_eye: Entity,
    view: &ExtractedView,
    textures: &ViewPrepassTextures,
    ctx: &mut RenderContext<'_, '_>,
    sample: &mut Sample,
) -> Result<(), &'static str> {
    let size = textures.size;
    let pixels = size
        .width
        .checked_mul(size.height)
        .filter(|&count| count > 0)
        .ok_or("viewport_size")?;
    if view.viewport.to_array() != [0, 0, size.width, size.height]
        || size.depth_or_array_layers != 1
    {
        return Err("unsupported_viewport");
    }
    let gbuffer = textures.deferred.as_ref().ok_or("gbuffer_missing")?;
    let depth = textures.depth.as_ref().ok_or("copied_depth_missing")?;
    for (texture, format) in [
        (&gbuffer.texture.texture, DEFERRED_PREPASS_FORMAT),
        (&depth.texture.texture, CORE_3D_DEPTH_FORMAT),
    ] {
        if texture.size() != size
            || texture.sample_count() != 1
            || texture.format() != format
            || !texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        {
            return Err("unsupported_attachment");
        }
    }
    let gbuffer = textures.deferred_view().ok_or("gbuffer_view_missing")?;
    let depth = textures
        .depth_only_view()
        .ok_or("copied_depth_view_missing")?;
    let cohort = deferred_mask_coverage_cohort(
        world,
        render_eye,
        view.retained_view_entity,
        receipts::alpha_calibration_enabled(),
    )
    .ok_or("phase_cohort_unobserved")?;
    let verified_opaque = cohort.verified_opaque_items == cohort.opaque_items;
    sample.viewport_pixels = Some(pixels);
    sample.cohort = Some(Cohort::from(cohort));
    if !verified_opaque {
        return Err("unverified_opaque_writers");
    }

    let device = ctx.render_device().wgpu_device();
    let groups = [size.width, size.height].map(|side| side.div_ceil(TILE_WIDTH));
    if groups
        .into_iter()
        .any(|groups| groups > device.limits().max_compute_workgroups_per_dimension)
    {
        return Err("compute_dispatch_limit");
    }
    let layout = gpu.reduction.get_bind_group_layout(0);
    let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(PROBE),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(gbuffer),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(depth),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: gpu.counter.as_entire_binding(),
            },
        ],
    });
    let encoder = ctx.command_encoder();
    encoder.clear_buffer(&gpu.counter, 0, None);
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(PROBE),
        ..default()
    });
    pass.set_pipeline(&gpu.reduction);
    pass.set_bind_group(0, &bindings, &[]);
    pass.dispatch_workgroups(groups[0], groups[1], 1);
    Ok(())
}

#[derive(Clone, Default, Serialize)]
struct Sample {
    request: u64,
    app_frame: Option<u32>,
    flight_row: Option<u64>,
    main_camera: Option<u64>,
    render_eye: Option<u64>,
    world_from_view: Option<[f32; 16]>,
    clip_from_view: Option<[f32; 16]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    viewport: Option<[u32; 4]>,
    fragment_status: &'static str,
    coverage_status: &'static str,
    cohort: Option<Cohort>,
    viewport_pixels: Option<u32>,
    fragment_shader_invocations: Option<u64>,
    unique_visible_marked_mask_pixels: Option<u32>,
    fragment_invocations_per_visible_mask_pixel: Option<f64>,
}

#[derive(Clone, Serialize)]
struct Cohort {
    opaque_prepared_items: u64,
    verified_opaque_items: u64,
    mask_prepared_items: u64,
    marked_mask_items: u64,
    packet_mask_prepared_items: u64,
    whole_mask_phase: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    mask_main_entities: Option<Vec<u64>>,
}

impl From<DeferredMaskCoverageCohort> for Cohort {
    fn from(cohort: DeferredMaskCoverageCohort) -> Self {
        Self {
            opaque_prepared_items: cohort.opaque_items,
            verified_opaque_items: cohort.verified_opaque_items,
            mask_prepared_items: cohort.mask_items,
            marked_mask_items: cohort.marked_mask_items,
            packet_mask_prepared_items: cohort.packet_mask_items,
            whole_mask_phase: cohort.verified_opaque_items == cohort.opaque_items
                && cohort.marked_mask_items == cohort.mask_items,
            mask_main_entities: cohort.mask_main_entities,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_keep_exact_distinct_frames_or_route_rows() {
        let frames = Selection::parse("app:280,300,560").unwrap();
        assert_eq!(frames.clock, Clock::AppFrame);
        assert_eq!(
            frames.requested.into_iter().collect::<Vec<_>>(),
            [280, 300, 560]
        );
        let rows = Selection::parse("flight:600,300").unwrap();
        assert_eq!(rows.clock, Clock::FlightRow);
        assert_eq!(rows.requested.into_iter().collect::<Vec<_>>(), [300, 600]);
        for invalid in [
            "",
            "app:",
            "app:1,1",
            "app:4294967296",
            "flight:1,app:2",
            "wall:30",
        ] {
            assert!(Selection::parse(invalid).is_err());
        }
    }
}
