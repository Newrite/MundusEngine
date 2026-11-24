//! One normal player-eye forest frontier backed by the current packed placement source.

use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use bevy::{
    camera::{
        RenderTarget,
        primitives::Aabb,
        visibility::{
            CpuVisibilitySelection, CpuVisibilitySelectionStats, ListedVisibilityCandidate,
            ManagedVisibilityCandidate, RenderLayers,
        },
    },
    core_pipeline::prepass::DeferredPrepass,
    diagnostic::FrameCount,
    light::NotShadowCaster,
    pbr::{
        PrepareStaticMeshInstances, StaticMeshInstanceBuffers, StaticMeshInstanceRange,
        StaticMeshInstances, StaticMeshPacketPhases, StaticMeshPrimaryPacket,
        StaticMeshRangeFrontier,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        render_asset::RenderAssets,
        render_resource::{PipelineCache, TextureId},
        renderer::RenderDevice,
        sync_world::RenderEntity,
        texture::GpuImage,
        view::{ExtractedView, NoIndirectDrawing},
    },
    window::WindowRef,
};
use mundus_world::{
    BaseAlpha, Bounds,
    hlod::{
        HlodNode, HlodRequest,
        node_packet::{NodePacket, NodePacketBucket},
        selection::{
            HlodCoverage, HlodCoverageCheck, HlodCoverageReadiness, HlodCoverageReceipt,
            HlodDistance, HlodDistanceBands,
        },
    },
};

use crate::{
    Pilot, SceneIndex,
    forest_startup::{CurrentForestPacket, ForestStartup},
    geometry::MeshStream,
    render::MainEye,
    stream::{
        DeferredReadiness, Stream,
        forest_source::{
            ForestSourceCoverage, ForestSourceDraw, ForestSourceInput, ForestSourcePartition,
            ForestSourcePartitionBuild, ForestSourceStep,
        },
    },
    texture::TextureStream,
    transform,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
enum Coverage {
    #[default]
    Source,
    Children,
    Parent,
}

impl Coverage {
    fn load(value: &AtomicU8) -> Self {
        match value.load(Ordering::Acquire) {
            1 => Self::Children,
            2 => Self::Parent,
            _ => Self::Source,
        }
    }

    fn frontier(self) -> Option<StaticMeshRangeFrontier> {
        match self {
            Self::Source => None,
            Self::Children => Some(StaticMeshRangeFrontier::Children),
            Self::Parent => Some(StaticMeshRangeFrontier::Parent),
        }
    }
}

struct Footprint {
    parent: (HlodNode, Bounds),
    leaves: [(HlodNode, Option<Bounds>); 4],
}

impl Footprint {
    fn from_packet(packet: &NodePacket) -> Option<Self> {
        fn union(bounds: impl Iterator<Item = Bounds>) -> Option<Bounds> {
            bounds.reduce(|a, b| Bounds {
                min: std::array::from_fn(|i| a.min[i].min(b.min[i])),
                max: std::array::from_fn(|i| a.max[i].max(b.max[i])),
            })
        }
        Some(Self {
            parent: (
                packet.parent(),
                union(packet.buckets().iter().filter_map(|b| b.parent.bounds))?,
            ),
            leaves: std::array::from_fn(|i| {
                (
                    packet.children()[i].node,
                    union(packet.buckets().iter().filter_map(|b| b.children[i].bounds)),
                )
            }),
        })
    }

    fn demand(
        &self,
        eye: [f32; 3],
        bands: &HlodDistanceBands,
        request: HlodRequest,
        applied: Coverage,
    ) -> Option<Demand> {
        let complete = HlodCoverageReceipt::Complete(request);
        let mut children = true;
        let mut warm_children = false;
        for (node, bounds) in self.leaves {
            let Some(bounds) = bounds else { continue };
            let distance = HlodDistance::to_bounds(eye, bounds).ok()?;
            let previous = if applied == Coverage::Children {
                HlodCoverage::Proxy
            } else {
                HlodCoverage::Source
            };
            let selection = bands.select(node, distance, previous, |check| HlodCoverageReadiness {
                current: request,
                receipt: match check {
                    HlodCoverageCheck::Proxy(_) | HlodCoverageCheck::Source(_) => Some(complete),
                    HlodCoverageCheck::Child(_) => None,
                },
            });
            let proxy = selection.frontier.coverage() == HlodCoverage::Proxy;
            children &= proxy;
            warm_children |= proxy || selection.prefetch == Some(HlodCoverage::Proxy);
        }
        let (node, bounds) = self.parent;
        let previous = match applied {
            Coverage::Source => HlodCoverage::Source,
            Coverage::Children => HlodCoverage::Children,
            Coverage::Parent => HlodCoverage::Proxy,
        };
        let selection = bands.select(
            node,
            HlodDistance::to_bounds(eye, bounds).ok()?,
            previous,
            |check| HlodCoverageReadiness {
                current: request,
                receipt: match check {
                    HlodCoverageCheck::Proxy(_) => Some(complete),
                    HlodCoverageCheck::Child(child) if children => self
                        .leaves
                        .iter()
                        .find(|(node, _)| *node == child)
                        .map(|(_, bounds)| {
                            if bounds.is_some() {
                                complete
                            } else {
                                HlodCoverageReceipt::Empty(request)
                            }
                        }),
                    _ => None,
                },
            },
        );
        let coverage = match selection.frontier.coverage() {
            HlodCoverage::Proxy => Coverage::Parent,
            HlodCoverage::Children => Coverage::Children,
            HlodCoverage::Source => Coverage::Source,
        };
        Some(Demand {
            coverage,
            // The two ranges share an uploaded model roster in this packet format.
            // Source remains available while a finer representation is warming.
            prefetch: coverage != Coverage::Source
                || warm_children
                || selection.prefetch == Some(HlodCoverage::Proxy),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Demand {
    coverage: Coverage,
    prefetch: bool,
}

enum Partition {
    Idle,
    Building(ForestSourcePartitionBuild),
    Ready {
        proof: ForestSourcePartition,
        entities: Box<[Entity]>,
    },
    Blocked,
}

struct Node {
    packet: Arc<NodePacket>,
    root: Entity,
    eye: Entity,
    footprint: Footprint,
    bands: HlodDistanceBands,
    source: Partition,
    installed: Option<Arc<Installed>>,
    demand: Demand,
}

impl Node {
    fn update_partition(&mut self, stream: &Stream, input: &CurrentForestPacket<'_>) {
        if matches!(self.source, Partition::Idle) {
            self.source = match stream.begin_forest_source_partition(
                ForestSourceInput {
                    source: input.source,
                    authority: input.authority,
                    request: input.request,
                    bases: input.bases,
                },
                input.packet.clone(),
                ForestSourceCoverage::Parent,
                input.max_rows,
            ) {
                Ok(build) => Partition::Building(build),
                Err(error) => {
                    warn!(parent = ?self.packet.parent().xz(), %error, "forest source coverage unavailable");
                    Partition::Blocked
                }
            };
            return;
        }
        let Partition::Building(build) = &mut self.source else {
            return;
        };
        match build.advance(stream, input.request, input.max_rows) {
            Ok(ForestSourceStep::Ready) => {
                let Partition::Building(build) =
                    std::mem::replace(&mut self.source, Partition::Blocked)
                else {
                    return;
                };
                match build.finish(stream, input.request) {
                    Ok(report) => {
                        info!(
                            parent = ?self.packet.parent().xz(),
                            request = ?input.request,
                            census = ?report.census,
                            compatible = report.partition.is_some(),
                            "forest main source partition"
                        );
                        if let Some(proof) = report.partition
                            && let Some(entities) = proof
                                .replaced_draws(stream, input.request)
                                .map(|draws| draws.map(|draw| draw.entity).collect())
                        {
                            self.source = Partition::Ready { proof, entities };
                        }
                    }
                    Err(error) => {
                        warn!(parent = ?self.packet.parent().xz(), %error, "forest source coverage unavailable")
                    }
                }
            }
            Ok(ForestSourceStep::More | ForestSourceStep::WaitingForPage(_)) => {}
            Ok(ForestSourceStep::NeedsRows(rows)) => {
                warn!(parent = ?self.packet.parent().xz(), rows, "forest source shard exceeds its authored row grant");
                self.source = Partition::Blocked;
            }
            Err(error) => {
                warn!(parent = ?self.packet.parent().xz(), %error, "forest source coverage unavailable");
                self.source = Partition::Blocked;
            }
        }
    }

    fn partition(&self) -> Option<&ForestSourcePartition> {
        match &self.source {
            Partition::Ready { proof, .. } => Some(proof),
            _ => None,
        }
    }

    fn retire(&mut self, commands: &mut Commands) {
        if let Some(installed) = self.installed.take() {
            installed.retire(self.eye, commands);
        }
    }
}

#[derive(Resource)]
struct ForestView {
    node: Option<Node>,
    serial: NonZeroU64,
    trace_frames: bool,
}

pub(crate) fn install(app: &mut App) {
    app.insert_resource(ForestView {
        node: None,
        serial: NonZeroU64::MIN,
        trace_frames: std::env::var("MUNDUS_FOREST_MAIN_RECEIPTS").as_deref() == Ok("1"),
    })
    .add_systems(Update, update.after(crate::geometry::update));
    app.sub_app_mut(RenderApp)
        .init_resource::<RenderFrame>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            (
                publish
                    .after(PrepareStaticMeshInstances)
                    .after(bevy::pbr::deferred::prepare_deferred_lighting_pipelines)
                    .in_set(RenderSystems::PrepareBindGroups),
                observe
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
}

#[expect(
    clippy::too_many_arguments,
    reason = "forest preparation uses the ordinary asset and draw budgets"
)]
fn update(
    mut owner: ResMut<ForestView>,
    startup: Res<ForestStartup>,
    pilot: Res<Pilot>,
    eye: Query<
        (Entity, &Camera, &RenderTarget, &Transform),
        (
            With<MainEye>,
            With<DeferredPrepass>,
            With<NoIndirectDrawing>,
        ),
    >,
    mut stream: ResMut<Stream>,
    index: Res<SceneIndex>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    device: Res<RenderDevice>,
    mut commands: Commands,
) {
    let ForestView {
        node,
        serial,
        trace_frames,
    } = &mut *owner;
    let current = eye
        .single()
        .ok()
        .filter(|(_, camera, target, _)| {
            camera.is_active && matches!(target, RenderTarget::Window(WindowRef::Primary))
        })
        .and_then(|(eye, _, _, transform)| {
            startup.with_current_main_packet(&stream, |input| {
                if input.space != pilot.space {
                    return false;
                }
                let Some((root, _)) = stream.placement_page_source(input.space) else {
                    return false;
                };
                if node.as_ref().is_some_and(|state| {
                    state.root != root
                        || state.eye != eye
                        || !Arc::ptr_eq(&state.packet, input.packet)
                }) && let Some(mut old) = node.take()
                {
                    old.retire(&mut commands);
                }
                if node.is_none() {
                    let Some(footprint) = Footprint::from_packet(input.packet) else {
                        return false;
                    };
                    *node = Some(Node {
                        packet: input.packet.clone(),
                        root,
                        eye,
                        footprint,
                        bands: *input.distance_bands,
                        source: Partition::Idle,
                        installed: None,
                        demand: Demand::default(),
                    });
                }
                let Some(state) = node.as_mut() else {
                    return false;
                };
                if state
                    .partition()
                    .is_some_and(|p| !p.is_current(&stream, input.request))
                {
                    state.retire(&mut commands);
                    state.source = Partition::Idle;
                }
                let applied = state
                    .installed
                    .as_ref()
                    .map_or(Coverage::Source, |p| Coverage::load(&p.applied));
                let Some(demand) = state.footprint.demand(
                    transform.translation.to_array(),
                    &state.bands,
                    input.request,
                    applied,
                ) else {
                    return false;
                };
                state.demand = demand;
                if demand.prefetch {
                    state.update_partition(&stream, &input);
                } else if applied == Coverage::Source {
                    state.retire(&mut commands);
                }
                true
            })
        })
        .unwrap_or_default();
    if !current {
        if let Some(mut state) = node.take() {
            state.retire(&mut commands);
        }
        return;
    }
    let Some(state) = node.as_mut() else { return };
    if let Some(installed) = &state.installed {
        if installed
            .bindings
            .iter()
            .zip(state.packet.buckets())
            .any(|(binding, bucket)| {
                geometry.handle(&bucket.mesh.id, bucket.mesh_lod) != Some(binding.mesh.id())
            })
        {
            state.retire(&mut commands);
        }
        return;
    }
    if !state.demand.prefetch {
        return;
    }
    let Partition::Ready { entities, .. } = &state.source else {
        return;
    };
    let layers = stream.layers(&pilot.space);
    if let Some(installed) = install_aliases(
        state,
        *serial,
        &layers,
        entities,
        &mut stream,
        &index,
        &geometry,
        &textures,
        &mut materials,
        &device,
        &mut commands,
        *trace_frames,
    ) {
        *serial = serial.checked_add(1).unwrap_or(NonZeroU64::MIN);
        state.installed = Some(Arc::new(installed));
    }
}

struct AliasBinding {
    mesh: Handle<Mesh>,
    mesh_slot: usize,
    material: Handle<StandardMaterial>,
    texture_slot: Option<usize>,
}

impl AliasBinding {
    fn image(
        &self,
        bucket: &NodePacketBucket,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> Option<Option<(AssetId<Image>, TextureId)>> {
        if geometry.handle(&bucket.mesh.id, bucket.mesh_lod)? != self.mesh.id()
            || geometry.shadow_mesh_bytes_tainted(self.mesh_slot)
        {
            return None;
        }
        let material = materials.get(&self.material)?;
        let expected_alpha = match bucket.alpha {
            BaseAlpha::Opaque {} => AlphaMode::Opaque,
            BaseAlpha::Mask { cutoff } => AlphaMode::Mask(cutoff),
            BaseAlpha::Blend { .. } => return None,
        };
        if material.alpha_mode != expected_alpha {
            return None;
        }
        let image = material.base_color_texture.as_ref().map(Handle::id);
        let Some(slot) = self.texture_slot else {
            return image.is_none().then_some(None);
        };
        let (id, gpu, _) = textures.confirmed_tail(slot)?;
        (image == Some(id) && !textures.shadow_tail_bytes_tainted(slot)).then_some(Some((id, gpu)))
    }
}

struct Installed {
    id: NonZeroU64,
    packet: StaticMeshPrimaryPacket,
    source_entities: Box<[Entity]>,
    aliases: Box<[Entity]>,
    storage: Box<[Entity]>,
    bindings: Box<[AliasBinding]>,
    applied: AtomicU8,
    _model_reservation: Arc<()>,
}

impl Installed {
    fn retire(&self, eye: Entity, commands: &mut Commands) {
        if let Ok(mut eye) = commands.get_entity(eye) {
            eye.remove::<(
                StaticMeshPrimaryPacket,
                CpuVisibilitySelection,
                CpuVisibilitySelectionStats,
            )>();
        }
        for &entity in &self.source_entities {
            if let Ok(mut source) = commands.get_entity(entity) {
                source.remove::<ManagedVisibilityCandidate>();
            }
        }
        despawn_aliases(commands, &self.aliases, &self.storage);
    }
}

fn despawn_aliases(commands: &mut Commands, aliases: &[Entity], storage: &[Entity]) {
    for &entity in aliases.iter().chain(storage) {
        if let Ok(mut candidate) = commands.get_entity(entity) {
            candidate.despawn();
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "forest aliases borrow ordinary room and asset bindings"
)]
fn install_aliases(
    state: &Node,
    id: NonZeroU64,
    layers: &RenderLayers,
    sources: &[Entity],
    stream: &mut Stream,
    index: &SceneIndex,
    geometry: &MeshStream,
    textures: &TextureStream,
    materials: &mut Assets<StandardMaterial>,
    device: &RenderDevice,
    commands: &mut Commands,
    trace_frames: bool,
) -> Option<Installed> {
    let capacity = StaticMeshInstances::capacity(device);
    let bytes = u64::try_from(state.packet.poses().len())
        .ok()?
        .checked_mul(StaticMeshInstances::instance_stride())?;
    let mut bindings = Vec::with_capacity(state.packet.buckets().len());
    for bucket in state.packet.buckets() {
        if bucket.parent.rows.len() > capacity as usize || bucket.parent.bounds.is_none() {
            return None;
        }
        let texture_slot = match &bucket.texture {
            Some((texture, _)) => Some(*index.2.textures.get(&texture.id)?),
            None => None,
        };
        let binding = AliasBinding {
            mesh: geometry
                .confirmed_asset(&bucket.mesh.id, bucket.mesh_lod)?
                .clone(),
            mesh_slot: *index.2.meshes.get(&bucket.mesh.id)?,
            material: stream.forest_material(bucket.color, bucket.alpha, texture_slot, materials),
            texture_slot,
        };
        binding.image(bucket, geometry, textures, materials)?;
        bindings.push(binding);
    }
    let reservation = stream.reserve_forest_model_bytes(bytes)?;
    let mut prepared = Vec::with_capacity(bindings.len());
    for bucket in state.packet.buckets() {
        let bounds = bucket.parent.bounds?;
        let base = bucket.parent.rows.start;
        let poses = state
            .packet
            .poses()
            .get(base as usize..bucket.parent.rows.end as usize)?;
        let instances = StaticMeshInstances::new(
            poses
                .iter()
                .map(|&pose| transform(pose).compute_affine())
                .collect(),
        )?;
        let children = bucket
            .children
            .each_ref()
            .map(|child| child.rows.start - base..child.rows.end - base);
        prepared.push((bounds, instances, children, poses.len() as u32));
    }
    let mut storage_entities = Vec::with_capacity(bindings.len());
    let mut aliases = Vec::with_capacity(bindings.len());
    for ((bounds, instances, children, count), binding) in prepared.into_iter().zip(&bindings) {
        let storage = commands.spawn_empty().id();
        storage_entities.push(storage);
        let Some(selection) = StaticMeshInstanceRange::new(
            storage,
            state.eye,
            &instances,
            binding.mesh.id(),
            binding.material.id(),
            0..count,
        )
        .and_then(|range| range.with_children(children)) else {
            despawn_aliases(commands, &aliases, &storage_entities);
            return None;
        };
        commands.entity(storage).insert((
            ChildOf(state.root),
            Transform::IDENTITY,
            Visibility::Hidden,
            RenderLayers::none(),
            Mesh3d(binding.mesh.clone()),
            MeshMaterial3d(binding.material.clone()),
            instances,
            NotShadowCaster,
        ));
        aliases.push(
            commands
                .spawn((
                    ChildOf(state.root),
                    Transform::IDENTITY,
                    Visibility::Visible,
                    layers.clone(),
                    Aabb::from_min_max(Vec3::from_array(bounds.min), Vec3::from_array(bounds.max)),
                    Mesh3d(binding.mesh.clone()),
                    MeshMaterial3d(binding.material.clone()),
                    ListedVisibilityCandidate,
                    selection,
                ))
                .id(),
        );
    }
    let Some(packet) = StaticMeshPrimaryPacket::new(
        id,
        sources.iter().copied().map(Into::into),
        aliases.iter().copied().map(Into::into),
    ) else {
        despawn_aliases(commands, &aliases, &storage_entities);
        return None;
    };
    for &entity in sources {
        commands.entity(entity).insert(ManagedVisibilityCandidate);
    }
    let mut eye = commands.entity(state.eye);
    eye.insert((packet.clone(), packet.overlap_selection()));
    if trace_frames {
        eye.insert(CpuVisibilitySelectionStats::default());
    }
    info!(
        parent = ?state.packet.parent().xz(),
        request = ?state.packet.request(),
        source_draws = sources.len(),
        aliases = aliases.len(),
        model_bytes = bytes,
        "forest main packet staged"
    );
    Some(Installed {
        id,
        packet,
        source_entities: sources.into(),
        aliases: aliases.into_boxed_slice(),
        storage: storage_entities.into_boxed_slice(),
        bindings: bindings.into_boxed_slice(),
        applied: AtomicU8::new(Coverage::Source as u8),
        _model_reservation: reservation,
    })
}

#[derive(Resource, Default)]
struct RenderFrame {
    target: Option<RenderTargetPacket>,
    assets_ready: bool,
    images: Vec<(AssetId<Image>, TextureId)>,
    sources: Vec<ForestSourceDraw>,
    selection: Option<Coverage>,
    wanted: Option<Coverage>,
    source_readiness: Option<(usize, usize)>,
    trace_frames: bool,
}

struct RenderTargetPacket {
    installed: Arc<Installed>,
    packet: Arc<NodePacket>,
    application_frame: u32,
    camera: Entity,
    eye: Entity,
    visits: Option<CpuVisibilitySelectionStats>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "late application checks the current source and bound assets"
)]
fn extract(
    mut frame: ResMut<RenderFrame>,
    owner: Extract<Res<ForestView>>,
    startup: Extract<Res<ForestStartup>>,
    stream: Extract<Res<Stream>>,
    cameras: Extract<Query<(RenderEntity, Option<&CpuVisibilitySelectionStats>), With<MainEye>>>,
    app_frame: Extract<Res<FrameCount>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
) {
    frame.target = None;
    frame.assets_ready = false;
    frame.selection = None;
    frame.wanted = None;
    frame.source_readiness = None;
    frame.images.clear();
    frame.sources.clear();
    frame.trace_frames = owner.trace_frames;

    let Some(node) = &owner.node else { return };
    let (Some(installed), Some(partition)) = (&node.installed, node.partition()) else {
        return;
    };
    let current = startup.with_current_main_packet(&stream, |input| {
        Arc::ptr_eq(input.packet, &node.packet) && partition.is_current(&stream, input.request)
    });
    let Ok((eye, visits)) = cameras.get(node.eye) else {
        return;
    };
    if current != Some(true) {
        return;
    }
    if node.demand.coverage == Coverage::Source
        && Coverage::load(&installed.applied) != Coverage::Source
        && let Some(sources) = partition.replaced_draws(&stream, node.packet.request())
    {
        frame.sources.extend(sources);
    }
    frame.assets_ready =
        installed
            .bindings
            .iter()
            .zip(node.packet.buckets())
            .all(|(binding, bucket)| {
                let Some(image) = binding.image(bucket, &geometry, &textures, &materials) else {
                    return false;
                };
                frame.images.extend(image);
                true
            });
    frame.target = Some(RenderTargetPacket {
        installed: installed.clone(),
        packet: node.packet.clone(),
        application_frame: app_frame.0,
        camera: node.eye,
        eye,
        visits: visits.copied(),
    });
    frame.wanted = Some(node.demand.coverage);
}

fn publish(
    mut frame: ResMut<RenderFrame>,
    mut rows: ResMut<StaticMeshInstanceBuffers>,
    images: Res<RenderAssets<GpuImage>>,
    phases: StaticMeshPacketPhases,
    view: DeferredReadiness,
    pipelines: Res<PipelineCache>,
) {
    let (Some(target), Some(wanted)) = (&frame.target, frame.wanted) else {
        return;
    };
    let packet = &target.installed.packet;
    let previous = Coverage::load(&target.installed.applied);
    let aliases_ready = frame.assets_ready
        && view.view_ready(target.camera, &pipelines) == Ok(true)
        && frame.images.iter().all(|&(id, gpu)| {
            images
                .get(id)
                .is_some_and(|image| image.texture.id() == gpu)
        });
    let source_readiness = if wanted == Coverage::Source && previous != Coverage::Source {
        phases.source_ready(
            target.eye,
            packet,
            &rows,
            frame
                .sources
                .iter()
                .map(|draw| (draw.entity.into(), draw.mesh, draw.material, draw.instances)),
        )
    } else {
        None
    };
    let selected = if aliases_ready
        && let Some(frontier) = wanted.frontier()
        && rows.commit_primary_ranges(target.eye, packet, frontier, &phases)
    {
        wanted
    } else if aliases_ready
        && wanted != previous
        && source_readiness.is_none()
        && let Some(frontier) = previous.frontier()
        && rows.commit_primary_ranges(target.eye, packet, frontier, &phases)
    {
        previous
    } else {
        Coverage::Source
    };
    frame.selection = Some(selected);
    frame.source_readiness = source_readiness;
}

fn observe(
    frame: Res<RenderFrame>,
    rows: Res<StaticMeshInstanceBuffers>,
    views: Query<&ExtractedView>,
) {
    let (Some(target), Some(wanted), Some(applied)) =
        (&frame.target, frame.wanted, frame.selection)
    else {
        return;
    };
    let previous = Coverage::load(&target.installed.applied);
    target
        .installed
        .applied
        .store(applied as u8, Ordering::Release);
    if previous != applied {
        info!(
            parent = ?target.packet.parent().xz(),
            request = ?target.packet.request(),
            app_frame = target.application_frame,
            ?previous,
            ?applied,
            "forest main coverage committed"
        );
    }
    if !frame.trace_frames {
        return;
    }
    let source = rows.primary_source_receipt(target.eye, &target.installed.packet);
    let mut alias_instances = [0u64; 6];
    let mut alias_draws = [0u64; 6];
    let mut alias_indices = [0u64; 6];
    let mut instance_totals_exact = true;
    let alias = target
        .installed
        .aliases
        .iter()
        .zip(target.packet.buckets())
        .filter_map(|(&entity, bucket)| {
            let receipt = rows.partition_receipt(entity.into(), target.eye)?;
            for phase in 0..6 {
                let mask = receipt.masks[phase];
                instance_totals_exact &= mask.count_ones() == receipt.draws[phase];
                alias_instances[phase] += if mask & (1 << 4) != 0 {
                    bucket.parent.rows.len() as u64
                } else {
                    bucket
                        .children
                        .iter()
                        .enumerate()
                        .filter(|(child, _)| mask & (1 << child) != 0)
                        .map(|(_, span)| span.rows.len() as u64)
                        .sum::<u64>()
                };
                alias_draws[phase] += u64::from(receipt.draws[phase]);
                alias_indices[phase] += receipt.index_references[phase];
            }
            Some((entity, receipt))
        })
        .collect::<Vec<_>>();
    let eye_position = views
        .get(target.eye)
        .ok()
        .map(|view| view.world_from_view.translation());
    info!(
        parent = ?target.packet.parent().xz(),
        request = ?target.packet.request(),
        packet = %target.installed.id,
        app_frame = target.application_frame,
        camera = target.camera.to_bits(),
        eye = target.eye.to_bits(),
        ?eye_position,
        ?wanted,
        ?applied,
        visits = ?target.visits,
        source_readiness = ?frame.source_readiness,
        ?source,
        ?alias_draws,
        alias_instances = ?instance_totals_exact.then_some(alias_instances),
        ?alias_indices,
        alias = ?alias,
        "forest main physical frame"
    );
}
