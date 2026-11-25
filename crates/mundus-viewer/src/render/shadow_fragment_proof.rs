//! Sparse Vulkan fragment statistics from one physical directional shadow map.
use super::Surface;
use bevy::{
    diagnostic::FrameCount,
    pbr::{
        ForestDirectionalOrder, PlanarWaterCapture, PlanarWaterReceiver, ShadowFragmentProbe,
        ShadowOverlayView,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp, RenderStartup,
        render_phase::{FragmentCounts, FragmentDrawRole},
        renderer::{
            PendingCommandBuffers, PendingSubmitBoundary, RenderAdapterInfo, RenderContext,
            RenderDevice, RenderGraph, RenderGraphSystems, RenderQueue,
        },
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const ENV: &str = "MUNDUS_SHADOW_MASK_SAMPLES";
const SLOTS: u32 = wgpu::QUERY_SET_MAX_QUERIES;
const MAX_SAMPLES: usize = 128;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Eye {
    Main,
    Mirror,
}
#[derive(Resource)]
struct Request {
    eye: Eye,
    cascade: u32,
    frames: BTreeSet<u32>,
    progress: Arc<Mutex<Progress>>,
    current: Option<u32>,
    at_extract: Option<PendingSubmitBoundary>,
    before_submit: Option<PendingSubmitBoundary>,
}
#[derive(Default)]
struct Progress {
    rows: BTreeMap<u32, Row>,
    busy: Option<u32>,
}
#[derive(Default)]
struct Row {
    seen: bool,
    error: Option<&'static str>,
    metadata: Value,
    counts: Option<FragmentCounts>,
    fragments: Option<u64>,
    proxy_fragments: Option<u64>,
    queue: Option<(u64, u64)>,
    area: u64,
}
#[derive(Resource)]
struct Gpu {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
}
pub(crate) struct Output {
    path: PathBuf,
    progress: Arc<Mutex<Progress>>,
    eye: Eye,
    cascade: u32,
}

fn selection(spec: &str) -> Result<(Eye, u32, BTreeSet<u32>), &'static str> {
    let mut fields = spec.split(':');
    let eye = match fields.next() {
        Some("main") => Eye::Main,
        Some("mirror") => Eye::Mirror,
        _ => return Err("expected main or mirror"),
    };
    let cascade = match fields.next() {
        Some("2") => 2,
        Some("3") => 3,
        _ => return Err("expected cascade 2 or 3"),
    };
    let mut frames = BTreeSet::new();
    for item in fields.next().ok_or("missing app frames")?.split(',') {
        if frames.len() >= MAX_SAMPLES
            || !frames.insert(item.parse().map_err(|_| "invalid app frame")?)
        {
            return Err("too many or repeated app frames");
        }
    }
    if fields.next().is_some() {
        return Err("unexpected selection fields");
    }
    Ok((eye, cascade, frames))
}

pub(crate) fn install(
    app: &mut App,
    evidence: Option<&Path>,
    timing: bool,
) -> Result<Option<Output>, Box<dyn std::error::Error>> {
    let Some(spec) = std::env::var_os(ENV) else {
        return Ok(None);
    };
    if timing || std::env::var_os("MUNDUS_ALPHA_MASK_SAMPLES").is_some() {
        return Err("shadow fragment proof requires a separate run from timing and the deferred fragment proof".into());
    }
    let (eye, cascade, frames) =
        selection(spec.to_str().ok_or("invalid shadow sample selection")?)?;
    let path = evidence
        .ok_or("shadow fragment proof requires a capture or route output directory")?
        .join("shadow-mask-fragments.json");
    let progress = Arc::new(Mutex::new(Progress {
        rows: frames.iter().map(|&f| (f, Row::default())).collect(),
        ..default()
    }));
    let order = match std::env::var_os("MUNDUS_SHADOW_FOREST_ORDER").as_deref() {
        None => ForestDirectionalOrder::default(),
        Some(value) if value == "anchored" => ForestDirectionalOrder::Anchored,
        Some(value) if value == "suffix" => ForestDirectionalOrder::Suffix,
        _ => return Err("expected MUNDUS_SHADOW_FOREST_ORDER=anchored or suffix".into()),
    };
    app.sub_app_mut(RenderApp)
        .insert_resource(order)
        .insert_resource(Request {
            eye,
            cascade,
            frames,
            progress: progress.clone(),
            current: None,
            at_extract: None,
            before_submit: None,
        })
        .add_systems(RenderStartup, prepare)
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            RenderGraph,
            (
                before
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                submitted
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
            ),
        );
    Ok(Some(Output {
        path,
        progress,
        eye,
        cascade,
    }))
}

fn prepare(device: Res<RenderDevice>, adapter: Res<RenderAdapterInfo>, mut commands: Commands) {
    let device = device.wgpu_device();
    if adapter.backend != wgpu::Backend::Vulkan
        || !device
            .features()
            .contains(wgpu::Features::PIPELINE_STATISTICS_QUERY)
    {
        return;
    }
    let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some(ENV),
        ty: wgpu::QueryType::PipelineStatistics(
            wgpu::PipelineStatisticsTypes::FRAGMENT_SHADER_INVOCATIONS,
        ),
        count: SLOTS,
    });
    let buf = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(ENV),
            size: u64::from(SLOTS) * 8,
            usage,
            mapped_at_creation: false,
        })
    };
    use wgpu::BufferUsages as U;
    commands.insert_resource(Gpu {
        queries,
        resolve: buf(U::QUERY_RESOLVE | U::COPY_SRC | U::COPY_DST),
        readback: buf(U::COPY_DST | U::MAP_READ),
    });
}

fn extract(
    frame: Extract<Res<FrameCount>>,
    surface: Extract<Option<Res<Surface>>>,
    receivers: Extract<Query<&PlanarWaterReceiver>>,
    mirrors: Extract<Query<(Entity, &PlanarWaterCapture)>>,
    mut request: ResMut<Request>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
    mut commands: Commands,
) {
    if request.current.take().is_some() {
        commands.remove_resource::<ShadowFragmentProbe>();
    }
    if !request.frames.contains(&frame.0) {
        return;
    }
    let Some(surface) = surface.as_ref() else {
        return;
    };
    let eye = match request.eye {
        Eye::Main => surface.main_camera,
        Eye::Mirror => {
            let Ok(link) = receivers.get(surface.main_camera) else {
                return;
            };
            let Ok((mirror, capture)) = mirrors.get(link.0.mirror) else {
                return;
            };
            if link.0 != capture.0 || link.0.eye != surface.main_camera {
                return;
            }
            mirror
        }
    };
    request.current = Some(frame.0);
    request.at_extract = Some(PendingSubmitBoundary::observe(&mut queue, &mut pending));
    request.before_submit = None;
    commands.insert_resource(ShadowFragmentProbe {
        frame: frame.0,
        eye,
        cascade: request.cascade,
        begin,
        finish,
    });
}
fn before(mut req: ResMut<Request>, queue: Res<RenderQueue>, pending: Res<PendingCommandBuffers>) {
    if req.current.is_some() {
        req.before_submit = PendingSubmitBoundary::snapshot(&queue, &pending);
    }
}
fn submitted(req: Res<Request>, queue: Res<RenderQueue>, pending: Res<PendingCommandBuffers>) {
    let Some(frame) = req.current else { return };
    let mut progress = req.progress.lock().unwrap();
    let row = progress.rows.get_mut(&frame).unwrap();
    match PendingSubmitBoundary::submitted_batch(
        req.at_extract,
        req.before_submit,
        PendingSubmitBoundary::snapshot(&queue, &pending),
    ) {
        Ok(s) => row.queue = Some((s.queue_id, s.submitted)),
        Err(e) => {
            row.error.get_or_insert(e);
        }
    }
}

fn begin(
    world: &World,
    view: &ShadowOverlayView,
    raster: [u32; 4],
    forest_cut_key: Option<u64>,
    static_seed: bool,
    invalid: Option<&'static str>,
) -> Option<wgpu::QuerySet> {
    let req = world.resource::<Request>();
    let mut state = req.progress.lock().unwrap();
    let busy = state.busy.is_some();
    let row = state.rows.get_mut(&view.frame)?;
    if row.seen {
        row.error = Some("duplicate_physical_owner");
        return None;
    }
    row.seen = true;
    row.area = u64::from(raster[2]) * u64::from(raster[3]);
    row.metadata = json!({"render_view":view.view.to_bits(),"camera":view.retained.auxiliary_entity?.id().to_bits(),
        "sun":view.retained.main_entity.id().to_bits(),"light_index":view.light_index,
        "texture":format!("{:?}",view.stock_texture),"layer":view.layer,"size":view.size,"raster":raster,
        "clip_bits":view.clip_from_world,"depth_bias_bits":view.depth_bias,"normal_bias_bits":view.normal_bias,"forest_cut":forest_cut_key.is_some(),"forest_cut_key":forest_cut_key.map(|key|format!("{key:016x}")),"forest_order": if forest_cut_key.is_some() { world.get_resource::<ForestDirectionalOrder>().map(|o| format!("{o:?}")) } else { None },"static_depth_seed":static_seed});
    let gpu = world.get_resource::<Gpu>();
    row.error = invalid
        .or_else(|| busy.then_some("previous_readback_busy"))
        .or_else(|| {
            gpu.is_none()
                .then_some("vulkan_pipeline_statistics_unavailable")
        });
    if row.error.is_some() {
        return None;
    }
    state.busy = Some(view.frame);
    Some(gpu?.queries.clone())
}

fn finish(
    world: &World,
    view: &ShadowOverlayView,
    counts: FragmentCounts,
    ok: bool,
    ctx: &mut RenderContext,
) {
    let req = world.resource::<Request>();
    let progress = req.progress.clone();
    let frame = view.frame;
    {
        let mut state = progress.lock().unwrap();
        let row = state.rows.get_mut(&frame).unwrap();
        row.counts = Some(counts.clone());
        let error = if !ok {
            Some("partial_shadow_phase")
        } else if counts.saturated {
            Some("query_slots_exhausted")
        } else if counts.raw || counts.unknown_draws != 0 {
            Some("unclassified_commands")
        } else {
            None
        };
        if let Some(reason) = error {
            row.error = Some(reason);
            state.busy = None;
            return;
        }
    }
    let gpu = world.resource::<Gpu>();
    let encoder = ctx.command_encoder();
    let intervals = counts.interval_roles.len() as u32;
    let size = u64::from(intervals.max(1)) * 8;
    if intervals != 0 {
        encoder.resolve_query_set(&gpu.queries, 0..intervals, &gpu.resolve, 0);
    } else {
        encoder.clear_buffer(&gpu.resolve, 0, Some(8));
    }
    encoder.copy_buffer_to_buffer(&gpu.resolve, 0, &gpu.readback, 0, Some(size));
    let buffer = gpu.readback.clone();
    encoder.map_buffer_on_submit(&gpu.readback, wgpu::MapMode::Read, 0..size, move |mapped| {
        let total = mapped.map_err(|_| "readback_map_error").and_then(|()| {
            let value = buffer
                .slice(0..size)
                .get_mapped_range()
                .map_err(|_| "readback_range_error")
                .and_then(|bytes| fragment_totals(&bytes, &counts));
            buffer.unmap();
            value
        });
        let mut state = progress.lock().unwrap();
        let row = state.rows.get_mut(&frame).unwrap();
        match total {
            Ok((total, proxy)) => {
                row.fragments = Some(total);
                row.proxy_fragments = Some(proxy);
            }
            Err(e) => row.error = Some(e),
        }
        if state.busy == Some(frame) {
            state.busy = None;
        }
    });
}

fn fragment_totals(bytes: &[u8], counts: &FragmentCounts) -> Result<(u64, u64), &'static str> {
    let slots = counts.interval_roles.len();
    if bytes.len() != slots.max(1) * 8 {
        return Err("invalid_query_readback_size");
    }
    let mut total = 0u64;
    let mut proxy = 0u64;
    for (role, word) in counts.interval_roles.iter().zip(bytes.chunks_exact(8)) {
        let value = u64::from_le_bytes(word.try_into().unwrap());
        total = total.checked_add(value).ok_or("fragment_count_overflow")?;
        if *role == FragmentDrawRole::ForestProxy {
            proxy += value;
        }
    }
    Ok((total, proxy))
}

impl Output {
    pub(crate) fn save(self) -> io::Result<()> {
        let progress = self.progress.lock().unwrap();
        let rows: Vec<_> = progress.rows.iter().map(|(frame, row)| {
            let status = row.error.unwrap_or_else(|| {
                if !row.seen { "physical_pass_missing" }
                else if row.queue.is_none() { "submission_unconfirmed" }
                else if row.fragments.is_none() { "readback_pending_at_exit" }
                else { "mapped" }
            });
            let valid = (status == "mapped").then_some(row.fragments).flatten();
            let proxy = valid.and(row.proxy_fragments);
            json!({
                "app_frame": frame, "eye": format!("{:?}", self.eye), "cascade": self.cascade,
                "status": status, "physical": row.metadata, "queue_id": row.queue.map(|q| q.0),
                "submission_id": row.queue.map(|q| q.1), "mask_draws": row.counts.as_ref().map(|c| c.mask_draws),
                "proxy_mask_draws": row.counts.as_ref().map(|c| c.proxy_mask_draws),
                "other_draws": row.counts.as_ref().map(|c| c.other_draws),
                "unknown_draws": row.counts.as_ref().map(|c| c.unknown_draws), "raw": row.counts.as_ref().map(|c| c.raw),
                "query_intervals": row.counts.as_ref().map(|c| c.interval_roles.len()),
                "masked_fragment_shader_invocations": valid,
                "forest_proxy_masked_fragment_shader_invocations": proxy,
                "stock_residual_masked_fragment_shader_invocations": valid.zip(proxy).map(|(v,p)|v-p),
                "masked_fragment_invocations_per_raster_texel":
                    valid.filter(|_| row.area > 0).map(|v| v as f64 / row.area as f64),
            })
        }).collect();
        serde_json::to_writer_pretty(File::create(self.path)?, &json!({"samples":rows}))
            .map_err(io::Error::other)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragment_words_follow_interleaved_roles_and_reject_overflow() {
        let counts = FragmentCounts {
            interval_roles: vec![
                FragmentDrawRole::ForestProxy,
                FragmentDrawRole::Stock,
                FragmentDrawRole::ForestProxy,
            ],
            ..default()
        };
        let words = [11u64, 2, 7].map(u64::to_le_bytes).concat();
        assert_eq!(fragment_totals(&words, &counts), Ok((20, 18)));
        assert!(fragment_totals(&words[8..], &counts).is_err());
        let overflow = [u64::MAX, 1, 0].map(u64::to_le_bytes).concat();
        assert!(fragment_totals(&overflow, &counts).is_err());
        assert_eq!(
            fragment_totals(&[0; 8], &FragmentCounts::default()),
            Ok((0, 0))
        );
    }

    #[test]
    fn physical_selector_is_bounded_and_unambiguous() {
        assert_eq!(
            selection("mirror:3:10,20").unwrap(),
            (Eye::Mirror, 3, [10, 20].into_iter().collect())
        );
        for bad in [
            "main:0:1",
            "portal:2:1",
            "main:2:1,1",
            "main:2:",
            "main:3:2:3",
        ] {
            assert!(selection(bad).is_err());
        }
    }
}
