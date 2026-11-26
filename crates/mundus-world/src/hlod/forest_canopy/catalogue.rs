//! Discover and authenticate cooked regions without reopening visual tiers.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{
    ForestCanopyMesh, ForestCanopyProxy, ForestCanopyQuality, NodeTierPayload, NodeTierPlan,
    Record, ResourceFingerprint, WorldError, invalid, tier_fingerprint, valid_mesh,
};
use crate::hlod::donors::{DonorCoverage, DonorMaterial, DonorSelection};
use crate::hlod::forest_geometry::FAR_FOREST_LEVELS;
use crate::hlod::node_packet::codec::NodePacketSource;
use crate::hlod::node_packet::tier::NodeTierSlab;
use crate::hlod::node_packet::union;
use crate::hlod::service::HlodProductTarget;
use crate::hlod::{HlodLevel, HlodNode, HlodReadBudget};
use crate::{Bounds, PlacementPageId, PlacementPages, validate_id};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ForestCanopyPage {
    pub id: PlacementPageId,
    pub body: ResourceFingerprint,
}

/// Every non-marker placement of this base in the certified source cell.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestCanopyBase {
    pub id: String,
    pub rows: u32,
}

/// A complete placement-page roster and its selected canopy cohorts.
#[derive(Clone, Debug)]
pub struct ForestCanopyCell {
    pub cell: [i128; 2],
    /// Conservative caster bounds. An empty cohort contributes no caster.
    pub bounds: Bounds,
    pub pages: Arc<[ForestCanopyPage]>,
    pub bases: Vec<ForestCanopyBase>,
}

/// One qualified region with a checked mesh and current source coverage.
#[derive(Clone, Debug)]
pub struct ForestCanopyRegion {
    pub mesh: ForestCanopyMesh,
    pub quality: ForestCanopyQuality,
    node: HlodNode,
    fingerprint: ResourceFingerprint,
    source_bounds: Bounds,
    cells: Vec<ForestCanopyCell>,
}

impl ForestCanopyRegion {
    pub fn node(&self) -> HlodNode {
        self.node
    }

    pub fn fingerprint(&self) -> ResourceFingerprint {
        self.fingerprint
    }

    pub fn source_bounds(&self) -> Bounds {
        self.source_bounds
    }

    pub fn cells(&self) -> &[ForestCanopyCell] {
        &self.cells
    }
}

/// Current ready regions from one immutable node packet store.
pub struct ForestCanopyCatalogue {
    regions: Vec<ForestCanopyRegion>,
    source_index: ResourceFingerprint,
    retained_bytes: u64,
}

impl ForestCanopyCatalogue {
    pub fn regions(&self) -> &[ForestCanopyRegion] {
        &self.regions
    }

    pub fn source_index(&self) -> ResourceFingerprint {
        self.source_index
    }

    pub fn retained_bytes(&self) -> u64 {
        self.retained_bytes
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanopyCatalogueRecord {
    version: u32,
    pub(crate) target: HlodProductTarget,
    pub(crate) recipe: NodeTierPayload,
    regions: Vec<RegionRecord>,
}

impl Record for CanopyCatalogueRecord {
    const NAME: &'static str = "forest canopy catalogue";
    const CURRENT_VERSION: u32 = 1;

    fn version(&self) -> u32 {
        self.version
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegionRecord {
    width: u32,
    cell: [i128; 2],
    source_bounds: Bounds,
    mesh: ForestCanopyMesh,
    quality: ForestCanopyQuality,
    fingerprint: NodeTierPayload,
    cells: Vec<CellRecord>,
    donors: Vec<DonorRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CellRecord {
    cell: [i128; 2],
    bounds: Bounds,
    pages: Vec<PageRecord>,
    bases: Vec<ForestCanopyBase>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageRecord {
    shard: u64,
    body: NodeTierPayload,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DonorRecord {
    id: String,
    fingerprint: [u8; 32],
}

/// Publishable standalone coverage from an authenticated fitted product and
/// the exact slabs consumed by its cooker.
pub struct ForestCanopyRegionBuild(RegionRecord);

impl ForestCanopyRegionBuild {
    pub fn from_cooked(
        proxy: &ForestCanopyProxy,
        plan: &NodeTierPlan,
        slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    ) -> Result<Self, WorldError> {
        if proxy.node() != plan.node()
            || proxy.request() != plan.request()
            || proxy.tier != tier_fingerprint(plan)?
        {
            return Err(invalid("canopy coverage requires its current cooked tier"));
        }
        let source_bounds = plan
            .bounds()
            .ok_or_else(|| invalid("canopy coverage has no caster bounds"))?;
        let slabs = plan
            .slabs()
            .iter()
            .map(|receipt| {
                let node = HlodNode::new(HlodLevel::Cell256, receipt.cell)?;
                slabs
                    .get(&node)
                    .filter(|slab| {
                        slab.receipt() == receipt && slab.packet().matches_request(plan.request())
                    })
                    .map(Arc::as_ref)
                    .ok_or_else(|| invalid("canopy coverage requires its exact source slabs"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut selected = vec![BTreeMap::<u32, u32>::new(); slabs.len()];
        let mut cell_bounds = vec![None; slabs.len()];
        for &ordinal in &proxy.source_draws {
            let draw = plan
                .draws()
                .get(ordinal as usize)
                .ok_or_else(|| invalid("canopy coverage has an invalid source draw"))?;
            for run in &draw.runs {
                let slab = run.slab as usize;
                cell_bounds[slab] = union(cell_bounds[slab], Some(run.bounds));
                let packet = slabs[slab].packet();
                for member in &packet.members()[run.rows.start as usize..run.rows.end as usize] {
                    *selected[slab].entry(member.base).or_default() += 1;
                }
            }
        }
        let mut donors = BTreeMap::new();
        let mut cells = Vec::with_capacity(slabs.len());
        for ((slab, counts), bounds) in slabs.into_iter().zip(selected).zip(cell_bounds) {
            let packet = slab.packet();
            let mut complete = vec![0u32; packet.bases().len()];
            for member in packet.members() {
                complete[member.base as usize] += 1;
            }
            let mut bases = Vec::with_capacity(counts.len());
            for (slot, rows) in counts {
                let base = &packet.bases()[slot as usize];
                if complete[slot as usize] != rows {
                    return Err(invalid("canopy source does not cover a whole base cohort"));
                }
                if donors
                    .insert(base.id.clone(), base.donor_fingerprint)
                    .is_some_and(|previous| previous != base.donor_fingerprint)
                {
                    return Err(invalid("canopy donor proof differs across source cells"));
                }
                bases.push(ForestCanopyBase {
                    id: base.id.clone(),
                    rows,
                });
            }
            cells.push(CellRecord {
                cell: packet.parent().xz(),
                bounds: bounds.unwrap_or(source_bounds),
                pages: packet
                    .shards()
                    .iter()
                    .map(|proof| PageRecord {
                        shard: proof.page.shard,
                        body: proof.body.into(),
                    })
                    .collect(),
                bases,
            });
        }
        let record = RegionRecord {
            width: proxy.node().level().width_meters(),
            cell: proxy.node().xz(),
            source_bounds,
            mesh: proxy.mesh.clone(),
            quality: proxy.quality,
            fingerprint: proxy.fingerprint().into(),
            cells,
            donors: donors
                .into_iter()
                .map(|(id, fingerprint)| DonorRecord { id, fingerprint })
                .collect(),
        };
        record.validate()?;
        Ok(Self(record))
    }
}

impl CanopyCatalogueRecord {
    pub(crate) fn new(target: HlodProductTarget, recipe: ResourceFingerprint) -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            target,
            recipe: recipe.into(),
            regions: Vec::new(),
        }
    }

    pub(crate) fn update(
        &mut self,
        regions: Vec<ForestCanopyRegionBuild>,
        replace: Option<HlodNode>,
    ) -> Result<(), WorldError> {
        if let Some(node) = replace {
            if regions
                .iter()
                .any(|region| region.0.address() != address(node))
            {
                return Err(invalid("canopy catalogue patch contains a foreign region"));
            }
            self.regions
                .retain(|region| region.address() != address(node));
        } else {
            self.regions.clear();
        }
        self.regions
            .extend(regions.into_iter().map(|region| region.0));
        self.regions.sort_unstable_by_key(RegionRecord::address);
        if !self.regions.is_sorted_by(|a, b| a.address() < b.address()) {
            return Err(invalid("canopy catalogue has duplicate region addresses"));
        }
        for region in &self.regions {
            region.validate()?;
        }
        Ok(())
    }

    pub(crate) fn open(
        self,
        source: NodePacketSource<'_>,
        mut mesh_current: impl FnMut(HlodNode, &ForestCanopyMesh) -> Result<bool, WorldError>,
    ) -> Result<ForestCanopyCatalogue, WorldError> {
        if !source.resolver.matches_packed_placements(source.pages)
            || !self.regions.is_sorted_by(|a, b| a.address() < b.address())
        {
            return Err(invalid(
                "canopy catalogue requires ordered regions and the current packed source",
            ));
        }
        let mut bodies: BTreeMap<_, Arc<[ForestCanopyPage]>> = BTreeMap::new();
        let mut donor_fingerprints = BTreeMap::new();
        let present_bases: BTreeSet<_> = source
            .pages
            .source()
            .1
            .base_objects
            .iter()
            .map(|base| base.id.as_str())
            .collect();
        let mut regions = Vec::new();
        for record in self.regions {
            let node = record.validate()?;
            let mut current = true;
            for donor in &record.donors {
                let actual = match donor_fingerprints.entry(donor.id.clone()) {
                    std::collections::btree_map::Entry::Occupied(slot) => *slot.get(),
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        let fingerprint = if source.recipe.bases.contains(&donor.id)
                            && present_bases.contains(donor.id.as_str())
                        {
                            current_donor(source, &donor.id)?
                        } else {
                            None
                        };
                        *slot.insert(fingerprint)
                    }
                };
                if actual != Some(donor.fingerprint) {
                    current = false;
                    break;
                }
            }
            if !current || !mesh_current(node, &record.mesh)? {
                continue;
            }
            let mut cells = Vec::with_capacity(record.cells.len());
            for cell in record.cells {
                let pages = match bodies.entry(cell.cell) {
                    std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(current_pages(source.pages, cell.cell)?)
                    }
                };
                if !same_pages(pages, &cell.pages) {
                    current = false;
                    break;
                }
                cells.push(ForestCanopyCell {
                    cell: cell.cell,
                    bounds: cell.bounds,
                    pages: Arc::clone(pages),
                    bases: cell.bases,
                });
            }
            if current {
                regions.push(ForestCanopyRegion {
                    mesh: record.mesh,
                    quality: record.quality,
                    node,
                    fingerprint: resource(record.fingerprint),
                    source_bounds: record.source_bounds,
                    cells,
                });
            }
        }
        Ok(ForestCanopyCatalogue {
            source_index: source.pages.index_fingerprint(),
            retained_bytes: catalogue_bytes(&regions),
            regions,
        })
    }
}

impl RegionRecord {
    fn address(&self) -> (u32, [i128; 2]) {
        (self.width, self.cell)
    }

    fn validate(&self) -> Result<HlodNode, WorldError> {
        let level = FAR_FOREST_LEVELS
            .into_iter()
            .find(|level| level.width_meters() == self.width)
            .ok_or_else(|| invalid("invalid forest canopy catalogue region width"))?;
        let node = HlodNode::new(level, self.cell)?;
        let span = i128::from(self.width / HlodLevel::Cell256.width_meters());
        if !valid_mesh(node, &self.mesh, &self.quality)
            || !(0..3).all(|axis| {
                self.source_bounds.min[axis].is_finite()
                    && self.source_bounds.max[axis].is_finite()
                    && self.source_bounds.min[axis] <= self.source_bounds.max[axis]
            })
            || self.fingerprint.len == 0
            || self.cells.len() != (span * span) as usize
            || !self.cells.is_sorted_by(|a, b| a.cell < b.cell)
            || self.donors.is_empty()
            || !self.donors.is_sorted_by(|a, b| a.id < b.id)
        {
            return Err(invalid("invalid forest canopy catalogue region"));
        }
        let mut selected = BTreeSet::new();
        for cell in &self.cells {
            if cell.cell.map(|axis| axis.div_euclid(span)) != self.cell
                || !(0..3).all(|axis| {
                    self.source_bounds.min[axis] <= cell.bounds.min[axis]
                        && cell.bounds.min[axis] <= cell.bounds.max[axis]
                        && cell.bounds.max[axis] <= self.source_bounds.max[axis]
                })
                || !cell.pages.is_sorted_by(|a, b| a.shard < b.shard)
                || !cell.bases.is_sorted_by(|a, b| a.id < b.id)
                || cell.pages.iter().any(|page| page.body.len == 0)
                || cell.pages.is_empty() && !cell.bases.is_empty()
            {
                return Err(invalid("invalid forest canopy catalogue source cell"));
            }
            for base in &cell.bases {
                validate_id(&base.id)?;
                if base.rows == 0 {
                    return Err(invalid("invalid forest canopy catalogue source count"));
                }
                selected.insert(base.id.as_str());
            }
        }
        if !selected
            .into_iter()
            .eq(self.donors.iter().map(|donor| donor.id.as_str()))
        {
            return Err(invalid(
                "canopy donors differ from the region source cohorts",
            ));
        }
        Ok(node)
    }
}

fn address(node: HlodNode) -> (u32, [i128; 2]) {
    (node.level().width_meters(), node.xz())
}

fn current_pages(
    pages: &PlacementPages,
    cell: [i128; 2],
) -> Result<Arc<[ForestCanopyPage]>, WorldError> {
    let index = pages.pages();
    let start = index.partition_point(|page| page.id.cell < cell);
    index[start..]
        .iter()
        .take_while(|page| page.id.cell == cell)
        .map(|page| {
            Ok(ForestCanopyPage {
                id: page.id,
                body: pages.page_fingerprint(page.id, 0)?.fingerprint,
            })
        })
        .collect()
}

fn same_pages(actual: &[ForestCanopyPage], claims: &[PageRecord]) -> bool {
    actual
        .iter()
        .map(|page| (page.id.shard, page.body.into()))
        .eq(claims.iter().map(|page| (page.shard, page.body)))
}

fn current_donor(source: NodePacketSource<'_>, id: &str) -> Result<Option<[u8; 32]>, WorldError> {
    let DonorCoverage::Resolved(donors) = source.resolver.resolve(
        DonorMaterial::FullSurface,
        source.recipe.donor,
        [DonorSelection {
            base: id,
            mesh_lod: source.recipe.donor.tier as usize,
            texture_first_mip: 0,
        }],
        &mut HlodReadBudget::new(0),
    )?
    else {
        return Ok(None);
    };
    Ok(donors
        .inputs()
        .first()
        .map(|donor| donor.build_fingerprint()))
}

fn resource(body: NodeTierPayload) -> ResourceFingerprint {
    ResourceFingerprint {
        len: body.len,
        digest: body.digest,
    }
}

fn catalogue_bytes(regions: &Vec<ForestCanopyRegion>) -> u64 {
    let mut bytes =
        size_of::<ForestCanopyCatalogue>() + regions.capacity() * size_of::<ForestCanopyRegion>();
    let mut shared = BTreeSet::new();
    for region in regions {
        bytes +=
            region.mesh.key.capacity() + region.cells.capacity() * size_of::<ForestCanopyCell>();
        for cell in &region.cells {
            if shared.insert(cell.cell) {
                bytes += 2 * size_of::<usize>() + size_of_val(cell.pages.as_ref());
            }
            bytes += cell.bases.capacity() * size_of::<ForestCanopyBase>();
            bytes += cell
                .bases
                .iter()
                .map(|base| base.id.capacity())
                .sum::<usize>();
        }
    }
    bytes as u64
}
