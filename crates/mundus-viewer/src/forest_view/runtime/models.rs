//! Normal resident geometry allocations shared by all forest eye representatives.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
};

use bevy::{
    camera::{
        primitives::{Aabb, Frustum},
        visibility::RenderLayers,
    },
    prelude::*,
    render::renderer::RenderDevice,
};
use mundus_world::{
    Bounds,
    hlod::{
        HlodLevel, HlodNode,
        node_packet::tier::{NodeTierBinding, NodeTierPlan},
    },
};

use crate::{
    SceneIndex,
    forest_spatial::ForestTierScope,
    forest_tier_startup::{
        CurrentForestTiers,
        visual::{ReadyProduct, VisualForestProducts},
    },
    frame_budget::StreamingPhase,
    geometry::MeshStream,
    stream::Stream,
    texture::TextureStream,
};

use super::super::upper::{
    Layout,
    models::{
        Model, ModelAllocation, ModelImage, ModelStageError, material_image, stage_allocation,
        stage_regional_allocation,
    },
};
use super::canonical::CanonicalSlabs;

pub(super) const LIFECYCLE: &str = "mundus_forest_model_lifecycle";

#[derive(Default)]
pub(super) struct Models {
    nodes: BTreeMap<HlodNode, Node>,
    dormant: BTreeMap<HlodNode, DormantNode>,
    dormant_host_bytes: u64,
    dormant_backing_revision: (u64, u64),
    reclaiming: Vec<Weak<ModelAllocation>>,
    regional: BTreeMap<HlodNode, RegionalModel>,
    regional_pending: Vec<HlodNode>,
    directional_lead: Option<HlodNode>,
    upper_geometry_demand: Option<Weak<()>>,
    binding_revision: Arc<AtomicU64>,
}

struct DormantNode {
    model: Node,
    since: u32,
    prepared: bool,
}

struct RegionalModel {
    allocation: Arc<ModelAllocation>,
    ready: Arc<ModelReadiness>,
    alias: Option<Arc<Model>>,
}

struct Node {
    layout: Layout,
    basis: Arc<CanonicalSlabs>,
    tier: ForestTierScope,
    plan: Option<NodeTierPlan>,
    buffers: BTreeMap<NodeTierBinding, Arc<ModelAllocation>>,
    by_eye: BTreeMap<Entity, ColorModels>,
    ready: Arc<ModelReadiness>,
    prepared_before_activation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorModelVisibility {
    Outside,
    Grazing,
    Inside,
}

fn color_model_visibility(
    bounds: Bounds,
    draw_bounds: impl IntoIterator<Item = Bounds>,
    frustum: &Frustum,
) -> ColorModelVisibility {
    use ColorModelVisibility::*;
    let aabb = |bounds: Bounds| {
        Aabb::from_min_max(Vec3::from_array(bounds.min), Vec3::from_array(bounds.max))
    };
    let group = aabb(bounds);
    if frustum.contains_aabb_identity(&group) {
        return Inside;
    }
    if !frustum.intersects_obb_identity(&group) {
        return Outside;
    }
    let mut grazing = false;
    let mut visible = false;
    for bounds in draw_bounds {
        let bounds = aabb(bounds);
        let inside = frustum.contains_aabb_identity(&bounds);
        grazing |= !inside;
        visible |= inside || frustum.intersects_obb_identity(&bounds);
        if grazing && visible {
            return Grazing;
        }
    }
    if visible { Inside } else { Outside }
}

/// Prove that a color eye cannot use this candidate before preparing its bindings.
pub(super) fn color_model_outside(
    tiers: &CurrentForestTiers<'_>,
    node: HlodNode,
    footprint: impl FnOnce() -> Option<Bounds>,
    frustum: &Frustum,
) -> bool {
    if node.level() != HlodLevel::Cell128 {
        let Some(plan) = tiers
            .plans
            .get(&node)
            .filter(|plan| plan.request() == tiers.request)
        else {
            return false;
        };
        return plan.bounds().is_some_and(|bounds| {
            color_model_visibility(bounds, plan.draws().iter().map(|draw| draw.bounds), frustum)
                == ColorModelVisibility::Outside
        });
    }
    let Some((bounds, parent)) = footprint().zip(node.parent()) else {
        return false;
    };
    let Some(slab) = tiers.slabs.get(&parent) else {
        return false;
    };
    let packet = slab.packet();
    if packet.parent() != parent || !packet.matches_request(tiers.request) {
        return false;
    }
    let Some(ordinal) = packet
        .children()
        .iter()
        .position(|child| child.node == node)
    else {
        return false;
    };
    // The authenticated leaf footprint and layout enclose the same occupied spans.
    let draws = packet
        .buckets()
        .iter()
        .filter_map(|bucket| bucket.children[ordinal].bounds);
    color_model_visibility(bounds, draws, frustum) == ColorModelVisibility::Outside
}

struct ColorModels {
    basis: Arc<CanonicalSlabs>,
    aliases: Box<[Arc<Model>]>,
}

impl ColorModels {
    fn despawn(self, commands: &mut Commands) {
        for alias in &self.aliases {
            if let Ok(mut entity) = commands.get_entity(alias.representative) {
                debug!(target: LIFECYCLE, event = "alias_withdrawn", node = ?alias.node,
                    storage = alias.storage().to_bits(), alias = alias.representative.to_bits(), eye = alias.eye.to_bits());
                entity.despawn();
            }
        }
    }
}

pub(super) struct ModelProbe {
    pub(super) owners: Box<[(Arc<ModelAllocation>, Option<ModelImage>)]>,
    pub(super) ready: Arc<ModelReadiness>,
}

#[derive(Default)]
pub(super) struct ModelReadiness(AtomicU8);

impl ModelReadiness {
    fn ready(&self) -> bool {
        self.0.load(Ordering::Acquire) == 2
    }

    fn unobserved(&self) -> bool {
        self.0.load(Ordering::Acquire) == 0
    }

    pub(super) fn observe(&self, ready: bool) -> bool {
        let state = 1 + u8::from(ready);
        let changed = self.0.load(Ordering::Relaxed) != state;
        if changed {
            self.0.store(state, Ordering::Release);
        }
        changed
    }
}

#[derive(Default)]
pub(super) struct ModelStage {
    pub(super) waiting_texture: Option<HlodNode>,
    pub(super) denied: Option<(HlodNode, u64, u64)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GeometryGate {
    SourceSlabPending(HlodNode),
    LayoutPending,
    ForeignBasis,
    Empty,
    Outside,
    Grazing,
    Allocations { ready: usize, expected: usize },
    GpuPending,
    Ready,
    GrazingReady,
}

impl Node {
    fn host_bytes(&self) -> u64 {
        self.buffers
            .values()
            .map(|allocation| allocation.binding_receipt().2)
            .sum()
    }

    fn matches(&self, tier: ForestTierScope, basis: &CanonicalSlabs) -> bool {
        self.tier == tier
            && (self.basis.same_basis(basis)
                || self
                    .layout
                    .slab_receipts()
                    .all(|receipt| basis.includes(receipt)))
    }

    fn backing_current(&self, geometry: &MeshStream) -> bool {
        self.buffers
            .values()
            .all(|model| model.resident_mesh_current(geometry))
    }

    fn remove_aliases(&mut self, commands: &mut Commands) {
        for aliases in std::mem::take(&mut self.by_eye).into_values() {
            aliases.despawn(commands);
        }
    }

    fn retire(
        mut self,
        reason: &'static str,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        self.ready.observe(false);
        self.remove_aliases(commands);
        retired.extend(self.buffers.into_values().inspect(|model| {
            debug!(target: LIFECYCLE, event = "retired", node = ?model.node,
                storage = model.storage().to_bits(), reason);
            model.despawn(commands);
        }));
    }

    fn gate(&self, basis: &CanonicalSlabs, frustum: &Frustum, allow_grazing: bool) -> GeometryGate {
        use GeometryGate::*;
        if !self.basis.same_basis(basis)
            && !self
                .layout
                .slab_receipts()
                .all(|receipt| basis.includes(receipt))
        {
            return ForeignBasis;
        }
        let Some(bounds) = self.layout.bounds else {
            return Empty;
        };
        let grazing = match color_model_visibility(
            bounds,
            self.layout.draws.values().map(|draw| draw.bounds),
            frustum,
        ) {
            ColorModelVisibility::Outside => return Outside,
            ColorModelVisibility::Grazing if !allow_grazing => return Grazing,
            ColorModelVisibility::Grazing => true,
            ColorModelVisibility::Inside => false,
        };
        if self.buffers.len() != self.layout.draws.len() {
            return Allocations {
                ready: self.buffers.len(),
                expected: self.layout.draws.len(),
            };
        }
        if !self.ready.ready() {
            return GpuPending;
        }
        if grazing { GrazingReady } else { Ready }
    }
}

impl Models {
    pub(super) fn binding_revision(&self) -> &Arc<AtomicU64> {
        &self.binding_revision
    }

    pub(super) fn selection_revision(&self) -> u64 {
        self.binding_revision.load(Ordering::Acquire)
    }

    pub(super) fn stage_regional(
        &mut self,
        room: Entity,
        node: HlodNode,
        product: Arc<ReadyProduct>,
        stream: &mut Stream,
        device: &RenderDevice,
        commands: &mut Commands,
    ) -> Result<bool, ModelStageError> {
        if self.regional.contains_key(&node) {
            return Ok(false);
        }
        let allocation = stage_regional_allocation(node, product, room, stream, device, commands)?;
        debug!(target: LIFECYCLE, event = "regional_staged", ?node,
            storage = allocation.storage().to_bits(), binding = ?allocation.binding_receipt());
        self.regional.insert(
            node,
            RegionalModel {
                allocation,
                ready: Arc::default(),
                alias: None,
            },
        );
        self.regional_pending.push(node);
        Ok(true)
    }

    pub(super) fn clear_completed_regional_probes(&mut self) {
        self.regional_pending.retain(|node| {
            self.regional
                .get(node)
                .is_some_and(|model| !model.ready.ready())
        });
    }

    pub(super) fn regional_binding(&self, node: HlodNode) -> Option<(u64, bool)> {
        self.regional
            .get(&node)
            .map(|model| (model.allocation.storage().to_bits(), model.ready.ready()))
    }

    pub(super) fn regional_for(
        &mut self,
        node: HlodNode,
        eye: Entity,
        layers: &RenderLayers,
        products: &VisualForestProducts,
        commands: &mut Commands,
    ) -> Option<Box<[Arc<Model>]>> {
        let resident = self.regional.get_mut(&node)?;
        let product = products.ready(node)?;
        if !resident.ready.ready()
            || !resident
                .allocation
                .regional_product()
                .is_some_and(|built| built.current() && built.identity == product.identity)
        {
            return None;
        }
        let alias = resident.alias.get_or_insert_with(|| {
            let alias = resident.allocation.for_eye(eye, layers, commands);
            log_alias(&alias);
            Arc::new(alias)
        });
        Some(Box::new([alias.clone()]))
    }

    pub(super) fn retain_regional(
        &mut self,
        clear: bool,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        self.regional.retain(|_, resident| {
            if !clear
                && resident
                    .allocation
                    .regional_product()
                    .is_some_and(ReadyProduct::current)
            {
                return true;
            }
            if let Some(alias) = &resident.alias
                && let Ok(mut entity) = commands.get_entity(alias.representative)
            {
                entity.despawn();
            }
            debug!(target: LIFECYCLE, event = "regional_retired", node = ?resident.allocation.node,
                storage = resident.allocation.storage().to_bits(), scope_changed = clear);
            resident.allocation.despawn(commands);
            retired.push(resident.allocation.clone());
            false
        });
    }

    pub(super) fn directional_preparing(
        &self,
        geometry: &MeshStream,
        mut wanted: impl FnMut(HlodNode) -> bool,
    ) -> bool {
        self.nodes.iter().any(|(&node, model)| {
            wanted(node)
                && model.layout.draws.values().any(|draw| {
                    draw.mesh
                        .far_key()
                        .is_some_and(|key| geometry.upper_forest_geometry_preparing(key))
                })
        })
    }

    pub(super) fn gate(
        &self,
        node: HlodNode,
        basis: &CanonicalSlabs,
        frustum: &bevy::camera::primitives::Frustum,
        allow_grazing: bool,
    ) -> GeometryGate {
        self.nodes
            .get(&node)
            .map_or(GeometryGate::LayoutPending, |node| {
                node.gate(basis, frustum, allow_grazing)
            })
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "resolve against existing resource owners"
    )]
    pub(super) fn resolve(
        &mut self,
        order: impl IntoIterator<Item = (HlodNode, Arc<CanonicalSlabs>)>,
        eye_wants: impl Fn(HlodNode) -> bool,
        tiers: &CurrentForestTiers<'_>,
        geometry: &MeshStream,
        index: &SceneIndex,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
        phase: StreamingPhase,
    ) {
        let tier = super::tier_scope(tiers);
        for (node, basis) in order {
            if self.nodes.contains_key(&node) {
                continue;
            }
            let Some(plan) = current_plan(tiers, node) else {
                continue;
            };
            if let Some(entry) = self.dormant.get(&node) {
                // A prepared directional candidate can be evaluated while
                // parked. Only its actual offer needs render participation.
                if entry.prepared && !eye_wants(node) {
                    continue;
                }
                let reason = if entry.prepared {
                    "eye_request"
                } else {
                    "incomplete"
                };
                if self.reactivate(
                    node, tier, &basis, plan, geometry, commands, retired, reason,
                ) {
                    if phase.is_initial_loading() {
                        continue;
                    }
                    break;
                }
            }
            let layout = match plan {
                Some(plan) => Layout::current(tiers, plan, geometry, index),
                None => Layout::leaf(tiers, node, geometry, index),
            };
            let Some(layout) = layout.filter(|layout| !layout.draws.is_empty()) else {
                continue;
            };
            debug!(target: LIFECYCLE, event = "layout_resolved", ?node, expected = layout.draws.len(),
                source_generation = tier.request.source_generation, sequence = tier.request.sequence);
            self.nodes.insert(
                node,
                Node {
                    layout,
                    basis,
                    tier,
                    plan: plan.cloned(),
                    buffers: BTreeMap::new(),
                    by_eye: BTreeMap::new(),
                    ready: Arc::default(),
                    prepared_before_activation: false,
                },
            );
            self.upper_geometry_demand = None;
            if !phase.is_initial_loading() {
                break;
            }
        }
    }

    pub(super) fn activate_directional(
        &mut self,
        offered: impl IntoIterator<Item = (HlodNode, Arc<CanonicalSlabs>)>,
        tiers: &CurrentForestTiers<'_>,
        geometry: &MeshStream,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        let tier = super::tier_scope(tiers);
        for (node, basis) in offered {
            if self.dormant.contains_key(&node)
                && let Some(plan) = current_plan(tiers, node)
            {
                self.reactivate(
                    node,
                    tier,
                    &basis,
                    plan,
                    geometry,
                    commands,
                    retired,
                    "directional_offer",
                );
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "rebind with the current authority and existing owners"
    )]
    fn reactivate(
        &mut self,
        node: HlodNode,
        tier: ForestTierScope,
        basis: &CanonicalSlabs,
        plan: Option<&NodeTierPlan>,
        geometry: &MeshStream,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
        reason: &'static str,
    ) -> bool {
        let Some(DormantNode {
            mut model,
            prepared,
            ..
        }) = self.take_dormant(node)
        else {
            return false;
        };
        let same_plan = match (&model.plan, plan) {
            (Some(old), Some(current)) => old.same_layout(current),
            (None, None) => true,
            _ => false,
        };
        if !same_plan || !model.matches(tier, basis) || !model.backing_current(geometry) {
            model.retire("stale_standby", commands, retired);
            return false;
        }
        for allocation in model.buffers.values() {
            allocation.set_dormant(false, commands);
            debug!(target: LIFECYCLE, event = "reactivated", ?node,
                storage = allocation.storage().to_bits(), reason);
        }
        model.prepared_before_activation = prepared;
        self.nodes.insert(node, model);
        self.upper_geometry_demand = None;
        true
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "runtime uses the same mesh, material and model grants"
    )]
    pub(super) fn stage_ready(
        &mut self,
        order: impl IntoIterator<Item = HlodNode>,
        coarse_directional: Vec<HlodNode>,
        room: Entity,
        geometry: &mut MeshStream,
        stream: &mut Stream,
        materials: &mut Assets<StandardMaterial>,
        textures: &TextureStream,
        device: &RenderDevice,
        commands: &mut Commands,
        frame: u32,
        phase: StreamingPhase,
        mut on_staged: impl FnMut(HlodNode),
    ) -> ModelStage {
        #[cfg(feature = "tracy")]
        let _zone = bevy::log::info_span!("streaming.forest.stage_models").entered();
        let mut progress = ModelStage::default();
        let sample = frame.is_multiple_of(60)
            && bevy::log::tracing::enabled!(target: LIFECYCLE, bevy::log::Level::DEBUG);
        let mut remaining_mesh = 0;
        let mut remaining_material = 0;
        let lead = coarse_directional.into_iter().find(|node| {
            self.nodes
                .get(node)
                .is_some_and(|model| model.buffers.len() < model.layout.draws.len())
        });
        if self.directional_lead != lead {
            debug!(?lead, "forest directional model lead changed");
            self.directional_lead = lead;
            self.upper_geometry_demand = None;
        }
        let demand_current = self
            .upper_geometry_demand
            .as_ref()
            .zip(geometry.upper_forest_geometry_demand_revision())
            .is_some_and(|(published, current)| {
                std::ptr::eq(published.as_ptr(), Arc::as_ptr(current))
            });
        if !demand_current {
            #[cfg(feature = "tracy")]
            let _zone = bevy::log::info_span!("streaming.forest.publish_geometry_demand").entered();
            if let Err(error) = geometry.set_upper_forest_geometry_demand_with_lead(
                self.nodes
                    .values()
                    .flat_map(|node| node.layout.draws.values())
                    .filter_map(|draw| draw.mesh.far_key()),
                lead.into_iter()
                    .filter_map(|node| self.nodes.get(&node))
                    .flat_map(|model| {
                        model
                            .layout
                            .draws
                            .iter()
                            .filter(|(key, _)| !model.buffers.contains_key(*key))
                            .filter_map(|(_, draw)| draw.mesh.far_key())
                    }),
            ) {
                debug!(%error, "forest runtime geometry demand unavailable");
                return progress;
            }
            self.upper_geometry_demand = geometry
                .upper_forest_geometry_demand_revision()
                .map(Arc::downgrade);
        }
        for id in lead
            .into_iter()
            .chain(order.into_iter().filter(|id| Some(*id) != lead))
        {
            let Some(node) = self.nodes.get_mut(&id) else {
                continue;
            };
            if node.buffers.len() == node.layout.draws.len() {
                continue;
            }
            for (key, draw) in &node.layout.draws {
                if node.buffers.contains_key(key) {
                    continue;
                }
                let Some(mesh) = draw.mesh.confirmed(geometry).cloned() else {
                    if sample {
                        remaining_mesh += 1;
                    }
                    continue;
                };
                let material = stream.forest_material(
                    draw.material.color,
                    draw.material.alpha,
                    draw.material.textures,
                    textures,
                    materials,
                );
                if material_image(draw.material, &material, textures, materials).is_none() {
                    if sample {
                        remaining_material += 1;
                    }
                    if draw.material.textures.base_color().is_some_and(|slot| {
                        textures.confirmed_tail(slot).is_none() && textures.tail_preparing(slot)
                    }) {
                        progress.waiting_texture.get_or_insert(id);
                    }
                    continue;
                }
                let Some(canonical) = node.basis.rows(node.layout.canonical_runs(draw)) else {
                    debug!(target: LIFECYCLE, event = "stage_blocked", ?id, frame, reason = "canonical_rows");
                    continue;
                };
                let allocation = match stage_allocation(
                    draw,
                    &node.layout,
                    room,
                    key,
                    mesh,
                    material,
                    true,
                    Some(canonical),
                    stream,
                    device,
                    commands,
                ) {
                    Ok(allocation) => allocation,
                    Err(ModelStageError::Invalid) => continue,
                    Err(ModelStageError::Admission { gpu, host }) => {
                        debug!(target: LIFECYCLE, event = "stage_blocked", ?id, frame, reason = "allocation", gpu, host);
                        progress.denied = Some((id, gpu, host));
                        return progress;
                    }
                };
                if bevy::log::tracing::enabled!(target: LIFECYCLE, bevy::log::Level::DEBUG) {
                    let (membership, layout) = node.layout.cohort_fingerprints(draw);
                    debug!(target: LIFECYCLE, event = "staged", frame, node = ?id,
                        root = ?super::driver::stable_root(id), storage = allocation.storage().to_bits(),
                        source_generation = node.tier.request.source_generation, sequence = node.tier.request.sequence,
                        authority = %blake3::Hash::from_bytes(node.tier.authority),
                        membership = %membership, layout = %layout, mesh = key.mesh.as_str(),
                        variant_lod = key.variant_lod, mesh_body = %blake3::Hash::from_bytes(key.mesh_body.digest),
                        material_fingerprint = %blake3::Hash::from_bytes(key.material),
                        rows = allocation.rows, binding = ?allocation.binding_receipt());
                }
                node.buffers.insert(key.clone(), allocation);
                if Some(id) == lead {
                    self.upper_geometry_demand = None;
                }
                on_staged(id);
                if !phase.is_initial_loading() {
                    return progress;
                }
            }
        }
        if sample {
            debug!(target: LIFECYCLE, event = "stage_idle", frame, remaining_mesh, remaining_material);
        }
        progress
    }

    pub(super) fn report_pending(&self, frame: u32, demand: [usize; 3], requested_nodes: usize) {
        if !frame.is_multiple_of(60)
            || !bevy::log::tracing::enabled!(target: LIFECYCLE, bevy::log::Level::DEBUG)
        {
            return;
        }
        let ready_nodes = self
            .nodes
            .values()
            .filter(|node| node.ready.ready())
            .count();
        let expected: usize = self
            .nodes
            .values()
            .map(|node| node.layout.draws.len())
            .sum();
        let staged: usize = self.nodes.values().map(|node| node.buffers.len()).sum();
        let mut host_bytes = 0;
        let mut gpu_bytes = 0;
        for model in self.nodes.values().flat_map(|node| node.buffers.values()) {
            let (_, _, host, gpu) = model.binding_receipt();
            host_bytes += host;
            gpu_bytes += gpu;
        }
        let mut dormant_allocations = 0;
        let mut dormant_host_bytes = 0;
        let mut dormant_gpu_bytes = 0;
        for model in self
            .dormant
            .values()
            .flat_map(|entry| entry.model.buffers.values())
        {
            let (_, _, host, gpu) = model.binding_receipt();
            dormant_allocations += 1;
            dormant_host_bytes += host;
            dormant_gpu_bytes += gpu;
        }
        debug!(target: LIFECYCLE, event = "pending", frame, ?demand, requested_nodes,
            nodes = self.nodes.len(), ready_nodes, expected, staged, host_bytes, gpu_bytes,
            dormant_nodes = self.dormant.len(), dormant_allocations, dormant_host_bytes, dormant_gpu_bytes,
            regional = self.regional.len(), regional_pending = self.regional_pending.len());
    }

    pub(super) fn ready_for(
        &mut self,
        node: HlodNode,
        eye: Entity,
        basis: &Arc<CanonicalSlabs>,
        layers: &RenderLayers,
        frustum: &bevy::camera::primitives::Frustum,
        allow_grazing: bool,
        commands: &mut Commands,
    ) -> Option<Box<[Arc<Model>]>> {
        let staged = self.nodes.get_mut(&node)?;
        if !matches!(
            staged.gate(basis, frustum, allow_grazing),
            GeometryGate::Ready | GeometryGate::GrazingReady
        ) {
            return None;
        }
        if let Some(color) = staged.by_eye.get(&eye)
            && color.basis.same_basis(basis)
        {
            return Some(color.aliases.clone());
        }
        let ranges = staged
            .buffers
            .values()
            .map(|owner| owner.color_range(eye, |rows| basis.readdress(&staged.basis, rows)))
            .collect::<Option<Vec<_>>>()?;
        let aliases: Box<[_]> = staged
            .buffers
            .values()
            .zip(ranges)
            .map(|(owner, range)| {
                let alias = owner.spawn_for_eye(eye, layers, range, commands);
                log_alias(&alias);
                Arc::new(alias)
            })
            .collect();
        if let Some(prior) = staged.by_eye.insert(
            eye,
            ColorModels {
                basis: basis.clone(),
                aliases: aliases.clone(),
            },
        ) {
            prior.despawn(commands);
        }
        Some(aliases)
    }

    pub(super) fn probes(
        &self,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> Vec<ModelProbe> {
        self.nodes
            .values()
            .filter_map(|node| {
                if node.buffers.len() != node.layout.draws.len() {
                    return None;
                }
                Some(ModelProbe {
                    owners: node
                        .buffers
                        .values()
                        .map(|owner| {
                            (
                                owner.clone(),
                                owner.confirmed_image(geometry, textures, materials),
                            )
                        })
                        .collect(),
                    ready: node.ready.clone(),
                })
            })
            .chain(
                self.regional_pending
                    .iter()
                    .filter_map(|node| self.regional.get(node))
                    .map(|resident| ModelProbe {
                        owners: Box::new([(
                            resident.allocation.clone(),
                            resident
                                .allocation
                                .confirmed_image(geometry, textures, materials),
                        )]),
                        ready: resident.ready.clone(),
                    }),
            )
            .collect()
    }

    /// Borrow the shared current allocations without creating color aliases.
    pub(super) fn directional_ready(
        &self,
        node: HlodNode,
    ) -> Option<(&CanonicalSlabs, Box<[Arc<ModelAllocation>]>)> {
        let staged = self.directional_candidate(node)?;
        let models: Box<[_]> = staged
            .buffers
            .values()
            .filter(|model| model.directional_material().is_some())
            .cloned()
            .collect();
        (!models.is_empty()).then_some((staged.basis.as_ref(), models))
    }

    pub(super) fn directional_prepared(&self, node: HlodNode) -> bool {
        self.nodes
            .get(&node)
            .is_some_and(|staged| staged.ready.ready())
    }

    pub(super) fn directional_binding_unobserved(&self, node: HlodNode) -> bool {
        self.nodes
            .get(&node)
            .is_some_and(|model| model.ready.unobserved() && model.prepared_before_activation)
    }

    pub(super) fn directional_selection_prepared(&self, node: HlodNode) -> bool {
        self.directional_candidate(node).is_some()
    }

    fn directional_candidate(&self, node: HlodNode) -> Option<&Node> {
        self.nodes
            .get(&node)
            .filter(|model| {
                model.ready.ready()
                    || (model.prepared_before_activation && model.ready.unobserved())
            })
            .or_else(|| {
                self.dormant
                    .get(&node)
                    .filter(|entry| entry.prepared)
                    .map(|entry| &entry.model)
            })
    }

    /// Removing one eye's representatives leaves the buffer owner and other
    /// eyes intact.
    pub(super) fn release_eye(&mut self, eye: Entity, commands: &mut Commands) {
        for resident in self.regional.values_mut() {
            if resident
                .alias
                .as_ref()
                .is_some_and(|alias| alias.eye == eye)
                && let Some(alias) = resident.alias.take()
                && let Ok(mut entity) = commands.get_entity(alias.representative)
            {
                entity.despawn();
            }
        }
        for node in self.nodes.values_mut() {
            if let Some(aliases) = node.by_eye.remove(&eye) {
                aliases.despawn(commands);
            }
        }
    }

    /// Keep active consumers and park valid backing from temporarily unwanted nodes.
    pub(super) fn retain(
        &mut self,
        keep: &BTreeSet<HlodNode>,
        geometry: &MeshStream,
        frame: u32,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        for (node, mut model) in self.nodes.extract_if(.., |node, model| {
            // A completed group belongs to preparation until the renderer
            // reports its first binding check and selection can act on it.
            let awaiting_probe =
                model.buffers.len() == model.layout.draws.len() && model.ready.unobserved();
            (!keep.contains(node) && !awaiting_probe) || !model.backing_current(geometry)
        }) {
            if model.ready.ready() {
                self.binding_revision.fetch_add(1, Ordering::Release);
            }
            self.upper_geometry_demand = None;
            if !model.buffers.is_empty() && !keep.contains(&node) && model.backing_current(geometry)
            {
                // A probe extracted before withdrawal must never make a newly
                // reactivated owner ready on its old observation.
                let prepared = model.ready.ready();
                model.ready = Arc::default();
                model.remove_aliases(commands);
                for allocation in model.buffers.values() {
                    allocation.set_dormant(true, commands);
                    debug!(target: LIFECYCLE, event = "parked", frame, ?node,
                        storage = allocation.storage().to_bits());
                }
                self.dormant_host_bytes += model.host_bytes();
                self.dormant.insert(
                    node,
                    DormantNode {
                        model,
                        since: frame,
                        prepared,
                    },
                );
            } else {
                model.retire("mesh_changed", commands, retired);
            }
        }
        let backing_revision = geometry.forest_model_backing_revision();
        if self.dormant_backing_revision != backing_revision {
            self.dormant_backing_revision = backing_revision;
            for (_, entry) in self
                .dormant
                .extract_if(.., |_, entry| !entry.model.backing_current(geometry))
            {
                self.dormant_host_bytes -= entry.model.host_bytes();
                entry
                    .model
                    .retire("standby_mesh_changed", commands, retired);
            }
        }
    }

    fn take_dormant(&mut self, node: HlodNode) -> Option<DormantNode> {
        let entry = self.dormant.remove(&node)?;
        self.dormant_host_bytes -= entry.model.host_bytes();
        Some(entry)
    }

    pub(super) fn reclaim_dormant(
        &mut self,
        stream: &Stream,
        denied: Option<(u64, u64)>,
        frame: u32,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        if self.dormant.is_empty() {
            return;
        }
        let (request_gpu, request_host) = denied.unwrap_or_default();
        let (mut gpu, mut host) = stream.forest_model_shortfall_with_standby(
            request_gpu,
            request_host,
            self.dormant_host_bytes,
        );
        if gpu == 0 && host == 0 {
            return;
        }
        // The renderer projects physical release during extraction. Wait for
        // the last batch's app-world fence before selecting another victim set.
        self.reclaiming.retain(|owner| owner.strong_count() != 0);
        if !self.reclaiming.is_empty() {
            return;
        }
        let mut oldest: Vec<_> = self
            .dormant
            .iter()
            .map(|(&node, model)| (frame.wrapping_sub(model.since), node))
            .collect();
        oldest.sort_unstable();
        for (_, node) in oldest.into_iter().rev() {
            let model = self
                .take_dormant(node)
                .expect("sorted standby victim")
                .model;
            for allocation in model.buffers.values() {
                let (_, _, pose_bytes, page_bytes) = allocation.binding_receipt();
                host = host.saturating_sub(pose_bytes);
                gpu = gpu.saturating_sub(page_bytes);
                self.reclaiming.push(Arc::downgrade(allocation));
            }
            model.retire("standby_pressure", commands, retired);
            if gpu == 0 && host == 0 {
                break;
            }
        }
    }

    pub(super) fn clear(
        &mut self,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        for model in std::mem::take(&mut self.nodes).into_values().chain(
            std::mem::take(&mut self.dormant)
                .into_values()
                .map(|entry| entry.model),
        ) {
            model.retire("scope_changed", commands, retired);
        }
        self.upper_geometry_demand = None;
        self.dormant_host_bytes = 0;
        self.binding_revision.fetch_add(1, Ordering::Release);
    }

    /// A changed, uninstalled root can receive a different canonical table.
    pub(super) fn discard_foreign_root(
        &mut self,
        root: HlodNode,
        scope: ForestTierScope,
        expected: Option<&CanonicalSlabs>,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        let invalid = |node, model: &Node| {
            super::driver::stable_root(node) == root
                && !expected.is_some_and(|basis| model.matches(scope, basis))
        };
        for (_, model) in self
            .nodes
            .extract_if(.., |&node, model| invalid(node, model))
        {
            model.retire("foreign_basis", commands, retired);
            self.binding_revision.fetch_add(1, Ordering::Release);
            self.upper_geometry_demand = None;
        }
        for (_, entry) in self
            .dormant
            .extract_if(.., |&node, entry| invalid(node, &entry.model))
        {
            self.dormant_host_bytes -= entry.model.host_bytes();
            entry.model.retire("foreign_basis", commands, retired);
        }
    }
}

fn log_alias(alias: &Model) {
    debug!(target: LIFECYCLE, event = "alias_spawned", node = ?alias.node,
        storage = alias.storage().to_bits(), alias = alias.representative.to_bits(), eye = alias.eye.to_bits());
}

fn current_plan<'a>(
    tiers: &'a CurrentForestTiers<'_>,
    node: HlodNode,
) -> Option<Option<&'a NodeTierPlan>> {
    if node.level() == HlodLevel::Cell128 {
        tiers.slabs.contains_key(&node.parent()?).then_some(None)
    } else {
        tiers.plans.get(&node).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::shape::ViewFrustum;

    #[test]
    fn color_visibility_checks_individual_draws_inside_an_intersecting_group() {
        let frustum = Frustum(ViewFrustum::from_clip_from_world(&Mat4::IDENTITY));
        let bounds = |left, right| Bounds {
            min: [left, -0.1, 0.25],
            max: [right, 0.1, 0.5],
        };
        let group = bounds(-3.0, 3.0);
        let left = bounds(-3.0, -2.0);
        let right = bounds(2.0, 3.0);
        assert_eq!(
            color_model_visibility(group, [left, right], &frustum),
            ColorModelVisibility::Outside,
        );
        assert_eq!(
            color_model_visibility(group, [left, bounds(0.9, 1.1), right], &frustum),
            ColorModelVisibility::Grazing,
        );
        let visible = bounds(-0.1, 0.1);
        assert_eq!(
            color_model_visibility(visible, [visible], &frustum),
            ColorModelVisibility::Inside,
        );
    }

    #[test]
    fn unobserved_preparation_differs_from_checked_unavailability() {
        let readiness = ModelReadiness::default();
        assert!(readiness.unobserved());
        assert!(!readiness.ready());
        assert!(readiness.observe(false));
        assert!(!readiness.unobserved());
        assert!(!readiness.ready());
        assert!(readiness.observe(true));
        assert!(readiness.ready());
        assert!(!readiness.observe(true));
    }
}
