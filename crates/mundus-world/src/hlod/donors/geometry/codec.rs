//! Persistent authored references and instance membership for compact geometry.

use std::io::{self, Write};

use super::*;
use crate::hlod::donors::{ResolvedDonors, recipe_fingerprint};
use crate::placement_pages::placement_cell;
use crate::{Record, decode};

pub const FORMAT_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Fingerprint {
    fn from(value: ResourceFingerprint) -> Self {
        Self {
            len: value.len,
            digest: value.digest,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    id: PlacementPageId,
    bounds: Bounds,
    body: Fingerprint,
    placements: usize,
    bases: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Donor {
    base: String,
    mesh_lod: usize,
    first_mip: Option<u32>,
    geometry: [u8; 32],
    material: [u8; 32],
    build: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TerrainBody {
    address: (u8, [u32; 2]),
    key: String,
    body: Fingerprint,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Group {
    cell: HlodGroupCell,
    bases: GroupPlacementBases,
}

fn terrain_tag(address: TerrainAddress) -> (u8, [u32; 2]) {
    match address {
        TerrainAddress::Page(coord, TerrainLod::Coarse) => (0, coord),
        TerrainAddress::Page(coord, TerrainLod::Fine) => (1, coord),
        TerrainAddress::Tile(tile) => (1 + tile.level, tile.coord),
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    world: String,
    space: String,
    requested: Bounds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<Group>,
    footprint: Bounds,
    recipe: [u8; 32],
    owners: Vec<Owner>,
    donors: Vec<Donor>,
    terrain: Vec<TerrainBody>,
    environment: Option<Fingerprint>,
    terrain_appearance: Option<[u8; 32]>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    version: u32,
    inputs: Inputs,
    batches: Vec<Vec<DonorInstances>>,
    grass_patches: Vec<GrassPatch>,
}

#[derive(Serialize)]
struct ReferenceView<'a> {
    version: u32,
    inputs: &'a Inputs,
    batches: Vec<&'a [DonorInstances]>,
    grass_patches: &'a [GrassPatch],
}

impl Record for Reference {
    const CURRENT_VERSION: u32 = FORMAT_VERSION;
    const NAME: &'static str = "compact planar donor reference";

    fn version(&self) -> u32 {
        self.version
    }
}

/// Current packed metadata proof. Preparing it reads no placement, geometry, texture
/// or environment payload. The owner still proves that its roster is sufficient
/// for any concrete render-pass substitution.
pub struct ReferencePlan<'a> {
    pages: &'a PlacementPages,
    recipe: DonorRecipe<'a>,
    selections: BTreeMap<String, (usize, u32)>,
    donors: Option<ResolvedDonors<'a>>,
    terrain_policy: Option<TerrainPolicy<'a>>,
    inputs: Inputs,
    fingerprint: [u8; 32],
}

pub fn plan<'a>(
    pages: &'a PlacementPages,
    scope: Bounds,
    recipe: DonorRecipe<'a>,
    select: impl FnMut(&str) -> Option<(usize, u32)>,
    terrain_policy: Option<TerrainPolicy<'a>>,
    budget: &mut HlodReadBudget,
) -> Result<Option<ReferencePlan<'a>>, WorldError> {
    plan_from(
        pages,
        scope,
        PlacementSource::Overlapping,
        recipe,
        select,
        terrain_policy,
        budget,
    )
}

/// Reference all selected placements belonging to this group. Placement poses
/// determine membership, including for meshes that extend outside the group.
pub fn plan_group<'a>(
    pages: &'a PlacementPages,
    cell: HlodGroupCell,
    bases: &GroupPlacementBases,
    recipe: DonorRecipe<'a>,
    select: impl FnMut(&str) -> Option<(usize, u32)>,
    budget: &mut HlodReadBudget,
) -> Result<Option<ReferencePlan<'a>>, WorldError> {
    let scope = cell.bounds(pages.space().bounds).ok_or_else(|| {
        invalid(format!(
            "HLOD group {cell:?} has no bounds inside its space"
        ))
    })?;
    plan_from(
        pages,
        scope,
        PlacementSource::Group(cell, bases),
        recipe,
        select,
        None,
        budget,
    )
}

fn plan_from<'a>(
    pages: &'a PlacementPages,
    scope: Bounds,
    source: PlacementSource<'_>,
    recipe: DonorRecipe<'a>,
    mut select: impl FnMut(&str) -> Option<(usize, u32)>,
    terrain_policy: Option<TerrainPolicy<'a>>,
    budget: &mut HlodReadBudget,
) -> Result<Option<ReferencePlan<'a>>, WorldError> {
    validate_id(recipe.name)?;
    validate_id(recipe.profile)?;
    let (vfs, world) = pages.derived_source();
    if recipe.version == 0
        || !vfs.is_packed_snapshot()
        || !pages.space().bounds.contains(scope.min)
        || !pages.space().bounds.contains(scope.max)
        || scope
            .min
            .into_iter()
            .zip(scope.max)
            .any(|(min, max)| min >= max)
    {
        return Err(invalid(
            "invalid compact donor reference plan source or scope",
        ));
    }
    if source.group().is_none() && pages.terrain_layout().is_some() && terrain_policy.is_none() {
        return Ok(None);
    }
    let mut footprint = scope;
    let mut owners = Vec::new();
    let mut bases = BTreeSet::new();
    for page in source.owners(pages, scope) {
        let body = budget.page_fingerprint(pages, page.id)?;
        for axis in [0, 2] {
            footprint.min[axis] = footprint.min[axis].min(page.bounds.min[axis]);
            footprint.max[axis] = footprint.max[axis].max(page.bounds.max[axis]);
        }
        bases.extend(
            page.bases
                .iter()
                .map(String::as_str)
                .filter(|base| source.includes(base)),
        );
        owners.push(Owner {
            id: page.id,
            bounds: page.bounds,
            body: body.into(),
            placements: page.placement_count,
            bases: page.bases.clone(),
        });
    }
    let mut selections = BTreeMap::new();
    let mut requests = Vec::new();
    for base in bases {
        let Some((mesh_lod, texture_first_mip)) = select(base) else {
            return Ok(None);
        };
        selections.insert(base.into(), (mesh_lod, texture_first_mip));
        requests.push(DonorSelection {
            base,
            mesh_lod,
            texture_first_mip,
        });
    }
    let donors = if requests.is_empty() {
        None
    } else {
        let resolved = DonorResolver::new(vfs, world).resolve(
            DonorMaterial::Albedo,
            recipe,
            requests,
            budget,
        )?;
        let DonorCoverage::Resolved(resolved) = resolved else {
            return Ok(None);
        };
        Some(resolved)
    };
    let donor_metadata = donors
        .iter()
        .flat_map(ResolvedDonors::inputs)
        .map(|input| Donor {
            base: input.base().id.clone(),
            mesh_lod: input.mesh().level,
            first_mip: input.texture().map(|texture| texture.first_mip),
            geometry: input.geometry_fingerprint(),
            material: input.material_fingerprint(),
            build: input.build_fingerprint(),
        })
        .collect();
    let mut terrain = Vec::new();
    let mut environment = None;
    let mut terrain_appearance = None;
    if let (Some(layout), Some(policy)) = (pages.terrain_layout(), terrain_policy) {
        let appearance = policy.appearance;
        if !appearance.grass_halo_meters.is_finite()
            || appearance.grass_halo_meters < 0.0
            || appearance
                .colors_linear
                .values()
                .flatten()
                .any(|c| !(0.0..=1.0).contains(c))
        {
            return Err(invalid("invalid compact donor terrain appearance policy"));
        }
        for address in terrain_addresses(layout, footprint, policy.detail)? {
            let (key, len) = address.resource(layout, &pages.space().id)?;
            let body = budget.fingerprint(vfs, &key)?;
            if body.len != len {
                return Err(invalid("compact donor terrain winner has the wrong length"));
            }
            terrain.push(TerrainBody {
                address: terrain_tag(address),
                key,
                body: body.into(),
            });
        }
        terrain_appearance = Some(recipe_fingerprint(
            "mundus-world:compact-donor-terrain-policy:v1",
            &(
                layout,
                appearance.source_fingerprint,
                appearance.colors_linear,
                appearance.grass_halo_meters,
            ),
        )?);
        if !terrain.is_empty() {
            environment = pages.environment_fingerprint()?.map(Fingerprint::from);
        }
    }
    let inputs = Inputs {
        world: world.id.clone(),
        space: pages.space().id.clone(),
        requested: scope,
        group: match source {
            PlacementSource::Overlapping => None,
            PlacementSource::Group(cell, bases) => Some(Group {
                cell,
                bases: bases.clone(),
            }),
        },
        footprint,
        recipe: recipe_fingerprint("mundus-world:compact-donor-recipe:v1", &recipe)?,
        owners,
        donors: donor_metadata,
        terrain,
        environment,
        terrain_appearance,
    };
    let fingerprint = recipe_fingerprint(
        "mundus-world:compact-donor-reference-inputs:v1",
        &(FORMAT_VERSION, &inputs),
    )?;
    Ok(Some(ReferencePlan {
        pages,
        recipe,
        selections,
        donors,
        terrain_policy,
        inputs,
        fingerprint,
    }))
}

impl ReferencePlan<'_> {
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    /// Placement input proof for an owned-group product. Empty groups have no
    /// product to publish. Mixed pages are authenticated as whole source shards.
    pub fn group_placement_fingerprint(&self) -> Result<Option<[u8; 32]>, WorldError> {
        if self.inputs.owners.is_empty() || self.inputs.group.is_none() {
            return Ok(None);
        }
        recipe_fingerprint(
            "mundus-world:hlod-group-placement-inputs:v1",
            &(&self.inputs.group, &self.inputs.owners),
        )
        .map(Some)
    }

    fn placement_source(&self) -> PlacementSource<'_> {
        self.inputs
            .group
            .as_ref()
            .map_or(PlacementSource::Overlapping, |group| {
                PlacementSource::Group(group.cell, &group.bases)
            })
    }

    pub fn build(&self, grant: DonorReadGrant) -> Result<GeometryProduct, WorldError> {
        match build_from(
            self.pages,
            self.inputs.requested,
            self.placement_source(),
            self.recipe,
            |base| self.selections.get(base).copied(),
            self.terrain_policy,
            PartialCoverage::Reject,
            grant,
        )? {
            GeometryBuild::Product(mut product) => {
                product.reference_inputs = Some(self.fingerprint);
                Ok(product)
            }
            GeometryBuild::Uncovered(gaps) => {
                Err(invalid(format!("uncovered compact donor inputs: {gaps:?}")))
            }
        }
    }

    /// Write only authenticated roster references. Geometry and RGB/alpha payloads stay in the source pack.
    pub fn write_reference(
        &self,
        product: &GeometryProduct,
        output: &mut dyn Write,
        max_bytes: u64,
    ) -> Result<(), WorldError> {
        if !product.gaps.is_empty()
            || product.scope != self.inputs.requested
            || product.group != self.placement_source().group()
            || product.reference_inputs != Some(self.fingerprint)
            || product.pages.len() != self.inputs.owners.len()
            || product.donors.len() != self.inputs.donors.len()
            || product.terrain.len() != self.inputs.terrain.len()
        {
            return Err(invalid(
                "compact donor product does not match its reference plan",
            ));
        }
        for (page, owner) in product.pages.iter().zip(&self.inputs.owners) {
            if page.id != owner.id
                || page.source_placements != owner.placements
                || page.payload_digest != blake3::Hash::from(owner.body.digest).to_hex().as_str()
            {
                return Err(invalid("compact donor product placement owner changed"));
            }
        }
        for (donor, expected) in product.donors.iter().zip(&self.inputs.donors) {
            if donor.base.id != expected.base || donor.data.build_fingerprint != expected.build {
                return Err(invalid("compact donor product material or mesh changed"));
            }
        }
        self.check_terrain(&product.terrain)?;
        // An authenticated product may be re-encoded. This compact form carries no raster state.
        let body = ReferenceView {
            version: Reference::CURRENT_VERSION,
            inputs: &self.inputs,
            batches: product
                .pages
                .iter()
                .map(|page| page.batches.as_slice())
                .collect(),
            grass_patches: product
                .terrain_appearance
                .as_ref()
                .map_or(&[], |appearance| appearance.grass_patches.as_slice()),
        };
        self.check_batches(body.batches.iter().copied())?;
        let mut output = LimitedWrite {
            output,
            remaining: max_bytes,
        };
        serde_json::to_writer(&mut output, &body).map_err(|source| WorldError::Json {
            record: Reference::NAME,
            source,
        })
    }

    /// Verify the cache manifest body digest before consuming the cached, authored roster.
    /// Meshes, textures and terrain are materialized from the current packed winners.
    pub fn reopen(
        &self,
        bytes: &[u8],
        expected: ResourceFingerprint,
        max_reference_bytes: u64,
        grant: DonorReadGrant,
    ) -> Result<GeometryProduct, WorldError> {
        let len = bytes.len() as u64;
        if len > max_reference_bytes || len != expected.len {
            return Err(invalid(
                "compact donor reference size exceeds its grant or receipt",
            ));
        }
        if blake3::hash(bytes).as_bytes() != &expected.digest {
            return Err(invalid("compact donor reference body digest mismatch"));
        }
        let mut budget = Budget {
            remaining: grant.max_payload_bytes,
            buffers: grant.max_buffer_bytes.min(isize::MAX as u64),
            reads: GeometryReads::default(),
        };
        budget.admit(
            0,
            len.checked_mul(4)
                .ok_or_else(|| invalid("compact donor reference buffers overflow"))?,
        )?;
        let reference: Reference = decode(bytes)?;
        if reference.inputs != self.inputs {
            return Err(invalid(
                "compact donor reference is stale for the effective inputs",
            ));
        }
        self.check_batches(reference.batches.iter().map(Vec::as_slice))?;
        if self.inputs.terrain.is_empty() && !reference.grass_patches.is_empty() {
            return Err(invalid(
                "compact donor reference carries grass without terrain",
            ));
        }
        let mut patch_ids = BTreeSet::new();
        for patch in &reference.grass_patches {
            validate_id(&patch.id)?;
            patch.validate()?;
            patch.check_bounds(self.pages.space())?;
            if !patch_ids.insert(&patch.id) {
                return Err(invalid("compact donor reference repeats a grass patch"));
            }
        }
        let pages = self
            .inputs
            .owners
            .iter()
            .zip(reference.batches)
            .map(|(owner, batches)| InstancePage {
                id: owner.id,
                payload_digest: blake3::Hash::from(owner.body.digest).to_hex().to_string(),
                source_placements: owner.placements,
                batches,
            })
            .collect();
        let donors = self
            .donors
            .iter()
            .flat_map(ResolvedDonors::inputs)
            .map(|input| read_donor(input, &mut budget))
            .collect::<Result<_, _>>()?;
        let mut terrain = Vec::new();
        let mut gaps = Vec::new();
        let terrain_appearance = if let (Some(layout), Some(policy)) =
            (self.pages.terrain_layout(), self.terrain_policy)
        {
            Some(terrain_inputs(
                self.pages,
                layout,
                self.inputs.footprint,
                policy,
                &mut terrain,
                &mut gaps,
                &mut budget,
                Some(reference.grass_patches),
            )?)
        } else {
            None
        };
        self.check_terrain(&terrain)?;
        if !gaps.is_empty() {
            return Err(invalid(format!(
                "compact donor reference has uncovered terrain: {gaps:?}"
            )));
        }
        Ok(GeometryProduct {
            scope: self.inputs.requested,
            group: self.placement_source().group(),
            pages,
            donors,
            terrain,
            terrain_appearance,
            reads: budget.reads,
            gaps,
            reference_inputs: Some(self.fingerprint),
        })
    }

    fn check_terrain(&self, terrain: &[TerrainGeometry]) -> Result<(), WorldError> {
        if terrain.len() != self.inputs.terrain.len()
            || terrain
                .iter()
                .zip(&self.inputs.terrain)
                .any(|(terrain, expected)| {
                    terrain_tag(terrain.address) != expected.address
                        || terrain.resource != expected.key
                        || Fingerprint::from(terrain.fingerprint) != expected.body
                })
        {
            return Err(invalid(
                "compact donor reference terrain provenance changed",
            ));
        }
        Ok(())
    }

    fn check_batches<'a>(
        &self,
        pages: impl ExactSizeIterator<Item = &'a [DonorInstances]>,
    ) -> Result<(), WorldError> {
        if pages.len() != self.inputs.owners.len() {
            return Err(invalid(
                "compact donor reference has the wrong owner roster",
            ));
        }
        let mut seen = BTreeSet::new();
        let source = self.placement_source();
        for (batches, owner) in pages.zip(&self.inputs.owners) {
            let mut count = 0usize;
            let mut prev = None;
            let mut bases = BTreeSet::new();
            for batch in batches {
                let donor = self.inputs.donors.get(batch.donor).ok_or_else(|| {
                    invalid("compact donor reference uses an unknown batch donor")
                })?;
                if batch.placements.is_empty() || prev.is_some_and(|idx| idx >= batch.donor) {
                    return Err(invalid(
                        "compact donor reference batches are empty or unordered",
                    ));
                }
                prev = Some(batch.donor);
                bases.insert(donor.base.as_str());
                if !batch
                    .placements
                    .windows(2)
                    .all(|pair| pair[0].id < pair[1].id)
                {
                    return Err(invalid("compact donor reference placements are unordered"));
                }
                for placed in &batch.placements {
                    validate_id(&placed.id)?;
                    let placement = Placement {
                        id: String::new(),
                        pose: placed.pose,
                        base: String::new(),
                        marker: None,
                        origin: None,
                    };
                    if !placed.pose.is_valid()
                        || placement_cell(&placement) != owner.id.cell
                        || !seen.insert(placed.id.as_str())
                    {
                        return Err(invalid(
                            "compact donor reference contains invalid or duplicate placement",
                        ));
                    }
                    count = count.checked_add(1).ok_or_else(|| {
                        invalid("compact donor reference placement count overflow")
                    })?;
                }
            }
            let selected = owner
                .bases
                .iter()
                .map(String::as_str)
                .filter(|base| source.includes(base));
            let whole_page = owner.bases.iter().all(|base| source.includes(base));
            // Mixed shards supply a whole-body fingerprint and a base list.
            // Their filtered roster is authenticated by the committed reference body.
            if count > owner.placements
                || (whole_page && count != owner.placements)
                || !bases.into_iter().eq(selected)
            {
                return Err(invalid(
                    "compact donor reference roster does not cover its placement owner",
                ));
            }
        }
        Ok(())
    }
}

struct LimitedWrite<'a> {
    output: &'a mut dyn Write,
    remaining: u64,
}

impl Write for LimitedWrite<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other(
                "compact donor reference exceeds its write grant",
            ));
        }
        let written = self.output.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests;
