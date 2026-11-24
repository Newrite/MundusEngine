//! Physical primary-eye forest census on the exact graph that produced the screenshot.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{Arc, Mutex},
};

use bevy::{
    diagnostic::FrameCount,
    pbr::{IndexedColorDraws, StaticMeshPrimarySteady},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        renderer::{
            PendingCommandBuffers, PendingSubmitBoundary, RenderGraph, RenderGraphSystems,
            RenderQueue,
        },
        view::{
            ExtractedView, NoIndirectDrawing,
            screenshot::{ScreenshotCopySubmissions, screenshot_is_prepared},
        },
    },
};
use mundus_world::hlod::HlodNode;
use serde::Serialize;

use crate::{
    forest_view::runtime::driver::Extracted as Forest,
    geometry::{MeshStream, PanoramaMeshVariant},
};

const PHASES: [&str; 6] = [
    "early_prepass_opaque",
    "early_prepass_mask",
    "deferred_opaque",
    "deferred_mask",
    "forward_opaque",
    "forward_mask",
];

#[derive(Clone, Copy)]
struct Request {
    screenshot: Entity,
    camera: Entity,
}

#[derive(Clone, Default, Resource)]
pub(super) struct Panorama(Arc<Mutex<Exchange>>);

#[derive(Default)]
struct Exchange {
    request: Option<Request>,
    receipt: Option<(Entity, Result<Receipt, &'static str>)>,
}

impl Panorama {
    pub(super) fn request(&self, screenshot: Entity, camera: Entity) {
        *self.0.lock().unwrap() = Exchange {
            request: Some(Request { screenshot, camera }),
            receipt: None,
        };
    }

    pub(super) fn save(&self, screenshot: Entity, image: &Path) -> io::Result<()> {
        let mut exchange = self.0.lock().unwrap();
        let (_, receipt) = exchange
            .receipt
            .take()
            .filter(|(owner, _)| *owner == screenshot)
            .ok_or_else(|| io::Error::other("no physical census for the completed screenshot"))?;
        exchange.request = None;
        drop(exchange);
        let mut receipt = receipt.map_err(io::Error::other)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(File::open(image)?)?;
        receipt.image_blake3 = hasher.finalize().to_hex().to_string();
        let mut out = BufWriter::new(
            File::options()
                .write(true)
                .create_new(true)
                .open(image.with_extension("forest-census.json"))?,
        );
        serde_json::to_writer_pretty(&mut out, &receipt)?;
        out.write_all(b"\n")?;
        out.flush()
    }

    pub(super) fn failure(&self) -> Option<&'static str> {
        self.0
            .lock()
            .unwrap()
            .receipt
            .as_ref()?
            .1
            .as_ref()
            .err()
            .copied()
    }
}

#[derive(Default, Resource)]
struct Capture {
    request: Option<Request>,
    app_frame: u32,
    render_frame: u64,
    variants: BTreeMap<AssetId<Mesh>, PanoramaMeshVariant>,
    view: Option<View>,
    extract: Option<PendingSubmitBoundary>,
    before_submit: Option<PendingSubmitBoundary>,
    graph: Option<Result<bevy::render::renderer::QueueSubmitSnapshot, &'static str>>,
}

#[derive(Serialize)]
struct View {
    render_eye: u64,
    viewport: [u32; 4],
    world_from_view: [f32; 16],
    clip_from_view: [f32; 16],
}

#[derive(Clone, Copy, Default, Serialize)]
struct Counts {
    commands: u64,
    instances: u64,
    triangles: u64,
    unsupported_commands: u64,
}

impl Counts {
    fn record(&mut self, commands: u32, instances: u64, indices: u64, triangle_list: bool) {
        self.commands += u64::from(commands);
        self.instances += instances;
        if triangle_list && indices.is_multiple_of(3) {
            self.triangles += indices / 3;
        } else {
            self.unsupported_commands += u64::from(commands);
        }
    }
}

type PhaseCounts = [Counts; PHASES.len()];

#[derive(Serialize)]
struct Tile {
    width_meters: u32,
    xz: [i128; 2],
    phases: PhaseCounts,
}

#[derive(Serialize)]
struct Receipt {
    screenshot: u64,
    image_blake3: String,
    camera: u64,
    app_frame: u32,
    render_frame: u64,
    view: View,
    queue: u64,
    graph_submission: u64,
    screenshot_copy_submission: u64,
    phases: [&'static str; PHASES.len()],
    original_lods: BTreeMap<usize, PhaseCounts>,
    hlod_tiles: Vec<Tile>,
    forest_unknown_variant: PhaseCounts,
    other_authored_meshes: PhaseCounts,
    unclassified_indexed_meshes: PhaseCounts,
    unclassified_leased_meshes: PhaseCounts,
}

pub(super) fn install(app: &mut App) {
    let exchange = Panorama::default();
    app.insert_resource(exchange.clone());
    app.sub_app_mut(RenderApp)
        .insert_resource(exchange)
        .init_resource::<Capture>()
        .init_resource::<IndexedColorDraws>()
        .add_systems(ExtractSchedule, latch)
        .add_systems(
            Render,
            (
                arm.after(RenderSystems::Prepare)
                    .before(RenderSystems::Render),
                finish
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        )
        .add_systems(
            RenderGraph,
            (
                before_submit
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                graph_submitted
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
            ),
        );
}

fn latch(
    frame: Extract<Res<FrameCount>>,
    meshes: Extract<Res<MeshStream>>,
    exchange: Res<Panorama>,
    mut capture: ResMut<Capture>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    let state = exchange.0.lock().unwrap();
    let request = state.request.filter(|_| state.receipt.is_none());
    let render_frame = capture.render_frame + 1;
    *capture = Capture {
        request,
        app_frame: frame.0,
        render_frame,
        ..default()
    };
    if request.is_some() {
        capture.variants = meshes.panorama_variant_handles();
        capture.extract = Some(PendingSubmitBoundary::observe(&mut queue, &mut pending));
    }
}

fn arm(world: &mut World) {
    let Some(request) = world.resource::<Capture>().request else {
        return;
    };
    if !screenshot_is_prepared(world, request.screenshot) {
        return;
    }
    let mut eyes = world.query_filtered::<(Entity, &ExtractedView), With<NoIndirectDrawing>>();
    let mut main = eyes.iter(world).filter(|(_, view)| {
        view.retained_view_entity.main_entity.id() == request.camera
            && view.retained_view_entity.auxiliary_entity.is_none()
            && view.retained_view_entity.subview_index == 0
    });
    let Some((eye, view)) = main.next() else {
        return;
    };
    if main.next().is_some() {
        return;
    }
    let stamp = View {
        render_eye: eye.to_bits(),
        viewport: view.viewport.to_array(),
        world_from_view: view.world_from_view.to_matrix().to_cols_array(),
        clip_from_view: view.clip_from_view.to_cols_array(),
    };
    world.resource_mut::<Capture>().view = Some(stamp);
    world.resource_mut::<IndexedColorDraws>().begin(Some(eye));
}

fn before_submit(
    mut capture: ResMut<Capture>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    if capture.view.is_some() {
        capture.before_submit = PendingSubmitBoundary::snapshot(&queue, &pending);
    }
}

fn graph_submitted(
    mut capture: ResMut<Capture>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    if capture.view.is_some() {
        capture.graph = Some(PendingSubmitBoundary::submitted_batch(
            capture.extract,
            capture.before_submit,
            PendingSubmitBoundary::snapshot(&queue, &pending),
        ));
    }
}

fn finish(
    mut capture: ResMut<Capture>,
    exchange: Res<Panorama>,
    mut ledger: ResMut<IndexedColorDraws>,
    forest: Option<Res<Forest>>,
    steady: Option<Res<StaticMeshPrimarySteady>>,
    copies: Res<ScreenshotCopySubmissions>,
) {
    let (Some(request), Some(view), Some(eye)) =
        (capture.request, capture.view.take(), ledger.eye())
    else {
        return;
    };
    let draws = ledger.finish();
    let receipt = (|| {
        let graph = capture.graph.ok_or("graph submission was not observed")??;
        let copy = copies
            .get(request.screenshot)
            .ok_or("this screenshot request has no encoded and submitted texture copy")?;
        if copy.queue_id != graph.queue_id || copy.submitted.checked_sub(graph.submitted) != Some(1)
        {
            return Err("screenshot copy did not follow the physical main graph");
        }
        let aliases = match forest.as_deref() {
            Some(forest) => forest
                .panorama_aliases(request.camera, eye, capture.app_frame)
                .ok_or("ambiguous alias owner or mismatched forest extract")?,
            None => BTreeMap::new(),
        };
        let mut tiles = BTreeMap::<HlodNode, PhaseCounts>::new();
        let mut receipt = Receipt {
            screenshot: request.screenshot.to_bits(),
            image_blake3: String::new(),
            camera: request.camera.to_bits(),
            view,
            app_frame: capture.app_frame,
            render_frame: capture.render_frame,
            queue: graph.queue_id,
            graph_submission: graph.submitted,
            screenshot_copy_submission: copy.submitted,
            phases: PHASES,
            original_lods: BTreeMap::new(),
            hlod_tiles: Vec::new(),
            forest_unknown_variant: default(),
            other_authored_meshes: default(),
            unclassified_indexed_meshes: default(),
            unclassified_leased_meshes: default(),
        };
        let mut leased = BTreeSet::new();
        if let Some(steady) = steady.as_deref() {
            for (representative, mesh, per_instance, physical) in
                steady.physical_indexed_draw_receipts(eye)
            {
                let owner = representative.id();
                let counts = match aliases.get(&owner) {
                    Some(alias) if alias.mesh == mesh && alias.indices == per_instance => {
                        tiles.entry(alias.node).or_default()
                    }
                    Some(_) => return Err("leased geometry differs from the HLOD owner"),
                    None => &mut receipt.unclassified_leased_meshes,
                };
                let per_instance = u64::from(per_instance);
                for phase in 0..PHASES.len() {
                    let commands = physical.draws[phase];
                    if commands == 0 {
                        continue;
                    }
                    let indices = physical.index_references[phase];
                    if per_instance == 0
                        || !indices.is_multiple_of(per_instance)
                        || !leased.insert((owner, phase))
                    {
                        return Err("invalid physical HLOD index range");
                    }
                    counts[phase].record(
                        commands,
                        indices / per_instance,
                        indices,
                        per_instance.is_multiple_of(3),
                    );
                }
            }
        }
        for draw in draws {
            if leased.contains(&(draw.representative.id(), draw.phase)) {
                return Err("one representative emitted both stock and leased draws in a phase");
            }
            let counts = if let Some(alias) = aliases.get(&draw.representative.id()) {
                if alias.mesh != draw.mesh || alias.indices != draw.count {
                    return Err("direct geometry differs from the HLOD owner");
                }
                tiles.entry(alias.node).or_default()
            } else {
                match capture.variants.get(&draw.mesh) {
                    Some(PanoramaMeshVariant::Forest(level)) => {
                        receipt.original_lods.entry(*level).or_default()
                    }
                    Some(PanoramaMeshVariant::UnverifiedForest) => {
                        &mut receipt.forest_unknown_variant
                    }
                    _ if matches!(
                        capture.variants.get(&draw.source),
                        Some(
                            PanoramaMeshVariant::Forest(_) | PanoramaMeshVariant::UnverifiedForest
                        )
                    ) =>
                    {
                        &mut receipt.forest_unknown_variant
                    }
                    Some(PanoramaMeshVariant::OtherAuthored) => &mut receipt.other_authored_meshes,
                    None => &mut receipt.unclassified_indexed_meshes,
                }
            };
            let instances = u64::from(draw.instances);
            counts[draw.phase].record(
                1,
                instances,
                u64::from(draw.count) * instances,
                draw.triangle_list && draw.count.is_multiple_of(3),
            );
        }
        receipt.hlod_tiles = tiles
            .into_iter()
            .map(|(node, phases)| Tile {
                width_meters: node.level().width_meters(),
                xz: node.xz(),
                phases,
            })
            .collect();
        Ok(receipt)
    })();
    exchange.0.lock().unwrap().receipt = Some((request.screenshot, receipt));
}
