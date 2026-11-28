//! Normal resident geometry allocations shared by all forest eye representatives.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{camera::visibility::RenderLayers, prelude::*, render::renderer::RenderDevice};
use mundus_world::hlod::{HlodLevel, HlodNode, node_packet::tier::NodeTierBinding};

use crate::{
    SceneIndex,
    forest_spatial::ForestTierScope,
    forest_tier_startup::{
        CurrentForestTiers,
        visual::{ReadyProduct, VisualForestProducts},
    },
    geometry::MeshStream,
    stream::Stream,
    texture::TextureStream,
};

use super::super::upper::{
    Layout,
    models::{
        Model, ModelAllocation, ModelImage, material_image, stage_allocation,
        stage_regional_allocation,
    },
};
use super::canonical::CanonicalSlabs;

pub(super) const LIFECYCLE: &str = "mundus_forest_model_lifecycle";

#[derive(Default)]
pub(super) struct Models {
    nodes: BTreeMap<HlodNode, Node>,
    regional: BTreeMap<HlodNode, RegionalModel>,
    regional_pending: Vec<HlodNode>,
    directional_lead: Option<HlodNode>,
    upper_geometry_demand: Option<Weak<()>>,
}

struct RegionalModel {
    allocation: Arc<ModelAllocation>,
    ready: Arc<AtomicBool>,
    alias: Option<Arc<Model>>,
}

struct Node {
    layout: Layout,
    basis: Arc<CanonicalSlabs>,
    tier: ForestTierScope,
    buffers: BTreeMap<NodeTierBinding, Arc<ModelAllocation>>,
    by_eye: BTreeMap<Entity, ColorModels>,
    ready: Arc<AtomicBool>,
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
    pub(super) ready: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct ModelStage {
    pub(super) staged: Option<HlodNode>,
    pub(super) waiting_texture: Option<HlodNode>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GeometryGate {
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
    fn gate(
        &self,
        basis: &CanonicalSlabs,
        frustum: &bevy::camera::primitives::Frustum,
        allow_grazing: bool,
    ) -> GeometryGate {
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
        let aabb = bevy::camera::primitives::Aabb::from_min_max(
            Vec3::from_array(bounds.min),
            Vec3::from_array(bounds.max),
        );
        let mut grazing = false;
        if !frustum.contains_aabb_identity(&aabb) {
            if !frustum.intersects_obb_identity(&aabb) {
                return Outside;
            }
            let mut visible = false;
            for draw in self.layout.draws.values() {
                let bounds = bevy::camera::primitives::Aabb::from_min_max(
                    Vec3::from_array(draw.bounds.min),
                    Vec3::from_array(draw.bounds.max),
                );
                let inside = frustum.contains_aabb_identity(&bounds);
                grazing |= !inside;
                visible = visible || inside || frustum.intersects_obb_identity(&bounds);
            }
            if !visible {
                return Outside;
            }
            if grazing && !allow_grazing {
                return Grazing;
            }
        }
        if self.buffers.len() != self.layout.draws.len() {
            return Allocations {
                ready: self.buffers.len(),
                expected: self.layout.draws.len(),
            };
        }
        if !self.ready.load(Ordering::Acquire) {
            return GpuPending;
        }
        if grazing { GrazingReady } else { Ready }
    }
}

impl Models {
    pub(super) fn stage_regional(
        &mut self,
        room: Entity,
        node: HlodNode,
        product: Arc<ReadyProduct>,
        stream: &mut Stream,
        device: &RenderDevice,
        commands: &mut Commands,
    ) -> bool {
        if self.regional.contains_key(&node) {
            return false;
        }
        let Some(allocation) =
            stage_regional_allocation(node, product, room, stream, device, commands)
        else {
            return false;
        };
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
        true
    }

    pub(super) fn clear_completed_regional_probes(&mut self) {
        self.regional_pending.retain(|node| {
            self.regional
                .get(node)
                .is_some_and(|model| !model.ready.load(Ordering::Acquire))
        });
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
        if !resident.ready.load(Ordering::Acquire)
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
    pub(super) fn resolve_one(
        &mut self,
        order: impl IntoIterator<Item = (HlodNode, Arc<CanonicalSlabs>)>,
        tiers: &CurrentForestTiers<'_>,
        geometry: &MeshStream,
        index: &SceneIndex,
    ) {
        if let Some((node, layout, basis)) = order
            .into_iter()
            .filter(|(node, _)| !self.nodes.contains_key(node))
            .find_map(|(node, basis)| {
                let layout = if node.level() == HlodLevel::Cell128 {
                    Layout::leaf(tiers, node, geometry, index)?
                } else {
                    Layout::current(tiers, tiers.plans.get(&node)?, geometry, index)?
                };
                (!layout.draws.is_empty()).then_some((node, layout, basis))
            })
        {
            let tier = ForestTierScope {
                room: tiers.room,
                authority: tiers.authority,
                request: tiers.request,
                geometry_manifest: tiers.geometry_manifest,
            };
            debug!(target: LIFECYCLE, event = "layout_resolved", ?node, expected = layout.draws.len(),
                source_generation = tier.request.source_generation, sequence = tier.request.sequence);
            self.nodes.insert(
                node,
                Node {
                    layout,
                    basis,
                    tier,
                    buffers: BTreeMap::new(),
                    by_eye: BTreeMap::new(),
                    ready: Arc::default(),
                },
            );
            self.upper_geometry_demand = None;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "runtime uses the same mesh, material and model grants"
    )]
    pub(super) fn stage_one(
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
                let Some(allocation) = stage_allocation(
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
                ) else {
                    if sample {
                        debug!(target: LIFECYCLE, event = "stage_blocked", ?id, frame, reason = "allocation");
                    }
                    return progress;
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
                progress.staged = Some(id);
                return progress;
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
            .filter(|node| node.ready.load(Ordering::Acquire))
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
        debug!(target: LIFECYCLE, event = "pending", frame, ?demand, requested_nodes,
            nodes = self.nodes.len(), ready_nodes, expected, staged, host_bytes, gpu_bytes,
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
        let staged = self.nodes.get(&node)?;
        if staged.buffers.len() != staged.layout.draws.len()
            || !staged.ready.load(Ordering::Acquire)
        {
            return None;
        }
        let models: Box<[_]> = staged
            .buffers
            .values()
            .filter(|model| model.directional_material().is_some())
            .cloned()
            .collect();
        (!models.is_empty()).then_some((staged.basis.as_ref(), models))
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

    /// Keep held and pending nodes, and retain removed allocations to a render
    /// queue fence. Representatives carry no additional model reservation.
    pub(super) fn retain(
        &mut self,
        keep: &BTreeSet<HlodNode>,
        geometry: &MeshStream,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        self.retain_where(
            |node, _| keep.contains(&node),
            "unused",
            geometry,
            commands,
            retired,
        );
    }

    /// A changed, uninstalled root can receive a different canonical table.
    pub(super) fn discard_foreign_root(
        &mut self,
        root: HlodNode,
        expected: Option<&CanonicalSlabs>,
        geometry: &MeshStream,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        self.retain_where(
            |node, basis| {
                super::driver::stable_root(node) != root
                    || expected.is_some_and(|expected| expected.same_basis(basis))
            },
            "foreign_basis",
            geometry,
            commands,
            retired,
        );
    }

    fn retain_where(
        &mut self,
        keep: impl Fn(HlodNode, &CanonicalSlabs) -> bool,
        removed: &'static str,
        geometry: &MeshStream,
        commands: &mut Commands,
        retired: &mut Vec<Arc<ModelAllocation>>,
    ) {
        let previous_nodes = self.nodes.len();
        self.nodes.retain(|node, model| {
            let wanted = keep(*node, &model.basis);
            if wanted
                && model
                    .buffers
                    .values()
                    .all(|model| model.mesh_current(geometry))
            {
                return true;
            }
            let reason = if wanted { "mesh_changed" } else { removed };
            model.ready.store(false, Ordering::Release);
            for aliases in std::mem::take(&mut model.by_eye).into_values() {
                aliases.despawn(commands);
            }
            retired.extend(
                std::mem::take(&mut model.buffers)
                    .into_values()
                    .inspect(|model| {
                        debug!(target: LIFECYCLE, event = "retired", node = ?model.node,
                            storage = model.storage().to_bits(), reason);
                        model.despawn(commands);
                    }),
            );
            false
        });
        if self.nodes.len() != previous_nodes {
            self.upper_geometry_demand = None;
        }
    }
}

fn log_alias(alias: &Model) {
    debug!(target: LIFECYCLE, event = "alias_spawned", node = ?alias.node,
        storage = alias.storage().to_bits(), alias = alias.representative.to_bits(), eye = alias.eye.to_bits());
}
