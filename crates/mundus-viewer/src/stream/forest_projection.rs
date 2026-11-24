//! Main-eye demand and the source fallback retained while its packet is selected.

use std::collections::BTreeMap;
use std::sync::Arc;

use bevy::pbr::{StaticMeshPrimaryPacket, StaticMeshRangeFrontier};
use bevy::prelude::*;
use bevy::render::render_resource::TextureId;
use mundus_world::hlod::node_packet::NodePacket;
use mundus_world::{BaseAlpha, PlacementPageId, TextureLayout};

use crate::ModelSlots;
use crate::geometry::MeshStream;
use crate::texture::{SubjectBounds, TextureStream, TextureView};

use super::Stream;
use super::forest_source::{
    CurrentForestSource, ForestPageResidual, ForestSourceCoverage, ForestSourcePartition,
};

/// The current desired primary scope, obtained from the current view owner.
pub(crate) struct ForestMainCut<'a> {
    pub eye: Entity,
    pub room: Entity,
    pub space: &'a str,
    pub packet: &'a Arc<NodePacket>,
    pub coverage: ForestSourceCoverage,
    pub renderer_packet: &'a StaticMeshPrimaryPacket,
    pub renderer_frontier: StaticMeshRangeFrontier,
}

pub(crate) struct ForestStandbyGrant {
    pub max_source_draws: usize,
    pub max_retained_bytes: u64,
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
    materials: BTreeMap<AssetId<StandardMaterial>, MaterialStandby>,
    proxy_textures: Vec<(usize, SubjectBounds)>,
    retained_bytes: u64,
}

#[derive(Clone)]
pub(crate) struct ForestResidualProjection {
    partition: Arc<ForestSourcePartition>,
    standby: Arc<ForestSourceStandby>,
    placement_revision: u64,
    completion: ForestProjectionCompletion,
}

#[derive(Clone)]
enum ForestProjectionCompletion {
    Renderer(StaticMeshPrimaryPacket, StaticMeshRangeFrontier),
    #[cfg(test)]
    Test,
}

#[derive(Default, Resource)]
pub(crate) struct ForestProjectionCache {
    attempted: Option<StandbyAttempt>,
    pub(crate) current: Option<ForestResidualProjection>,
}

type TextureStamp = (AssetId<Image>, TextureId, u32);

#[derive(PartialEq, Eq)]
struct AssetStamp {
    mesh: [Option<AssetId<Mesh>>; 3],
    mesh_tainted: bool,
    texture: Option<(Option<TextureStamp>, bool)>,
}

struct StandbyAttempt {
    partition: Arc<ForestSourcePartition>,
    eye: Entity,
    room: Entity,
    coverage: ForestSourceCoverage,
    bindings: Vec<(Entity, u64)>,
    assets: Vec<AssetStamp>,
    reusable: Option<Arc<ForestSourceStandby>>,
}

impl ForestProjectionCache {
    /// Called by the active primary owner only after checking the current authored
    /// cut and its exact previously completed renderer packet.
    pub(crate) fn select(
        &mut self,
        cut: &ForestMainCut<'_>,
        partition: &Arc<ForestSourcePartition>,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
        slots: &ModelSlots,
        grant: ForestStandbyGrant,
    ) -> Option<()> {
        if !partition.coverage.same_members(cut.coverage) {
            return None;
        }
        let source = partition.current(stream, cut.packet, cut.room, cut.space)?;
        let bindings = source.binding_revisions(stream, cut.eye)?;
        let assets = cut
            .packet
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
                })
            })
            .collect::<Option<Vec<_>>>()?;
        if !self.attempted.as_ref().is_some_and(|attempt| {
            Arc::ptr_eq(&attempt.partition, partition)
                && attempt.eye == cut.eye
                && attempt.room == cut.room
                && attempt.coverage == cut.coverage
                && attempt.bindings == bindings
                && attempt.assets == assets
        }) {
            let reusable = ForestSourceStandby::prepare(
                cut, source, stream, geometry, textures, materials, slots, grant,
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
                    ready = reusable.is_some(),
                    finer_allocations,
                    retained_bytes = reusable.as_ref().map(|hold| hold.retained_bytes),
                    "forest source standby"
                );
            }
            self.attempted = Some(StandbyAttempt {
                partition: partition.clone(),
                eye: cut.eye,
                room: cut.room,
                coverage: cut.coverage,
                bindings,
                assets,
                reusable,
            });
        }
        let attempt = self.attempted.as_mut()?;
        let standby = attempt.reusable.as_ref()?;
        if !standby.is_current(stream, geometry, textures, materials) {
            // Retain the rejected generation key. It must not rescan the
            // covered draws until the published bindings or asset identity moves.
            attempt.reusable = None;
            return None;
        }
        self.current = Some(ForestResidualProjection {
            partition: partition.clone(),
            standby: standby.clone(),
            placement_revision: stream.placement_revision,
            completion: ForestProjectionCompletion::Renderer(
                cut.renderer_packet.clone(),
                cut.renderer_frontier,
            ),
        });
        Some(())
    }

    pub(crate) fn withdraw(&mut self) {
        self.current = None;
        self.attempted = None;
    }

    pub(crate) fn revoke_current(&mut self) {
        self.current = None;
        if let Some(attempt) = &mut self.attempted {
            attempt.reusable = None;
        }
    }
}

/// Visits of the actual selected iterators, including each proxy texture bound.
/// The caller owns reporting and keeps secondary consumers in their own fields.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ForestProjectionVisits {
    pub main_original_demand_subjects: usize,
    pub main_residual_demand_subjects: usize,
    pub main_proxy_texture_bounds: usize,
    pub main_original_binding_draws: usize,
    pub main_residual_binding_draws: usize,
    pub main_original_color_draws: usize,
    pub main_residual_color_draws: usize,
    pub reflected_demand_subjects: usize,
    pub portal_demand_subjects: usize,
    pub shared_binding_draws: usize,
    pub shadow_shared_binding_draws: usize,
}

impl ForestSourceStandby {
    /// Amortized handover work. Every covered source draw must already have
    /// its confirmed authored mesh and exact current material tail.
    /// Independent renderer readiness still decides when to select the packet.
    fn prepare(
        cut: &ForestMainCut<'_>,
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
            materials: BTreeMap::new(),
            proxy_textures: Vec::new(),
            retained_bytes: 0,
        };
        for (index, draw) in source.replaced_draws(stream)?.enumerate() {
            if index >= grant.max_source_draws {
                return None;
            }
            let bucket = cut.packet.buckets().get(draw.bucket)?;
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
                out.retained_bytes = charge(out.retained_bytes, bytes, grant.max_retained_bytes)?;
                entry.insert(MeshStandby {
                    handle: mesh.clone(),
                    reserved_bytes: bytes,
                });
            }
            let material = materials.get(draw.material)?;
            let alpha = match bucket.alpha {
                BaseAlpha::Opaque {} => AlphaMode::Opaque,
                BaseAlpha::Mask { cutoff } => AlphaMode::Mask(cutoff),
                BaseAlpha::Blend { .. } => return None,
            };
            if material.alpha_mode != alpha {
                return None;
            }
            let texture_slot = if let Some((texture, _)) = &bucket.texture {
                let slot = *slots.textures.get(&texture.id)?;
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
                    let tail = TextureLayout::new(texture.width, texture.height)?.tail(mip)?;
                    out.retained_bytes = charge(
                        out.retained_bytes,
                        tail.range.end - tail.range.start,
                        grant.max_retained_bytes,
                    )?;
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
        for bucket in cut.packet.buckets() {
            let Some((texture, _)) = &bucket.texture else {
                continue;
            };
            let slot = *slots.textures.get(&texture.id)?;
            let mut add = |bounds| {
                out.proxy_textures.push((
                    slot,
                    SubjectBounds::authored_mesh(Transform::IDENTITY, bounds),
                ));
            };
            match cut.coverage {
                ForestSourceCoverage::Parent => {
                    if let Some(bounds) = bucket.parent.bounds {
                        add(bounds);
                    }
                }
                ForestSourceCoverage::Children(selected) => {
                    for (child, selected) in bucket.children.iter().zip(selected) {
                        if selected && let Some(bounds) = child.bounds {
                            add(bounds);
                        }
                    }
                }
            }
        }
        Some(out)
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

fn charge(current: u64, bytes: u64, limit: u64) -> Option<u64> {
    current.checked_add(bytes).filter(|&next| next <= limit)
}

impl ForestResidualProjection {
    #[cfg(test)]
    pub(super) fn test_partition(partition: Arc<ForestSourcePartition>, stream: &Stream) -> Self {
        Self {
            partition,
            standby: Arc::new(ForestSourceStandby {
                meshes: BTreeMap::new(),
                textures: BTreeMap::new(),
                materials: BTreeMap::new(),
                proxy_textures: Vec::new(),
                retained_bytes: 0,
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
                #[cfg(test)]
                ForestProjectionCompletion::Test => true,
            }
    }

    pub(super) fn same_coverage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.partition, &other.partition) && Arc::ptr_eq(&self.standby, &other.standby)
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

    /// Only main-eye code uses this result. The stock full index/draw list
    /// remains available for other consumers and for pages outside the scope.
    pub(crate) fn page(&self, id: PlacementPageId, root: Entity) -> Option<&ForestPageResidual> {
        self.partition.page_at(id, root)
    }

    /// Merge these slots into the existing main coarse-presence floor.
    pub(crate) fn coarse_meshes(&self) -> impl Iterator<Item = usize> + '_ {
        self.standby.meshes.keys().map(|&(slot, _)| slot)
    }

    /// The normal texture stream merges these floors with residual and secondary
    /// pixels. The standby floor keeps the existing authored tail required by stock.
    pub(crate) fn project_textures(
        &self,
        view: &TextureView,
        visits: &mut ForestProjectionVisits,
        mut demand: impl FnMut(usize, u32),
    ) {
        for (&slot, texture) in &self.standby.textures {
            demand(slot, texture.pixels);
        }
        for (slot, bounds) in &self.standby.proxy_textures {
            visits.main_proxy_texture_bounds += 1;
            if let Some(pixels) = view.pixels(bounds) {
                demand(*slot, pixels);
            }
        }
    }
}
