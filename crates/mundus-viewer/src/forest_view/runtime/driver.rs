//! Attach independently certified live forest roots to the ordinary direct eye.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{
    camera::{
        RenderTarget,
        primitives::Frustum,
        visibility::{
            CpuVisibilityScopes, CpuVisibilitySelection, ManagedVisibilityCandidate,
            VisibilitySystems,
        },
    },
    core_pipeline::prepass::DeferredPrepass,
    diagnostic::FrameCount,
    ecs::system::SystemParam,
    pbr::{
        PrepareStaticMeshInstances, RequestStaticMeshPrimary, StaticMeshCutScope,
        StaticMeshInstanceBuffers, StaticMeshPacketPhases, StaticMeshPrimaryCut,
        StaticMeshPrimaryIntent, StaticMeshPrimaryPacket, StaticMeshPrimarySteady,
        StaticMeshRangeFrontier, StaticMeshSourceRecipes, StaticMeshSubmittedCover,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
        renderer::{RenderDevice, RenderQueue},
        sync_world::RenderEntity,
        texture::GpuImage,
        view::NoIndirectDrawing,
    },
    window::WindowRef,
};
use mundus_world::hlod::{HlodNode, node_packet::tier::NodeTierSlabReceipt};

use crate::{
    Pilot, SceneIndex,
    forest_spatial::ForestTierScope,
    forest_tier_startup::{CurrentForestTiers, ForestTierStartup},
    geometry::MeshStream,
    render::MainEye,
    stream::{DeferredReadiness, Stream, forest_source::ForestSourceDraw},
    texture::TextureStream,
};

use super::super::{
    frontier::{
        ForestFrontierDecision, ForestFrontierFootprints, ForestFrontierReady, ForestPreparation,
    },
    upper::models::ModelAllocation,
};
use super::{
    ForestFrontier, ForestFrontierEntry, ForestFrontierKind, ForestFrontierScope, ForestRuntime,
    PendingCut, PreparedMember, SourceProgress, SubmittedCut,
    canonical::CanonicalSlabs,
    models::{GeometryGate, ModelProbe, Models},
    promotion::{ExtractedPreview, Preview},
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
    startup: Res<'w, ForestTierStartup>,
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
struct Driver {
    current: Option<(Entity, ForestTierScope)>,
    roots: BTreeMap<HlodNode, Root>,
    models: Models,
    retired: Mutex<Vec<Arc<ModelAllocation>>>,
    generation: u64,
    trace: bool,
}

struct Root {
    key: StaticMeshCutScope,
    footprint: Option<(Vec<NodeTierSlabReceipt>, ForestFrontierFootprints)>,
    canonical: Option<Arc<CanonicalSlabs>>,
    incoming: Option<Arc<ForestFrontier<PreparedMember>>>,
    installed: Option<Arc<Attachment>>,
    submitted: Option<StaticMeshSubmittedCover>,
    preview: Option<Arc<Preview>>,
    geometry_gates: BTreeMap<HlodNode, GeometryGate>,
    declared_stock: BTreeSet<Entity>,
}

struct Attachment {
    pending: PendingCut,
    exclusive: AtomicBool,
    acknowledged: AtomicBool,
    report: Mutex<Option<SubmittedCut>>,
    stock_gate: Option<Mutex<Option<StockGate>>>,
}

#[derive(Debug, PartialEq, Eq)]
enum StockGate {
    ViewPending,
    StockBindingsPending,
    Recipes(Option<StaticMeshSourceRecipes>),
    StockPhasePending,
    AliasPhasePending,
    OfferPending,
    Offered,
    Exclusive,
}

impl Attachment {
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
    app.insert_resource(Driver {
        trace,
        ..Default::default()
    })
    .add_systems(
        PostUpdate,
        update
            .after(VisibilitySystems::UpdateFrusta)
            .before(VisibilitySystems::VisibilityPropagate)
            .in_set(RequestStaticMeshPrimary),
    );
    app.sub_app_mut(RenderApp)
        .init_resource::<Extracted>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            (
                (probe_models, publish, prepare_previews)
                    .chain()
                    .after(PrepareStaticMeshInstances)
                    .in_set(RenderSystems::PrepareBindGroups),
                observe
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
}

fn update(
    mut input: MainInputs,
    mut owner: ResMut<ForestRuntime>,
    mut driver: ResMut<Driver>,
    mut commands: Commands,
) {
    let driver = &mut *driver;
    let selected = input
        .startup
        .request_scope(&input.stream)
        .filter(|scope| scope.source.space().id == input.pilot.space);
    let view = input
        .eye
        .single_mut()
        .ok()
        .filter(|(_, camera, target, _, _, _, _)| {
            camera.is_active && matches!(target, RenderTarget::Window(WindowRef::Primary))
        });
    let current = view
        .as_ref()
        .zip(selected.as_ref())
        .and_then(|(view, source)| {
            Some((
                view.0,
                ForestTierScope {
                    room: source.room,
                    authority: source.authority,
                    request: source.request,
                    geometry_manifest: input.geometry.forest_geometry_manifest()?,
                },
            ))
        });
    if driver.current != current {
        if let Some((old, _)) = driver.current
            && let Ok(mut camera) = commands.get_entity(old)
        {
            camera.remove::<(StaticMeshPrimaryCut, CpuVisibilityScopes)>();
        }
        for root in std::mem::take(&mut driver.roots).into_values() {
            if let Some(attachment) = root.installed {
                attachment.pending.packet.withdraw_steady();
                owner.retire(attachment.pending.cut().scope());
            }
        }
        driver.models.retain(
            &BTreeSet::new(),
            &input.geometry,
            &mut commands,
            driver.retired.get_mut().unwrap(),
        );
        driver.current = current;
        if current.is_none() {
            let _ = input.geometry.set_upper_forest_geometry_demand([]);
            return;
        }
        // Remove the old policy before adding the new immutable scope.
        return;
    }
    let (Some((camera, scope)), Some((_, _, _, pose, frustum, cut, selections))) = (current, view)
    else {
        return;
    };
    let next_window = input.startup.current_window(&input.stream);
    // Start allocations and transactions only from live discovery windows.
    // The legacy proof path keeps its own independent installer.
    if next_window.is_none() && driver.roots.is_empty() {
        return;
    }
    let (Some(mut cut), Some(mut selections)) = (cut, selections) else {
        commands
            .entity(camera)
            .insert(StaticMeshPrimaryCut::default());
        return;
    };
    let Some(bands) = input.startup.request_distance_bands(&input.stream) else {
        return;
    };
    let space = &selected
        .as_ref()
        .expect("validated published room")
        .source
        .space()
        .id;
    let layers = input.stream.layers(space);

    let is_model_current = |model: &ModelAllocation| {
        model.inside(frustum)
            && model
                .confirmed_image(&input.geometry, &input.textures, &input.materials)
                .is_some()
    };
    for root in driver.roots.values_mut() {
        let Some(installed) = root.installed.as_ref() else {
            continue;
        };
        if !installed.pending.cut().current(&input.stream)
            || !installed
                .pending
                .cut()
                .models()
                .iter()
                .all(|model| is_model_current(model))
        {
            detach(root, &mut cut, &mut selections, &mut owner, &mut commands);
            continue;
        }
        if owner.applied(installed.pending.cut().scope()).is_some()
            && !installed.exclusive.load(Ordering::Acquire)
        {
            owner.retire(installed.pending.cut().scope());
            owner.nominate(&installed.pending);
            installed.acknowledged.store(false, Ordering::Release);
            root.submitted = None;
            if let Some(preview) = root.preview.take() {
                preview.withdraw(&mut cut, root.key, &mut commands);
            }
        }
        if let Some(receipt) = installed.report.lock().unwrap().take() {
            let phase_cost = receipt.phase_cost;
            let canonical = receipt.canonical.clone();
            if owner.apply(receipt, &input.stream) {
                root.submitted = Some(canonical);
                info!(?camera, root = ?installed.pending.cut().scope().root, ?phase_cost,
                    residual = installed.pending.cut().residual().len(),
                    "forest runtime whole cut physically applied");
            }
        }
        cut.request(
            root.key,
            Some(StaticMeshPrimaryIntent::new(
                &installed.pending.packet,
                input.frame.0,
                StaticMeshRangeFrontier::Parent,
            )),
        );
        if let Some(preview) = root.preview.as_ref() {
            if preview.target.current(&input.stream)
                && preview
                    .target
                    .models()
                    .iter()
                    .all(|model| is_model_current(model))
            {
                preview.request(&mut cut, root.key, input.frame.0);
            } else if let Some(preview) = root.preview.take() {
                preview.withdraw(&mut cut, root.key, &mut commands);
            }
        }
    }

    let mut demand = Vec::new();
    let mut keep = BTreeSet::new();
    let mut completed = None;
    if let Some(window) = &next_window {
        let roots: BTreeSet<_> = window.roots().iter().copied().map(stable_root).collect();
        driver
            .roots
            .retain(|node, root| roots.contains(node) || root.installed.is_some());
        let _ = window.with_current(&input.stream, |tiers| {
            if tiers.space != space {
                return;
            }
            for node in roots {
                if !driver.roots.contains_key(&node) {
                    let Some(key) = next_serial(&mut driver.generation) else { return };
                    driver.roots.insert(node, Root {
                        key, footprint: None, canonical: None, incoming: None,
                        installed: None, submitted: None, preview: None, geometry_gates: BTreeMap::new(),
                        declared_stock: BTreeSet::new(),
                    });
                }
                let root = driver.roots.get_mut(&node).unwrap();
                if root.resolve(camera, node, &tiers, driver.trace) {
                    driver.models.discard_foreign_root(
                        node, root.canonical.as_deref(), &input.geometry, &mut commands,
                        driver.retired.get_mut().unwrap(),
                    );
                }
            }
            for root in driver.roots.values_mut() {
                let Some((_, footprint)) = &root.footprint else { continue };
                let Some(basis) = &root.canonical else { continue };
                let previous = root.preview.as_ref()
                    .filter(|preview| preview.submitted_frame().is_some())
                    .map(|preview| preview.target.frontier())
                    .or_else(|| owner.applied(footprint.scope()).map(|cut| cut.frontier()));
                let choice = footprint.select_with_ordinary(
                    pose.translation().to_array(),
                    bands,
                    previous,
                    |ready| match &*ready.token {
                        PreparedMember::Source => true,
                        PreparedMember::Proxy(models) => models.iter().all(|model| is_model_current(model)),
                    },
                    |scope, member| {
                        let token = match member.kind {
                            ForestFrontierKind::Source => PreparedMember::Source,
                            ForestFrontierKind::Proxy => {
                                if driver.trace {
                                    let state = driver.models.gate(member.node, basis, frustum);
                                    if root.geometry_gates.insert(member.node, state) != Some(state) {
                                        info!(?camera, root = ?scope.root, node = ?member.node, ?state,
                                            "forest runtime model preparation gate");
                                    }
                                }
                                PreparedMember::Proxy(
                                    driver.models.ready_for(member.node, camera, basis, &layers, frustum, &mut commands)?,
                                )
                            }
                        };
                        Some(ForestFrontierReady { scope, member, token: Arc::new(token) })
                    },
                );
                let Ok(choice) = choice else { continue };
                demand.extend(choice.demand.into_iter().filter(|item| item.preparation == ForestPreparation::Proxy)
                    .map(|item| (item.intent, item.node)));
                if let ForestFrontierDecision::Apply(next) = choice.decision {
                    let has_proxy = next.entries().iter().any(|entry| matches!(entry,
                        ForestFrontierEntry::Drawable(draw) if draw.member.kind == ForestFrontierKind::Proxy
                    ));
                    if has_proxy {
                        let same_preview = root.preview.as_ref().is_some_and(|preview| {
                            preview.target.frontier().same_proxies(&next)
                                && preview.target.current(&input.stream)
                                && preview.target.models().iter().all(|model| is_model_current(model))
                        });
                        if !same_preview {
                            if let Some(preview) = root.preview.take() {
                                preview.withdraw(&mut cut, root.key, &mut commands);
                            }
                            let incumbent = root.installed.as_ref().is_some_and(|old| {
                                old.pending.cut().frontier().same_proxies(&next)
                            });
                            root.incoming = (!incumbent).then(|| Arc::new(next));
                        }
                    } else if let Some(old) = &root.installed {
                        // Covered original allocations stay resident. If the
                        // current source cannot restore, keep this outgoing cut.
                        if old.pending.cut().source_inputs(&input.stream)
                            .is_some_and(|draws| draws.iter().all(|draw| draw.mesh.is_some()))
                        {
                            detach(root, &mut cut, &mut selections, &mut owner, &mut commands);
                        }
                    } else {
                        root.incoming = None;
                    }
                } else {
                    root.incoming = None;
                    if root.preview.as_ref().is_some_and(|preview| preview.submitted_frame().is_none()) {
                        if let Some(preview) = root.preview.take() {
                            preview.withdraw(&mut cut, root.key, &mut commands);
                        }
                    }
                }
            }
            demand.sort_unstable();
            demand.dedup();
            driver.models.resolve_one(demand.iter().filter_map(|&(_, node)| {
                Some((node, driver.roots.get(&stable_root(node))?.canonical.as_ref()?.clone()))
            }), &tiers, &input.geometry, &input.index);
            let requested = driver.roots.values()
                .filter_map(|root| root.incoming.as_deref());
            if let SourceProgress::Prepared(proof) = owner.prepare_sources(requested, &tiers, &input.stream) {
                completed = Some(proof);
            }
            for root in driver.roots.values_mut() {
                        let Some(incoming) = root.incoming.clone() else { continue };
                        let Some(basis) = &root.canonical else { continue };
                        let Some(prepared) = owner.compose(incoming, &tiers, basis, &input.stream).map(Arc::new) else { continue };
                        if let Some(outgoing) = &root.installed {
                            if let Some(submitted) = &root.submitted
                                && let Some(preview) = Preview::install(
                                    &mut cut, root.key, outgoing.pending.cut(), submitted, prepared,
                                    &mut root.declared_stock, &mut commands,
                                )
                            {
                                root.preview = Some(Arc::new(preview));
                                root.preview.as_ref().unwrap().request(&mut cut, root.key, input.frame.0);
                                root.incoming = None;
                                break;
                            }
                            continue;
                        }
                        let Some(generation) = next_serial(&mut driver.generation) else { return };
                        let Some(pending) = prepared.packet(generation) else { continue };
                        if !cut.install_partial(root.key, CpuVisibilitySelection::new(prepared.stock().iter().copied()), pending.packet.clone()) {
                            continue;
                        }
                        for &source in prepared.stock() {
                            commands.entity(source).insert(ManagedVisibilityCandidate);
                        }
                        for alias in prepared.aliases() {
                            commands.entity(alias).insert(Visibility::Visible);
                        }
                        cut.request(root.key, Some(StaticMeshPrimaryIntent::new(&pending.packet, input.frame.0, StaticMeshRangeFrontier::Parent)));
                        owner.nominate(&pending);
                        root.declared_stock = prepared.stock().iter().copied().collect();
                        root.incoming = None;
                        root.installed = Some(Arc::new(Attachment {
                            pending, exclusive: AtomicBool::new(false), acknowledged: AtomicBool::new(false),
                            report: Mutex::new(None),
                            stock_gate: driver.trace.then(Mutex::default),
                        }));
                        // At most one new physical scope per main update.
                        break;
            }
        });
    }
    if let Some(proof) = completed {
        owner.admit_source(proof, &mut input.stream);
    }
    keep.extend(demand.iter().map(|&(_, node)| node));
    for root in driver.roots.values() {
        if let Some(attached) = &root.installed {
            keep.extend(
                attached
                    .pending
                    .cut()
                    .models()
                    .iter()
                    .map(|model| model.node),
            );
        }
        if let Some(preview) = &root.preview {
            keep.extend(preview.target.models().iter().map(|model| model.node));
        }
    }
    driver.models.retain(
        &keep,
        &input.geometry,
        &mut commands,
        driver.retired.get_mut().unwrap(),
    );
    driver.models.stage_one(
        demand.into_iter().map(|(_, node)| node),
        scope.room,
        &mut input.geometry,
        &mut input.stream,
        &mut input.materials,
        &input.textures,
        &input.device,
        &mut commands,
    );
}

impl Root {
    fn resolve(
        &mut self,
        eye: Entity,
        node: HlodNode,
        tiers: &CurrentForestTiers<'_>,
        trace: bool,
    ) -> bool {
        let mut stamp = Vec::new();
        for child in node.children().expect("stable 1024 m root") {
            for slab in child.children().expect("512 m child") {
                if let Some(slab) = tiers.slabs.get(&slab) {
                    stamp.push(*slab.receipt());
                }
            }
        }
        if self
            .footprint
            .as_ref()
            .is_some_and(|(prior, _)| *prior == stamp)
        {
            return false;
        }
        // Keep an authenticated complete snapshot if another view's pending
        // window temporarily has fewer slabs of this same stable root.
        if self
            .footprint
            .as_ref()
            .is_some_and(|(prior, _)| prior.len() > stamp.len())
        {
            return false;
        }
        if trace {
            info!(?eye, root = ?node, canonical_slabs = stamp.len(),
                occupied_slabs = stamp.iter().filter(|slab| slab.rows != 0).count(),
                "forest runtime root slab acquisition gate");
        }
        self.footprint = ForestFrontierFootprints::from_tiers(eye, node, tiers)
            .ok()
            .map(|footprint| (stamp, footprint));
        self.incoming = None;
        if self.installed.is_some() {
            // Physical ranges and their stock roster still share the exact old
            // basis. Admitting rows from a wider table is a new transaction.
            return false;
        }
        self.canonical = self
            .footprint
            .as_ref()
            .and_then(|(_, footprint)| CanonicalSlabs::current(footprint.scope(), tiers))
            .map(Arc::new);
        true
    }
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

fn detach(
    root: &mut Root,
    cut: &mut StaticMeshPrimaryCut,
    selections: &mut CpuVisibilityScopes,
    owner: &mut ForestRuntime,
    commands: &mut Commands,
) {
    if let Some(preview) = root.preview.take() {
        preview.withdraw(cut, root.key, commands);
    }
    root.submitted = None;
    if let Some(old) = root.installed.take() {
        cut.detach(root.key, selections);
        owner.retire(old.pending.cut().scope());
        for alias in old.pending.cut().aliases() {
            if let Ok(mut entity) = commands.get_entity(alias) {
                entity.insert(Visibility::Hidden);
            }
        }
    }
    root.incoming = None;
    root.footprint = None;
    root.canonical = None;
    root.declared_stock.clear();
}

#[derive(Resource, Default)]
struct Extracted {
    probes: Vec<ModelProbe>,
    targets: Vec<RenderTargetCut>,
    previews: Vec<ExtractedPreview>,
    app_frame: u32,
    trace: bool,
}

struct RenderTargetCut {
    camera: Entity,
    eye: Entity,
    attachment: Arc<Attachment>,
    source: Vec<ForestSourceDraw>,
}

fn extract(
    mut frame: ResMut<Extracted>,
    driver: Extract<Res<Driver>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    stream: Extract<Res<Stream>>,
    eyes: Extract<Query<&RenderEntity, With<MainEye>>>,
    app_frame: Extract<Res<FrameCount>>,
    queue: Res<RenderQueue>,
) {
    frame.probes = driver.models.probes(&geometry, &textures, &materials);
    frame.app_frame = app_frame.0;
    frame.trace = driver.trace;
    frame.targets.clear();
    frame.previews.clear();
    let retired = std::mem::take(&mut *driver.retired.lock().unwrap());
    if !retired.is_empty() {
        queue.on_submitted_work_done(move || drop(retired));
    }
    let Some((camera, _)) = driver.current else {
        return;
    };
    let Ok(eye) = eyes.get(camera) else { return };
    frame
        .previews
        .extend(driver.roots.values().filter_map(|root| {
            root.preview
                .as_ref()?
                .extract(&stream, &geometry, &textures, &materials)
        }));
    for attachment in driver
        .roots
        .values()
        .filter_map(|root| root.installed.as_ref())
    {
        let candidate = attachment.pending.cut();
        if !candidate.current(&stream) {
            continue;
        }
        let source = if attachment.exclusive.load(Ordering::Acquire) {
            Vec::new()
        } else {
            candidate.source_inputs(&stream).unwrap_or_default()
        };
        frame.targets.push(RenderTargetCut {
            camera,
            eye: eye.id(),
            attachment: attachment.clone(),
            source,
        });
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
    for preview in &mut frame.previews {
        preview.prepare(&mut steady, &rows, &phases, &meshes, &allocator, &images);
    }
}

fn probe_models(
    frame: Res<Extracted>,
    rows: Res<StaticMeshInstanceBuffers>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    images: Res<RenderAssets<GpuImage>>,
) {
    for probe in &frame.probes {
        let ready = probe.owners.iter().all(|(owner, image)| {
            owner
                .prepared_binding(*image, &rows, &meshes, &allocator, &images)
                .is_some()
        });
        probe.ready.store(ready, Ordering::Release);
    }
}

fn publish(
    frame: Res<Extracted>,
    mut rows: ResMut<StaticMeshInstanceBuffers>,
    phases: StaticMeshPacketPhases,
    deferred: DeferredReadiness,
    mut steady: ResMut<StaticMeshPrimarySteady>,
) {
    for target in &frame.targets {
        let attachment = &target.attachment;
        let packet = &attachment.pending.packet;
        let eye = target.eye;
        let view_ready = deferred.geometry_view_ready(eye, target.camera);
        let exclusive = view_ready && steady.is_exclusive(eye, packet);
        attachment.exclusive.store(exclusive, Ordering::Release);
        if exclusive {
            attachment.report_stock_gate(StockGate::Exclusive);
            continue;
        }
        if !view_ready {
            attachment.report_stock_gate(StockGate::ViewPending);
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
        let recipes = phases.source_recipes(eye, packet, &rows, inputs());
        if !recipes
            .as_ref()
            .is_some_and(StaticMeshSourceRecipes::all_deferred)
        {
            attachment.report_stock_gate(StockGate::Recipes(recipes));
            continue;
        }
        if phases.source_ready(eye, packet, &rows, inputs()).is_none() {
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
    for preview in &frame.previews {
        preview.observe(&steady, &rows);
    }
    for target in &frame.targets {
        let attached = &target.attachment;
        if frame.trace {
            let packet = &attached.pending.packet;
            let scope = attached.pending.cut().scope();
            let work = steady.work_for(target.eye, packet);
            let source = rows.primary_source_receipt(target.eye, packet);
            info!(app_frame = frame.app_frame, camera = ?target.camera, eye = ?target.eye,
                root = ?scope.root, exclusive = steady.is_exclusive(target.eye, packet),
                extracted_source_inputs = target.source.len(), ?work,
                physical_source_draws = ?source.map(|receipt| receipt.draws),
                "forest runtime scoped source work");
        }
        if !attached.acknowledged.load(Ordering::Acquire)
            && steady.submitted_current(target.eye, &attached.pending.packet, &rows)
            && let Some(proof) = attached.pending.observe(target.eye, &rows, &steady)
        {
            *attached.report.lock().unwrap() = Some(proof);
            attached.acknowledged.store(true, Ordering::Release);
        }
    }
}
