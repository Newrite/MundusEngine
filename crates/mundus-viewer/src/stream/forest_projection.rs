//! Per-view demand cuts and the authored source retained while a packet is selected.

use std::collections::BTreeMap;
use std::sync::Arc;

use bevy::pbr::{StaticMeshPrimaryPacket, StaticMeshRangeFrontier};
use bevy::prelude::*;
use bevy::render::render_resource::TextureId;
use mundus_world::BaseAlpha;
use mundus_world::hlod::node_packet::NodePacket;

use crate::ModelSlots;
use crate::forest_view::SparseMirrorWitness;
use crate::geometry::MeshStream;
use crate::texture::TextureStream;

use super::Stream;
use super::forest_source::{CurrentForestSource, ForestSourceCoverage, ForestSourcePartition};

pub(crate) mod receipts;
pub(crate) mod scoped;

#[repr(usize)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum ForestProjectionPass {
    Main,
    Reflected,
}

impl ForestProjectionPass {
    pub(crate) const ALL: [Self; 2] = [Self::Main, Self::Reflected];

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

/// A view's desired authored cut and its independently completed packet.
pub(crate) struct ForestViewCut<'a> {
    /// The eye which published the ordinary page bindings for the shared source.
    pub source_eye: Entity,
    pub room: Entity,
    pub space: &'a str,
    pub packet: &'a Arc<NodePacket>,
    pub coverage: ForestSourceCoverage,
    pub renderer_frontier: StaticMeshRangeFrontier,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ForestStandbyGrant {
    pub max_source_draws: usize,
}

struct MeshStandby {
    handle: Handle<Mesh>,
    reserved_bytes: u64,
}

struct TextureStandby {
    handle: Handle<Image>,
    physical: TextureId,
    mip: u32,
    pixels: u32,
}

#[derive(PartialEq)]
struct MaterialStandby {
    alpha: AlphaMode,
    texture: Option<usize>,
}

/// Exact source bindings certified at handover. Strong handles keep the
/// admitted allocations alive until the owner releases the scope.
struct ForestSourceStandby {
    meshes: BTreeMap<(usize, usize), MeshStandby>,
    textures: BTreeMap<usize, TextureStandby>,
    // Optional shading maps can stream after coverage switches to the proxy.
    surface_pixels: BTreeMap<usize, u32>,
    materials: BTreeMap<AssetId<StandardMaterial>, MaterialStandby>,
    retained_bytes: u64,
    source_draws: usize,
}

#[derive(Clone)]
pub(crate) struct ForestResidualProjection {
    partition: Arc<ForestSourcePartition>,
    standby: Arc<ForestSourceStandby>,
    coverage: ForestSourceCoverage,
    placement_revision: u64,
    completion: ForestProjectionCompletion,
}

#[derive(Clone)]
pub(crate) enum ForestProjectionCompletion {
    Renderer(StaticMeshPrimaryPacket, StaticMeshRangeFrontier),
    Reflected(SparseMirrorWitness),
    #[cfg(test)]
    Test,
}

#[derive(Default, Resource)]
pub(crate) struct ForestProjectionCache {
    passes: [ProjectionState; 2],
    // Both views select from the one current authored root. They share its
    // source owners and reserve, while keeping distinct completion receipts.
    attempted: Option<StandbyAttempt>,
    pub(crate) scoped: scoped::ScopedForestProjectionCache,
}

#[derive(Default)]
struct ProjectionState {
    current: Option<ForestResidualProjection>,
    texture_scope: Option<ForestTextureScope>,
}

struct ForestTextureScope {
    partition: Arc<ForestSourcePartition>,
    eye: Entity,
    room: Entity,
    // Only already certified authored tails. This demand floor owns no image,
    // and persists across temporary stock overlap within the same wanted cut.
    pixels: Arc<BTreeMap<usize, u32>>,
}

type TextureStamp = (AssetId<Image>, TextureId, u32);

#[derive(PartialEq, Eq)]
struct AssetStamp {
    mesh: [Option<AssetId<Mesh>>; 3],
    mesh_tainted: bool,
    texture: Option<(Option<TextureStamp>, bool)>,
    source_lod_texture_tails: Vec<(Option<TextureStamp>, bool)>,
}

struct StandbyAttempt {
    partition: Arc<ForestSourcePartition>,
    eye: Entity,
    room: Entity,
    coverage: ForestSourceCoverage,
    bindings: Vec<(Entity, u64)>,
    assets: Vec<AssetStamp>,
    grant: ForestStandbyGrant,
    reusable: Option<Arc<ForestSourceStandby>>,
}

impl ForestProjectionCache {
    pub(crate) fn current(&self, pass: ForestProjectionPass) -> Option<&ForestResidualProjection> {
        self.passes[pass.index()].current.as_ref()
    }

    pub(crate) fn clear_current(&mut self, pass: ForestProjectionPass) {
        self.passes[pass.index()].current = None;
    }

    pub(crate) fn retain_texture_scope(
        &mut self,
        pass: ForestProjectionPass,
        cut: &ForestViewCut<'_>,
        partition: &Arc<ForestSourcePartition>,
        stream: &Stream,
    ) -> Option<()> {
        if !partition.coverage.same_members(cut.coverage) {
            return None;
        }
        partition.current(stream, cut.packet, cut.room, cut.space)?;
        if self.attempted.as_ref().is_some_and(|attempt| {
            !Arc::ptr_eq(&attempt.partition, partition)
                || attempt.eye != cut.source_eye
                || attempt.room != cut.room
        }) {
            self.attempted = None;
        }
        let state = &mut self.passes[pass.index()];
        if !state.texture_scope.as_ref().is_some_and(|scope| {
            Arc::ptr_eq(&scope.partition, partition)
                && scope.eye == cut.source_eye
                && scope.room == cut.room
        }) {
            state.texture_scope = Some(ForestTextureScope {
                partition: partition.clone(),
                eye: cut.source_eye,
                room: cut.room,
                pixels: Arc::default(),
            });
        }
        Some(())
    }

    pub(crate) fn retained_texture_pixels(
        &self,
        pass: ForestProjectionPass,
    ) -> Option<&Arc<BTreeMap<usize, u32>>> {
        Some(&self.passes[pass.index()].texture_scope.as_ref()?.pixels)
    }

    /// Called by the physical view owner only after checking the current authored
    /// cut and its exact previously completed renderer packet.
    pub(crate) fn select(
        &mut self,
        pass: ForestProjectionPass,
        cut: &ForestViewCut<'_>,
        partition: &Arc<ForestSourcePartition>,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
        slots: &ModelSlots,
        grant: ForestStandbyGrant,
        completion: ForestProjectionCompletion,
    ) -> Option<()> {
        if !partition.coverage.same_members(cut.coverage) {
            return None;
        }
        let source = partition.current(stream, cut.packet, cut.room, cut.space)?;
        let bindings = source.binding_revisions(stream, cut.source_eye)?;
        let assets = asset_stamps(cut.packet, geometry, textures, slots)?;
        let matches = |attempt: &StandbyAttempt| {
            Arc::ptr_eq(&attempt.partition, partition)
                && attempt.eye == cut.source_eye
                && attempt.room == cut.room
                && attempt.coverage.same_members(cut.coverage)
                && attempt.bindings == bindings
                && attempt.assets == assets
                && attempt.grant == grant
        };
        if !self.attempted.as_ref().is_some_and(matches) {
            if !stream.allows_new_forest_standby() {
                self.attempted = None;
                return None;
            }
            let reusable = ForestSourceStandby::prepare(
                cut.packet, source, stream, geometry, textures, materials, slots, grant,
            )
            .map(Arc::new);
            if super::demand::trace_forest_visits() {
                let finer_allocations = reusable.as_ref().map(|hold| {
                    hold.meshes
                        .keys()
                        .filter(|&&(slot, level)| level != geometry.coarse(slot))
                        .count()
                });
                info!(
                    scope = ?partition.parent,
                    coverage = ?cut.coverage,
                    ?pass,
                    ready = reusable.is_some(),
                    finer_allocations,
                    retained_bytes = reusable.as_ref().map(|hold| hold.retained_bytes),
                    "forest source standby"
                );
            }
            self.attempted = Some(StandbyAttempt {
                partition: partition.clone(),
                eye: cut.source_eye,
                room: cut.room,
                coverage: cut.coverage,
                bindings,
                assets,
                grant,
                reusable,
            });
        }
        let state = &mut self.passes[pass.index()];
        let attempt = self.attempted.as_mut()?;
        let standby = attempt.reusable.as_ref()?;
        if !standby.is_current(stream, geometry, textures, materials) {
            // Retain the rejected generation key. It must not rescan the
            // covered draws until the published bindings or asset identity moves.
            attempt.reusable = None;
            return None;
        }
        if let Some(scope) = &mut state.texture_scope {
            for (slot, pixels) in standby.texture_floors() {
                if scope.pixels.get(&slot).is_none_or(|&old| old < pixels) {
                    Arc::make_mut(&mut scope.pixels).insert(slot, pixels);
                }
            }
        }
        state.current = Some(ForestResidualProjection {
            partition: partition.clone(),
            standby: standby.clone(),
            coverage: cut.coverage,
            placement_revision: stream.placement_revision,
            completion,
        });
        Some(())
    }

    pub(crate) fn withdraw(&mut self, pass: ForestProjectionPass) {
        self.passes[pass.index()] = ProjectionState::default();
        if self
            .passes
            .iter()
            .all(|state| state.texture_scope.is_none())
        {
            self.attempted = None;
        }
    }

    pub(crate) fn revoke_current(&mut self, pass: ForestProjectionPass) {
        let state = &mut self.passes[pass.index()];
        state.current = None;
        if let Some(attempt) = &mut self.attempted {
            attempt.reusable = None;
        }
    }
}

fn asset_stamps(
    packet: &NodePacket,
    geometry: &MeshStream,
    textures: &TextureStream,
    slots: &ModelSlots,
) -> Option<Vec<AssetStamp>> {
    packet
        .buckets()
        .iter()
        .map(|bucket| {
            let mesh = *slots.meshes.get(&bucket.mesh.id)?;
            let texture = if let Some((texture, _)) = &bucket.texture {
                let slot = *slots.textures.get(&texture.id)?;
                Some((
                    textures.confirmed_tail(slot),
                    textures.shadow_tail_bytes_tainted(slot),
                ))
            } else {
                None
            };
            Some(AssetStamp {
                mesh: geometry.spatial_lods(mesh).handles(),
                mesh_tainted: geometry.shadow_mesh_bytes_tainted(mesh),
                texture,
                source_lod_texture_tails: textures
                    .lod_texture_slots(mesh)
                    .map(|slot| {
                        (
                            textures.confirmed_tail(slot),
                            textures.shadow_tail_bytes_tainted(slot),
                        )
                    })
                    .collect(),
            })
        })
        .collect()
}

/// Visits of the actual selected iterators and retained authored texture slots.
/// The caller owns reporting and keeps secondary consumers in their own fields.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ForestProjectionVisits {
    pub main_original_demand_subjects: usize,
    pub main_residual_demand_subjects: usize,
    pub main_retained_texture_slots: usize,
    pub main_sparse_projection_rebuilds: usize,
    pub main_original_binding_draws: usize,
    pub main_residual_binding_draws: usize,
    pub main_original_color_draws: usize,
    pub main_residual_color_draws: usize,
    pub reflected_demand_subjects: usize,
    pub reflected_original_demand_subjects: usize,
    pub reflected_residual_demand_subjects: usize,
    pub reflected_covered_demand_rows: usize,
    pub reflected_sparse_projection_rebuilds: usize,
    pub reflected_retained_texture_slots: usize,
    pub portal_demand_subjects: usize,
    pub shared_binding_draws: usize,
    pub shadow_shared_binding_draws: usize,
}

impl ForestSourceStandby {
    /// Amortized handover work. Every covered source draw must already have
    /// its confirmed authored mesh and exact current material tail.
    /// Independent renderer readiness still decides when to select the packet.
    fn prepare(
        packet: &NodePacket,
        source: CurrentForestSource<'_>,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
        slots: &ModelSlots,
        grant: ForestStandbyGrant,
    ) -> Option<Self> {
        let mut out = Self {
            meshes: BTreeMap::new(),
            textures: BTreeMap::new(),
            surface_pixels: BTreeMap::new(),
            materials: BTreeMap::new(),
            retained_bytes: 0,
            source_draws: 0,
        };
        for (index, draw) in source.replaced_draws(stream)?.enumerate() {
            if index >= grant.max_source_draws {
                return None;
            }
            out.source_draws += 1;
            let bucket = packet.buckets().get(draw.bucket)?;
            let mesh_slot = *slots.meshes.get(&bucket.mesh.id)?;
            let confirmed = draw.mesh.and_then(|mesh| {
                geometry.confirmed_forest_source_mesh(&stream.vfs, mesh_slot, mesh)
            });
            let Some((level, mesh, bytes)) = confirmed else {
                if super::demand::trace_forest_visits() {
                    info!(
                        asset = %bucket.mesh.id,
                        ?draw.entity,
                        bound = ?draw.mesh,
                        "forest standby requires a confirmed authored source binding"
                    );
                }
                return None;
            };
            if bucket.mesh.id != geometry.asset_name(mesh_slot)
                || Some(bytes) != bucket.mesh.geometry_bytes(level)
            {
                return None;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) =
                out.meshes.entry((mesh_slot, level))
            {
                out.retained_bytes = out.retained_bytes.checked_add(bytes)?;
                entry.insert(MeshStandby {
                    handle: mesh.clone(),
                    reserved_bytes: bytes,
                });
            }
            let material = materials.get(draw.material)?;
            let (alpha, source_textures) =
                if let Some((active_level, alpha, textures)) = draw.surface {
                    if active_level != level {
                        return None;
                    }
                    (alpha, textures)
                } else {
                    (
                        bucket.alpha,
                        super::MaterialTextures::for_bucket(bucket, slots)?,
                    )
                };
            let alpha = match alpha {
                BaseAlpha::Opaque {} => AlphaMode::Opaque,
                BaseAlpha::Mask { cutoff } => AlphaMode::Mask(cutoff),
                BaseAlpha::Blend { .. } => return None,
            };
            if material.alpha_mode != alpha {
                return None;
            }
            let texture_slot = if let Some(slot) = source_textures.base_color() {
                let texture = textures.asset_descriptor(slot)?;
                let (image, physical, mip) = textures.confirmed_tail(slot)?;
                let handle = material
                    .base_color_texture
                    .as_ref()
                    .filter(|handle| handle.id() == image)?;
                if textures.shadow_tail_bytes_tainted(slot) {
                    return None;
                }
                if let std::collections::btree_map::Entry::Vacant(entry) = out.textures.entry(slot)
                {
                    let tail = texture.layout()?.tail(mip)?;
                    let reserved_bytes = tail.range.end - tail.range.start;
                    out.retained_bytes = out.retained_bytes.checked_add(reserved_bytes)?;
                    entry.insert(TextureStandby {
                        handle: handle.clone(),
                        physical,
                        mip,
                        pixels: (texture.width.max(texture.height) >> mip).max(1),
                    });
                }
                Some(slot)
            } else {
                if material.base_color_texture.is_some() {
                    return None;
                }
                None
            };
            let color_pixels = texture_slot.map_or(1, |slot| out.textures[&slot].pixels);
            for (_, slot) in source_textures
                .iter()
                .filter(|(role, _)| *role != mundus_world::TextureFormat::BaseColorSrgb)
            {
                let texture = textures.asset_descriptor(slot)?;
                let pixels = textures
                    .confirmed_tail(slot)
                    .map_or(color_pixels, |(_, _, mip)| {
                        (texture.width.max(texture.height) >> mip).max(1)
                    });
                out.surface_pixels
                    .entry(slot)
                    .and_modify(|floor| *floor = (*floor).max(pixels))
                    .or_insert(pixels);
            }
            let expected = MaterialStandby {
                alpha,
                texture: texture_slot,
            };
            match out.materials.entry(draw.material) {
                std::collections::btree_map::Entry::Occupied(entry) if entry.get() != &expected => {
                    return None;
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(expected);
                }
                _ => {}
            }
        }
        Some(out)
    }

    fn add_texture_floors(&self, floors: &mut BTreeMap<usize, u32>) {
        for (slot, pixels) in self.texture_floors() {
            floors
                .entry(slot)
                .and_modify(|floor| *floor = (*floor).max(pixels))
                .or_insert(pixels);
        }
    }

    fn texture_floors(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.textures
            .iter()
            .map(|(&slot, tail)| (slot, tail.pixels))
            .chain(
                self.surface_pixels
                    .iter()
                    .map(|(&slot, &pixels)| (slot, pixels)),
            )
    }

    fn is_current(
        &self,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> bool {
        self.meshes_are_current(stream, geometry)
            && self.textures.iter().all(|(&slot, texture)| {
                !textures.shadow_tail_bytes_tainted(slot)
                    && textures.confirmed_tail(slot)
                        == Some((texture.handle.id(), texture.physical, texture.mip))
            })
            && self.materials.iter().all(|(&id, expected)| {
                materials.get(id).is_some_and(|material| {
                    material.alpha_mode == expected.alpha
                        && material.base_color_texture.as_ref().map(Handle::id)
                            == expected
                                .texture
                                .map(|slot| self.textures[&slot].handle.id())
                })
            })
    }

    fn meshes_are_current(&self, stream: &Stream, geometry: &MeshStream) -> bool {
        self.meshes.iter().all(|(&(slot, level), mesh)| {
            geometry
                .confirmed_forest_source_mesh(&stream.vfs, slot, mesh.handle.id())
                .is_some_and(|(current, _, bytes)| current == level && bytes == mesh.reserved_bytes)
        })
    }
}

impl ForestResidualProjection {
    pub(super) fn cpu_receipt(&self, camera: Option<Entity>) -> Option<receipts::Applied> {
        let packet = match &self.completion {
            ForestProjectionCompletion::Renderer(packet, _) => packet,
            ForestProjectionCompletion::Reflected(_) => return None,
            #[cfg(test)]
            ForestProjectionCompletion::Test => return None,
        };
        let (frame, _) = packet.completed_frontier()?;
        Some(receipts::Applied::new(
            self.partition.parent,
            camera?,
            packet.generation().get(),
            frame,
            self.coverage,
        ))
    }

    #[cfg(test)]
    pub(super) fn test_partition(partition: Arc<ForestSourcePartition>, stream: &Stream) -> Self {
        Self {
            coverage: partition.coverage,
            partition,
            standby: Arc::new(ForestSourceStandby {
                meshes: BTreeMap::new(),
                textures: BTreeMap::new(),
                surface_pixels: BTreeMap::new(),
                materials: BTreeMap::new(),
                retained_bytes: 0,
                source_draws: 0,
            }),
            placement_revision: stream.placement_revision,
            completion: ForestProjectionCompletion::Test,
        }
    }

    pub(crate) fn applies(&self, stream: &Stream) -> bool {
        self.placement_revision == stream.placement_revision
            && match &self.completion {
                ForestProjectionCompletion::Renderer(packet, frontier) => packet
                    .completed_frontier()
                    .is_some_and(|(_, completed)| completed == *frontier),
                ForestProjectionCompletion::Reflected(proof) => proof.is_current(),
                #[cfg(test)]
                ForestProjectionCompletion::Test => true,
            }
    }

    pub(super) fn same_coverage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.partition, &other.partition)
    }

    pub(crate) fn backing_is_current(
        &self,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> bool {
        self.applies(stream)
            && self
                .standby
                .is_current(stream, geometry, textures, materials)
    }

    pub(super) fn mesh_backing_is_current(&self, stream: &Stream, geometry: &MeshStream) -> bool {
        self.applies(stream) && self.standby.meshes_are_current(stream, geometry)
    }

    pub(super) fn partition(&self) -> &ForestSourcePartition {
        &self.partition
    }

    /// Merge these slots into the existing main coarse-presence floor.
    pub(crate) fn coarse_meshes(&self) -> impl Iterator<Item = usize> + '_ {
        self.standby.meshes.keys().map(|&(slot, _)| slot)
    }
}
