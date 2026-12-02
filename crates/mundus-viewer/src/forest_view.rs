//! One normal player-eye forest frontier backed by the current packed placement source.

pub(crate) mod frontier;
mod reflection;
pub(crate) use reflection::SparseMirrorWitness;
pub(crate) mod runtime;
pub(crate) mod shadow;
mod sparse;
mod upper;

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
    math::Affine3A,
    pbr::{
        PrepareStaticMeshInstances, RequestStaticMeshPrimary, StaticMeshInstanceBuffers,
        StaticMeshInstanceRange, StaticMeshInstances, StaticMeshPacketPhases,
        StaticMeshRowTags,
        StaticMeshPrimaryIntent, StaticMeshPrimaryPacket, StaticMeshPrimarySteady,
        StaticMeshRangeFrontier, install_static_mesh_primary_steady,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        render_asset::RenderAssets,
        render_resource::{PipelineCache, TextureId},
        renderer::{RenderDevice, RenderQueue},
        sync_world::RenderEntity,
        texture::GpuImage,
        view::{ExtractedView, NoIndirectDrawing},
    },
    window::WindowRef,
};
use mundus_world::{
    BaseAlpha, Bounds,
    hlod::{
        HlodLevel, HlodNode, HlodRequest,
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
    geometry::{MeshStream, forest::ForestMeshKey},
    render::MainEye,
    stream::{
        DeferredReadiness, Stream,
        forest_source::{
            ForestSourceCoverage, ForestSourceDraw, ForestSourceInput, ForestSourcePartition,
            ForestSourcePartitionBuild, ForestSourceStep,
        },
        material_textures::MaterialTextures,
    },
    texture::TextureStream,
    transform,
};

/// Convert the cooker-local coordinates once for the position-only shadow pipeline.
pub(crate) fn canopy_world_bytes(
    geometry: mundus_world::hlod::forest_canopy::ForestCanopyMeshData,
    mesh: &mundus_world::hlod::forest_canopy::ForestCanopyMesh,
) -> Result<Arc<[u8]>, mundus_world::WorldError> {
    let mut data = Vec::with_capacity(mesh.body.len as usize);
    for position in geometry.positions {
        for (offset, origin) in position.into_iter().zip(mesh.origin) {
            let position = offset + origin;
            if !position.is_finite() {
                return Err(mundus_world::WorldError::Invalid(
                    "regional canopy world position is out of range".into(),
                ));
            }
            data.extend_from_slice(&position.to_le_bytes());
        }
    }
    for index in geometry.indices {
        data.extend_from_slice(&index.to_le_bytes());
    }
    Ok(data.into())
}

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
        Some(Self {
            parent: (
                packet.parent(),
                packet
                    .buckets()
                    .iter()
                    .filter_map(|b| b.parent.bounds)
                    .reduce(Bounds::union)?,
            ),
            leaves: std::array::from_fn(|i| {
                (
                    packet.children()[i].node,
                    packet
                        .buckets()
                        .iter()
                        .filter_map(|b| b.children[i].bounds)
                        .reduce(Bounds::union),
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
            prefetch: coverage != Coverage::Source || warm_children,
            parent_prefetch: coverage == Coverage::Parent
                || selection.prefetch == Some(HlodCoverage::Proxy),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Demand {
    coverage: Coverage,
    prefetch: bool,
    parent_prefetch: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ParentBinding {
    key: Option<ForestMeshKey>,
    indices: u32,
}

fn parent_bindings(packet: &NodePacket, geometry: &MeshStream) -> Option<Box<[ParentBinding]>> {
    let mut bindings = vec![None; packet.buckets().len()];
    for base in packet.bases() {
        let bucket = packet.buckets().get(base.bucket as usize)?;
        let (key, variant) = geometry.forest_geometry_variant(&base.id, HlodLevel::Cell256)?;
        let indices = variant
            .asset
            .mesh
            .lods
            .get(variant.level.variant_lod)?
            .indices;
        let source_indices = bucket.mesh.lods.get(bucket.mesh_lod)?.indices;
        if !variant.asset.matches_bucket(bucket)
            || variant.level.authored_lod != 3
            || indices == 0
            || indices > source_indices
        {
            return None;
        }
        let selected = ParentBinding {
            key: (indices < source_indices).then_some(key),
            indices,
        };
        let slot = &mut bindings[base.bucket as usize];
        if slot.is_some_and(|binding| binding != selected) {
            return None;
        }
        *slot = Some(selected);
    }
    bindings.into_iter().collect()
}

enum Partition {
    Idle,
    Building(ForestSourcePartitionBuild),
    Ready {
        proof: Arc<ForestSourcePartition>,
        entities: Box<[Entity]>,
    },
    Blocked,
}

struct Node {
    id: NonZeroU64,
    packet: Arc<NodePacket>,
    root: Entity,
    eye: Entity,
    footprint: Footprint,
    bands: HlodDistanceBands,
    source: Partition,
    installed: Option<Arc<Installed>>,
    applied: Arc<AtomicU8>,
    children: Option<Arc<AliasSet>>,
    parent: Option<Arc<AliasSet>>,
    parent_bindings: Option<Box<[ParentBinding]>>,
    distinct_parent: bool,
    parent_demanded: bool,
    model_poses: Option<Box<[Arc<[Affine3A]>]>>,
    demand: Demand,
    reflection: reflection::View,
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
                            self.source = Partition::Ready {
                                proof: Arc::new(proof),
                                entities,
                            };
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
        self.reflection.withdraw(commands);
        if let Some(installed) = self.installed.take() {
            installed.withdraw(self.eye, commands);
        }
        retire_set(&mut self.children, commands);
        retire_set(&mut self.parent, commands);
        self.applied
            .store(Coverage::Source as u8, Ordering::Release);
    }

    fn request_parent(&mut self, wanted: bool, geometry: &mut MeshStream) {
        if self.parent_demanded == wanted {
            return;
        }
        let bindings = self
            .parent_bindings
            .as_deref()
            .filter(|_| wanted)
            .unwrap_or_default();
        match geometry.set_forest_geometry_demand(bindings.iter().filter_map(|binding| binding.key))
        {
            Ok(()) => self.parent_demanded = wanted,
            Err(error) => warn!(?error, "forest parent geometry demand unavailable"),
        }
    }

    fn prepare_poses(&mut self) {
        if self.model_poses.is_some() {
            return;
        }
        self.model_poses = self
            .packet
            .buckets()
            .iter()
            .map(|bucket| {
                let rows = &bucket.parent.rows;
                let poses = self
                    .packet
                    .poses()
                    .get(rows.start as usize..rows.end as usize)?;
                Some(
                    poses
                        .iter()
                        .map(|&pose| transform(pose).compute_affine())
                        .collect(),
                )
            })
            .collect();
    }

    fn sync_membership(&mut self, commands: &mut Commands, trace_frames: bool) {
        fn same_set(a: Option<&Arc<AliasSet>>, b: Option<&Arc<AliasSet>>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        }
        if self.installed.as_ref().is_some_and(|current| {
            same_set(current.children.as_ref(), self.children.as_ref())
                && same_set(current.parent.as_ref(), self.parent.as_ref())
        }) {
            return;
        }
        if self.children.is_none() && self.parent.is_none() {
            self.retire(commands);
            return;
        }
        let Partition::Ready { entities, .. } = &self.source else {
            self.retire(commands);
            return;
        };
        let sources = entities.iter().copied().map(Into::into);
        let children = self
            .children
            .iter()
            .flat_map(|set| set.aliases.iter())
            .copied()
            .map(Into::into);
        let packet = if self.distinct_parent {
            let parent = self
                .parent
                .iter()
                .flat_map(|set| set.aliases.iter())
                .copied()
                .map(Into::into);
            StaticMeshPrimaryPacket::with_tier_aliases(self.id, sources, children, parent)
        } else {
            StaticMeshPrimaryPacket::new(self.id, sources, children)
        };
        let Some(mut packet) = packet else {
            self.retire(commands);
            return;
        };
        let continued = self
            .installed
            .as_ref()
            .is_some_and(|old| packet.continue_with_added_tier(&old.packet));
        if self.installed.is_none() {
            for &entity in entities.iter() {
                commands.entity(entity).insert(ManagedVisibilityCandidate);
            }
            if trace_frames {
                commands
                    .entity(self.eye)
                    .insert(CpuVisibilitySelectionStats::default());
            }
        }
        commands
            .entity(self.eye)
            .insert((packet.clone(), packet.overlap_selection()));
        let sets = self.children.iter().chain(&self.parent);
        let aliases = sets.clone().map(|set| set.aliases.len()).sum::<usize>();
        let bytes = sets.map(|set| set.model_bytes).sum::<u64>();
        info!(
            parent = ?self.packet.parent().xz(),
            request = ?self.packet.request(),
            source_draws = entities.len(),
            aliases,
            model_bytes = bytes,
            parent_indices = ?self.parent.as_ref().map(|set| set.index_references),
            "forest main packet staged"
        );
        if !continued && let Some(old) = &self.installed {
            old.packet.withdraw_steady();
        }
        self.installed = Some(Arc::new(Installed {
            id: self.id,
            packet,
            source_entities: entities.clone(),
            children: self.children.clone(),
            parent: self.parent.clone(),
            distinct_parent: self.distinct_parent,
            applied: self.applied.clone(),
        }));
    }
}

#[derive(Resource)]
struct ForestView {
    node: Option<Node>,
    serial: NonZeroU64,
    trace_frames: bool,
    steady_deferred: bool,
}

pub(crate) fn install(app: &mut App, steady_deferred: bool) {
    if upper::draw_requested() {
        upper::install_evidence(app);
        return;
    }
    let use_reflection = app
        .world()
        .get_resource::<crate::config::ExteriorView>()
        .and_then(|exterior| exterior.water)
        .is_some_and(|water| water.planar_forest_hlod && water.compact_planar.is_none());
    let lease = (steady_deferred || use_reflection) && install_static_mesh_primary_steady(app);
    if (steady_deferred || use_reflection) && !lease {
        warn!("forest deferred lease unavailable, using overlap");
    }
    if steady_deferred && lease {
        app.add_systems(
            PostUpdate,
            issue_steady_intent.in_set(RequestStaticMeshPrimary),
        );
    }
    if lease {
        sparse::install(app, steady_deferred, use_reflection);
    }
    app.insert_resource(ForestView {
        node: None,
        serial: NonZeroU64::MIN,
        trace_frames: std::env::var("MUNDUS_FOREST_MAIN_RECEIPTS").as_deref() == Ok("1"),
        steady_deferred: steady_deferred && lease,
    });
    let update = update.after(crate::geometry::update);
    if use_reflection {
        app.add_systems(
            Update,
            update.after(crate::render::water::PreparePlanarCamera),
        );
        reflection::install(app, lease);
    } else {
        app.add_systems(Update, update);
    }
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
    upper::install_evidence(app);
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
    mut geometry: ResMut<MeshStream>,
    mirror: Option<Res<crate::render::water::Mirror>>,
    textures: Res<TextureStream>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    device: Res<RenderDevice>,
    mut commands: Commands,
) {
    let ForestView {
        node,
        serial,
        trace_frames,
        ..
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
                    old.request_parent(false, &mut geometry);
                }
                if node.is_none() {
                    let Some(footprint) = Footprint::from_packet(input.packet) else {
                        return false;
                    };
                    let far = input.distinct_parent.then(|| parent_bindings(input.packet, &geometry)).flatten();
                    if input.distinct_parent && far.is_none() {
                        warn!(parent = ?input.packet.parent().xz(), "forest parent has no complete current LOD3 binding");
                    }
                    *node = Some(Node {
                        id: *serial,
                        packet: input.packet.clone(),
                        root,
                        eye,
                        footprint,
                        bands: *input.distance_bands,
                        source: Partition::Idle,
                        installed: None,
                        applied: Arc::new(AtomicU8::new(Coverage::Source as u8)),
                        children: None,
                        parent: None,
                        parent_bindings: far,
                        distinct_parent: input.distinct_parent,
                        parent_demanded: false,
                        model_poses: None,
                        demand: Demand::default(),
                        reflection: default(),
                    });
                    *serial = serial.checked_add(1).unwrap_or(NonZeroU64::MIN);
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
                let applied = Coverage::load(&state.applied);
                let Some(demand) = state.footprint.demand(
                    transform.translation.to_array(),
                    &state.bands,
                    input.request,
                    applied,
                ) else {
                    return false;
                };
                state.demand = demand;
                state.reflection.update_request(
                    mirror.as_deref().and_then(crate::render::water::Mirror::forest_capture),
                    state.root,
                    state.eye,
                    &state.footprint,
                    &state.bands,
                    state.packet.request(),
                );
                if demand.prefetch || demand.parent_prefetch || state.reflection.requested() {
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
            state.request_parent(false, &mut geometry);
        }
        return;
    }
    let Some(state) = node.as_mut() else { return };
    let applied = Coverage::load(&state.applied);
    let keep_parent = state.parent_bindings.is_some()
        && !matches!(state.source, Partition::Blocked)
        && (state.demand.parent_prefetch
            || applied == Coverage::Parent
            || state.reflection.wants_parent());
    state.request_parent(keep_parent, &mut geometry);
    if !keep_parent
        || state
            .parent
            .as_ref()
            .is_some_and(|set| !set.meshes_current(&state.packet, &geometry))
    {
        retire_set(&mut state.parent, &mut commands);
    }
    if state
        .children
        .as_ref()
        .is_some_and(|set| !set.meshes_current(&state.packet, &geometry))
    {
        retire_set(&mut state.children, &mut commands);
    }
    if state.partition().is_none()
        || (!state.demand.prefetch
            && !state.demand.parent_prefetch
            && !state.reflection.requested())
    {
        state.sync_membership(&mut commands, *trace_frames);
        state.reflection.sync(
            state.installed.as_ref(),
            &state.packet,
            state.root,
            &stream.layers(&pilot.space),
            &mut commands,
        );
        return;
    }
    let layers = stream.layers(&pilot.space);
    state.prepare_poses();
    if state.children.is_none()
        && let Some(aliases) = install_aliases(
            state,
            &layers,
            None,
            &mut stream,
            &index,
            &geometry,
            &textures,
            &mut materials,
            &device,
            &mut commands,
        )
    {
        state.children = Some(Arc::new(aliases));
    }
    if keep_parent
        && state.parent.is_none()
        && let Some(keys) = state.parent_bindings.as_deref()
        && let Some(aliases) = install_aliases(
            state,
            &layers,
            Some(keys),
            &mut stream,
            &index,
            &geometry,
            &textures,
            &mut materials,
            &device,
            &mut commands,
        )
    {
        state.parent = Some(Arc::new(aliases));
    }
    state.sync_membership(&mut commands, *trace_frames);
    state.reflection.sync(
        state.installed.as_ref(),
        &state.packet,
        state.root,
        &layers,
        &mut commands,
    );
}

#[derive(Clone, Copy)]
enum AliasMesh {
    Ordinary { slot: usize },
    Far(ForestMeshKey),
}

struct AliasBinding {
    mesh: Handle<Mesh>,
    authority: AliasMesh,
    material: Handle<StandardMaterial>,
    texture_slot: Option<usize>,
}

impl AliasBinding {
    fn mesh_is_current(&self, bucket: &NodePacketBucket, geometry: &MeshStream) -> bool {
        let candidate = match self.authority {
            AliasMesh::Ordinary { slot } if !geometry.shadow_mesh_bytes_tainted(slot) => {
                geometry.confirmed_asset(&bucket.mesh.id, bucket.mesh_lod)
            }
            AliasMesh::Far(key) => geometry.confirmed_forest_geometry(key),
            _ => None,
        };
        candidate.is_some_and(|mesh| mesh.id() == self.mesh.id())
    }

    fn image(
        &self,
        bucket: &NodePacketBucket,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> Option<Option<(AssetId<Image>, TextureId)>> {
        if !self.mesh_is_current(bucket, geometry) {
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
    children: Option<Arc<AliasSet>>,
    parent: Option<Arc<AliasSet>>,
    distinct_parent: bool,
    applied: Arc<AtomicU8>,
}

impl Installed {
    fn slot(&self, coverage: Coverage) -> Option<usize> {
        match coverage {
            Coverage::Source => None,
            Coverage::Children => Some(0),
            Coverage::Parent => Some(usize::from(self.distinct_parent)),
        }
    }

    fn tiers(&self) -> [Option<&AliasSet>; 2] {
        [self.children.as_deref(), self.parent.as_deref()]
    }

    fn withdraw(&self, eye: Entity, commands: &mut Commands) {
        self.packet.withdraw_steady();
        if let Ok(mut eye) = commands.get_entity(eye) {
            eye.remove::<(
                StaticMeshPrimaryPacket,
                StaticMeshPrimaryIntent,
                CpuVisibilitySelection,
                CpuVisibilitySelectionStats,
            )>();
        }
        for &entity in &self.source_entities {
            if let Ok(mut source) = commands.get_entity(entity) {
                source.remove::<ManagedVisibilityCandidate>();
            }
        }
    }
}

struct AliasSet {
    aliases: Box<[Entity]>,
    storage: Box<[Entity]>,
    bindings: Box<[AliasBinding]>,
    ranges: Box<[StaticMeshInstanceRange]>,
    model_bytes: u64,
    index_references: u64,
    authored_lod: usize,
    _pick_tags: Option<crate::memory::Lease>,
}

impl AliasSet {
    fn meshes_current(&self, packet: &NodePacket, geometry: &MeshStream) -> bool {
        self.bindings
            .iter()
            .zip(packet.buckets())
            .all(|(binding, bucket)| binding.mesh_is_current(bucket, geometry))
    }
}

fn retire_set(set: &mut Option<Arc<AliasSet>>, commands: &mut Commands) {
    if let Some(set) = set.take() {
        despawn_aliases(commands, &set.aliases, &set.storage);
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
    layers: &RenderLayers,
    far: Option<&[ParentBinding]>,
    stream: &mut Stream,
    index: &SceneIndex,
    geometry: &MeshStream,
    textures: &TextureStream,
    materials: &mut Assets<StandardMaterial>,
    device: &RenderDevice,
    commands: &mut Commands,
) -> Option<AliasSet> {
    let capacity = StaticMeshInstances::capacity(device);
    let bytes = u64::try_from(state.packet.poses().len())
        .ok()?
        .checked_mul(StaticMeshInstances::instance_stride())?;
    let mut bindings = Vec::with_capacity(state.packet.buckets().len());
    let mut index_references = 0u64;
    let model_poses = state.model_poses.as_deref()?;
    for (i, bucket) in state.packet.buckets().iter().enumerate() {
        if bucket.parent.rows.len() > capacity as usize || bucket.parent.bounds.is_none() {
            return None;
        }
        let material_textures = MaterialTextures::for_bucket(bucket, &index.2)?;
        let texture_slot = material_textures.base_color();
        let far = match far {
            Some(bindings) => {
                let binding = bindings.get(i)?;
                binding.key.map(|key| (key, binding.indices))
            }
            None => None,
        };
        let (mesh, authority, indices) = if let Some((key, indices)) = far {
            (
                geometry.confirmed_forest_geometry(key)?,
                AliasMesh::Far(key),
                indices,
            )
        } else {
            (
                geometry.confirmed_asset(&bucket.mesh.id, bucket.mesh_lod)?,
                AliasMesh::Ordinary {
                    slot: *index.2.meshes.get(&bucket.mesh.id)?,
                },
                bucket.mesh.lods.get(bucket.mesh_lod)?.indices,
            )
        };
        let binding = AliasBinding {
            mesh: mesh.clone(),
            authority,
            material: stream.forest_material(
                bucket.color,
                bucket.alpha,
                material_textures,
                textures,
                materials,
            ),
            texture_slot,
        };
        binding.image(bucket, geometry, textures, materials)?;
        bindings.push(binding);
        index_references += u64::from(indices) * bucket.parent.rows.len() as u64;
    }
    let mut prepared = Vec::with_capacity(bindings.len());
    let tag_lease = if stream.editor_pick_enabled(state.root) {
        let bytes = u64::try_from(state.packet.poses().len())
            .ok()?
            .checked_mul(size_of::<u32>() as u64)?;
        Some((stream.reserve_forest_host(bytes.checked_mul(2)?)?, bytes))
    } else {
        None
    };
    for (bucket, poses) in state.packet.buckets().iter().zip(model_poses) {
        let bounds = bucket.parent.bounds?;
        let base = bucket.parent.rows.start;
        let count = u32::try_from(poses.len()).ok()?;
        let page = stream.reserve_forest_model_page(count)?;
        let instances = StaticMeshInstances::new(poses.clone())?.with_reserved_page(page)?;
        let row_tags = if tag_lease.is_some() {
            let rows = bucket.parent.rows.start as usize..bucket.parent.rows.end as usize;
            let members = state.packet.members().get(rows)?;
            let tags = stream.editor_pick_tags_for_members(
                state.root,
                members.iter().map(|member| member.id.as_str()),
            )?;
            Some(StaticMeshRowTags::new(&instances, tags)?)
        } else {
            None
        };
        let children = bucket
            .children
            .each_ref()
            .map(|child| child.rows.start - base..child.rows.end - base);
        prepared.push((bounds, instances, row_tags, children, count));
    }
    let mut storage_entities = Vec::with_capacity(bindings.len());
    let mut aliases = Vec::with_capacity(bindings.len());
    let mut ranges = Vec::with_capacity(bindings.len());
    for ((bounds, instances, row_tags, children, count), binding) in prepared.into_iter().zip(&bindings) {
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
        ranges.push(selection.for_eye(state.eye));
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
        if let Some(row_tags) = row_tags {
            commands.entity(storage).insert(row_tags);
        }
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
    let tag_lease = tag_lease.map(|(mut lease, bytes)| {
        lease.confirm_upload(bytes, 0);
        lease
    });
    Some(AliasSet {
        aliases: aliases.into_boxed_slice(),
        storage: storage_entities.into_boxed_slice(),
        bindings: bindings.into_boxed_slice(),
        ranges: ranges.into_boxed_slice(),
        model_bytes: bytes,
        index_references,
        authored_lod: if far.is_some() {
            3
        } else {
            state.packet.buckets().first()?.mesh_lod
        },
        _pick_tags: tag_lease,
    })
}

/// A request lives for exactly this Update frame. On withdrawal the ordinary
/// culler re-admits the original roster before render extraction.
fn issue_steady_intent(
    owner: Res<ForestView>,
    startup: Res<ForestStartup>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    frame: Res<FrameCount>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
    mut commands: Commands,
) {
    let Some(node) = &owner.node else { return };
    let (Some(installed), Some(partition), Some(wanted)) = (
        &node.installed,
        node.partition(),
        node.demand.coverage.frontier(),
    ) else {
        return;
    };
    if startup.with_current_main_packet(&stream, |input| {
        input.space == pilot.space
            && Arc::ptr_eq(input.packet, &node.packet)
            && partition.is_current(&stream, input.request)
    }) != Some(true)
    {
        return;
    }
    // A cold incoming tier must not invalidate a still-current outgoing tier.
    let previous = Coverage::load(&installed.applied);
    let outgoing = if previous == Coverage::Source {
        node.demand.coverage
    } else {
        previous
    };
    let assets_ready = |coverage| {
        installed
            .slot(coverage)
            .and_then(|slot| installed.tiers()[slot])
            .is_some_and(|set| {
                set.bindings
                    .iter()
                    .zip(node.packet.buckets())
                    .all(|(binding, bucket)| {
                        binding
                            .image(bucket, &geometry, &textures, &materials)
                            .is_some()
                    })
            })
    };
    if !assets_ready(outgoing) {
        return;
    }
    let frontier = if outgoing == node.demand.coverage || assets_ready(node.demand.coverage) {
        wanted
    } else if let Some(active) = outgoing.frontier() {
        active
    } else {
        return;
    };
    commands
        .entity(node.eye)
        .insert(StaticMeshPrimaryIntent::new(
            &installed.packet,
            frame.0,
            frontier,
        ));
}

#[derive(Resource, Default)]
struct RenderFrame {
    target: Option<RenderTargetPacket>,
    last_published: Option<Arc<Installed>>,
    tiers: [RenderTier; 2],
    sources: Vec<ForestSourceDraw>,
    selection: Option<Coverage>,
    wanted: Option<Coverage>,
    source_readiness: Option<(usize, usize)>,
    trace_frames: bool,
    lighting_ready: bool,
    target_staged: bool,
    steady_deferred: bool,
}

#[derive(Default)]
struct RenderTier {
    assets_ready: bool,
    images: Vec<(AssetId<Image>, TextureId)>,
}

impl RenderTier {
    fn refresh(
        &mut self,
        aliases: &AliasSet,
        packet: &NodePacket,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) {
        self.assets_ready =
            aliases
                .bindings
                .iter()
                .zip(packet.buckets())
                .all(|(binding, bucket)| {
                    let Some(image) = binding.image(bucket, geometry, textures, materials) else {
                        return false;
                    };
                    self.images.extend(image);
                    true
                });
    }

    fn ready(&self, images: &RenderAssets<GpuImage>) -> bool {
        self.assets_ready
            && self.images.iter().all(|&(id, gpu)| {
                images
                    .get(id)
                    .is_some_and(|image| image.texture.id() == gpu)
            })
    }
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
    queue: Res<RenderQueue>,
    steady: Option<Res<StaticMeshPrimarySteady>>,
) {
    frame.lighting_ready = false;
    frame.target_staged = false;
    frame.target = None;
    frame.selection = None;
    frame.wanted = None;
    frame.source_readiness = None;
    for tier in &mut frame.tiers {
        tier.assets_ready = false;
        tier.images.clear();
    }
    frame.sources.clear();
    frame.trace_frames = owner.trace_frames;
    frame.steady_deferred = owner.steady_deferred;

    let current_binding = owner.node.as_ref().and_then(|node| node.installed.as_ref());
    let changed = match (&frame.last_published, current_binding) {
        (Some(old), Some(new)) => !Arc::ptr_eq(old, new),
        (None, None) => false,
        _ => true,
    };
    if changed {
        let old = std::mem::replace(&mut frame.last_published, current_binding.cloned());
        if let Some(old) = old {
            // Retain model charges until the queue has finished with the outgoing bindings.
            queue.on_submitted_work_done(move || drop(old));
        }
    }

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
    for (tier, aliases) in frame.tiers.iter_mut().zip(installed.tiers()) {
        let Some(aliases) = aliases else { continue };
        tier.refresh(aliases, &node.packet, &geometry, &textures, &materials);
    }
    let previous = Coverage::load(&installed.applied);
    let restore = node.demand.coverage == Coverage::Source && previous != Coverage::Source;
    let stage = frame.steady_deferred
        && steady
            .as_deref()
            .is_some_and(|s| !s.is_exclusive(eye, &installed.packet))
        && node.demand.coverage != Coverage::Source
        && [node.demand.coverage, previous, Coverage::Children]
            .into_iter()
            .filter_map(|coverage| installed.slot(coverage))
            .any(|slot| frame.tiers[slot].assets_ready);
    if (restore || stage)
        && let Some(sources) = partition.replaced_draws(&stream, node.packet.request())
    {
        frame.sources.extend(sources);
    }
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
    mut steady: Option<ResMut<StaticMeshPrimarySteady>>,
) {
    let (Some(target), Some(wanted)) = (&frame.target, frame.wanted) else {
        return;
    };
    if !frame.steady_deferred {
        steady = None;
    }
    let packet = &target.installed.packet;
    let previous = Coverage::load(&target.installed.applied);
    let lighting_ready = view.view_ready(target.camera, &pipelines) == Ok(true);
    let geometry_ready = view.geometry_view_ready(target.eye, target.camera);
    let tier_ready = |slot: usize| {
        let tier = &frame.tiers[slot];
        tier.assets_ready
            && tier.images.iter().all(|&(id, gpu)| {
                images
                    .get(id)
                    .is_some_and(|image| image.texture.id() == gpu)
            })
    };
    if let Some(steady) = steady.as_deref_mut()
        && let Some(active) = steady.frontier(target.eye, packet)
    {
        let applied = match active {
            StaticMeshRangeFrontier::Parent => Coverage::Parent,
            StaticMeshRangeFrontier::Children => Coverage::Children,
        };
        let staged = geometry_ready
            && wanted != applied
            && wanted
                .frontier()
                .zip(target.installed.slot(wanted))
                .is_some_and(|(frontier, slot)| {
                    tier_ready(slot)
                        && steady.stage_target(target.eye, packet, frontier, &rows, &phases)
                });
        frame.selection = Some(applied);
        frame.target_staged = staged;
        frame.lighting_ready = lighting_ready;
        return;
    }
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
    let mut selected = Coverage::Source;
    let can_draw = if steady.is_some() {
        geometry_ready
    } else {
        lighting_ready
    };
    let mut staged = false;
    if can_draw && (wanted != Coverage::Source || source_readiness.is_none()) {
        let fallback = if wanted == Coverage::Parent || previous == Coverage::Parent {
            Coverage::Children
        } else {
            Coverage::Source
        };
        let choices = [wanted, previous, fallback];
        for (i, coverage) in choices.into_iter().enumerate() {
            if choices[..i].contains(&coverage) {
                continue;
            }
            let (Some(frontier), Some(slot)) =
                (coverage.frontier(), target.installed.slot(coverage))
            else {
                continue;
            };
            if tier_ready(slot) && rows.commit_primary_ranges(target.eye, packet, frontier, &phases)
            {
                if wanted != Coverage::Source
                    && !frame.sources.is_empty()
                    && let Some(steady) = steady.as_deref_mut()
                {
                    staged = steady.stage(
                        target.eye,
                        packet,
                        &rows,
                        &phases,
                        frame.sources.iter().map(|draw| {
                            (draw.entity.into(), draw.mesh, draw.material, draw.instances)
                        }),
                    );
                }
                selected = coverage;
                break;
            }
        }
    }
    frame.selection = Some(selected);
    frame.source_readiness = source_readiness;
    frame.lighting_ready = lighting_ready;
    frame.target_staged = staged;
}

fn observe(
    frame: Res<RenderFrame>,
    rows: Res<StaticMeshInstanceBuffers>,
    views: Query<&ExtractedView>,
    steady: Option<Res<StaticMeshPrimarySteady>>,
) {
    let steady = steady.filter(|_| frame.steady_deferred);
    let (Some(target), Some(wanted), Some(applied)) =
        (&frame.target, frame.wanted, frame.selection)
    else {
        return;
    };
    let previous = Coverage::load(&target.installed.applied);
    let leased = steady
        .as_deref()
        .filter(|s| s.is_exclusive(target.eye, &target.installed.packet));
    let submitted =
        leased.is_none_or(|s| s.submitted_current(target.eye, &target.installed.packet, &rows));
    if submitted {
        target
            .installed
            .applied
            .store(applied as u8, Ordering::Release);
    }
    if submitted && previous != applied {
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
    let tiers = target.installed.tiers();
    let alias_mesh_lod = target
        .installed
        .slot(applied)
        .and_then(|slot| tiers[slot])
        .map(|set| set.authored_lod);
    let alias = tiers
        .into_iter()
        .flatten()
        .flat_map(|set| set.aliases.iter().zip(target.packet.buckets()))
        .filter_map(|(&entity, bucket)| {
            let receipt = if let Some(lease) = leased {
                lease.receipt(target.eye, entity.into())
            } else {
                rows.partition_receipt(entity.into(), target.eye)
            }?;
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
        exclusive = leased.is_some(),
        submitted,
        source_inputs = frame.sources.len(),
        lighting_ready = frame.lighting_ready,
        target_staged = frame.target_staged,
        steady_reason = ?steady.as_deref().map(|s| s.reason(target.eye)),
        target_reason = ?steady.as_deref().map(|s| s.target_reason(target.eye)),
        steady_work = ?steady.as_deref().map(|s| s.work(target.eye)),
        source_readiness = ?frame.source_readiness,
        ?source,
        ?alias_mesh_lod,
        ?alias_draws,
        alias_instances = ?instance_totals_exact.then_some(alias_instances),
        ?alias_indices,
        alias = ?alias,
        "forest main physical frame"
    );
}
