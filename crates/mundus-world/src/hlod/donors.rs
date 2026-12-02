//! Effective authored inputs for a compact planar donor build.

pub mod geometry;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use mundus_vfs::{RangeRead, ResourceFingerprint, Vfs};
use serde::Serialize;

use super::HlodReadBudget;
use crate::records::GeometryLookup;
use crate::{
    BaseAlpha, BaseGeometry, BaseMaterial, BaseObject, MeshAsset, MeshGeometry, MeshLod, MipTail,
    TextureAsset, TextureLayout, WorldError, WorldIndex, invalid, resource_io, validate_id,
};

#[derive(Clone, Copy, Debug, Serialize)]
pub struct DonorRecipe<'a> {
    pub name: &'a str,
    pub version: u32,
    pub profile: &'a str,
    pub tier: u32,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct DonorSelection<'a> {
    pub base: &'a str,
    pub mesh_lod: usize,
    pub texture_first_mip: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UncoveredReason {
    Primitive,
    Skinned,
    Blended,
    MissingMeshLod,
    MaskWithoutTexture,
    MissingTextureMip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UncoveredDonor<'a> {
    pub selection: DonorSelection<'a>,
    pub reason: UncoveredReason,
}

/// Covers the supplied authored roster only. Its owner must establish that the roster
/// includes all required placements and other land geometry before replacing a group.
pub enum DonorCoverage<'a, 'request> {
    Resolved(ResolvedDonors<'a>),
    Uncovered(Vec<UncoveredDonor<'request>>),
}

pub struct ResolvedDonors<'a>(Vec<ResolvedDonor<'a>>);

impl<'a> ResolvedDonors<'a> {
    pub fn inputs(&self) -> &[ResolvedDonor<'a>] {
        &self.0
    }
}

/// Only inputs sampled by a consumer participate in its material identity.
#[derive(Clone, Copy)]
pub enum DonorMaterial {
    Albedo,
    FullSurface,
}

/// Resolved plan from a validated effective index and the VFS used to load it.
pub struct DonorResolver<'a> {
    vfs: &'a Vfs,
    world: &'a WorldIndex,
    geometry: GeometryLookup,
    textures: BTreeMap<&'a str, &'a TextureAsset>,
}

impl<'a> DonorResolver<'a> {
    pub fn new(vfs: &'a Vfs, world: &'a WorldIndex) -> Self {
        Self {
            vfs,
            world,
            geometry: world.geometry_lookup(),
            textures: world
                .textures
                .iter()
                .map(|asset| (asset.id.as_str(), asset))
                .collect(),
        }
    }

    pub(super) fn matches_packed_placements(&self, pages: &crate::PlacementPages) -> bool {
        let (vfs, world) = pages.derived_source();
        self.vfs.is_packed_snapshot()
            && std::ptr::eq(self.vfs, vfs)
            && std::ptr::eq(self.world, world.as_ref())
    }

    pub fn resolve<'request>(
        &self,
        material: DonorMaterial,
        recipe: DonorRecipe<'_>,
        roster: impl IntoIterator<Item = DonorSelection<'request>>,
        budget: &mut HlodReadBudget,
    ) -> Result<DonorCoverage<'a, 'request>, WorldError> {
        validate_id(recipe.name)?;
        validate_id(recipe.profile)?;
        if recipe.version == 0 {
            return Err(invalid(
                "compact planar donor recipe version must be positive",
            ));
        }
        let roster = roster.into_iter().collect::<BTreeSet<_>>();
        if roster.is_empty() {
            return Err(invalid("compact planar donor roster is empty"));
        }
        let mut selected = Vec::new();
        let mut uncovered = Vec::new();
        for selection in roster {
            match self.select(selection)? {
                Ok(source) => selected.push((selection, source)),
                Err(reason) => uncovered.push(UncoveredDonor { selection, reason }),
            }
        }
        if !uncovered.is_empty() {
            return Ok(DonorCoverage::Uncovered(uncovered));
        }
        let donors = selected
            .into_iter()
            .map(|(selection, source)| {
                self.fingerprint(material, recipe, selection, source, budget)
            })
            .collect::<Result<_, _>>()?;
        Ok(DonorCoverage::Resolved(ResolvedDonors(donors)))
    }

    fn select(
        &self,
        selection: DonorSelection<'_>,
    ) -> Result<Result<Selected<'a>, UncoveredReason>, WorldError> {
        let base = self
            .geometry
            .base(self.world, selection.base)
            .ok_or_else(|| invalid(format!("unknown planar donor base {}", selection.base)))?;
        let BaseGeometry::Mesh { mesh } = &base.geometry else {
            return Ok(Err(UncoveredReason::Primitive));
        };
        let mesh = self
            .geometry
            .mesh(self.world, mesh)
            .ok_or_else(|| invalid(format!("unknown planar donor mesh {mesh}")))?;
        if mesh.skin.is_some() {
            return Ok(Err(UncoveredReason::Skinned));
        }
        let Some(lod) = mesh.lods.get(selection.mesh_lod).copied() else {
            return Ok(Err(UncoveredReason::MissingMeshLod));
        };
        let surface = base.material_at(selection.mesh_lod);
        if matches!(surface.alpha, BaseAlpha::Blend { .. }) {
            return Ok(Err(UncoveredReason::Blended));
        }
        let Some(texture_id) = surface.base_color_texture else {
            return if matches!(surface.alpha, BaseAlpha::Mask { .. }) {
                Ok(Err(UncoveredReason::MaskWithoutTexture))
            } else {
                Ok(Ok(Selected {
                    base,
                    surface,
                    mesh,
                    lod,
                    texture: None,
                }))
            };
        };
        let asset = *self
            .textures
            .get(texture_id)
            .ok_or_else(|| invalid(format!("unknown planar donor texture {texture_id}")))?;
        let layout = asset
            .layout()
            .ok_or_else(|| invalid(format!("invalid planar donor texture layout {texture_id}")))?;
        let Some(tail) = layout.tail(selection.texture_first_mip) else {
            return Ok(Err(UncoveredReason::MissingTextureMip));
        };
        Ok(Ok(Selected {
            base,
            surface,
            mesh,
            lod,
            texture: Some((asset, layout, tail)),
        }))
    }

    fn fingerprint(
        &self,
        material: DonorMaterial,
        recipe: DonorRecipe<'_>,
        selection: DonorSelection<'_>,
        selected: Selected<'a>,
        budget: &mut HlodReadBudget,
    ) -> Result<ResolvedDonor<'a>, WorldError> {
        let Selected {
            base,
            surface,
            mesh,
            lod,
            texture,
        } = selected;
        let mesh_bytes = mesh
            .byte_len()
            .ok_or_else(|| invalid("invalid planar donor mesh length"))?;
        let mesh_range = mesh
            .range(selection.mesh_lod)
            .ok_or_else(|| invalid("invalid planar donor LOD range"))?;
        let payload = DonorPayload::resolve(self.vfs, &mesh.key, mesh_bytes, mesh_range, budget)?;
        let geometry_fingerprint = recipe_fingerprint(
            "mundus-world:planar-donor-geometry:v1",
            &(
                &mesh.id,
                &mesh.bounds,
                selection.mesh_lod,
                lod,
                payload.key(),
            ),
        )?;
        let mesh = DonorMesh {
            asset: mesh,
            level: selection.mesh_lod,
            lod,
            payload,
        };

        let texture = texture
            .map(|(asset, layout, tail)| {
                let payload = DonorPayload::resolve(
                    self.vfs,
                    &asset.key,
                    layout.byte_len(),
                    tail.range.clone(),
                    budget,
                )?;
                Ok::<_, WorldError>(DonorTexture {
                    asset,
                    layout,
                    first_mip: selection.texture_first_mip,
                    tail,
                    payload,
                })
            })
            .transpose()?;
        let texture_key = texture
            .as_ref()
            .map(|texture| (texture.asset, texture.first_mip, texture.payload.key()));
        // Compact planar radiance uses the albedo tail. Ordinary forest HLOD
        // shares the full surface material, so its bucket identity includes
        // the current packed normal and metallic/roughness bodies as well.
        let mut surface_texture = |id: Option<&str>| -> Result<_, WorldError> {
            id.map(|id| {
                let asset = *self
                    .textures
                    .get(id)
                    .ok_or_else(|| invalid(format!("unknown donor surface texture {id}")))?;
                let body = budget.fingerprint(self.vfs, &asset.key)?;
                if asset.layout().map(|layout| layout.byte_len()) != Some(body.len) {
                    return Err(invalid(format!(
                        "inconsistent donor texture length: {}",
                        asset.key
                    )));
                }
                Ok((asset, body))
            })
            .transpose()
        };
        let (normal, metallic_roughness) = match material {
            DonorMaterial::Albedo => (None, None),
            DonorMaterial::FullSurface => (
                surface_texture(surface.normal_texture)?,
                surface_texture(surface.metallic_roughness_texture)?,
            ),
        };
        fn surface_key(
            item: Option<(&TextureAsset, ResourceFingerprint)>,
        ) -> Option<(&TextureAsset, u64, [u8; 32])> {
            item.map(|(asset, body)| (asset, body.len, body.digest))
        }
        let material_fingerprint = recipe_fingerprint(
            "mundus-world:planar-donor-material:v2",
            &(
                surface.color,
                surface.alpha,
                texture_key,
                surface_key(normal),
                surface_key(metallic_roughness),
            ),
        )?;
        let build_fingerprint = recipe_fingerprint(
            "mundus-world:planar-donor-build:v1",
            &(recipe, geometry_fingerprint, material_fingerprint),
        )?;
        Ok(ResolvedDonor {
            vfs: self.vfs,
            base,
            surface,
            mesh,
            texture,
            geometry_fingerprint,
            material_fingerprint,
            build_fingerprint,
            normal,
            metallic_roughness,
        })
    }
}

struct Selected<'a> {
    base: &'a BaseObject,
    surface: BaseMaterial<'a>,
    mesh: &'a MeshAsset,
    lod: MeshLod,
    texture: Option<(&'a TextureAsset, TextureLayout, MipTail)>,
}

pub(super) fn recipe_fingerprint(
    domain: &'static str,
    value: &impl Serialize,
) -> Result<[u8; 32], WorldError> {
    let data = serde_json::to_vec(value).map_err(|source| WorldError::Json {
        record: domain,
        source,
    })?;
    Ok(blake3::derive_key(domain, &data))
}

/// Metadata of the winning resource and exact selected bytes. Whole resource fingerprints
/// conservatively invalidate every selection from a changed monolithic mesh or texture.
#[derive(Debug)]
pub struct DonorPayload<'a> {
    pub key: &'a str,
    pub resource: ResourceFingerprint,
    pub range: Range<u64>,
}

impl<'a> DonorPayload<'a> {
    fn resolve(
        vfs: &Vfs,
        key: &'a str,
        expected: u64,
        range: Range<u64>,
        budget: &mut HlodReadBudget,
    ) -> Result<Self, WorldError> {
        let resource = budget.fingerprint(vfs, key)?;
        if resource.len != expected || range.is_empty() || range.end > resource.len {
            return Err(invalid(format!("inconsistent planar donor payload {key}")));
        }
        Ok(Self {
            key,
            resource,
            range,
        })
    }

    fn key(&self) -> (&str, u64, [u8; 32], &Range<u64>) {
        (
            self.key,
            self.resource.len,
            self.resource.digest,
            &self.range,
        )
    }

    fn selected_len(&self) -> u64 {
        self.range.end - self.range.start
    }

    fn read_range(&self, packed: bool) -> Range<u64> {
        if packed {
            self.range.clone()
        } else {
            0..self.resource.len
        }
    }

    fn read(&self, vfs: &Vfs, packed: bool) -> Result<RangeRead, WorldError> {
        let mut read = vfs
            .read_range_exact_measured(self.key, self.read_range(packed), self.resource.len)
            .map_err(|error| resource_io(self.key, error))?;
        if !packed {
            if blake3::hash(&read.bytes).as_bytes() != &self.resource.digest {
                return Err(invalid(format!(
                    "planar donor changed after resolution: {}",
                    self.key
                )));
            }
            read.bytes = read.bytes[self.range.start as usize..self.range.end as usize].to_vec();
        }
        Ok(read)
    }
}

#[derive(Debug)]
pub struct DonorMesh<'a> {
    pub asset: &'a MeshAsset,
    pub level: usize,
    pub lod: MeshLod,
    pub payload: DonorPayload<'a>,
}

#[derive(Debug)]
pub struct DonorTexture<'a> {
    pub asset: &'a TextureAsset,
    pub layout: TextureLayout,
    pub first_mip: u32,
    pub tail: MipTail,
    pub payload: DonorPayload<'a>,
}

/// Fingerprinting alone does not read packed data or qualify a compiled representation.
pub struct ResolvedDonor<'a> {
    vfs: &'a Vfs,
    base: &'a BaseObject,
    surface: BaseMaterial<'a>,
    mesh: DonorMesh<'a>,
    texture: Option<DonorTexture<'a>>,
    pub normal: Option<(&'a TextureAsset, ResourceFingerprint)>,
    pub metallic_roughness: Option<(&'a TextureAsset, ResourceFingerprint)>,
    geometry_fingerprint: [u8; 32],
    material_fingerprint: [u8; 32],
    build_fingerprint: [u8; 32],
}

/// A one-donor payload grant. The allocation limit covers logical input and decoded
/// buffers, apart from VFS integrity scratch and allocator overhead.
#[derive(Clone, Copy, Debug)]
pub struct DonorReadGrant {
    pub max_payload_bytes: u64,
    pub max_buffer_bytes: u64,
}

#[derive(Debug)]
pub struct DonorRead {
    pub geometry_fingerprint: [u8; 32],
    pub material_fingerprint: [u8; 32],
    pub build_fingerprint: [u8; 32],
    pub geometry: MeshGeometry,
    pub texture_tail_rgba8: Option<Vec<u8>>,
    pub mesh_payload_bytes_read: u64,
    pub texture_payload_bytes_read: u64,
}

impl<'a> ResolvedDonor<'a> {
    pub fn base(&self) -> &'a BaseObject {
        self.base
    }
    pub fn material(&self) -> &BaseMaterial<'a> {
        &self.surface
    }
    pub fn mesh(&self) -> &DonorMesh<'a> {
        &self.mesh
    }
    pub fn texture(&self) -> Option<&DonorTexture<'a>> {
        self.texture.as_ref()
    }
    pub fn geometry_fingerprint(&self) -> [u8; 32] {
        self.geometry_fingerprint
    }
    pub fn material_fingerprint(&self) -> [u8; 32] {
        self.material_fingerprint
    }
    pub fn build_fingerprint(&self) -> [u8; 32] {
        self.build_fingerprint
    }

    /// Consume and independently verify the ranges declared at resolution.
    pub fn read(&self, grant: DonorReadGrant) -> Result<DonorRead, WorldError> {
        let packed = self.vfs.is_packed_snapshot();
        let mesh = &self.mesh.payload;
        let texture = self.texture.as_ref().map(|texture| &texture.payload);
        let (bound, buffers) = std::iter::once(mesh)
            .chain(texture)
            .try_fold((0u64, 0u64), |(bound, buffers), payload| {
                let range = payload.read_range(packed);
                let next_buffers = buffers
                    .checked_add(range.end - range.start)?
                    .checked_add(payload.selected_len())?;
                let next_bound =
                    bound.checked_add(Vfs::range_read_bound(range, payload.resource.len)?)?;
                Some((next_bound, next_buffers))
            })
            .ok_or_else(|| invalid("planar donor payload size overflow"))?;
        if bound > grant.max_payload_bytes
            || buffers > grant.max_buffer_bytes
            || buffers > isize::MAX as u64
        {
            return Err(invalid(format!(
                "planar donor {} requires up to {bound} payload bytes and {buffers} buffer bytes",
                self.base.id
            )));
        }
        let read = mesh.read(self.vfs, packed)?;
        let geometry = self.mesh.asset.decode_lod(self.mesh.level, &read.bytes)?;
        let mesh_payload_bytes_read = read.payload_bytes_read;
        drop(read);
        let texture = texture
            .map(|payload| payload.read(self.vfs, packed))
            .transpose()?;
        let texture_payload_bytes_read = texture.as_ref().map_or(0, |read| read.payload_bytes_read);
        Ok(DonorRead {
            geometry_fingerprint: self.geometry_fingerprint,
            material_fingerprint: self.material_fingerprint,
            build_fingerprint: self.build_fingerprint,
            geometry,
            texture_tail_rgba8: texture.map(|read| read.bytes),
            mesh_payload_bytes_read,
            texture_payload_bytes_read,
        })
    }
}

#[cfg(test)]
mod tests;
