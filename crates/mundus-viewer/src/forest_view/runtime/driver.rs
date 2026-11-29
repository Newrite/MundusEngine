//! Attach independently certified forest roots using one shared source and model bank.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bevy::{
    camera::{
        CameraUpdateSystems, RenderTarget,
        primitives::{Aabb, Frustum},
        visibility::{
            CpuVisibilityScopes, CpuVisibilitySelection, ManagedVisibilityCandidate,
            NoFrustumCulling, VisibilitySystems,
        },
    },
    core_pipeline::prepass::DeferredPrepass,
    diagnostic::FrameCount,
    ecs::system::SystemParam,
    pbr::{
        ForestDirectionalCuts, PlanarBinding, PlanarWaterCapture, PlanarWaterLink,
        PlanarWaterReceiver, PrepareStaticMeshInstances, PrepareStockPlanarLods,
        RequestStaticMeshPrimary, StaticMeshCutScope, StaticMeshInstanceBuffers,
        StaticMeshPacketPhases, StaticMeshPrimaryCut, StaticMeshPrimaryIntent,
        StaticMeshPrimaryPacket, StaticMeshPrimarySteady, StaticMeshRangeFrontier,
        StaticMeshSourceRecipes, StaticMeshSubmittedCover,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_resource::PipelineCache,
        renderer::{RenderDevice, RenderQueue},
        sync_world::RenderEntity,
        texture::GpuImage,
        view::{ExtractedView, NoIndirectDrawing},
    },
    window::WindowRef,
};
use mundus_world::Bounds;
use mundus_world::hlod::{
    HlodNode,
    node_packet::tier::NodeTierSlabReceipt,
    selection::{HlodDistance, HlodDistanceBands},
};

use crate::{
    Pilot, SceneIndex,
    config::forest_lod::{RegionalLodBands, RegionalLodOverrides},
    config::{DirectionalForestHlod, ExteriorView},
    editor::Editor,
    forest_discovery::dispatch::{DirectionalForestProgress, DirectionalForestViews},
    forest_spatial::{ForestSpatialIndex, ForestTierScope},
    forest_tier_startup::{
        CurrentForestTiers, ForestTierPublication, ForestTierStartup, ForestTierWindow,
        visual::{VisualForestProducts, eligible_regional_color_distance},
    },
    frame_budget::StreamingPhase,
    geometry::MeshStream,
    render::MainEye,
    stream::{DeferredReadiness, Stream, forest_source::ForestSourceDraw},
    texture::TextureStream,
};

use super::super::{
    frontier::{
        ForestColorIntent, ForestFrontierDecision, ForestFrontierFootprints, ForestFrontierMember,
        ForestFrontierReady, ForestFrontierScope, ForestPreparation, ForestPreparationIntent,
    },
    upper::models::{Model, ModelAllocation, ModelStageError},
};
use super::{
    ForestFrontier, ForestFrontierEntry, ForestFrontierKind, ForestRuntime, PendingCut,
    PreparedCut, PreparedMember, SourceProgress, SubmittedCut,
    canonical::CanonicalSlabs,
    directional, grazing, mirror,
    models::{GeometryGate, ModelProbe, Models, color_model_outside},
    promotion::{ExtractedPreview, Preview},
    source::RegionalStockDelta,
};

type MainCutQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Camera,
        &'static RenderTarget,
        &'static GlobalTransform,
        &'static Frustum,
        &'static Projection,
        Option<&'static mut StaticMeshPrimaryCut>,
        Option<&'static mut CpuVisibilityScopes>,
    ),
    (
        With<MainEye>,
        With<DeferredPrepass>,
        With<NoIndirectDrawing>,
        Without<StaticMeshPrimaryPacket>,
    ),
>;

#[derive(SystemParam)]
struct MainInputs<'w, 's> {
    eye: MainCutQuery<'w, 's>,
    shadow_casters: directional::visibility::CasterLists<'w, 's>,
    startup: Option<Res<'w, ForestTierStartup>>,
    editor: Option<ResMut<'w, Editor>>,
    visual: ResMut<'w, VisualForestProducts>,
    phase: Option<Res<'w, StreamingPhase>>,
    regional_settings: Res<'w, RegionalLodOverrides>,
    stream: ResMut<'w, Stream>,
    pilot: Res<'w, Pilot>,
    index: Res<'w, SceneIndex>,
    geometry: ResMut<'w, MeshStream>,
    materials: ResMut<'w, Assets<StandardMaterial>>,
    textures: Res<'w, TextureStream>,
    device: Res<'w, RenderDevice>,
    frame: Res<'w, FrameCount>,
}

#[derive(Resource, Default)]
pub(super) struct Driver {
    scope: Option<ForestTierScope>,
    eyes: [EyeRoots; 2],
    canonical: BTreeMap<HlodNode, Arc<CanonicalRoot>>,
    canonical_window: CanonicalWindow,
    models: Models,
    directional_policy: Option<DirectionalForestHlod>,
    directional: directional::Directional,
    directional_source_slabs: BTreeSet<HlodNode>,
    retired: Mutex<Vec<Arc<ModelAllocation>>>,
    generation: u64,
    trace_frames: bool,
    stock_control: Option<super::cpu_receipt::StockControl>,
    editor_roots: EditorRoots,
    regional_backing_revision: u64,
}

#[derive(Default)]
struct EditorRoots {
    roster: Option<(Entity, u64)>,
    nodes: Vec<(HlodNode, Bounds)>,
    bands: Option<HlodDistanceBands>,
}

#[derive(Default)]
struct CanonicalWindow {
    admitted: Option<ForestTierPublication>,
    early: Option<ForestTierPublication>,
    roots: Arc<BTreeSet<HlodNode>>,
}

impl CanonicalWindow {
    fn matches(
        &self,
        admitted: Option<&ForestTierWindow>,
        early: Option<&ForestTierWindow>,
    ) -> bool {
        fn same(a: Option<&ForestTierWindow>, b: Option<&ForestTierPublication>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => a.matches_publication(b),
                (None, None) => true,
                _ => false,
            }
        }
        (admitted.is_some() || early.is_some())
            && same(admitted, self.admitted.as_ref())
            && same(early, self.early.as_ref())
    }
}

impl Driver {
    pub(super) fn directional_policy(&self) -> Option<DirectionalForestHlod> {
        self.directional_policy
    }

    pub(super) fn directional(&self) -> &directional::Directional {
        &self.directional
    }

    pub(super) fn directional_binding_unobserved(&self, node: HlodNode) -> bool {
        self.models.directional_binding_unobserved(node)
    }

    fn directional_roots<'a>(
        canonical: &'a BTreeMap<HlodNode, Arc<CanonicalRoot>>,
        roots: &'a BTreeSet<HlodNode>,
    ) -> impl Iterator<Item = &'a ForestFrontierFootprints> + Clone {
        roots
            .iter()
            .filter_map(|node| canonical.get(node)?.footprint.as_ref())
    }
}

#[derive(Clone, Copy, PartialEq)]
struct EyeOwner {
    camera: Entity,
    scope: ForestTierScope,
    link: Option<PlanarWaterLink>,
}

#[derive(Default)]
struct EyeRoots {
    current: Option<EyeOwner>,
    optics: Option<mirror::Optics>,
    raster: Option<grazing::CameraStamp>,
    roots: BTreeMap<HlodNode, Root>,
}

struct CanonicalRoot {
    tier: ForestTierScope,
    slabs: BTreeMap<[i128; 2], NodeTierSlabReceipt>,
    footprint: Option<ForestFrontierFootprints>,
    basis: Option<Arc<CanonicalSlabs>>,
}

struct CameraView<'w> {
    camera: Entity,
    optics: Option<mirror::Optics>,
    position: Vec3,
    frustum: Frustum,
    reach: Option<HlodDistance>,
    raster: Option<grazing::CameraStamp>,
    stationary: bool,
    stock_floor_required: bool,
    cut: Option<Mut<'w, StaticMeshPrimaryCut>>,
    selections: Option<Mut<'w, CpuVisibilityScopes>>,
}

struct ResidentBindings<'a> {
    stream: &'a Stream,
    geometry: &'a MeshStream,
    textures: &'a TextureStream,
    materials: &'a Assets<StandardMaterial>,
}

impl CameraView<'_> {
    fn intent(&self, packet: &StaticMeshPrimaryPacket, frame: u32) -> StaticMeshPrimaryIntent {
        self.optics.map_or_else(
            || StaticMeshPrimaryIntent::new(packet, frame, StaticMeshRangeFrontier::Parent),
            |optics| optics.intent(packet, frame),
        )
    }
}

struct Root {
    key: StaticMeshCutScope,
    canonical: Option<Arc<CanonicalRoot>>,
    settled_frontier: Option<SettledFrontier>,
    incoming: Option<Arc<ForestFrontier<PreparedMember>>>,
    prepared: Option<Arc<PreparedCut>>,
    near_stock: bool,
    distance_frontier: Option<Arc<ForestFrontier<PreparedMember>>>,
    installed: Option<Arc<Attachment>>,
    submitted: Option<StaticMeshSubmittedCover>,
    preview: Option<Arc<Preview>>,
    successor: Option<Arc<Attachment>>,
    missing_delta: Option<(Weak<PreparedCut>, Weak<PreparedCut>)>,
    geometry_gates: BTreeMap<HlodNode, GeometryGate>,
    color_intent: ForestColorIntent,
    color_trace: String,
    declared_stock: Arc<BTreeSet<Entity>>,
    refused_grazing: Option<grazing::CameraStamp>,
    clipped_aliases: bool,
}

impl Root {
    fn model_owners(&self) -> impl Iterator<Item = &Arc<Model>> {
        let incoming = self.incoming.iter().flat_map(|frontier| {
            frontier
                .entries()
                .iter()
                .filter_map(|entry| {
                    let ForestFrontierEntry::Drawable(draw) = entry else {
                        return None;
                    };
                    match draw.token.as_ref() {
                        PreparedMember::Proxy(models) => Some(models.as_ref()),
                        PreparedMember::Source => None,
                    }
                })
                .flatten()
        });
        self.installed
            .iter()
            .map(|cut| cut.pending.cut().models())
            .chain(self.prepared.iter().map(|cut| cut.models()))
            .chain(self.preview.iter().map(|preview| preview.target.models()))
            .chain(
                self.successor
                    .iter()
                    .map(|next| next.pending.cut().models()),
            )
            .flatten()
            .chain(incoming)
    }
}

/// A held game eye can replay requests when selection had no unresolved
/// drawable candidates. The live packet and its backing still go through
/// refresh_eye and render extraction.
struct SettledFrontier {
    raster: grazing::CameraStamp,
    bands: HlodDistanceBands,
    regional_bands: RegionalLodBands,
    canonical: Weak<CanonicalRoot>,
    installed: Option<Weak<Attachment>>,
    grazing: bool,
    demand: Box<[(ForestPreparationIntent, HlodNode)]>,
    regional_demand: Box<[(ForestPreparationIntent, HlodNode)]>,
}

impl SettledFrontier {
    fn matches(&self, other: &Self) -> bool {
        self.raster == other.raster
            && self.bands == other.bands
            && self.regional_bands == other.regional_bands
            && self.canonical.ptr_eq(&other.canonical)
            && self.grazing == other.grazing
            && match (&self.installed, &other.installed) {
                (None, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b),
                _ => false,
            }
    }
}

struct Attachment {
    pending: PendingCut,
    authoritative: bool,
    routing_only: bool,
    routed_stock: Option<StockRouting>,
    released_cells: BTreeSet<HlodNode>,
    exclusive: AtomicBool,
    acknowledged: AtomicBool,
    report: Mutex<Option<SubmittedCut>>,
    stock_gate: Option<Mutex<Option<StockGate>>>,
    grazing: Option<grazing::Proof>,
}

struct StockRouting {
    complete: Arc<BTreeSet<Entity>>,
    added: Box<[Entity]>,
    donor_roots: Box<[(mundus_world::PlacementPageId, Entity)]>,
}

impl StockRouting {
    fn staged(
        complete: BTreeSet<Entity>,
        declared: &BTreeSet<Entity>,
        from: &PreparedCut,
        to: &PreparedCut,
    ) -> Self {
        let added = complete.difference(declared).copied().collect();
        let incumbent: BTreeSet<_> = from.routed_packed_roots().collect();
        let donor_roots = to
            .routed_packed_roots()
            .filter(|root| !incumbent.contains(root))
            .collect();
        Self {
            complete: Arc::new(complete),
            added,
            donor_roots,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StockGate {
    ViewPending,
    MirrorBindingPending,
    StockBindingsPending,
    Recipes(Option<StaticMeshSourceRecipes>),
    StockPhasePending,
    GrazingStockSample,
    GrazingStockRejected,
    GrazingViewChanged,
    StockControl,
    AliasPhasePending,
    RegionalPending(&'static str),
    OfferPending,
    Offered,
    Exclusive,
}

impl Attachment {
    fn committed_successor_frame(&self) -> Option<u32> {
        self.pending
            .packet
            .coverage_frame()
            .or_else(|| self.pending.packet.per_tree_successor_frame())
    }

    fn report_stock_gate(&self, gate: StockGate) {
        let Some(last) = &self.stock_gate else { return };
        let mut last = last.lock().unwrap();
        if last.as_ref() != Some(&gate) {
            let scope = self.pending.cut().scope();
            info!(camera = ?scope.eye, root = ?scope.root, ?gate, "forest runtime scoped render acquisition gate");
            *last = Some(gate);
        }
    }
}

pub(super) fn install(app: &mut App, trace: bool) {
    let directional_policy = app
        .world()
        .contains_resource::<ForestTierStartup>()
        .then(|| app.world().get_resource::<ExteriorView>())
        .flatten()
        .and_then(|view| view.shadows)
        .and_then(|shadows| shadows.forest_hlod);
    crate::geometry::install_authored_mesh_tracking(app);
    app.insert_resource(Driver {
        trace_frames: trace,
        stock_control: super::cpu_receipt::StockControl::requested(),
        directional_policy,
        ..default()
    })
    .add_systems(First, adopt_successors)
    .add_systems(
        PostUpdate,
        update
            .after(CameraUpdateSystems)
            .after(VisibilitySystems::UpdateFrusta)
            .after(crate::geometry::track_authored_mesh_changes)
            .after(crate::texture::track_authored_image_changes)
            .before(VisibilitySystems::VisibilityPropagate)
            .in_set(RequestStaticMeshPrimary),
    );
    app.sub_app_mut(RenderApp)
        .init_resource::<Extracted>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            (
                (
                    probe_models,
                    publish
                        .after(bevy::pbr::deferred::prepare_deferred_lighting_pipelines)
                        .after(PrepareStockPlanarLods),
                    prepare_previews,
                )
                    .chain()
                    .after(PrepareStaticMeshInstances)
                    .in_set(RenderSystems::PrepareBindGroups),
                observe
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
    if directional_policy.is_some() {
        let account = app.world().resource::<crate::memory::Memory>().account(
            crate::memory::Consumer::Shadow,
            crate::memory::BackingKind::Dedicated,
        );
        let render = app.sub_app_mut(RenderApp);
        render
            .insert_resource(bevy::pbr::ForestCanopyGeometry::new(
                crate::memory::dedicated_render_budget(account),
            ))
            .init_resource::<ForestDirectionalCuts>();
        directional::install_extraction(render);
    }
    if directional_policy.is_some() {
        directional::visibility::install(app);
    }
}

fn adopt_successors(
    mut driver: ResMut<Driver>,
    mut owner: ResMut<ForestRuntime>,
    mut visual: ResMut<VisualForestProducts>,
    mut stream: ResMut<Stream>,
    mut commands: Commands,
) {
    #[cfg(feature = "tracy")]
    let _zone = bevy::log::info_span!("streaming.forest.adopt_successors").entered();
    for root in driver
        .eyes
        .iter_mut()
        .flat_map(|eye| eye.roots.values_mut())
    {
        let Some(next) = root
            .successor
            .take_if(|next| next.committed_successor_frame().is_some())
        else {
            continue;
        };
        let old = root.installed.replace(next.clone());
        if let Some(old) = &old {
            hide_replaced_aliases(old, Some(&next), &mut commands);
            owner.retire(old.pending.cut().scope());
            debug!(
                root = ?next.pending.cut().scope().root,
                incumbent_generation = %old.pending.packet.generation(),
                successor_generation = %next.pending.packet.generation(),
                successor_frame = ?next.committed_successor_frame(),
                models = ?next.pending.cut().models().iter().map(|model| model.node).collect::<Vec<_>>(),
                "{}", if next.authoritative {
                    "forest runtime adopted direct regional successor"
                } else {
                    "forest runtime adopted direct per-tree successor"
                }
            );
        }
        if let Some(stock) = &next.routed_stock {
            root.declared_stock = stock.complete.clone();
            for &entity in &stock.added {
                if let Ok(mut entity) = commands.get_entity(entity) {
                    entity.remove::<bevy::pbr::StaticMeshRegionalDonor>();
                }
            }
        }
        owner.nominate(&next.pending);
        if next.authoritative {
            owner.accept_authoritative(&next.pending, &stream);
        }
        if let Some(stock) = &next.routed_stock
            && let Some(old) = old
        {
            stream.acknowledge_packed_donors(
                next.pending.cut().scope().tier.room,
                old.pending.packet.generation(),
                stock.donor_roots.iter().copied(),
            );
        }
        if next.authoritative {
            visual.protect_selected(
                next.pending
                    .cut()
                    .models()
                    .iter()
                    .filter_map(|model| model.regional_product().is_some().then_some(model.node)),
            );
        }
        root.submitted = None;
        root.near_stock = false;
        root.clipped_aliases = false;
        root.distance_frontier = None;
    }
}

fn hide_replaced_aliases(old: &Attachment, current: Option<&Attachment>, commands: &mut Commands) {
    for alias in old.pending.cut().aliases() {
        if current.is_some_and(|next| next.pending.cut().aliases().any(|keep| keep == alias)) {
            continue;
        }
        if let Ok(mut entity) = commands.get_entity(alias) {
            entity
                .insert(Visibility::Hidden)
                .remove::<NoFrustumCulling>();
        }
    }
}

fn cancel_regional_successor(
    root: &mut Root,
    cut: &mut StaticMeshPrimaryCut,
    commands: &mut Commands,
    reason: &'static str,
) {
    if let Some(staged) = root.successor.take() {
        debug!(
            root = ?staged.pending.cut().scope().root,
            successor = %staged.pending.packet.generation(),
            reason,
            "forest runtime withdrew direct regional successor"
        );
        cut.cancel_regional_successor(root.key);
        hide_replaced_aliases(&staged, root.installed.as_deref(), commands);
    }
}

fn update(
    mut input: MainInputs,
    mut mirrors: mirror::Cameras,
    exterior: Option<Res<crate::config::ExteriorView>>,
    shadow_views: Option<Res<DirectionalForestViews>>,
    regional: Option<Res<crate::forest_tier_startup::regional::RegionalCanopies>>,
    mut shadow_progress: Option<ResMut<DirectionalForestProgress>>,
    mut owner: ResMut<ForestRuntime>,
    mut driver: ResMut<Driver>,
    mut commands: Commands,
) {
    #[cfg(feature = "tracy")]
    let _zone = bevy::log::info_span!("streaming.forest.update").entered();
    let driver = &mut *driver;
    let phase = input.phase.as_deref().copied().unwrap_or_default();
    owner.startup_required = phase.is_initial_loading()
        && input.startup.as_ref().is_some_and(|startup| {
            startup.owns_space(&input.pilot.space)
                && startup.configured_distance_bands().is_some()
                && startup.prepared().visual_catalogue().is_some()
        });
    owner.startup_ready = None;
    if let Some(progress) = shadow_progress.as_deref_mut() {
        progress.mesh_work(
            driver
                .models
                .directional_preparing(&input.geometry, |node| progress.wants(node)),
        );
    }
    let selected = input
        .startup
        .as_ref()
        .and_then(|startup| startup.request_scope(&input.stream))
        .filter(|scope| scope.source.space().id == input.pilot.space);
    let game_scope = selected.as_ref().and_then(|source| {
        Some(ForestTierScope {
            room: source.room,
            authority: source.authority,
            request: source.request,
            geometry_manifest: input.geometry.forest_geometry_manifest()?,
        })
    });
    let editor_room = input.editor.as_deref_mut().and_then(|editor| {
        let (room, stock) = input.stream.regional_editor_stock(&input.pilot.space)?;
        let stamp = (room, stock.authored_root_revision()?);
        if driver.editor_roots.roster != Some(stamp) {
            driver.editor_roots.roster = Some(stamp);
            driver.editor_roots.nodes = stock.authored_roots().into_iter().collect();
        }
        let (_, camera, _, pose, frustum, projection, _, _) = input.eye.single_mut().ok()?;
        if !camera.is_active {
            return None;
        }
        let reach = crate::forest_discovery::dispatch::camera_reach(projection);
        let mut wanted = driver
            .editor_roots
            .nodes
            .iter()
            .filter_map(|&(node, bounds)| {
                let distance =
                    HlodDistance::to_bounds(pose.translation().to_array(), bounds).ok()?;
                let visible = frustum.intersects_obb_identity(&aabb(bounds));
                (visible || reach.is_some_and(|reach| distance <= reach))
                    .then_some((node, !visible, distance))
            })
            .collect::<Vec<_>>();
        wanted.sort_by(|(a, hidden_a, distance_a), (b, hidden_b, distance_b)| {
            hidden_a
                .cmp(hidden_b)
                .then_with(|| {
                    distance_a
                        .partial_cmp(distance_b)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.cmp(b))
        });
        editor.request_visual_forest_roots(wanted.into_iter().map(|(node, _, _)| node));
        Some(room)
    });
    let editor_scope = input
        .editor
        .as_deref()
        .zip(editor_room)
        .and_then(|(editor, room)| {
            editor
                .with_current_visual_forest(room, |_, tiers, sequence| {
                    let scope = ForestTierScope {
                        room,
                        authority: tiers.authority,
                        request: tiers.request,
                        geometry_manifest: tiers.geometry_manifest,
                    };
                    if !input.stream.set_editor_forest_source(
                        tiers.source.clone(),
                        tiers.authority,
                        tiers.request,
                        sequence.clone(),
                    ) {
                        return None;
                    }
                    if driver.editor_roots.bands.is_none() {
                        driver.editor_roots.bands =
                            ForestSpatialIndex::read_bands(tiers.vfs).ok().flatten();
                    }
                    Some(scope)
                })
                .flatten()
        });
    let scope = game_scope.or(editor_scope);
    let bindings = ResidentBindings {
        stream: &input.stream,
        geometry: &input.geometry,
        textures: &input.textures,
        materials: &input.materials,
    };
    let main = input.eye.single_mut().ok().and_then(
        |(camera, view, target, pose, frustum, projection, cut, selections)| {
            (view.is_active && matches!(target, RenderTarget::Window(WindowRef::Primary)))
                .then_some(CameraView {
                    camera,
                    optics: None,
                    position: pose.translation(),
                    frustum: *frustum,
                    reach: crate::forest_discovery::dispatch::camera_reach(projection),
                    raster: grazing::CameraStamp::current(view, pose.to_matrix()),
                    stationary: false,
                    stock_floor_required: false,
                    cut,
                    selections,
                })
        },
    );
    let reflected = match (main.as_ref(), game_scope) {
        (Some(main), Some(scope)) => mirrors.current(main.camera, scope.room),
        _ => None,
    }
    .map(|view| CameraView {
        camera: view.optics.link.mirror,
        optics: Some(view.optics),
        position: view.position,
        frustum: view.frustum,
        reach: None,
        raster: view.raster,
        stationary: false,
        stock_floor_required: exterior
            .as_ref()
            .and_then(|exterior| exterior.water)
            .and_then(|water| water.planar_mesh_lods)
            .is_some_and(|policy| policy.enabled),
        cut: view.cut,
        selections: view.selections,
    });
    let mut views = [main, reflected];
    for (eye, view) in driver.eyes.iter_mut().zip(&mut views) {
        let next = view.as_ref().zip(scope).map(|(view, scope)| EyeOwner {
            camera: view.camera,
            scope,
            link: view.optics.map(|optics| optics.link),
        });
        if eye.current != next {
            eye.retire(&mut owner, &mut driver.models, &mut commands);
            eye.current = next;
            *view = None;
        }
        eye.optics = view.as_ref().and_then(|view| view.optics);
        if let Some(view) = view {
            view.stationary = view.raster.is_some() && view.raster == eye.raster;
        }
        eye.raster = view.as_ref().and_then(|view| view.raster);
    }
    if driver.scope != scope {
        owner.reset_preparation_signals();
        input.visual.retain_scope(scope);
        driver.directional = directional::Directional::default();
        driver.canonical.clear();
        driver.canonical_window = CanonicalWindow::default();
        driver
            .models
            .clear(&mut commands, driver.retired.get_mut().unwrap());
        driver.scope = scope;
        driver.directional_source_slabs.clear();
        driver
            .models
            .retain_regional(true, &mut commands, driver.retired.get_mut().unwrap());
    }
    let Some(scope) = scope else {
        let _ = input.geometry.set_upper_forest_geometry_demand([]);
        return;
    };
    let next_window = input
        .startup
        .as_ref()
        .and_then(|startup| startup.current_window(&input.stream));
    let early_window = input
        .startup
        .as_ref()
        .and_then(|startup| startup.early_window(&input.stream));
    let has_game_window = next_window.is_some() || early_window.is_some();
    let Some(bands) = input
        .startup
        .as_ref()
        .and_then(|startup| startup.request_distance_bands(&input.stream))
        .or(driver.editor_roots.bands)
    else {
        driver.directional = directional::Directional::default();
        return;
    };
    let regional_bands = input.regional_settings.resolve(bands);
    if !has_game_window {
        driver.directional = directional::Directional::default();
        driver.directional_source_slabs.clear();
        driver.canonical_window = CanonicalWindow::default();
    }
    let space = input.pilot.space.as_str();
    let layers = input.stream.layers(space);
    let frame = input.frame.0;
    for (eye, view) in driver.eyes.iter().zip(&mut views) {
        let Some(current) = view else { continue };
        if eye.current.is_none()
            || (!has_game_window && editor_scope.is_none() && eye.roots.is_empty())
        {
            *view = None;
            continue;
        }
        if current.cut.is_none() || current.selections.is_none() {
            commands
                .entity(current.camera)
                .insert(StaticMeshPrimaryCut::default());
            *view = None;
            continue;
        }
    }
    // Use the last selection's pending work and renew the installed roster
    // before checking its physical claims against newly published stock.
    let mut completed = None;
    with_window(
        next_window.as_ref(),
        early_window.as_ref(),
        input.editor.as_deref().zip(editor_room),
        &input.stream,
        |_, _, tiers| {
            if tiers.space != space {
                return;
            }
            let requested = driver.eyes.iter().zip(&views).flat_map(|(eye, view)| {
                let allow_absent = view
                    .as_ref()
                    .is_some_and(|view| view.optics.is_none() && driver.stock_control.is_none());
                eye.roots
                    .values()
                    .filter_map(move |root| Some((root.incoming.as_ref()?, allow_absent)))
            });
            let preferred_shadows = driver
                .directional_source_slabs
                .iter()
                .copied()
                .filter(|node| {
                    shadow_progress
                        .as_ref()
                        .is_some_and(|progress| progress.wants(*node))
                })
                .collect();
            match owner.prepare_sources(
                requested,
                &driver.directional_source_slabs,
                driver
                    .directional
                    .roster_groups(&driver.canonical_window.roots),
                preferred_shadows,
                &tiers,
                &input.stream,
                super::SourceWindows {
                    admitted: next_window.as_ref(),
                    early: early_window.as_ref(),
                },
                phase,
            ) {
                SourceProgress::Prepared(proof) => completed = Some(proof),
                SourceProgress::Advanced(node) => {
                    if let Some(progress) = shadow_progress.as_deref_mut() {
                        progress.advanced(node);
                    }
                }
                SourceProgress::PagePending(node, page) => {
                    if let Some(progress) = shadow_progress.as_deref_mut() {
                        progress.waiting_for_page(node, page);
                    }
                }
                _ => {}
            }
        },
    );
    if let Some(proof) = completed {
        let node = proof.node();
        let bytes = proof.needed_bytes();
        let admitted = owner.admit_source(proof, &input.stream);
        if let Some(progress) = shadow_progress.as_deref_mut() {
            if admitted {
                progress.advanced(node);
            } else if input.stream.forest_host_headroom() < bytes {
                progress.waiting_for_host(node, bytes);
            }
        }
    }
    let mut allocation_need = owner.take_source_preparation_need().map(|host| (0, host));
    for (eye, view) in driver.eyes.iter_mut().zip(&mut views) {
        let Some(current) = view else { continue };
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.forest.refresh_eye").entered();
        refresh_eye(
            eye,
            current,
            &mut owner,
            &bindings,
            regional_bands,
            frame,
            &mut driver.generation,
            &mut commands,
        );
    }
    let backing_revision = input.visual.backing_revision();
    if driver.regional_backing_revision != backing_revision {
        driver.regional_backing_revision = backing_revision;
        driver
            .models
            .retain_regional(false, &mut commands, driver.retired.get_mut().unwrap());
    }
    driver.models.clear_completed_regional_probes();

    let mut demand = [Vec::new(), Vec::new()];
    let mut regional_demand = Vec::new();
    let mut stages = Vec::new();
    let mut regional_stages = Vec::new();
    let mut directional_leads = Vec::new();
    let mut shadow_roots = BTreeSet::new();
    let mut directional_requests = 0;
    let mut outside_color_requests = [0; 2];
    let mut main_evaluated = false;
    let mut startup_targets = StartupRegionalTargets::default();
    with_window(
        next_window.as_ref(),
        early_window.as_ref(),
        input.editor.as_deref().zip(editor_room),
        &input.stream,
        |roots, early_roots, tiers| {
            if tiers.space != space {
                return;
            }
            let same_window = driver
                .canonical_window
                .matches(next_window.as_ref(), early_window.as_ref());
            let visible = if same_window {
                driver.canonical_window.roots.clone()
            } else {
                Arc::new(
                    roots
                        .iter()
                        .chain(early_roots)
                        .copied()
                        .map(stable_root)
                        .collect::<BTreeSet<_>>(),
                )
            };
            let mut directional_views = driver
                .directional_policy
                .zip(shadow_views.as_deref())
                .zip(selected.as_ref())
                .map(|((policy, views), source)| (policy, views.current(source).peekable()));
            let has_directional = directional_views
                .as_mut()
                .is_some_and(|(_, views)| views.peek().is_some());
            if has_directional {
                shadow_roots.extend(visible.iter());
            }
            if has_directional || views.iter().any(Option::is_some) {
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.forest.canonical_roots").entered();
                for &node in visible.iter() {
                    // The admitted windows are immutable. A root pruned while
                    // its consumers were inactive still needs to be rebuilt.
                    if same_window && driver.canonical.contains_key(&node) {
                        continue;
                    }
                    if CanonicalRoot::refresh(
                        &mut driver.canonical,
                        node,
                        &tiers,
                        frame,
                        driver.trace_frames,
                    ) {
                        for (eye, view) in driver.eyes.iter_mut().zip(&mut views) {
                            let Some((root, view)) = eye.roots.get_mut(&node).zip(view.as_mut())
                            else {
                                continue;
                            };
                            detach(
                                root,
                                view.cut.as_mut().unwrap(),
                                view.selections.as_mut().unwrap(),
                                &mut owner,
                                &mut commands,
                            );
                        }
                        driver.models.discard_foreign_root(
                            node,
                            driver.canonical[&node].tier,
                            driver.canonical[&node].basis().map(Arc::as_ref),
                            &mut commands,
                            driver.retired.get_mut().unwrap(),
                        );
                    }
                }
                if has_game_window && !same_window {
                    driver.canonical_window = CanonicalWindow {
                        admitted: next_window.as_ref().map(ForestTierWindow::publication),
                        early: early_window.as_ref().map(ForestTierWindow::publication),
                        roots: visible.clone(),
                    };
                }
            }
            for (index, (eye, view)) in driver.eyes.iter_mut().zip(&mut views).enumerate() {
                let Some(view) = view else { continue };
                #[cfg(feature = "tracy")]
                let _zone = info_span!("streaming.forest.select_eye").entered();
                main_evaluated |= index == 0;
                eye.resolve(&visible, &driver.canonical, &mut driver.generation);
                select_eye(
                    eye,
                    view,
                    &visible,
                    &bands,
                    regional_bands,
                    &layers,
                    &mut owner,
                    &bindings,
                    &mut driver.models,
                    (index == 0).then_some((&*input.visual, &tiers)),
                    has_game_window && index == 0,
                    frame,
                    &mut demand[index],
                    &mut regional_demand,
                    &mut commands,
                    driver.trace_frames,
                );
                if has_game_window && phase.is_initial_loading() {
                    // Resolve each eye's eligibility before sharing model demand with
                    // other eyes and cascades. The complete cut still owns its routing.
                    demand[index].retain(|&(_, node)| {
                        let footprint = || {
                            eye.roots
                                .get(&stable_root(node))
                                .and_then(|root| root.canonical.as_ref())
                                .and_then(|root| root.footprint.as_ref())
                                .and_then(|footprint| footprint.bounds(node))
                        };
                        let outside = color_model_outside(&tiers, node, footprint, &view.frustum);
                        outside_color_requests[index] += usize::from(outside);
                        !outside
                    });
                }
                if owner.startup_required && index == 0 {
                    startup_targets = selected_startup_regional_targets(
                        eye,
                        view,
                        &tiers,
                        &input.visual,
                        &input.stream,
                        driver.stock_control.is_none(),
                    );
                }
            }
            regional_demand.sort_unstable_by_key(|&(intent, node)| {
                (intent, std::cmp::Reverse(node.level()), node)
            });
            regional_demand.dedup();
            let desired_regional = |node| {
                driver.eyes[0]
                    .roots
                    .get(&stable_root(node))
                    .is_some_and(|root| root.color_intent.wants_regional(node))
            };
            input.visual.set_demand(
                &tiers,
                regional_demand.iter().copied(),
                desired_regional,
                phase,
            );
            regional_stages.extend(regional_demand.iter().filter_map(|&(_, node)| {
                input
                    .visual
                    .ready_for(tiers.plans.get(&node)?)
                    .map(|_| node)
            }));
            let now = std::time::Instant::now();
            let defer_main_model = |node: HlodNode| {
                std::iter::successors(Some(node), |node| node.parent()).any(|region| {
                    desired_regional(region) && input.visual.color_preparing(region, now)
                })
            };
            let shadow_demand = match directional_views {
                Some((policy, views)) => driver.directional.select(
                    views,
                    Driver::directional_roots(&driver.canonical, &shadow_roots),
                    bands,
                    frame,
                    policy,
                    &directional::Inputs {
                        tiers: &tiers,
                        windows: directional::Windows {
                            admitted: next_window.as_ref(),
                            early: early_window.as_ref(),
                        },
                        source: &owner.source,
                        models: &driver.models,
                        stream: &input.stream,
                        geometry: &input.geometry,
                        regional: regional.as_deref(),
                        caster_lists: &input.shadow_casters,
                    },
                ),
                _ => directional::Demand::default(),
            };
            directional_requests = shadow_demand.models.len();
            if let Some(progress) = shadow_progress.as_deref_mut() {
                progress.offered(|node| driver.directional.offered_groups(node));
            }
            directional_leads = shadow_demand.lead_nodes;
            directional_leads.sort_by_key(|node| {
                (
                    !shadow_progress
                        .as_ref()
                        .is_some_and(|progress| progress.wants(*node)),
                    std::cmp::Reverse(node.level()),
                )
            });
            // A current main request precedes a current mirror request. Both
            // take precedence over speculative requests in either view.
            let mut ordered = demand[0]
                .iter()
                .filter(|&&(_, node)| !defer_main_model(node))
                .map(|&(intent, node)| (intent, 0, node))
                .chain(demand[1].iter().map(|&(intent, node)| (intent, 1, node)))
                .chain(
                    shadow_demand
                        .models
                        .into_iter()
                        .map(|(intent, node)| (intent, 2, node)),
                )
                .collect::<Vec<_>>();
            ordered.sort_unstable();
            let mut seen = BTreeSet::new();
            stages.extend(
                ordered
                    .into_iter()
                    .filter_map(|(_, _, node)| seen.insert(node).then_some(node)),
            );
            if game_scope.is_some() {
                let current_basis = |node| {
                    Some((
                        node,
                        driver.canonical.get(&stable_root(node))?.basis()?.clone(),
                    ))
                };
                driver.models.activate_directional(
                    driver
                        .directional
                        .retained_nodes()
                        .filter_map(current_basis),
                    &tiers,
                    &input.geometry,
                    &mut commands,
                    driver.retired.get_mut().unwrap(),
                );
                driver.models.resolve(
                    directional_leads
                        .iter()
                        .chain(&stages)
                        .copied()
                        .filter_map(current_basis),
                    |node| {
                        demand[0]
                            .iter()
                            .any(|&(_, wanted)| wanted == node && !defer_main_model(node))
                            || demand[1].iter().any(|&(_, wanted)| wanted == node)
                    },
                    &tiers,
                    &input.geometry,
                    &input.index,
                    &mut commands,
                    driver.retired.get_mut().unwrap(),
                    phase,
                );
            }
            driver.directional_source_slabs = shadow_demand.slabs;
            for (eye, view) in driver.eyes.iter_mut().zip(&mut views) {
                let Some(view) = view else { continue };
                if install_ready(
                    eye,
                    view,
                    &tiers,
                    &mut owner,
                    &input.stream,
                    &input.materials,
                    &mut input.visual,
                    driver.stock_control,
                    frame,
                    &mut driver.generation,
                    &mut commands,
                    driver.trace_frames,
                    phase,
                ) {
                    break;
                }
            }
        },
    );
    for (eye, view) in driver.eyes.iter_mut().zip(&mut views) {
        let Some(view) = view else { continue };
        restore_near_stock(eye, view, &mut owner, &input.stream, &mut commands);
    }
    if owner.startup_required
        && (!has_game_window || main_evaluated)
        && let Some(game) = input.startup.as_ref()
        && let Some(main) = driver.eyes[0].current.as_ref()
        && game_scope == Some(main.scope)
        && let Some(submitted_nodes) = startup_main_coverage(
            &owner,
            &input.visual,
            game.prepared(),
            main,
            has_game_window,
            &startup_targets.required,
        )
    {
        let required = startup_targets.required.len();
        let submitted = submitted_nodes.len();
        let progress = StartupRegionalProgress {
            camera: main.camera,
            room: main.scope.room,
            targets: startup_targets,
            submitted: submitted_nodes,
        };
        if owner.startup_progress.as_ref() != Some(&progress) {
            debug!(
                room = ?main.scope.room,
                camera = ?main.camera,
                required,
                submitted,
                targets = ?progress.targets.required,
                missing = ?progress.targets.required.difference(&progress.submitted).collect::<Vec<_>>(),
                skipped_outside_pages = ?progress.targets.outside_pages,
                "initial main forest regional coverage"
            );
            owner.startup_progress = Some(progress);
        }
        if required == submitted {
            owner.startup_ready = Some((main.camera, main.scope.room));
        }
    }
    let keep = stages
        .iter()
        .copied()
        .chain(driver.directional.retained_nodes())
        .chain(
            driver
                .eyes
                .iter()
                .flat_map(|eye| eye.roots.values())
                .flat_map(Root::model_owners)
                .filter(|model| model.regional_product().is_none())
                .map(|model| model.node),
        )
        .collect();
    shadow_roots.extend(driver.directional.applied_roots());
    driver.models.retain(
        &keep,
        &input.geometry,
        frame,
        &mut commands,
        driver.retired.get_mut().unwrap(),
    );
    driver.canonical.retain(|node, root| {
        let keep = shadow_roots.contains(node)
            || driver.eyes.iter().any(|eye| eye.roots.contains_key(node))
            || root.basis().is_some_and(|basis| Arc::strong_count(basis) > 1);
        if !keep {
            debug!(target: super::models::LIFECYCLE, event = "canonical_pruned", frame, root = ?node);
        }
        keep
    });
    for node in regional_stages {
        let Some(product) = input.visual.ready(node).cloned() else {
            continue;
        };
        match driver.models.stage_regional(
            scope.room,
            node,
            product,
            &mut input.stream,
            &input.device,
            &mut commands,
        ) {
            Ok(true) => {
                owner.note_forest_preparation(node, None);
                if !phase.is_initial_loading() {
                    break;
                }
            }
            Err(ModelStageError::Admission { gpu, host }) => {
                owner.note_forest_preparation(node, Some((gpu, host)));
                allocation_need = Some((gpu, host));
                break;
            }
            Ok(false) | Err(ModelStageError::Invalid) => {}
        }
    }
    let requested_nodes = stages.len();
    let staged = driver.models.stage_ready(
        stages,
        directional_leads,
        scope.room,
        &mut input.geometry,
        &mut input.stream,
        &mut input.materials,
        &input.textures,
        &input.device,
        &mut commands,
        frame,
        phase,
        |node| {
            owner.note_forest_preparation(node, None);
            if let Some(progress) = shadow_progress.as_deref_mut() {
                progress.advanced(node);
            }
        },
    );
    if let Some((node, gpu, host)) = staged.denied {
        owner.note_forest_preparation(node, Some((gpu, host)));
        allocation_need = Some((gpu, host));
    }
    driver.models.reclaim_dormant(
        &input.stream,
        allocation_need,
        frame,
        &mut commands,
        driver.retired.get_mut().unwrap(),
    );
    driver.models.report_pending(
        frame,
        [demand[0].len(), demand[1].len(), directional_requests],
        requested_nodes,
    );
    if frame.is_multiple_of(60) && outside_color_requests != [0; 2] {
        debug!(target: super::models::LIFECYCLE, event = "outside_color_demand", frame,
            main = outside_color_requests[0], mirror = outside_color_requests[1], directional_requests);
    }
    if let Some(progress) = shadow_progress.as_deref_mut() {
        if let Some(node) = staged.waiting_texture {
            progress.texture_work(node);
        }
    }
    input
        .visual
        .set_selected(driver.eyes[0].roots.values().flat_map(|root| {
            root.installed.iter().flat_map(|cut| {
                cut.pending
                    .cut()
                    .models()
                    .iter()
                    .filter_map(|model| model.regional_product().is_some().then_some(model.node))
            })
        }));
}

#[derive(Default, PartialEq)]
struct StartupRegionalTargets {
    required: BTreeSet<HlodNode>,
    outside_pages: BTreeMap<HlodNode, mundus_world::PlacementPageId>,
}

#[derive(PartialEq)]
pub(super) struct StartupRegionalProgress {
    camera: Entity,
    room: Entity,
    targets: StartupRegionalTargets,
    submitted: BTreeSet<HlodNode>,
}

/// Startup owns the admitted, visible part of the primary colour cut.
fn selected_startup_regional_targets(
    eye: &EyeRoots,
    view: &CameraView,
    tiers: &CurrentForestTiers<'_>,
    visual: &VisualForestProducts,
    stream: &Stream,
    allow_absent_stock: bool,
) -> StartupRegionalTargets {
    let mut targets = StartupRegionalTargets::default();
    let Some(prepared) = tiers.prepared else {
        return targets;
    };
    let packed = allow_absent_stock && stream.can_prepare_packed_forest_stock(tiers.source);
    for (root, footprint) in eye
        .roots
        .values()
        .filter_map(|root| Some((root, root.canonical.as_ref()?.footprint.as_ref()?)))
    {
        let incumbent = root.installed.as_ref().filter(|installed| {
            installed.authoritative
                && installed.pending.packet.coverage_frame().is_some()
                && installed.pending.cut().current(stream)
        });
        // A mixed transaction needs the canonical plans for all regional
        // members, including an incumbent kept beside the new product.
        let blocked_successor = incumbent.is_some()
            && root.incoming.as_ref().is_some_and(|incoming| {
                incoming.entries().iter().any(|entry| {
                    matches!(entry, ForestFrontierEntry::Drawable(draw)
                            if draw.member.kind == ForestFrontierKind::Regional
                                && !tiers.plans.contains_key(&draw.member.node))
                })
            });
        let fallback = incumbent
            .filter(|_| blocked_successor)
            .into_iter()
            .flat_map(|installed| installed.pending.cut().models())
            .filter(|model| model.regional_product().is_some() && model.intersects(&view.frustum))
            .map(|model| model.node);
        targets.required.extend(fallback);
        targets
            .required
            .extend(root.color_intent.members().filter_map(|member| {
                let node = member.node;
                if blocked_successor
                    || member.kind != ForestFrontierKind::Regional
                    || prepared.visual(node).is_none()
                {
                    return None;
                }
                let plan = tiers.plans.get(&node)?;
                let bounds = visual
                    .ready_for(plan)
                    .map(|product| Bounds {
                        min: std::array::from_fn(|axis| {
                            product.origin[axis] + product.bounds.min[axis]
                        }),
                        max: std::array::from_fn(|axis| {
                            product.origin[axis] + product.bounds.max[axis]
                        }),
                    })
                    .or_else(|| footprint.bounds(node))?;
                if !view.frustum.intersects_obb_identity(&aabb(bounds)) {
                    return None;
                }
                if let Some(page) = super::source::startup_outside_page(plan, tiers, stream, packed) {
                    targets.outside_pages.insert(node, page);
                    return None;
                }
                Some(node)
            }));
    }
    targets
}

/// Dormant/prefetch products and acknowledged predecessors do not replace a
/// receipt for the selected target. Out-of-view wishes and roots displaced
/// from this admitted window continue to use the renderer's existing coverage.
fn startup_main_coverage(
    owner: &ForestRuntime,
    visual: &VisualForestProducts,
    prepared: &mundus_cook::hlod::forest_preprocess::PreparedForest,
    main: &EyeOwner,
    has_window: bool,
    required: &BTreeSet<HlodNode>,
) -> Option<BTreeSet<HlodNode>> {
    let scope = main.scope;
    if prepared.visual_catalogue().is_some() {
        let candidates = visual.startup_targets(scope)?;
        if !candidates.is_empty() && !has_window {
            return None;
        }
    }
    Some(
        owner
            .submitted_regional_nodes(main.camera, scope.room, scope.authority, scope.request)
            .filter(|node| required.contains(node))
            .collect(),
    )
}

fn with_window(
    game: Option<&ForestTierWindow>,
    early: Option<&ForestTierWindow>,
    editor: Option<(&Editor, Entity)>,
    stream: &Stream,
    visit: impl FnOnce(&[HlodNode], &[HlodNode], CurrentForestTiers<'_>),
) {
    if let Some(game) = game {
        game.with_companion(stream, early, |early_roots, tiers| {
            visit(game.roots(), early_roots, tiers);
        });
    } else if let Some(early) = early {
        early.with_current(stream, |tiers| visit(early.roots(), &[], tiers));
    } else if let Some((editor, room)) = editor {
        editor.with_current_visual_forest(room, |roots, tiers, _| visit(roots, &[], tiers));
    }
}

fn aabb(bounds: Bounds) -> Aabb {
    Aabb::from_min_max(Vec3::from_array(bounds.min), Vec3::from_array(bounds.max))
}

impl EyeRoots {
    fn retire(&mut self, owner: &mut ForestRuntime, models: &mut Models, commands: &mut Commands) {
        if let Some(old) = self.current {
            if let Ok(mut camera) = commands.get_entity(old.camera) {
                camera.remove::<(StaticMeshPrimaryCut, CpuVisibilityScopes)>();
            }
            models.release_eye(old.camera, commands);
        }
        for root in std::mem::take(&mut self.roots).into_values() {
            if let Some(attachment) = root.installed {
                attachment.pending.packet.withdraw_steady();
                owner.retire(attachment.pending.cut().scope());
            }
        }
    }

    fn resolve(
        &mut self,
        visible: &BTreeSet<HlodNode>,
        canonical: &BTreeMap<HlodNode, Arc<CanonicalRoot>>,
        generation: &mut u64,
    ) {
        self.roots
            .retain(|node, root| visible.contains(node) || root.installed.is_some());
        for &node in visible {
            let root = match self.roots.entry(node) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let Some(key) = next_serial(generation) else {
                        return;
                    };
                    entry.insert(Root {
                        key,
                        canonical: None,
                        settled_frontier: None,
                        incoming: None,
                        prepared: None,
                        near_stock: false,
                        distance_frontier: None,
                        installed: None,
                        submitted: None,
                        preview: None,
                        successor: None,
                        geometry_gates: BTreeMap::new(),
                        color_intent: ForestColorIntent::default(),
                        color_trace: String::new(),
                        declared_stock: Arc::default(),
                        missing_delta: None,
                        refused_grazing: None,
                        clipped_aliases: false,
                    })
                }
            };
            // Color promotion joins the incumbent and delta on exactly one
            // row basis. Directional groups can use independently certified bases.
            if root.installed.is_none() {
                root.canonical = canonical.get(&node).cloned();
            }
        }
    }
}

fn model_current(
    model: &ModelAllocation,
    frustum: Option<&Frustum>,
    bindings: &ResidentBindings<'_>,
) -> bool {
    frustum.is_none_or(|frustum| {
        if model.regional_product().is_some() {
            model.intersects(frustum)
        } else {
            model.inside(frustum)
        }
    }) && model
        .confirmed_image(bindings.geometry, bindings.textures, bindings.materials)
        .is_some()
}

fn refresh_eye(
    eye: &mut EyeRoots,
    view: &mut CameraView,
    owner: &mut ForestRuntime,
    bindings: &ResidentBindings<'_>,
    regional_bands: RegionalLodBands,
    frame: u32,
    generation: &mut u64,
    commands: &mut Commands,
) {
    for root in eye.roots.values_mut() {
        if root.installed.as_ref().is_some_and(|installed| {
            installed.authoritative && !installed.pending.cut().current(bindings.stream)
        }) {
            if !root.successor.as_ref().is_some_and(|staged| {
                staged.routing_only && staged.pending.cut().current(bindings.stream)
            }) {
                cancel_regional_successor(
                    root,
                    view.cut.as_mut().unwrap(),
                    commands,
                    "incumbent stock changed",
                );
                refresh_stock(root, view, owner, bindings, frame, generation, commands);
            }
        }
        let Some(installed) = root.installed.as_ref() else {
            continue;
        };
        let grazing = installed.grazing.as_ref();
        let refused = grazing
            .filter(|proof| proof.rejected())
            .map(|proof| proof.view);
        let motion = grazing
            .and_then(|proof| proof.motion_support(bindings.geometry.authored_stock_revision()))
            .filter(|support| {
                grazing
                    .zip(view.raster)
                    .is_some_and(|(proof, raster)| proof.view.same_extent(raster))
                    && support.proves(&view.frustum)
            });
        let clip_is_current =
            motion.is_some() || grazing.is_none_or(|proof| view.raster == Some(proof.view));
        let regional = installed.pending.cut().is_regional();
        let any_visible = !regional
            || installed.authoritative
            || installed
                .pending
                .cut()
                .models()
                .iter()
                .any(|model| model.intersects(&view.frustum));
        let in_reach = view.reach.is_none_or(|reach| {
            installed
                .pending
                .cut()
                .models()
                .iter()
                .any(|model| model.in_reach(view.position, reach))
        });
        if refused.is_some()
            || !clip_is_current
            || !any_visible
            || !in_reach
            || (!installed.pending.cut().current(bindings.stream)
                && !(installed.pending.packet.coverage_frame().is_some()
                    && installed.pending.cut().retains_routed_stock(
                        bindings.stream,
                        installed.pending.packet.generation(),
                    )))
            || !installed.pending.cut().models().iter().all(|model| {
                let clip = grazing.is_none() && !regional;
                model_current(model, clip.then_some(&view.frustum), bindings)
            })
        {
            detach(
                root,
                view.cut.as_mut().unwrap(),
                view.selections.as_mut().unwrap(),
                owner,
                commands,
            );
            if refused.is_some() {
                root.refused_grazing = refused;
            }
            continue;
        }
        if installed.authoritative {
            let clip = installed.exclusive.load(Ordering::Acquire);
            if root.clipped_aliases != clip {
                for alias in installed.pending.cut().aliases() {
                    let mut alias = commands.entity(alias);
                    if clip {
                        alias.remove::<NoFrustumCulling>();
                    } else {
                        alias.insert(NoFrustumCulling);
                    }
                }
                root.clipped_aliases = clip;
            }
        }
        if owner.applied(installed.pending.cut().scope()).is_some()
            && !installed.exclusive.load(Ordering::Acquire)
        {
            owner.retire(installed.pending.cut().scope());
            owner.nominate(&installed.pending);
            installed.acknowledged.store(false, Ordering::Release);
            root.submitted = None;
            if let Some(preview) = root.preview.take() {
                preview.withdraw(view.cut.as_mut().unwrap(), root.key, commands);
            }
        }
        if installed.authoritative
            && owner.accept_authoritative(&installed.pending, bindings.stream)
        {
            debug!(camera = ?view.camera, root = ?installed.pending.cut().scope().root,
                covered_rows = installed.pending.cut().covered_rows(),
                regional_rows = installed.pending.cut().regional_rows(),
                stock_rows = installed.pending.cut().stock_rows(),
                frame, coverage_frame = ?installed.pending.packet.coverage_frame(),
                "forest runtime authoritative regional coverage acquired");
        }
        let prepared = installed.pending.cut();
        root.near_stock = installed.authoritative
            && root
                .canonical
                .as_ref()
                .and_then(|root| root.footprint.as_ref())
                .is_some_and(|footprint| {
                    prepared.models().iter().any(|model| {
                        model.regional_product().is_some()
                            && model.intersects(&view.frustum)
                            && footprint.bounds(model.node).is_some_and(|bounds| {
                                eligible_regional_color_distance(
                                    model.node,
                                    bounds,
                                    view.position.to_array(),
                                    regional_bands,
                                    true,
                                )
                                .is_none()
                            })
                    })
                });
        let waiting_for_bridge = root.prepared.as_ref().is_some_and(|next| {
            (prepared.is_regional() || next.is_regional()) && next.current(bindings.stream)
        });
        if let Some(next) = root
            .successor
            .as_ref()
            .filter(|next| !next.released_cells.is_empty())
        {
            owner.need_stock_cells(prepared.scope(), next.released_cells.clone());
        } else {
            owner.need_stock(prepared.scope(), root.near_stock || waiting_for_bridge);
        }
        if let Some(receipt) = installed.report.lock().unwrap().take() {
            let phase_cost = receipt.phase_cost;
            let canonical = receipt.canonical.clone();
            if installed.authoritative || owner.apply(receipt, bindings.stream) {
                root.submitted = canonical;
                info!(camera = ?view.camera, root = ?installed.pending.cut().scope().root, ?phase_cost,
                    covered_rows = installed.pending.cut().covered_rows(),
                    regional_rows = installed.pending.cut().regional_rows(),
                    models = ?installed.pending.cut().models().iter().map(|model| model.node).collect::<Vec<_>>(),
                    source_generation = installed.pending.cut().scope().tier.request.source_generation,
                    residual = installed.pending.cut().residual().len(), reflected = view.optics.is_some(),
                    "forest runtime whole cut physically applied");
            }
        }
        let request = view.intent(&installed.pending.packet, frame);
        let request = match motion {
            Some(support) => request.with_stock_motion_support(support),
            None => request,
        };
        let cut = view.cut.as_mut().unwrap();
        cut.request(root.key, Some(request));
        if let Some(preview) = root.preview.as_ref() {
            if preview.target.current(bindings.stream)
                && preview
                    .target
                    .models()
                    .iter()
                    .all(|model| model_current(model, Some(&view.frustum), bindings))
            {
                preview.request(cut, root.key, frame);
            } else if let Some(preview) = root.preview.take() {
                preview.withdraw(cut, root.key, commands);
            }
        }
    }
}

fn refresh_stock(
    root: &mut Root,
    view: &mut CameraView,
    owner: &mut ForestRuntime,
    bindings: &ResidentBindings<'_>,
    frame: u32,
    generation: &mut u64,
    commands: &mut Commands,
) -> Option<()> {
    let old = root.installed.as_ref()?;
    let basis = root.canonical.as_ref()?.basis()?;
    let prepared = owner.refresh_packed_stock(old.pending.cut(), basis, bindings.stream)?;
    if !prepared.sources_are_deferred(bindings.materials) {
        return None;
    }
    let mut pending = prepared.packet(next_serial(generation)?, true)?;
    let incumbent = old.pending.packet.generation();
    if old.pending.packet.coverage_frame().is_some()
        && old
            .pending
            .cut()
            .retains_routed_stock(bindings.stream, incumbent)
    {
        let request = view.intent(&pending.packet, frame);
        let complete: BTreeSet<_> = prepared
            .stock()
            .iter()
            .copied()
            .chain(root.declared_stock.iter().copied().filter(|entity| {
                old.pending.cut().stock().binary_search(entity).is_err()
                    && commands.get_entity(*entity).is_ok()
            }))
            .collect();
        if !view.cut.as_mut()?.request_regional_routing_successor(
            root.key,
            incumbent,
            request,
            CpuVisibilitySelection::new(complete.iter().copied()),
        ) {
            return None;
        }
        for &entity in prepared.stock() {
            commands
                .entity(entity)
                .insert_if_new(ManagedVisibilityCandidate);
        }
        root.successor = Some(Arc::new(Attachment {
            pending,
            authoritative: true,
            routing_only: true,
            routed_stock: Some(StockRouting::staged(
                complete,
                &root.declared_stock,
                old.pending.cut(),
                &prepared,
            )),
            released_cells: BTreeSet::new(),
            exclusive: AtomicBool::new(false),
            acknowledged: AtomicBool::new(false),
            report: Mutex::new(None),
            stock_gate: old.stock_gate.as_ref().map(|_| Mutex::default()),
            grazing: None,
        }));
        return Some(());
    }
    if !pending
        .packet
        .continue_authoritative_aliases(&old.pending.packet)
    {
        return None;
    }
    let request = view.intent(&pending.packet, frame);
    let cut = view.cut.as_mut()?;
    if !cut.install_partial(
        root.key,
        CpuVisibilitySelection::new(prepared.stock().iter().copied()),
        pending.packet.clone(),
    ) {
        return None;
    }
    for &source in prepared.stock() {
        commands
            .entity(source)
            .insert_if_new(ManagedVisibilityCandidate);
    }
    cut.request(root.key, Some(request));
    owner.retire(old.pending.cut().scope());
    owner.nominate(&pending);
    root.declared_stock = Arc::new(prepared.stock().iter().copied().collect());
    root.submitted = None;
    root.installed = Some(Arc::new(Attachment {
        pending,
        authoritative: true,
        routing_only: false,
        routed_stock: None,
        released_cells: BTreeSet::new(),
        exclusive: AtomicBool::new(true),
        acknowledged: AtomicBool::new(false),
        report: Mutex::new(None),
        stock_gate: old.stock_gate.as_ref().map(|_| Mutex::default()),
        grazing: None,
    }));
    Some(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "one eye's independent frontier from the shared bank"
)]
fn select_eye(
    eye: &mut EyeRoots,
    view: &mut CameraView,
    visible: &BTreeSet<HlodNode>,
    bands: &HlodDistanceBands,
    regional_bands: RegionalLodBands,
    layers: &bevy::camera::visibility::RenderLayers,
    owner: &mut ForestRuntime,
    bindings: &ResidentBindings<'_>,
    models: &mut Models,
    visual: Option<(&VisualForestProducts, &CurrentForestTiers<'_>)>,
    reuse_settled: bool,
    frame: u32,
    demand: &mut Vec<(ForestPreparationIntent, HlodNode)>,
    regional_demand: &mut Vec<(ForestPreparationIntent, HlodNode)>,
    commands: &mut Commands,
    trace: bool,
) {
    let startup_visual = visual.filter(|_| owner.startup_required);
    for root in eye.roots.values_mut() {
        // Pending coverage must be nominated from this frame's own view.
        root.incoming = None;
        if let Some(staged) = &root.successor
            && staged.routing_only
            && staged.pending.cut().current(bindings.stream)
            && {
                let intent = view.intent(&staged.pending.packet, frame);
                view.cut
                    .as_mut()
                    .unwrap()
                    .request_regional_successor(root.key, intent)
            }
        {
            root.settled_frontier = None;
            continue;
        }
        let Some((footprint, basis)) = root
            .canonical
            .as_ref()
            .and_then(|root| root.footprint.as_ref().zip(root.basis()))
        else {
            continue;
        };
        if root.refused_grazing != view.raster {
            root.refused_grazing = None;
        }
        let allow_grazing = view.stationary && root.refused_grazing.is_none();
        let settled = view.raster.and_then(|raster| {
            (reuse_settled
                && view.stationary
                && root.preview.is_none()
                && root.successor.is_none()
                && root.prepared.is_none()
                && root.distance_frontier.is_none()
                && root.installed.as_ref().is_none_or(|installed| {
                    installed.authoritative
                        && installed
                            .pending
                            .cut()
                            .models()
                            .iter()
                            .all(|model| model.regional_product().is_some())
                }))
            .then(|| SettledFrontier {
                raster,
                bands: *bands,
                regional_bands,
                canonical: Arc::downgrade(root.canonical.as_ref().unwrap()),
                installed: root.installed.as_ref().map(Arc::downgrade),
                grazing: allow_grazing,
                demand: Box::default(),
                regional_demand: Box::default(),
            })
        });
        let previous_settled = root.settled_frontier.take();
        if let Some(previous) = previous_settled
            && settled
                .as_ref()
                .is_some_and(|stamp| previous.matches(stamp))
        {
            demand.extend_from_slice(&previous.demand);
            regional_demand.extend_from_slice(&previous.regional_demand);
            root.settled_frontier = Some(previous);
            continue;
        }
        // Use the nominated representation for distance hysteresis while the
        // incumbent still owns physical submission. The solver may retain a
        // current complete target when a different frontier is still warming.
        let staged_frontier = root
            .successor
            .as_ref()
            .filter(|staged| {
                !staged.routing_only
                    && staged.routed_stock.is_some()
                    && staged.pending.cut().current(bindings.stream)
            })
            .map(|staged| staged.pending.cut().frontier());
        let previous = staged_frontier
            .or_else(|| {
                root.preview
                    .as_ref()
                    .filter(|preview| preview.submitted_frame().is_some())
                    .map(|preview| preview.target.frontier())
            })
            // A render binding can be refreshed independently of the selected
            // distance band. Keep its hysteresis while the logical cut is current.
            .or_else(|| {
                root.installed
                    .as_ref()
                    .filter(|cut| cut.authoritative)
                    .map(|cut| {
                        root.distance_frontier
                            .as_deref()
                            .unwrap_or_else(|| cut.pending.cut().frontier())
                    })
            })
            .or_else(|| {
                owner
                    .applied(footprint.scope_for(view.camera))
                    .map(|cut| cut.frontier())
            });
        let scope = footprint.scope_for(view.camera);
        let mut needs_proxy = false;
        // An installed root can outlive admission. Check current slabs when
        // proposing a cut in the active window and keep off-window ownership.
        let startup_visual = startup_visual.filter(|_| visible.contains(&scope.root));
        let missing_startup_slab = |member: ForestFrontierMember| {
            let (_, tiers) = startup_visual?;
            super::source::missing_source_slab(member.node, tiers)
        };
        let current = |ready: &ForestFrontierReady<PreparedMember>| match &*ready.token {
            PreparedMember::Source => true,
            PreparedMember::Proxy(models) => {
                missing_startup_slab(ready.member).is_none()
                    && models.iter().all(|model| {
                        if model.regional_product().is_some() {
                            footprint.bounds(model.node).is_some_and(|bounds| {
                                eligible_regional_color_distance(
                                    model.node,
                                    bounds,
                                    view.position.to_array(),
                                    regional_bands,
                                    true,
                                )
                                .is_some()
                            }) && model_current(model, None, bindings)
                        } else {
                            model_current(model, (!allow_grazing).then_some(&view.frustum), bindings)
                        }
                    })
            }
        };
        let geometry_gates = &mut root.geometry_gates;
        let prepare = |scope: ForestFrontierScope, member: ForestFrontierMember| {
            if member.kind.is_proxy()
                && let Some(slab) = missing_startup_slab(member)
            {
                needs_proxy = true;
                let state = GeometryGate::SourceSlabPending(slab);
                if trace && geometry_gates.insert(member.node, state) != Some(state) {
                    info!(camera = ?view.camera, root = ?scope.root, node = ?member.node,
                        ?state, "forest runtime model preparation gate");
                }
                return None;
            }
            let token = match member.kind {
                ForestFrontierKind::Source => PreparedMember::Source,
                ForestFrontierKind::Regional => {
                    needs_proxy = true;
                    let (products, tiers) = visual?;
                    products.ready_for(tiers.plans.get(&member.node)?)?;
                    PreparedMember::Proxy(models.regional_for(
                        member.node,
                        view.camera,
                        layers,
                        products,
                        commands,
                    )?)
                }
                ForestFrontierKind::Proxy => {
                    needs_proxy = true;
                    if trace {
                        let state = models.gate(member.node, basis, &view.frustum, allow_grazing);
                        if geometry_gates.insert(member.node, state) != Some(state) {
                            info!(camera = ?view.camera, root = ?scope.root, node = ?member.node,
                                ?state, "forest runtime model preparation gate");
                        }
                    }
                    PreparedMember::Proxy(models.ready_for(
                        member.node,
                        view.camera,
                        basis,
                        layers,
                        &view.frustum,
                        allow_grazing,
                        commands,
                    )?)
                }
            };
            Some(ForestFrontierReady {
                scope,
                member,
                token: Arc::new(token),
            })
        };
        let choice = if visual.is_some() {
            footprint.select_main_color(
                view.camera,
                view.position.to_array(),
                *bands,
                regional_bands,
                &mut root.color_intent,
                previous,
                current,
                prepare,
            )
        } else {
            footprint.select_with_ordinary(
                view.camera,
                view.position.to_array(),
                *bands,
                previous,
                current,
                prepare,
                false,
            )
        };
        let Ok(choice) = choice else {
            cancel_regional_successor(
                root,
                view.cut.as_mut().unwrap(),
                commands,
                "eye demand changed",
            );
            continue;
        };
        if trace && let Some((products, _)) = visual {
            let wanted = root
                .color_intent
                .members()
                .filter_map(|member| {
                    let bounds = footprint.bounds(member.node)?;
                    let distance =
                        HlodDistance::to_bounds(view.position.to_array(), bounds).ok()?;
                    let gate = match member.kind {
                        ForestFrontierKind::Regional => format!(
                            "{:?} {:?}",
                            products.discovery_product(member.node, std::time::Instant::now()),
                            models.regional_binding(member.node),
                        ),
                        ForestFrontierKind::Proxy => format!(
                            "{:?}",
                            models.gate(member.node, basis, &view.frustum, allow_grazing),
                        ),
                        ForestFrontierKind::Source => String::from("ordinary source"),
                    };
                    Some((member, distance.meters(), gate))
                })
                .collect::<Vec<_>>();
            let selected = match &choice.decision {
                ForestFrontierDecision::Apply(cut) => Some(cut),
                ForestFrontierDecision::Retain => previous,
                ForestFrontierDecision::Unavailable => None,
            };
            let selected = selected.map(|cut| {
                cut.entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        ForestFrontierEntry::Drawable(draw) => Some(draw.member),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            });
            let decision = match &choice.decision {
                ForestFrontierDecision::Apply(_) => "apply ready cut",
                ForestFrontierDecision::Retain => "retain live cut",
                ForestFrontierDecision::Unavailable => "recover ordinary stock",
            };
            let receipt = format!("{wanted:?} {selected:?} {decision}");
            if root.color_trace != receipt {
                root.color_trace = receipt;
                debug!(target: "mundus_forest_lod", frame, eye = ?view.camera, root = ?scope.root,
                    position = ?view.position, ?wanted, ?selected, decision,
                    "forest desired representation and readiness");
            }
        }
        let first_request = demand.len();
        let first_regional = regional_demand.len();
        regional_demand.extend(choice.demand.iter().filter_map(|item| {
            (item.preparation == ForestPreparation::Regional).then_some((item.intent, item.node))
        }));
        demand.extend(
            choice
                .demand
                .into_iter()
                .filter(|item| item.preparation == ForestPreparation::Proxy)
                .filter(|item| {
                    view.optics.is_none()
                        || item.bounds.is_some_and(|b| {
                            let bounds = Aabb::from_min_max(
                                Vec3::from_array(b.min),
                                Vec3::from_array(b.max),
                            );
                            view.frustum.contains_aabb_identity(&bounds)
                                || (allow_grazing && view.frustum.intersects_obb_identity(&bounds))
                        })
                })
                .map(|item| (item.intent, item.node)),
        );
        if let Some(mut settled) = settled
            && !needs_proxy
            && match &choice.decision {
                ForestFrontierDecision::Retain => root.installed.is_some(),
                ForestFrontierDecision::Apply(next) => {
                    root.installed.is_none()
                        && previous.is_none()
                        && next.entries().iter().all(|entry| {
                            !matches!(entry, ForestFrontierEntry::Drawable(draw)
                                if draw.member.kind.is_proxy())
                        })
                }
                ForestFrontierDecision::Unavailable => false,
            }
        {
            settled.demand = demand[first_request..].into();
            settled.regional_demand = regional_demand[first_regional..].into();
            root.settled_frontier = Some(settled);
        }
        if let Some(staged) = &root.successor {
            let cut = view.cut.as_mut().unwrap();
            let selected = match &choice.decision {
                ForestFrontierDecision::Apply(next) => staged.pending.cut().same_models(next),
                ForestFrontierDecision::Retain => staged_frontier.is_some(),
                ForestFrontierDecision::Unavailable => false,
            };
            let withdrawal = if !selected {
                match &choice.decision {
                    ForestFrontierDecision::Apply(_) => "another frontier selected",
                    ForestFrontierDecision::Retain => "incumbent frontier selected",
                    ForestFrontierDecision::Unavailable => "frontier unavailable",
                }
            } else if !staged.pending.cut().current(bindings.stream) {
                "successor source changed"
            } else if !staged.pending.cut().proxy_bindings_current(
                bindings.geometry,
                bindings.textures,
                bindings.materials,
            ) {
                "successor model backing changed"
            } else if if staged.authoritative {
                cut.request_regional_successor(
                    root.key,
                    StaticMeshPrimaryIntent::new(
                        &staged.pending.packet,
                        frame,
                        StaticMeshRangeFrontier::Parent,
                    ),
                )
            } else {
                view.stationary
                    && staged
                        .grazing
                        .as_ref()
                        .is_some_and(|proof| view.raster == Some(proof.view))
                    && root.submitted.as_ref().is_some_and(|receipt| {
                        cut.request_per_tree_successor(
                            root.key,
                            StaticMeshPrimaryIntent::new(
                                &staged.pending.packet,
                                frame,
                                StaticMeshRangeFrontier::Parent,
                            ),
                            receipt,
                        )
                    })
            } {
                root.near_stock = false;
                owner.need_stock_cells(staged.pending.cut().scope(), staged.released_cells.clone());
                continue;
            } else {
                "successor request rejected"
            };
            cancel_regional_successor(root, cut, commands, withdrawal);
        }
        if let ForestFrontierDecision::Apply(next) = choice.decision {
            let has_proxy = next.entries().iter().any(|entry| {
                matches!(entry,
                    ForestFrontierEntry::Drawable(draw) if draw.member.kind.is_proxy()
                )
            });
            if has_proxy {
                let same_preview = root.preview.as_ref().is_some_and(|preview| {
                    preview.target.frontier().same_proxies(&next)
                        && preview.target.current(bindings.stream)
                        && preview
                            .target
                            .models()
                            .iter()
                            .all(|model| model_current(model, Some(&view.frustum), bindings))
                });
                if !same_preview {
                    if let Some(preview) = root.preview.take() {
                        preview.withdraw(view.cut.as_mut().unwrap(), root.key, commands);
                    }
                    match root
                        .installed
                        .as_ref()
                        .filter(|old| old.pending.cut().same_models(&next))
                    {
                        Some(old) if old.authoritative => {
                            root.distance_frontier = Some(Arc::new(next))
                        }
                        Some(_) => {}
                        None => root.incoming = Some(Arc::new(next)),
                    }
                }
            } else if let Some(old) = &root.installed {
                if stock_ready(old, bindings.stream, &view.frustum) {
                    detach(
                        root,
                        view.cut.as_mut().unwrap(),
                        view.selections.as_mut().unwrap(),
                        owner,
                        commands,
                    );
                } else {
                    owner.need_stock(scope, true);
                }
            }
        } else if root
            .preview
            .as_ref()
            .is_some_and(|preview| preview.submitted_frame().is_none())
            && let Some(preview) = root.preview.take()
        {
            preview.withdraw(view.cut.as_mut().unwrap(), root.key, commands);
        }
    }
}

fn restore_near_stock(
    eye: &mut EyeRoots,
    view: &mut CameraView,
    owner: &mut ForestRuntime,
    stream: &Stream,
    commands: &mut Commands,
) {
    for root in eye.roots.values_mut().filter(|root| root.near_stock) {
        let Some(incumbent) = root.installed.as_ref() else {
            continue;
        };
        if !stock_ready(incumbent, stream, &view.frustum) {
            continue;
        }
        debug!(root = ?incumbent.pending.cut().scope().root, camera = ?view.camera, position = ?view.position,
            "forest runtime restored near stock while regional refinement prepares");
        detach(
            root,
            view.cut.as_mut().unwrap(),
            view.selections.as_mut().unwrap(),
            owner,
            commands,
        );
    }
}

fn stock_ready(cut: &Attachment, stream: &Stream, frustum: &Frustum) -> bool {
    let prepared = cut.pending.cut();
    if cut.authoritative {
        prepared.stock_ready_for_view(stream, frustum)
    } else {
        prepared
            .source_inputs(stream)
            .is_some_and(|draws| draws.iter().all(|draw| draw.mesh.is_some()))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "install independently certified scopes against the existing cut owners"
)]
fn install_ready(
    eye: &mut EyeRoots,
    view: &mut CameraView,
    tiers: &CurrentForestTiers<'_>,
    owner: &mut ForestRuntime,
    stream: &Stream,
    materials: &Assets<StandardMaterial>,
    visual: &mut VisualForestProducts,
    stock_control: Option<super::cpu_receipt::StockControl>,
    frame: u32,
    generation: &mut u64,
    commands: &mut Commands,
    trace: bool,
    phase: StreamingPhase,
) -> bool {
    for root in eye.roots.values_mut() {
        let Some(incoming) = root.incoming.clone() else {
            root.prepared = None;
            continue;
        };
        let Some(basis) = root.canonical.as_ref().and_then(|root| root.basis()) else {
            continue;
        };
        let allow_absent = view.optics.is_none() && stock_control.is_none();
        let prepared = root.prepared.take().filter(|prepared| {
            prepared.frontier().same_members(&incoming)
                && prepared.same_models(&incoming)
                && prepared.current(stream)
        });
        let newly_prepared = prepared.is_none();
        let Some(prepared) = prepared.or_else(|| {
            owner
                .compose(incoming, tiers, basis, stream, allow_absent)
                .map(Arc::new)
        }) else {
            continue;
        };
        root.prepared = Some(prepared.clone());
        let grazing = if !prepared.is_regional()
            && prepared
                .models()
                .iter()
                .any(|model| !model.inside(&view.frustum))
        {
            let Some(raster) = view.raster.filter(|_| view.stationary) else {
                continue;
            };
            Some(grazing::Proof::new(
                raster,
                view.frustum,
                view.stock_floor_required,
            ))
        } else {
            None
        };
        let mut replace_regional = false;
        let authoritative = prepared.is_regional()
            && view.optics.is_none()
            && !stock_control.is_some_and(|control| control.covers(&prepared, false))
            && prepared.sources_are_deferred(materials);
        if let Some(outgoing) = &root.installed {
            if authoritative
                && outgoing.authoritative
                && outgoing.pending.packet.coverage_frame().is_some()
                && prepared.scope() == outgoing.pending.cut().scope()
                && outgoing.pending.cut().current(stream)
                && let Some(transition) =
                    regional_transition(&mut root.missing_delta, outgoing.pending.cut(), &prepared)
                && let Some(generation) = next_serial(generation)
                && let Some(pending) = prepared.packet(generation, true)
                && let Some(routed_stock) = stage_representation_successor(
                    view,
                    root.key,
                    &root.declared_stock,
                    outgoing,
                    &pending,
                    frame,
                    transition,
                )
            {
                if let Some(stock) = &routed_stock {
                    for &entity in &stock.added {
                        commands
                            .entity(entity)
                            .insert_if_new(ManagedVisibilityCandidate);
                    }
                }
                for alias in prepared
                    .aliases()
                    .filter(|&alias| !outgoing.pending.cut().aliases().any(|old| old == alias))
                {
                    commands
                        .entity(alias)
                        .insert((Visibility::Visible, NoFrustumCulling));
                }
                let released_cells = outgoing.pending.cut().released_donor_cells(&prepared);
                debug!(
                    root = ?prepared.scope().root, eye = ?view.camera,
                    incumbent = %outgoing.pending.packet.generation(),
                    successor = %pending.packet.generation(),
                    models = ?prepared.models().iter().map(|model| model.node).collect::<Vec<_>>(),
                    mixed_stock = routed_stock.is_some(),
                    ?released_cells,
                    frame, "forest runtime staged direct regional successor"
                );
                owner.need_stock_cells(prepared.scope(), released_cells.clone());
                for model in prepared
                    .models()
                    .iter()
                    .filter(|model| model.regional_product().is_some())
                {
                    visual.nominate_early_color(model.node);
                }
                root.successor = Some(Arc::new(Attachment {
                    pending,
                    authoritative: true,
                    routing_only: false,
                    routed_stock,
                    released_cells,
                    exclusive: AtomicBool::new(false),
                    acknowledged: AtomicBool::new(false),
                    report: Mutex::new(None),
                    stock_gate: trace.then(Mutex::default),
                    grazing: None,
                }));
                root.incoming = None;
                root.prepared = None;
                root.near_stock = false;
                if !phase.is_initial_loading() {
                    return true;
                }
                continue;
            }
            if prepared.is_regional() || outgoing.pending.cut().is_regional() {
                // Coverage changes still need the ordinary handover until the
                // renderer can commit their physical stock delta directly.
                if !stock_ready(outgoing, stream, &view.frustum) {
                    if newly_prepared {
                        debug!(root = ?prepared.scope().root, camera = ?view.camera, position = ?view.position,
                            outgoing_regional = outgoing.pending.cut().is_regional(), incoming_regional = prepared.is_regional(),
                            "forest runtime waiting for stock bridge");
                    }
                    if authoritative && outgoing.authoritative {
                        let released = outgoing.pending.cut().released_donor_cells(&prepared);
                        if released.is_empty() {
                            owner.need_stock(outgoing.pending.cut().scope(), true);
                        } else {
                            owner.need_stock_cells(outgoing.pending.cut().scope(), released);
                        }
                    } else {
                        owner.need_stock(outgoing.pending.cut().scope(), true);
                    }
                    continue;
                }
                replace_regional = true;
            } else {
                // Promotion compares separately verified incumbent and stock-delta
                // work. The stock-only witness is for initial acquisition.
                if grazing.is_some() || outgoing.grazing.is_some() {
                    let Some(raster) = view.raster.filter(|_| {
                        view.optics.is_none()
                            && view.stationary
                            && outgoing
                                .grazing
                                .as_ref()
                                .is_none_or(|proof| Some(proof.view) == view.raster)
                    }) else {
                        continue;
                    };
                    if !prepared.same_stock_routing(outgoing.pending.cut())
                        || !outgoing.pending.cut().current(stream)
                    {
                        continue;
                    }
                    let Some(receipt) = &root.submitted else {
                        continue;
                    };
                    let Some(generation) = next_serial(generation) else {
                        return false;
                    };
                    let Some(pending) = prepared.packet(generation, false) else {
                        continue;
                    };
                    let intent = StaticMeshPrimaryIntent::new(
                        &pending.packet,
                        frame,
                        StaticMeshRangeFrontier::Parent,
                    );
                    if !view
                        .cut
                        .as_mut()
                        .unwrap()
                        .request_per_tree_successor(root.key, intent, receipt)
                    {
                        continue;
                    }
                    let needs_clip = grazing.is_some();
                    for alias in prepared
                        .aliases()
                        .filter(|&alias| !outgoing.pending.cut().aliases().any(|old| old == alias))
                    {
                        let mut alias = commands.entity(alias);
                        alias.insert(Visibility::Visible);
                        if needs_clip {
                            alias.insert(NoFrustumCulling);
                        }
                    }
                    debug!(target: "mundus_forest_lod", frame, root = ?prepared.scope().root,
                        incumbent = %outgoing.pending.packet.generation(),
                        successor = %pending.packet.generation(),
                        covered_rows = prepared.covered_rows(),
                        shared_aliases = prepared.aliases().filter(|&alias| outgoing.pending.cut().aliases().any(|old| old == alias)).count(),
                        "staged same-roster per-tree successor");
                    root.successor = Some(Arc::new(Attachment {
                        pending,
                        authoritative: false,
                        routing_only: false,
                        routed_stock: None,
                        released_cells: BTreeSet::new(),
                        exclusive: AtomicBool::new(false),
                        acknowledged: AtomicBool::new(false),
                        report: Mutex::new(None),
                        stock_gate: trace.then(Mutex::default),
                        grazing: Some(grazing.unwrap_or_else(|| {
                            grazing::Proof::new(raster, view.frustum, view.stock_floor_required)
                        })),
                    }));
                    root.incoming = None;
                    root.prepared = None;
                    if !phase.is_initial_loading() {
                        return true;
                    }
                    continue;
                }
                let cut = view.cut.as_mut().unwrap();
                if let Some(submitted) = &root.submitted
                    && let Some(preview) = Preview::install(
                        cut,
                        root.key,
                        outgoing.pending.cut(),
                        submitted,
                        prepared,
                        Arc::make_mut(&mut root.declared_stock),
                        commands,
                    )
                {
                    preview.request(cut, root.key, frame);
                    root.preview = Some(Arc::new(preview));
                    root.incoming = None;
                    root.prepared = None;
                    if !phase.is_initial_loading() {
                        return true;
                    }
                }
                continue;
            }
        }
        let Some(generation) = next_serial(generation) else {
            return false;
        };
        let Some(pending) = prepared.packet(generation, authoritative) else {
            continue;
        };
        if replace_regional {
            let canonical = root.canonical.clone();
            detach(
                root,
                view.cut.as_mut().unwrap(),
                view.selections.as_mut().unwrap(),
                owner,
                commands,
            );
            root.canonical = canonical;
        }
        let request = view.intent(&pending.packet, frame);
        let cut = view.cut.as_mut().unwrap();
        if !cut.install_partial(
            root.key,
            CpuVisibilitySelection::new(prepared.stock().iter().copied()),
            pending.packet.clone(),
        ) {
            continue;
        }
        for &source in prepared.stock() {
            // Adding a second eye must not republish this shared source marker.
            commands
                .entity(source)
                .insert_if_new(ManagedVisibilityCandidate);
        }
        for alias in prepared.aliases() {
            let mut representative = commands.entity(alias);
            representative.insert(Visibility::Visible);
            if grazing.is_some() || prepared.is_regional() {
                representative.insert(NoFrustumCulling);
            } else {
                representative.remove::<NoFrustumCulling>();
            }
        }
        cut.request(root.key, Some(request));
        owner.nominate(&pending);
        root.declared_stock = Arc::new(prepared.stock().iter().copied().collect());
        root.incoming = None;
        root.prepared = None;
        root.near_stock = false;
        root.clipped_aliases = false;
        if authoritative {
            for model in prepared
                .models()
                .iter()
                .filter(|model| model.regional_product().is_some())
            {
                visual.nominate_early_color(model.node);
            }
            debug!(root = ?prepared.scope().root, camera = ?view.camera, position = ?view.position,
                models = ?prepared.models().iter().map(|model| model.node).collect::<Vec<_>>(),
                "forest runtime nominated authoritative regional representation");
        }
        root.installed = Some(Arc::new(Attachment {
            pending,
            authoritative,
            routing_only: false,
            routed_stock: None,
            released_cells: BTreeSet::new(),
            exclusive: AtomicBool::new(false),
            acknowledged: AtomicBool::new(false),
            report: Mutex::new(None),
            stock_gate: trace.then(Mutex::default),
            grazing,
        }));
        if !phase.is_initial_loading() {
            return true;
        }
    }
    false
}

enum RegionalTransition {
    SameRouting,
    Mixed(RegionalStockDelta),
}

fn regional_transition(
    missing: &mut Option<(Weak<PreparedCut>, Weak<PreparedCut>)>,
    incumbent: &Arc<PreparedCut>,
    candidate: &Arc<PreparedCut>,
) -> Option<RegionalTransition> {
    if missing.as_ref().is_some_and(|(old, new)| {
        old.as_ptr() == Arc::as_ptr(incumbent) && new.as_ptr() == Arc::as_ptr(candidate)
    }) {
        return None;
    }
    if candidate.same_stock_routing(incumbent) {
        return Some(RegionalTransition::SameRouting);
    }
    if let Some(delta) = candidate.regional_stock_delta(incumbent) {
        return Some(RegionalTransition::Mixed(delta));
    }
    *missing = Some((Arc::downgrade(incumbent), Arc::downgrade(candidate)));
    None
}

fn stage_representation_successor(
    view: &mut CameraView,
    key: StaticMeshCutScope,
    declared_stock: &BTreeSet<Entity>,
    incumbent: &Attachment,
    next: &PendingCut,
    frame: u32,
    transition: RegionalTransition,
) -> Option<Option<StockRouting>> {
    let intent = view.intent(&next.packet, frame);
    let cut = view.cut.as_mut()?;
    let from = incumbent.pending.cut();
    let to = next.cut();
    let RegionalTransition::Mixed(delta) = transition else {
        return cut.request_regional_successor(key, intent).then_some(None);
    };
    let complete: BTreeSet<_> = declared_stock
        .iter()
        .copied()
        .chain(to.stock().iter().copied())
        .chain(delta.release.iter().map(|draw| draw.draw.id()))
        .collect();
    cut.request_regional_mixed_successor(
        key,
        incumbent.pending.packet.generation(),
        intent,
        CpuVisibilitySelection::new(complete.iter().copied()),
        delta.release,
        delta.absorb,
    )
    .then(|| Some(StockRouting::staged(complete, declared_stock, from, to)))
}

impl CanonicalRoot {
    fn basis(&self) -> Option<&Arc<CanonicalSlabs>> {
        self.basis.as_ref()
    }

    /// Keep only authenticated metadata between waves. Return true when a
    /// previously known receipt or source authority was replaced.
    fn refresh(
        bank: &mut BTreeMap<HlodNode, Arc<Self>>,
        node: HlodNode,
        tiers: &CurrentForestTiers<'_>,
        frame: u32,
        trace: bool,
    ) -> bool {
        let tier = ForestTierScope {
            room: tiers.room,
            authority: tiers.authority,
            request: tiers.request,
            geometry_manifest: tiers.geometry_manifest,
        };
        let current = node
            .children()
            .expect("stable 1024 m root")
            .into_iter()
            .flat_map(|branch| branch.children().expect("512 m child"))
            .filter_map(|node| Some((node.xz(), *tiers.slabs.get(&node)?.receipt())));
        let prior = bank.get(&node);
        let change = prior
            .filter(|prior| prior.tier == tier)
            .map_or(ReceiptChange::Changed, |prior| {
                receipt_change(&prior.slabs, current.clone())
            });
        if change == ReceiptChange::Unchanged {
            return false;
        }
        let compatible = prior.filter(|_| change == ReceiptChange::Extended);
        let mut replaced = prior.is_some() && change == ReceiptChange::Changed;
        let mut slabs = compatible.map_or_else(BTreeMap::new, |prior| prior.slabs.clone());
        let previous_footprint = compatible.and_then(|prior| prior.footprint.as_ref());
        slabs.extend(current);
        let footprint = ForestFrontierFootprints::from_tiers(node, tiers, previous_footprint).ok();
        if footprint.is_none() {
            slabs.clear();
            replaced |= prior.is_some();
        }
        let basis =
            CanonicalSlabs::from_receipts(node, tiers, slabs.values().copied()).map(Arc::new);
        debug!(target: super::models::LIFECYCLE, event = "canonical_acquired", frame, root = ?node,
            canonical_slabs = slabs.len(), ?change, had_prior = prior.is_some(), replaced,
            source_generation = tiers.request.source_generation, sequence = tiers.request.sequence);
        if trace {
            info!(app_frame = frame, root = ?node, canonical_slabs = slabs.len(),
                occupied_slabs = slabs.values().filter(|slab| slab.rows != 0).count(),
                replaced, "forest runtime root slab acquisition gate");
        }
        bank.insert(
            node,
            Arc::new(Self {
                tier,
                slabs,
                footprint,
                basis,
            }),
        );
        replaced
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReceiptChange {
    Unchanged,
    Extended,
    Changed,
}

fn receipt_change(
    known: &BTreeMap<[i128; 2], NodeTierSlabReceipt>,
    current: impl IntoIterator<Item = ([i128; 2], NodeTierSlabReceipt)>,
) -> ReceiptChange {
    let mut change = ReceiptChange::Unchanged;
    for (cell, receipt) in current {
        match known.get(&cell) {
            None => change = ReceiptChange::Extended,
            Some(previous) if *previous != receipt => return ReceiptChange::Changed,
            Some(_) => {}
        }
    }
    change
}

pub(super) fn stable_root(mut node: HlodNode) -> HlodNode {
    while let Some(parent) = node.parent() {
        node = parent;
    }
    node
}

fn next_serial(generation: &mut u64) -> Option<NonZeroU64> {
    let next = generation.checked_add(1)?;
    *generation = next;
    NonZeroU64::new(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forest_view::frontier::test_footprint;
    use bevy::{
        math::Affine3A,
        shape::{HalfSpace, ViewFrustum},
    };

    #[test]
    fn merged_canopy_uses_each_authored_band() {
        use mundus_world::hlod::HlodLevel;

        let bands = HlodDistanceBands::from_bytes(include_bytes!(
            "../../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap();
        let bounds = Bounds {
            min: [0.; 3],
            max: [32.; 3],
        };
        let wants = |level, distance: f32, was_regional| {
            let node = HlodNode::new(level, [0, 0]).unwrap();
            let regional = RegionalLodOverrides::default().resolve(bands);
            eligible_regional_color_distance(
                node,
                bounds,
                [-distance, 0., 0.],
                regional,
                was_regional,
            )
            .is_some()
        };

        assert!(!wants(HlodLevel::Cell128, 4000.0, true));
        for (level, enter, exit) in [
            (HlodLevel::Cell256, 600.0, 550.0),
            (HlodLevel::Cell512, 1500.0, 1400.0),
            (HlodLevel::Cell1024, 4000.0, 3700.0),
        ] {
            assert!(!wants(level, enter - 1.0, false), "{level:?} entered early");
            assert!(wants(level, enter, false), "{level:?} missed entry");
            assert!(wants(level, exit + 1.0, true), "{level:?} lost hysteresis");
            assert!(!wants(level, exit, true), "{level:?} missed exit");
        }
    }

    #[test]
    fn rolling_window_keeps_absent_receipts_and_rejects_an_edited_slab() {
        use mundus_world::hlod::node_packet::tier::NodeTierPayload;

        let old = NodeTierSlabReceipt {
            cell: [0, 0],
            rows: 1,
            membership: [1; 32],
            layout: NodeTierPayload {
                len: 16,
                digest: [2; 32],
            },
        };
        let new = NodeTierSlabReceipt {
            cell: [1, 0],
            ..old
        };
        let staged = BTreeMap::from([(old.cell, old)]);
        assert_eq!(receipt_change(&staged, []), ReceiptChange::Unchanged);
        assert_eq!(
            receipt_change(&staged, [(new.cell, new)]),
            ReceiptChange::Extended
        );
        let edited = NodeTierSlabReceipt {
            membership: [3; 32],
            ..old
        };
        assert_eq!(
            receipt_change(&staged, [(new.cell, new), (edited.cell, edited)]),
            ReceiptChange::Changed
        );
    }

    #[test]
    fn an_off_eye_directional_root_requests_models_without_a_color_cut() {
        let footprint = test_footprint(None);
        let eye = Entity::from_raw_u32(5).unwrap();
        let root = footprint.scope_for(eye).root;
        let bounds = footprint.bounds(root).unwrap();
        let frustum = Frustum(ViewFrustum {
            half_spaces: [
                Vec3::X.extend(1.),
                Vec3::NEG_X.extend(1024.),
                Vec3::Y.extend(1.),
                Vec3::NEG_Y.extend(1.),
                Vec3::NEG_Z.extend(-2.),
                Vec3::Z.extend(100.),
            ]
            .map(HalfSpace::new),
        });
        let aabb =
            |bounds: mundus_world::Bounds| Aabb::from_min_max(bounds.min.into(), bounds.max.into());
        assert!(!frustum.intersects_obb_identity(&aabb(bounds)));
        let mut driver = Driver::default();
        assert!(driver.eyes.iter().all(|eye| eye.roots.is_empty()));
        let requested = BTreeSet::from([root]);
        let basis = Arc::new(CanonicalSlabs::test_basis());
        driver.canonical.insert(
            root,
            Arc::new(CanonicalRoot {
                tier: footprint.scope_for(eye).tier,
                slabs: BTreeMap::new(),
                footprint: Some(footprint),
                basis: Some(basis.clone()),
            }),
        );
        let bands = HlodDistanceBands::from_bytes(include_bytes!(
            "../../../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap();
        let footprint = Driver::directional_roots(&driver.canonical, &requested)
            .next()
            .unwrap();
        let cut = footprint
            .select_directional::<()>(
                eye,
                [0., 4200., 0.],
                bands,
                None,
                |_| true,
                |_, _| None,
                mundus_world::hlod::HlodLevel::Cell1024,
                |bounds| frustum.intersects_obb(&aabb(bounds), &Affine3A::IDENTITY, false, true),
            )
            .unwrap();
        assert!(cut.demand.iter().any(|item| item.node == root
            && item.preparation == ForestPreparation::Proxy
            && item.intent == ForestPreparationIntent::Current));
        driver.eyes[0].resolve(&requested, &driver.canonical, &mut driver.generation);
        let color_basis = driver.eyes[0].roots[&root]
            .canonical
            .as_ref()
            .unwrap()
            .basis()
            .unwrap();
        assert!(Arc::ptr_eq(color_basis, &basis));
    }
}

fn detach(
    root: &mut Root,
    cut: &mut StaticMeshPrimaryCut,
    selections: &mut CpuVisibilityScopes,
    owner: &mut ForestRuntime,
    commands: &mut Commands,
) {
    cancel_regional_successor(root, cut, commands, "scope detached");
    if let Some(preview) = root.preview.take() {
        preview.withdraw(cut, root.key, commands);
    }
    root.submitted = None;
    if let Some(old) = root.installed.take() {
        if old.pending.cut().is_regional() {
            debug!(scope = ?old.pending.cut().scope(), covered_rows = old.pending.cut().covered_rows(),
                "regional visual cut withdrawn");
        }
        cut.detach(root.key, selections);
        owner.retire(old.pending.cut().scope());
        for alias in old.pending.cut().aliases() {
            if let Ok(mut entity) = commands.get_entity(alias) {
                entity
                    .insert(Visibility::Hidden)
                    .remove::<NoFrustumCulling>();
            }
        }
    }
    root.incoming = None;
    root.prepared = None;
    root.near_stock = false;
    root.distance_frontier = None;
    root.canonical = None;
    root.declared_stock = Arc::default();
    root.missing_delta = None;
}

#[derive(Resource, Default)]
struct Extracted {
    probes: Vec<ModelProbe>,
    model_binding_revision: Arc<AtomicU64>,
    targets: Vec<RenderTargetCut>,
    previews: Vec<RenderPreview>,
    successors: Vec<(Entity, Arc<Attachment>)>,
    mirror: Option<RenderMirror>,
    stock_support_bounds: BTreeMap<Entity, (Aabb, u64)>,
    authored_stock_revision: u64,
    application_frame: u32,
    trace_frames: bool,
}

struct RenderPreview {
    preview: ExtractedPreview,
    mirror_owner: Option<Arc<Attachment>>,
}

impl RenderPreview {
    fn view_current(&self) -> bool {
        self.mirror_owner
            .as_ref()
            .is_none_or(|owner| owner.exclusive.load(Ordering::Acquire))
    }
}

struct RenderMirror {
    optics: mirror::Optics,
    eye: Entity,
    receiver: Entity,
}

struct RenderTargetCut {
    camera: Entity,
    eye: Entity,
    attachment: Arc<Attachment>,
    source: Vec<ForestSourceDraw>,
    reflected: bool,
    raster: Option<grazing::CameraStamp>,
    visibility: Option<super::cpu_receipt::Cull>,
    stock_control: Option<StockControlFrame>,
}

struct StockControlFrame {
    scope: super::cpu_receipt::StockControl,
    prepared: Mutex<Option<(usize, usize)>>,
}

fn extract(
    mut frame: ResMut<Extracted>,
    driver: Extract<Res<Driver>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    stream: Extract<Res<Stream>>,
    eyes: Extract<
        Query<
            (
                &RenderEntity,
                Option<&bevy::camera::visibility::CpuVisibilityScopeStats>,
            ),
            Or<(With<MainEye>, With<PlanarWaterCapture>)>,
        >,
    >,
    application_frame: Extract<Res<FrameCount>>,
    stock_bounds: Extract<Query<(&Aabb, &GlobalTransform)>>,
    demand: Extract<Option<Res<crate::stream::PlacementDemand>>>,
    queue: Res<RenderQueue>,
) {
    #[cfg(feature = "tracy")]
    let _zone = bevy::log::info_span!("streaming.forest.extract").entered();
    frame.probes = driver.models.probes(&geometry, &textures, &materials);
    if !Arc::ptr_eq(
        &frame.model_binding_revision,
        driver.models.binding_revision(),
    ) {
        frame.model_binding_revision = driver.models.binding_revision().clone();
    }
    frame.targets.clear();
    frame.previews.clear();
    frame.successors.clear();
    frame.mirror = None;
    frame.stock_support_bounds.clear();
    frame.authored_stock_revision = geometry.authored_stock_revision();
    let mut authored_floors = None;
    frame.application_frame = application_frame.0;
    frame.trace_frames = driver.trace_frames;
    let retired = std::mem::take(&mut *driver.retired.lock().unwrap());
    if !retired.is_empty() {
        queue.on_submitted_work_done(move || drop(retired));
    }
    for state in &driver.eyes {
        let Some(owner) = state.current else { continue };
        let camera = owner.camera;
        let Ok((eye, cull)) = eyes.get(camera) else {
            continue;
        };
        let eye = eye.id();
        if !state.roots.values().any(|root| root.installed.is_some()) {
            continue;
        }
        let reflected = owner.link.is_some();
        if reflected {
            let Some(optics) = state.optics else { continue };
            let Ok((receiver, _)) = eyes.get(optics.link.eye) else {
                continue;
            };
            frame.mirror = Some(RenderMirror {
                optics,
                eye,
                receiver: receiver.id(),
            });
        }
        for root in state.roots.values() {
            let Some(mut attachment) = root.installed.as_ref() else {
                continue;
            };
            if let Some(next) = root.successor.as_ref() {
                if next.committed_successor_frame().is_some() {
                    attachment = next;
                } else if next.pending.cut().current(&stream)
                    && next
                        .pending
                        .cut()
                        .proxy_bindings_current(&geometry, &textures, &materials)
                {
                    frame.successors.push((eye, next.clone()));
                }
            }
            let candidate = attachment.pending.cut();
            if !candidate.current(&stream) {
                continue;
            }
            if let Some(preview) = root
                .preview
                .as_ref()
                .and_then(|preview| preview.extract(&stream, &geometry, &textures, &materials))
            {
                frame.previews.push(RenderPreview {
                    preview,
                    mirror_owner: reflected.then(|| attachment.clone()),
                });
            }
            let source = if attachment.authoritative || attachment.exclusive.load(Ordering::Acquire)
            {
                Vec::new()
            } else {
                candidate.source_inputs(&stream).unwrap_or_default()
            };
            if attachment.grazing.as_ref().is_some_and(|proof| {
                proof
                    .motion_support(frame.authored_stock_revision)
                    .is_none()
            }) {
                let floors =
                    authored_floors.get_or_insert_with(|| geometry.authored_stock_index_floors());
                for draw in &source {
                    if !frame.stock_support_bounds.contains_key(&draw.entity)
                        && let Some(count) = draw.mesh.and_then(|mesh| floors.get(&mesh))
                        && let Ok((local, transform)) = stock_bounds.get(draw.entity)
                        && let Some(bounds) = grazing::source_world_bounds(local, transform)
                    {
                        frame.stock_support_bounds.insert(
                            draw.entity,
                            (bounds, u64::from(*count) * u64::from(draw.instances)),
                        );
                    }
                }
            }
            frame.targets.push(RenderTargetCut {
                camera,
                eye,
                attachment: attachment.clone(),
                source,
                reflected,
                raster: state.raster,
                visibility: super::cpu_receipt::visibility(
                    cull,
                    root.key,
                    demand
                        .as_deref()
                        .and_then(crate::stream::PlacementDemand::footprint_update_frame),
                ),
                stock_control: driver
                    .stock_control
                    .filter(|control| control.covers(candidate, reflected))
                    .map(|scope| StockControlFrame {
                        scope,
                        prepared: Mutex::default(),
                    }),
            });
        }
    }
}

fn prepare_previews(
    mut frame: ResMut<Extracted>,
    rows: Res<StaticMeshInstanceBuffers>,
    phases: StaticMeshPacketPhases,
    mut steady: ResMut<StaticMeshPrimarySteady>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    images: Res<RenderAssets<GpuImage>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = (!frame.successors.is_empty() || !frame.previews.is_empty())
        .then(|| bevy::log::info_span!("streaming.forest.prepare_successors").entered());
    for (eye, next) in &frame.successors {
        if steady.stage_forest_successor(*eye, &next.pending.packet, &rows, &phases) {
            next.report_stock_gate(StockGate::Offered);
        }
    }
    for entry in &mut frame.previews {
        if entry.view_current() {
            entry
                .preview
                .prepare(&mut steady, &rows, &phases, &meshes, &allocator, &images);
        }
    }
}

fn probe_models(
    frame: Res<Extracted>,
    rows: Res<StaticMeshInstanceBuffers>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    images: Res<RenderAssets<GpuImage>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = (!frame.probes.is_empty())
        .then(|| bevy::log::info_span!("streaming.forest.prepare_models").entered());
    let trace =
        bevy::log::tracing::enabled!(target: super::models::LIFECYCLE, bevy::log::Level::DEBUG);
    let mut changed = false;
    for probe in &frame.probes {
        let ready = probe.owners.iter().all(|(owner, image)| {
            owner
                .prepared_binding(*image, &rows, &meshes, &allocator, &images)
                .is_some()
        });
        let transition = probe.ready.observe(ready);
        changed |= transition;
        if trace && transition {
            for (owner, _) in &probe.owners {
                debug!(target: super::models::LIFECYCLE, event = "prepared_state", frame = frame.application_frame,
                    node = ?owner.node, storage = owner.storage().to_bits(), ready);
            }
        }
    }
    if changed {
        frame.model_binding_revision.fetch_add(1, Ordering::Release);
    }
}

fn publish(
    frame: Res<Extracted>,
    mut rows: ResMut<StaticMeshInstanceBuffers>,
    phases: StaticMeshPacketPhases,
    deferred: DeferredReadiness,
    pipelines: Res<PipelineCache>,
    views: Query<&ExtractedView>,
    mirrors: Query<(&PlanarWaterCapture, &ExtractedView)>,
    receivers: Query<(&PlanarWaterReceiver, &ExtractedView, &PlanarBinding)>,
    mut steady: ResMut<StaticMeshPrimarySteady>,
) {
    #[cfg(feature = "tracy")]
    let _zone = bevy::log::info_span!("streaming.forest.publish").entered();
    let mirror = frame.mirror.as_ref().and_then(|current| {
        let camera = current.optics.link.mirror;
        if !deferred.geometry_view_ready(current.eye, camera)
            || deferred.view_ready(camera, &pipelines) != Ok(true)
        {
            return None;
        }
        let binding = current.optics.binding(
            mirrors.get(current.eye).ok()?,
            receivers.get(current.receiver).ok()?,
        )?;
        Some((current, binding))
    });
    for target in &frame.targets {
        let attachment = &target.attachment;
        let packet = &attachment.pending.packet;
        let eye = target.eye;
        if attachment.grazing.is_some()
            && !target
                .raster
                .is_some_and(|raster| views.get(eye).is_ok_and(|view| raster.matches(view)))
        {
            attachment.exclusive.store(false, Ordering::Release);
            attachment.report_stock_gate(StockGate::GrazingViewChanged);
            continue;
        }
        let view_ready = deferred.geometry_view_ready(eye, target.camera);
        let ready = view_ready
            && (!target.reflected
                || mirror.is_some_and(|(current, binding)| {
                    current.eye == eye
                        && steady.confirm_planar(eye, packet, current.optics.link, binding)
                }));
        let exclusive = ready && steady.is_exclusive(eye, packet);
        let was_exclusive = attachment.exclusive.swap(exclusive, Ordering::AcqRel);
        if was_exclusive && !exclusive && attachment.authoritative {
            debug!(app_frame = frame.application_frame, camera = ?target.camera,
                root = ?attachment.pending.cut().scope().root,
                reason = steady.reason_for(eye, packet), view_ready,
                "forest runtime authoritative regional coverage withdrawn");
        }
        if !exclusive
            && was_exclusive
            && let Some(proof) = &attachment.grazing
        {
            proof.invalidate_motion();
        }
        if exclusive {
            attachment.report_stock_gate(StockGate::Exclusive);
            continue;
        }
        if !ready {
            attachment.report_stock_gate(if view_ready {
                StockGate::MirrorBindingPending
            } else {
                StockGate::ViewPending
            });
            continue;
        }
        if attachment.authoritative {
            let offered = steady.stage_authoritative_regional(eye, packet, &rows, &phases);
            attachment.report_stock_gate(if offered {
                StockGate::Offered
            } else {
                StockGate::RegionalPending(steady.target_reason_for(eye, packet))
            });
            continue;
        }
        if target.source.is_empty() {
            attachment.report_stock_gate(StockGate::StockBindingsPending);
            continue;
        }
        let inputs = || {
            target
                .source
                .iter()
                .map(|draw| (draw.entity.into(), draw.mesh, draw.material, draw.instances))
        };
        if attachment.pending.cut().is_regional() && target.stock_control.is_none() {
            let offered = steady.stage_regional(
                eye,
                packet,
                StaticMeshRangeFrontier::Parent,
                &mut rows,
                &phases,
                inputs(),
            );
            attachment.report_stock_gate(if offered {
                StockGate::Offered
            } else {
                StockGate::RegionalPending(steady.target_reason_for(eye, packet))
            });
            continue;
        }
        let recipes = phases.source_recipes(eye, packet, &rows, inputs());
        if !recipes
            .as_ref()
            .is_some_and(StaticMeshSourceRecipes::all_deferred)
        {
            attachment.report_stock_gate(StockGate::Recipes(recipes));
            continue;
        }
        if let Some(control) = &target.stock_control {
            *control.prepared.lock().unwrap() = phases.source_ready(eye, packet, &rows, inputs());
            attachment.report_stock_gate(StockGate::StockControl);
            continue;
        }
        if let Some(grazing) = &attachment.grazing {
            let mut work = Vec::new();
            let Some(stock) =
                phases.prepared_deferred_source_work(eye, packet, &rows, inputs(), &mut work)
            else {
                attachment.report_stock_gate(StockGate::StockPhasePending);
                continue;
            };
            let frontier = StaticMeshRangeFrontier::Parent;
            let epoch = steady
                .stock_support_epoch(eye, packet, frontier)
                .map(|render| grazing::MotionEpoch {
                    render,
                    authored_stock: frame.authored_stock_revision,
                });
            match grazing.check(
                frame.application_frame,
                stock,
                attachment.pending.cut().color_cost(),
            ) {
                grazing::Decision::NeedStock => {
                    grazing.sample_motion(frame.application_frame, epoch, work);
                    attachment.report_stock_gate(StockGate::GrazingStockSample);
                    continue;
                }
                grazing::Decision::KeepStock => {
                    attachment.report_stock_gate(StockGate::GrazingStockRejected);
                    continue;
                }
                grazing::Decision::Admit => {
                    if let Some(epoch) = epoch {
                        grazing.certify_motion(
                            packet,
                            &work,
                            &frame.stock_support_bounds,
                            attachment.pending.cut().color_cost(),
                            epoch,
                        );
                    }
                    if let Some(support) = grazing.motion_support(frame.authored_stock_revision) {
                        if !steady.using_stock_motion_support(eye, packet, frontier, &support) {
                            if epoch.is_none() {
                                grazing.invalidate_motion();
                            }
                            // Wait for the early guard to see the same proof.
                            continue;
                        }
                    } else if !grazing.allow_stationary_without_floor() {
                        attachment.report_stock_gate(StockGate::GrazingStockRejected);
                        continue;
                    }
                }
            }
        } else if phases.source_ready(eye, packet, &rows, inputs()).is_none() {
            attachment.report_stock_gate(StockGate::StockPhasePending);
            continue;
        }
        if !rows.commit_primary_ranges(eye, packet, StaticMeshRangeFrontier::Parent, &phases) {
            attachment.report_stock_gate(StockGate::AliasPhasePending);
            continue;
        }
        let staged = steady.stage(eye, packet, &rows, &phases, inputs());
        attachment.report_stock_gate(if staged {
            StockGate::Offered
        } else {
            StockGate::OfferPending
        });
    }
}

fn observe(
    frame: Res<Extracted>,
    steady: Res<StaticMeshPrimarySteady>,
    rows: Res<StaticMeshInstanceBuffers>,
) {
    #[cfg(feature = "tracy")]
    let _zone = bevy::log::info_span!("streaming.forest.observe_submission").entered();
    for entry in &frame.previews {
        if entry.view_current() {
            entry.preview.observe(&steady, &rows);
        }
    }
    for target in &frame.targets {
        let attached = &target.attachment;
        if let Some(control) = &target.stock_control {
            let packet = &attached.pending.packet;
            if let Some(prepared) = *control.prepared.lock().unwrap()
                && let Some(stock) = rows.primary_source_receipt(target.eye, packet)
            {
                control.scope.observe(
                    attached.pending.cut(),
                    packet,
                    frame.application_frame,
                    target.eye,
                    &target.source,
                    prepared,
                    stock,
                    frame
                        .mirror
                        .as_ref()
                        .filter(|_| target.reflected)
                        .map(|mirror| mirror.optics.link),
                    target.visibility.as_ref(),
                );
            }
            continue;
        }
        if let Some(proof) = &attached.grazing {
            proof.observe(
                frame.application_frame,
                rows.primary_source_receipt(target.eye, &attached.pending.packet),
            );
        }
        if frame.trace_frames {
            let packet = &attached.pending.packet;
            let scope = attached.pending.cut().scope();
            let work = steady.work_for(target.eye, packet);
            let source = rows.primary_source_receipt(target.eye, packet);
            info!(app_frame = frame.application_frame, camera = ?target.camera, eye = ?target.eye,
                root = ?scope.root, exclusive = steady.is_exclusive(target.eye, packet),
                extracted_source_inputs = target.source.len(), ?work,
                physical_source_draws = ?source.map(|receipt| receipt.draws),
                reflected = target.reflected, "forest runtime scoped source work");
        }
        let acknowledged = attached.acknowledged.load(Ordering::Acquire);
        if (!frame.trace_frames && acknowledged)
            || (target.reflected && !attached.exclusive.load(Ordering::Acquire))
            || !steady.submitted_current(target.eye, &attached.pending.packet, &rows)
        {
            continue;
        }
        let Some(proof) = attached.pending.observe(target.eye, &rows, &steady) else {
            continue;
        };
        if frame.trace_frames {
            let applied = attached.pending.cut();
            super::cpu_receipt::observe(
                applied,
                &attached.pending.packet,
                frame.application_frame,
                target.eye,
                target.reflected,
                target.source.len(),
                steady.work_for(target.eye, &attached.pending.packet),
                target.visibility.as_ref(),
                &steady,
            );
            let owners: Vec<_> = applied
                .models()
                .iter()
                .filter_map(|model| {
                    let receipt = steady.receipt(target.eye, model.representative.into())?;
                    Some((
                        model.node,
                        receipt.model_buffer,
                        receipt.model_writes,
                        receipt.model_bytes_written,
                    ))
                })
                .collect();
            let link = frame
                .mirror
                .as_ref()
                .filter(|_| target.reflected)
                .map(|mirror| mirror.optics.link);
            let grazing_stock = attached
                .grazing
                .as_ref()
                .and_then(grazing::Proof::verified_stock);
            let grazing_motion = attached
                .grazing
                .as_ref()
                .and_then(|proof| proof.motion_support(frame.authored_stock_revision))
                .is_some();
            info!(app_frame = frame.application_frame, camera = target.camera.to_bits(),
                eye = target.eye.to_bits(), reflected = target.reflected,
                receiver = ?link.map(|link| link.eye.to_bits()), link_generation = ?link.map(|link| link.revision),
                root = ?applied.scope().root, packet = attached.pending.packet.generation().get(),
                phase_cost = ?proof.phase_cost, source_inputs = target.source.len(), ?owners,
                ?grazing_stock, grazing_motion,
                "forest runtime scoped color submitted");
        }
        if !acknowledged {
            for model in attached.pending.cut().models() {
                debug!(target: super::models::LIFECYCLE, event = "color_submitted", frame = frame.application_frame,
                    node = ?model.node, reflected = target.reflected, eye = target.eye.to_bits(),
                    storage = model.storage().to_bits(), alias = model.representative.to_bits());
            }
            *attached.report.lock().unwrap() = Some(proof);
            attached.acknowledged.store(true, Ordering::Release);
        }
    }
}
