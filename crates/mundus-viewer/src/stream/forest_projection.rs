//! Main-eye demand and the source fallback retained while its packet is selected.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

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
    /// Revision of the actual published source bindings, owned by the binding
    /// system. It must change when any covered Mesh3d binding changes.
    pub source_binding_revision: u64,
}

pub(crate) struct ForestStandbyGrant {
    pub max_source_draws: usize,
    pub max_retained_bytes: u64,
}

struct MeshStandby {
    handle: Handle<Mesh>,
    level: usize,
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
pub(crate) struct ForestSourceStandby {
    partition: Weak<()>,
    eye: Entity,
    room: Entity,
    coverage: ForestSourceCoverage,
    source_binding_revision: u64,
    meshes: BTreeMap<usize, MeshStandby>,
    textures: BTreeMap<usize, TextureStandby>,
    materials: BTreeMap<AssetId<StandardMaterial>, MaterialStandby>,
    proxy_textures: Vec<(usize, SubjectBounds)>,
    retained_bytes: u64,
}

pub(crate) enum ForestMainProjection<'a> {
    Source,
    Residual(ForestResidualProjection<'a>),
}

pub(crate) struct ForestResidualProjection<'a> {
    source: CurrentForestSource<'a>,
    standby: &'a ForestSourceStandby,
}

/// Visits of the actual selected iterators, including each proxy texture bound.
/// The caller owns reporting and keeps secondary consumers in their own fields.
#[derive(Debug, Default)]
pub(crate) struct ForestProjectionVisits {
    pub main_demand_subjects: usize,
    pub main_proxy_texture_bounds: usize,
    pub main_binding_draws: usize,
    pub main_color_draws: usize,
    pub reflected_demand_subjects: usize,
    pub portal_demand_subjects: usize,
    pub shared_binding_draws: usize,
    pub shadow_draws: usize,
}

impl ForestSourceStandby {
    /// Amortized handover work. Every covered source draw must already have
    /// its confirmed ordinary coarse mesh and exact current material tail.
    /// Independent renderer readiness still decides when to select the packet.
    pub(crate) fn prepare(
        cut: &ForestMainCut<'_>,
        partition: &ForestSourcePartition,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
        slots: &ModelSlots,
        grant: ForestStandbyGrant,
    ) -> Option<Self> {
        if !partition.coverage.same_members(cut.coverage) {
            return None;
        }
        let source = partition.current(stream, cut.packet, cut.room, cut.space)?;
        let mut out = Self {
            partition: Arc::downgrade(partition.generation()),
            eye: cut.eye,
            room: cut.room,
            coverage: cut.coverage,
            source_binding_revision: cut.source_binding_revision,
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
            let level = geometry.coarse(mesh_slot);
            if geometry.shadow_mesh_bytes_tainted(mesh_slot) {
                return None;
            }
            let mesh = geometry.confirmed_asset(&bucket.mesh.id, level)?;
            if draw.mesh != Some(mesh.id()) {
                return None;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = out.meshes.entry(mesh_slot) {
                out.retained_bytes = charge(
                    out.retained_bytes,
                    bucket.mesh.geometry_bytes(level)?,
                    grant.max_retained_bytes,
                )?;
                entry.insert(MeshStandby {
                    handle: mesh.clone(),
                    level,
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

    pub(crate) fn retained_bytes(&self) -> u64 {
        self.retained_bytes
    }

    fn is_current(
        &self,
        cut: &ForestMainCut<'_>,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> bool {
        self.eye == cut.eye
            && self.room == cut.room
            && self.coverage == cut.coverage
            && self.source_binding_revision == cut.source_binding_revision
            && self.meshes.iter().all(|(&slot, mesh)| {
                !geometry.shadow_mesh_bytes_tainted(slot)
                    && geometry
                        .confirmed_asset(geometry.asset_name(slot), mesh.level)
                        .is_some_and(|handle| handle.id() == mesh.handle.id())
            })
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

    /// The caller first checks the current packet/eye selection and current renderer
    /// admission. A completed earlier frontier is advisory. Source readiness must
    /// survive an immediate paint back to stock independently of that receipt.
    pub(crate) fn projection<'a>(
        &'a self,
        cut: &ForestMainCut<'_>,
        partition: &'a ForestSourcePartition,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> ForestMainProjection<'a> {
        if self.partition.as_ptr() != Arc::as_ptr(partition.generation())
            || !self.is_current(cut, geometry, textures, materials)
            || !partition.coverage.same_members(cut.coverage)
        {
            return ForestMainProjection::Source;
        }
        match partition.current(stream, cut.packet, cut.room, cut.space) {
            Some(source) => ForestMainProjection::Residual(ForestResidualProjection {
                source,
                standby: self,
            }),
            None => ForestMainProjection::Source,
        }
    }
}

fn charge(current: u64, bytes: u64, limit: u64) -> Option<u64> {
    current.checked_add(bytes).filter(|&next| next <= limit)
}

impl ForestResidualProjection<'_> {
    pub(crate) fn applies(&self, stream: &Stream) -> bool {
        self.source.applies(stream)
    }

    /// Only main-eye code uses this result. The stock full index/draw list
    /// remains available for other consumers and for pages outside the scope.
    pub(crate) fn page(&self, id: PlacementPageId, root: Entity) -> Option<&ForestPageResidual> {
        self.source.page(id, root)
    }

    /// Merge these slots into the existing main coarse-presence floor.
    pub(crate) fn coarse_meshes(&self) -> impl Iterator<Item = usize> + '_ {
        self.standby.meshes.keys().copied()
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
