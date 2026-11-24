//! Bounded CPU geometry assembled from authoritative placement and terrain pages.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;

use mundus_vfs::{ResourceFingerprint, Vfs};

pub mod codec;

use serde::{Deserialize, Serialize};

use super::super::HlodGroupCell;
use super::{
    DonorCoverage, DonorRead, DonorReadGrant, DonorRecipe, DonorResolver, DonorSelection,
    HlodReadBudget, ResolvedDonor, UncoveredReason,
};
use crate::{
    BaseObject, Bounds, GrassPatch, Placement, PlacementPage, PlacementPageId, PlacementPages,
    Pose, TerrainLayout, TerrainLod, TerrainPage, TerrainTile, TerrainVertex, TextureAsset,
    WorldError, invalid, resource_io, validate_id,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerrainDetail {
    Pages(TerrainLod),
    Overview(u8),
}

/// The effective colors and grass evaluation policy belong to the source owner.
#[derive(Clone, Copy)]
pub struct TerrainAppearance<'a> {
    pub colors_linear: &'a BTreeMap<u16, [f32; 3]>,
    pub grass_halo_meters: f32,
    pub source_fingerprint: [u8; 32],
}

#[derive(Clone, Copy)]
pub struct TerrainPolicy<'a> {
    pub detail: TerrainDetail,
    pub appearance: TerrainAppearance<'a>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartialCoverage {
    Reject,
    Preview,
}

#[derive(Debug, Eq, PartialEq)]
pub enum CoverageGap {
    MissingSelection(String),
    UnsupportedBase(String, UncoveredReason),
    TerrainPolicyMissing,
    TerrainMaterialMissing(u16),
}

pub enum GeometryBuild {
    Product(GeometryProduct),
    Uncovered(Vec<CoverageGap>),
}

pub struct GeometryProduct {
    scope: Bounds,
    group: Option<HlodGroupCell>,
    pages: Vec<InstancePage>,
    donors: Vec<DonorGeometry>,
    terrain: Vec<TerrainGeometry>,
    terrain_appearance: Option<TerrainAppearanceInputs>,
    reads: GeometryReads,
    gaps: Vec<CoverageGap>,
    reference_inputs: Option<[u8; 32]>,
}

impl GeometryProduct {
    pub fn scope(&self) -> Bounds {
        self.scope
    }

    pub fn group(&self) -> Option<HlodGroupCell> {
        self.group
    }

    pub fn pages(&self) -> &[InstancePage] {
        &self.pages
    }

    pub fn donors(&self) -> &[DonorGeometry] {
        &self.donors
    }

    pub fn terrain(&self) -> &[TerrainGeometry] {
        &self.terrain
    }

    pub fn terrain_appearance(&self) -> Option<&TerrainAppearanceInputs> {
        self.terrain_appearance.as_ref()
    }

    pub fn reads(&self) -> &GeometryReads {
        &self.reads
    }

    pub fn coverage_gaps(&self) -> &[CoverageGap] {
        &self.gaps
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstancePage {
    pub id: PlacementPageId,
    pub payload_digest: String,
    pub source_placements: usize,
    pub batches: Vec<DonorInstances>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DonorInstances {
    pub donor: usize,
    pub placements: Vec<DonorInstance>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DonorInstance {
    pub id: String,
    pub pose: Pose,
}

pub struct DonorGeometry {
    pub base: BaseObject,
    pub mesh_lod: usize,
    pub texture: Option<(TextureAsset, u32)>,
    pub data: DonorRead,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerrainAddress {
    Page([u32; 2], TerrainLod),
    /// Uniform overview level with its canonical unstitched indices.
    Tile(TerrainTile),
}

pub struct TerrainGeometry {
    pub address: TerrainAddress,
    pub resource: String,
    pub fingerprint: ResourceFingerprint,
    pub page: TerrainPage,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainAppearanceInputs {
    pub colors_linear: BTreeMap<u16, [f32; 3]>,
    pub grass_patches: Vec<GrassPatch>,
    pub grass_halo_meters: f32,
    pub source_fingerprint: [u8; 32],
}

#[derive(Default, Debug)]
pub struct GeometryReads {
    pub placement_bytes: u64,
    pub mesh_bytes: u64,
    pub texture_bytes: u64,
    pub terrain_bytes: u64,
    pub environment_bytes: u64,
    /// Bound on logical working buffers, excluding allocator slack and VFS scratch.
    pub buffer_bound_bytes: u64,
}

struct Budget {
    remaining: u64,
    buffers: u64,
    reads: GeometryReads,
}

impl Budget {
    fn admit(&mut self, payload: u64, buffers: u64) -> Result<(), WorldError> {
        self.remaining = self
            .remaining
            .checked_sub(payload)
            .ok_or_else(|| invalid("compact donor geometry payload grant exhausted"))?;
        self.buffers = self
            .buffers
            .checked_sub(buffers)
            .ok_or_else(|| invalid("compact donor geometry buffer grant exhausted"))?;
        self.reads.buffer_bound_bytes += buffers;
        Ok(())
    }
}

/// Authored bases participating in an exact placement group representation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "BTreeSet<String>")]
pub struct GroupPlacementBases(BTreeSet<String>);

impl GroupPlacementBases {
    pub fn contains(&self, base: &str) -> bool {
        self.0.contains(base)
    }
}

impl TryFrom<BTreeSet<String>> for GroupPlacementBases {
    type Error = WorldError;

    fn try_from(bases: BTreeSet<String>) -> Result<Self, Self::Error> {
        if bases.is_empty() {
            return Err(invalid("HLOD placement group requires authored base IDs"));
        }
        for base in &bases {
            validate_id(base)?;
        }
        Ok(Self(bases))
    }
}

#[derive(Clone, Copy)]
enum PlacementSource<'a> {
    Overlapping,
    Group(HlodGroupCell, &'a GroupPlacementBases),
}

impl PlacementSource<'_> {
    fn group(self) -> Option<HlodGroupCell> {
        match self {
            Self::Overlapping => None,
            Self::Group(cell, _) => Some(cell),
        }
    }

    fn includes(self, base: &str) -> bool {
        match self {
            Self::Overlapping => true,
            Self::Group(_, bases) => bases.contains(base),
        }
    }

    fn owners(self, pages: &PlacementPages, scope: Bounds) -> impl Iterator<Item = &PlacementPage> {
        let (overlapping, owned_cells) = match self {
            Self::Overlapping => (Some(pages.overlapping(scope)), [None; 4]),
            Self::Group(HlodGroupCell::Cell(cell), _) => (None, [Some(cell), None, None, None]),
            Self::Group(HlodGroupCell::Parent([x, z]), _) => (
                None,
                // A parent clipped to a finite f32 space is well within this range.
                [
                    [2 * x, 2 * z],
                    [2 * x, 2 * z + 1],
                    [2 * x + 1, 2 * z],
                    [2 * x + 1, 2 * z + 1],
                ]
                .map(Some),
            ),
        };
        let page_index = pages.pages();
        let owned = owned_cells.into_iter().flatten().flat_map(move |cell| {
            let start = page_index.partition_point(|page| page.id.cell < cell);
            page_index[start..]
                .iter()
                .take_while(move |page| page.id.cell == cell)
        });
        overlapping
            .into_iter()
            .flatten()
            .chain(owned)
            .filter(move |page| page.bases.iter().any(|base| self.includes(base)))
    }
}

/// Assemble current cooked sources. Page owners are kept whole so a cross-cell
/// instance cannot be lost when an owner batch is eventually replaced.
pub fn build(
    pages: &PlacementPages,
    scope: Bounds,
    recipe: DonorRecipe<'_>,
    select: impl FnMut(&str) -> Option<(usize, u32)>,
    terrain_policy: Option<TerrainPolicy<'_>>,
    partial: PartialCoverage,
    grant: DonorReadGrant,
) -> Result<GeometryBuild, WorldError> {
    build_from(
        pages,
        scope,
        PlacementSource::Overlapping,
        recipe,
        select,
        terrain_policy,
        partial,
        grant,
    )
}

fn build_from(
    pages: &PlacementPages,
    scope: Bounds,
    source: PlacementSource<'_>,
    recipe: DonorRecipe<'_>,
    mut select: impl FnMut(&str) -> Option<(usize, u32)>,
    terrain_policy: Option<TerrainPolicy<'_>>,
    partial: PartialCoverage,
    grant: DonorReadGrant,
) -> Result<GeometryBuild, WorldError> {
    if scope
        .min
        .into_iter()
        .zip(scope.max)
        .any(|(a, b)| !a.is_finite() || !b.is_finite() || a >= b)
    {
        return Err(invalid("invalid compact donor geometry scope"));
    }
    if !pages.space().bounds.contains(scope.min) || !pages.space().bounds.contains(scope.max) {
        return Err(invalid(
            "compact donor geometry scope is outside its source space",
        ));
    }
    let (vfs, world) = pages.source();
    if !vfs.is_packed_snapshot() {
        return Err(invalid(
            "compact donor geometry requires a current cooked pack snapshot",
        ));
    }
    let mut budget = Budget {
        remaining: grant.max_payload_bytes,
        buffers: grant.max_buffer_bytes.min(isize::MAX as u64),
        reads: GeometryReads::default(),
    };
    let owners = source
        .owners(pages, scope)
        .map(|page| {
            let entries = (page.bases.len() as u64)
                .checked_mul(size_of::<&str>() as u64)
                .and_then(|bytes| bytes.checked_add(size_of::<&crate::PlacementPage>() as u64))
                .ok_or_else(|| invalid("placement owner metadata size overflow"))?;
            budget.admit(0, entries)?;
            Ok(page)
        })
        .collect::<Result<Vec<_>, WorldError>>()?;
    let all_bases = owners
        .iter()
        .flat_map(|page| page.bases.iter().map(String::as_str))
        .filter(|base| source.includes(base))
        .collect::<BTreeSet<_>>();
    let mut gaps = Vec::new();
    let resolver = DonorResolver::new(vfs, world);
    let mut selections = Vec::new();
    for base in all_bases {
        let Some((mesh_lod, texture_first_mip)) = select(base) else {
            gaps.push(CoverageGap::MissingSelection(base.into()));
            continue;
        };
        let selection = DonorSelection {
            base,
            mesh_lod,
            texture_first_mip,
        };
        match resolver.select(selection)? {
            Ok(_) => selections.push(selection),
            Err(reason) => gaps.push(CoverageGap::UnsupportedBase(base.into(), reason)),
        }
    }
    if source.group().is_none() && pages.terrain_layout().is_some() && terrain_policy.is_none() {
        gaps.push(CoverageGap::TerrainPolicyMissing);
    }
    if partial == PartialCoverage::Reject && !gaps.is_empty() {
        return Ok(GeometryBuild::Uncovered(gaps));
    }

    let mut donors = Vec::new();
    let mut donor_by_base = BTreeMap::new();
    if !selections.is_empty() {
        let DonorCoverage::Resolved(resolved) =
            resolver.resolve(recipe, selections, &mut HlodReadBudget::new(0))?
        else {
            return Err(invalid("compact donor roster changed while resolving"));
        };
        for input in resolved.inputs() {
            donor_by_base.insert(input.base().id.clone(), donors.len());
            donors.push(read_donor(input, &mut budget)?);
        }
    }

    let mut instance_pages = Vec::new();
    let mut seen = BTreeSet::new();
    let mut footprint = scope;
    for owner in owners {
        for axis in [0, 2] {
            footprint.min[axis] = footprint.min[axis].min(owner.bounds.min[axis]);
            footprint.max[axis] = footprint.max[axis].max(owner.bounds.max[axis]);
        }
        let bytes = owner.byte_len();
        let buffers = (owner.placement_count as u64)
            .checked_mul((size_of::<Placement>() + size_of::<DonorInstance>()) as u64)
            .and_then(|overhead| bytes.checked_mul(4)?.checked_add(overhead))
            .ok_or_else(|| invalid("placement owner buffer size overflow"))?;
        budget.admit(bytes, buffers)?;
        let mut batches: BTreeMap<usize, Vec<DonorInstance>> = BTreeMap::new();
        for placement in pages.read_page(owner.id)? {
            if !source.includes(&placement.base) {
                continue;
            }
            if !seen.insert(placement.id.clone()) {
                return Err(invalid(format!(
                    "duplicate compact donor placement {}",
                    placement.id
                )));
            }
            if let Some(&donor) = donor_by_base.get(&placement.base) {
                batches.entry(donor).or_default().push(DonorInstance {
                    id: placement.id,
                    pose: placement.pose,
                });
            }
        }
        budget.reads.placement_bytes += bytes;
        instance_pages.push(InstancePage {
            id: owner.id,
            payload_digest: owner.payload_digest().into(),
            source_placements: owner.placement_count,
            batches: batches
                .into_iter()
                .map(|(donor, placements)| DonorInstances { donor, placements })
                .collect(),
        });
    }

    let mut terrain = Vec::new();
    let terrain_appearance =
        if let (Some(layout), Some(policy)) = (pages.terrain_layout(), terrain_policy) {
            let appearance = terrain_inputs(
                pages,
                layout,
                footprint,
                policy,
                &mut terrain,
                &mut gaps,
                &mut budget,
                None,
            )?;
            Some(appearance)
        } else {
            None
        };
    if partial == PartialCoverage::Reject && !gaps.is_empty() {
        return Ok(GeometryBuild::Uncovered(gaps));
    }
    Ok(GeometryBuild::Product(GeometryProduct {
        scope,
        group: source.group(),
        pages: instance_pages,
        donors,
        terrain,
        terrain_appearance,
        reads: budget.reads,
        gaps,
        reference_inputs: None,
    }))
}

fn read_donor(input: &ResolvedDonor<'_>, budget: &mut Budget) -> Result<DonorGeometry, WorldError> {
    let logical = input
        .mesh()
        .payload
        .selected_len()
        .checked_add(
            input
                .texture()
                .map_or(0, |texture| texture.payload.selected_len()),
        )
        .and_then(|n| n.checked_mul(2))
        .ok_or_else(|| invalid("compact donor geometry buffer size overflow"))?;
    let data = input.read(DonorReadGrant {
        max_payload_bytes: budget.remaining,
        max_buffer_bytes: budget.buffers,
    })?;
    budget.admit(
        data.mesh_payload_bytes_read + data.texture_payload_bytes_read,
        logical,
    )?;
    budget.reads.mesh_bytes += data.mesh_payload_bytes_read;
    budget.reads.texture_bytes += data.texture_payload_bytes_read;
    Ok(DonorGeometry {
        base: input.base().clone(),
        mesh_lod: input.mesh().level,
        texture: input
            .texture()
            .map(|texture| (texture.asset.clone(), texture.first_mip)),
        data,
    })
}

fn terrain_inputs(
    pages: &PlacementPages,
    layout: &TerrainLayout,
    scope: Bounds,
    policy: TerrainPolicy<'_>,
    output: &mut Vec<TerrainGeometry>,
    gaps: &mut Vec<CoverageGap>,
    budget: &mut Budget,
    cached_grass: Option<Vec<GrassPatch>>,
) -> Result<TerrainAppearanceInputs, WorldError> {
    let (vfs, _) = pages.source();
    if !policy.appearance.grass_halo_meters.is_finite() || policy.appearance.grass_halo_meters < 0.0
    {
        return Err(invalid("invalid compact donor terrain grass halo"));
    }
    let mut materials = BTreeSet::new();
    let mut appearance_bounds = [[f32::INFINITY; 2], [f32::NEG_INFINITY; 2]];
    for address in terrain_addresses(layout, scope, policy.detail)? {
        let (resource, bytes) = address.resource(layout, &pages.space().id)?;
        let fingerprint = vfs
            .resource_fingerprint(&resource, 0)
            .map_err(|error| resource_io(&resource, error))?
            .fingerprint;
        let decoded_bound =
            bytes / 18 * (size_of::<TerrainVertex>() as u64 + 6 * size_of::<u32>() as u64);
        budget.admit(bytes, bytes + decoded_bound)?;
        let read = vfs
            .read_range_exact_measured(&resource, 0..bytes, bytes)
            .map_err(|error| resource_io(&resource, error))?;
        if fingerprint.len != bytes || read.payload_bytes_read != bytes {
            return Err(invalid("compact donor terrain byte count mismatch"));
        }
        let page = match address {
            TerrainAddress::Page(coord, lod) => layout.decode_page(coord, lod, &read.bytes)?,
            TerrainAddress::Tile(tile) => layout.decode_tile(tile, 0, &read.bytes)?,
        };
        for vertex in &page.vertices {
            if !pages.space().bounds.contains(vertex.position) {
                return Err(invalid("compact donor terrain vertex outside its space"));
            }
            materials.insert(vertex.material);
            for axis in 0..2 {
                let value = vertex.position[axis * 2];
                appearance_bounds[0][axis] = appearance_bounds[0][axis].min(value);
                appearance_bounds[1][axis] = appearance_bounds[1][axis].max(value);
            }
        }
        budget.reads.terrain_bytes += read.payload_bytes_read;
        output.push(TerrainGeometry {
            address,
            resource,
            fingerprint,
            page,
        });
    }
    let mut colors_linear = BTreeMap::new();
    for id in materials {
        if let Some(&color) = policy.appearance.colors_linear.get(&id)
            && color.into_iter().all(|value| (0.0..=1.0).contains(&value))
        {
            colors_linear.insert(id, color);
        } else {
            gaps.push(CoverageGap::TerrainMaterialMissing(id));
        }
    }
    let grass = if let Some(grass) = cached_grass {
        grass
    } else if !output.is_empty() {
        let bytes = pages.environment_byte_len();
        budget.admit(
            bytes,
            bytes
                .checked_mul(4)
                .ok_or_else(|| invalid("terrain appearance buffer size overflow"))?,
        )?;
        let halo = policy.appearance.grass_halo_meters;
        let grass = pages
            .read_metadata()?
            .grass_patches
            .into_iter()
            .filter(|patch| {
                (0..2).all(|axis| {
                    patch.min[axis] < appearance_bounds[1][axis] + halo
                        && patch.max[axis] > appearance_bounds[0][axis] - halo
                })
            })
            .collect();
        budget.reads.environment_bytes += bytes;
        grass
    } else {
        Vec::new()
    };
    Ok(TerrainAppearanceInputs {
        colors_linear,
        grass_patches: grass,
        grass_halo_meters: policy.appearance.grass_halo_meters,
        source_fingerprint: policy.appearance.source_fingerprint,
    })
}

impl TerrainAddress {
    fn resource(self, layout: &TerrainLayout, space: &str) -> Result<(String, u64), WorldError> {
        let (key, len) = match self {
            Self::Page(coord, lod) => (
                TerrainLayout::key(space, coord, lod),
                layout.byte_len(coord, lod),
            ),
            Self::Tile(tile) => (
                TerrainLayout::tile_key(space, tile),
                layout.tile_byte_len(tile),
            ),
        };
        Ok((
            key,
            len.ok_or_else(|| invalid("invalid compact donor terrain address"))?,
        ))
    }
}

fn terrain_addresses(
    layout: &TerrainLayout,
    scope: Bounds,
    detail: TerrainDetail,
) -> Result<impl Iterator<Item = TerrainAddress>, WorldError> {
    let count = layout.page_counts();
    let page_range = |axis: usize| {
        let world_axis = axis * 2;
        let bounds = |n| {
            let mut coord = [0; 2];
            coord[axis] = n;
            let [[x0, z0], [x1, z1]] = layout.page_bounds(coord).expect("validated axis page");
            ([x0, z0][axis], [x1, z1][axis])
        };
        first_page(count[axis], |n| bounds(n).1 > scope.min[world_axis])
            ..first_page(count[axis], |n| bounds(n).0 >= scope.max[world_axis])
    };
    let ranges = [page_range(0), page_range(1)];
    let range = match detail {
        TerrainDetail::Pages(_) => ranges.clone(),
        TerrainDetail::Overview(level)
            if layout
                .overview_root()
                .is_some_and(|root| (1..=root.level).contains(&level)) =>
        {
            let stride = 1u32 << level;
            ranges
                .each_ref()
                .map(|pages| pages.start / stride..pages.end.div_ceil(stride))
        }
        TerrainDetail::Overview(_) => {
            return Err(invalid("invalid compact donor terrain overview level"));
        }
    };
    let [x, z] = if ranges.iter().any(|range| range.is_empty()) {
        [0..0, 0..0]
    } else {
        range
    };
    Ok(z.flat_map(move |z| {
        x.clone().map(move |x| match detail {
            TerrainDetail::Pages(lod) => TerrainAddress::Page([x, z], lod),
            TerrainDetail::Overview(level) => TerrainAddress::Tile(TerrainTile {
                level,
                coord: [x, z],
            }),
        })
    }))
}

fn first_page(mut end: u32, predicate: impl Fn(u32) -> bool) -> u32 {
    let mut start = 0;
    while start < end {
        let midpoint = start + (end - start) / 2;
        if predicate(midpoint) {
            end = midpoint;
        } else {
            start = midpoint + 1;
        }
    }
    start
}

#[cfg(test)]
mod tests;
