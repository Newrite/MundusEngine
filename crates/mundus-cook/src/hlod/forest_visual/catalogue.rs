//! Spatial lookup for already cooked regional color products.

use std::{collections::BTreeMap, io::ErrorKind, path::Path};

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::{
    Bounds, Placement, PlacementPages, WorldError,
    hlod::{
        HlodLevel, HlodNode,
        forest_geometry::FAR_FOREST_LEVELS,
        forest_visual::geometry::{VISUAL_FOREST_GEOMETRY_VERSION, VisualForestMesh},
        node_packet::{
            NodeChildMembership,
            codec::{NodePacketIdentity, identity},
            tier::{NodeTierPayload, NodeTierPlan},
        },
    },
};
use serde::{Deserialize, Serialize};

use super::{VisualForestInput, decode_product, invalid, io, require_grant};

pub const KEY: &str = "forest-visual/v1/catalogue.json";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualForestCatalogue {
    version: u32,
    geometry_version: u32,
    world: String,
    space: String,
    placements: NodeTierPayload,
    geometry: NodeTierPayload,
    regions: Vec<VisualForestRegion>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualForestRegion {
    width: u32,
    cell: [i128; 2],
    source_bounds: Bounds,
    membership: NodeChildMembership,
    product: [u8; 32],
    body: NodeTierPayload,
    draws: Vec<usize>,
    cells: Vec<VisualForestCell>,
    #[serde(skip)]
    node: Option<HlodNode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualForestCell {
    xz: [i128; 2],
    donor_bases: Vec<String>,
    identity: NodePacketIdentity,
    source_rows: u32,
    placement_rows: u64,
}

impl VisualForestCell {
    pub fn xz(&self) -> [i128; 2] {
        self.xz
    }

    pub fn identity(&self) -> NodePacketIdentity {
        self.identity
    }

    /// Membership in the cooked canonical donor cohort under the exact
    /// placement snapshot checked by the catalogue reader. This is a planning
    /// predicate. Active ownership still requires the current packet and grant.
    pub fn contains(&self, placement: &Placement) -> bool {
        placement.marker.is_none() && self.donor_bases.binary_search(&placement.base).is_ok()
    }

    pub fn donor_bases(&self) -> &[String] {
        &self.donor_bases
    }

    pub fn source_rows(&self) -> u32 {
        self.source_rows
    }

    pub fn covers_entire_cell(&self) -> bool {
        u64::from(self.source_rows) == self.placement_rows
    }
}

impl VisualForestCatalogue {
    pub fn bytes(vfs: &Vfs) -> Result<Option<u64>, WorldError> {
        match vfs.resource_len(KEY) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io(KEY, error)),
        }
    }

    /// The winning packed placement index and independently checked geometry
    /// snapshot fence all metadata. A changed source falls back to tier planning.
    pub fn read(
        vfs: &Vfs,
        pages: &PlacementPages,
        geometry: ResourceFingerprint,
        max_bytes: u64,
    ) -> Result<Option<Self>, WorldError> {
        if !vfs.is_packed_snapshot() {
            return Ok(None);
        }
        let Some(len) = Self::bytes(vfs)? else {
            return Ok(None);
        };
        require_grant(KEY, len, max_bytes)?;
        let bytes = vfs
            .read_range_exact_measured(KEY, 0..len, len)
            .map_err(|error| io(KEY, error))?;
        let mut record: Self = serde_json::from_slice(&bytes.bytes)
            .map_err(|error| invalid(format!("invalid visual forest catalogue: {error}")))?;
        if record.version != VERSION || record.geometry_version != VISUAL_FOREST_GEOMETRY_VERSION {
            return Err(invalid("unsupported visual forest catalogue version"));
        }
        if record.world != pages.source().1.id
            || record.space != pages.space().id
            || record.placements != NodeTierPayload::from(pages.index_fingerprint())
            || record.geometry != NodeTierPayload::from(geometry)
        {
            return Ok(None);
        }
        let mut previous = None;
        for region in &mut record.regions {
            let node = region.validate(pages)?;
            if previous.is_some_and(|old| node <= old) {
                return Err(invalid(
                    "visual forest catalogue regions are not unique and ordered",
                ));
            }
            previous = Some(node);
            region.node = Some(node);
        }
        Ok(Some(record))
    }

    pub fn regions(&self) -> &[VisualForestRegion] {
        &self.regions
    }

    pub fn region(&self, node: HlodNode) -> Option<&VisualForestRegion> {
        let index = self
            .regions
            .binary_search_by_key(&node, VisualForestRegion::node)
            .ok()?;
        Some(&self.regions[index])
    }

    pub fn retained_bytes(&self) -> u64 {
        (size_of::<Self>()
            + self.world.capacity()
            + self.space.capacity()
            + self.regions.capacity() * size_of::<VisualForestRegion>()
            + self
                .regions
                .iter()
                .map(VisualForestRegion::heap_bytes)
                .sum::<usize>()) as u64
    }

    fn build(
        pages: &PlacementPages,
        geometry: ResourceFingerprint,
        regions: BTreeMap<HlodNode, VisualForestRegion>,
    ) -> Self {
        Self {
            version: VERSION,
            geometry_version: VISUAL_FOREST_GEOMETRY_VERSION,
            world: pages.source().1.id.clone(),
            space: pages.space().id.clone(),
            placements: pages.index_fingerprint().into(),
            geometry: geometry.into(),
            regions: regions.into_values().collect(),
        }
    }

    pub(crate) fn encode(
        pages: &PlacementPages,
        geometry: ResourceFingerprint,
        regions: BTreeMap<HlodNode, VisualForestRegion>,
    ) -> Result<Vec<u8>, WorldError> {
        serde_json::to_vec(&Self::build(pages, geometry, regions))
            .map_err(|error| invalid(format!("writing visual forest catalogue: {error}")))
    }

    pub(super) fn write(
        stage: &Path,
        pages: &PlacementPages,
        geometry: ResourceFingerprint,
        regions: BTreeMap<HlodNode, VisualForestRegion>,
    ) -> Result<(), WorldError> {
        let record = Self::build(pages, geometry, regions);
        let file = crate::staged_file(stage, KEY).map_err(|error| io(KEY, error))?;
        serde_json::to_writer(file, &record)
            .map_err(|error| invalid(format!("writing visual forest catalogue: {error}")))
    }
}

impl VisualForestRegion {
    pub fn node(&self) -> HlodNode {
        self.node.expect("validated catalogue address")
    }

    pub fn source_bounds(&self) -> Bounds {
        self.source_bounds
    }

    pub fn membership(&self) -> NodeChildMembership {
        self.membership
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.product
    }

    pub fn byte_len(&self) -> u64 {
        self.body.len
    }

    pub fn draws(&self) -> &[usize] {
        &self.draws
    }

    pub fn source_rows(&self) -> u32 {
        match self.membership {
            NodeChildMembership::Empty => 0,
            NodeChildMembership::Members { rows, .. } => rows.get(),
        }
    }

    pub fn cells(&self) -> &[VisualForestCell] {
        &self.cells
    }

    pub fn cell(&self, xz: [i128; 2]) -> Option<&VisualForestCell> {
        let index = self.cells.binary_search_by_key(&xz, |cell| cell.xz).ok()?;
        Some(&self.cells[index])
    }

    pub fn read_mesh(&self, vfs: &Vfs, max_bytes: u64) -> Result<VisualForestMesh, WorldError> {
        let key = format!(
            "forest-visual/v1/{}.mesh",
            blake3::Hash::from_bytes(self.product).to_hex()
        );
        let len = self.byte_len();
        require_grant(&key, len, max_bytes)?;
        let winner = vfs
            .resource_fingerprint(&key, 0)
            .map_err(|error| io(&key, error))?;
        if NodeTierPayload::from(winner.fingerprint) != self.body {
            return Err(invalid(
                "visual forest catalogue body differs from its packed winner",
            ));
        }
        let product = vfs
            .read_range_exact_measured(&key, 0..len, len)
            .map_err(|error| io(&key, error))?;
        decode_product(self.product, &product.bytes)
    }

    pub(crate) fn from_input(
        pages: &PlacementPages,
        plan: &NodeTierPlan,
        input: &VisualForestInput<'_>,
        body: ResourceFingerprint,
    ) -> Option<Self> {
        let cells: Vec<_> = input
            .slabs
            .iter()
            .filter_map(|slab| {
                let receipt = slab.receipt();
                (receipt.rows != 0).then(|| VisualForestCell {
                    xz: receipt.cell,
                    donor_bases: slab
                        .packet()
                        .bases()
                        .iter()
                        .map(|base| base.id.clone())
                        .collect(),
                    identity: identity(slab.packet()),
                    source_rows: receipt.rows,
                    placement_rows: placement_rows(pages, receipt.cell),
                })
            })
            .collect();
        if input.source_rows()
            != cells
                .iter()
                .map(|cell| u64::from(cell.source_rows))
                .sum::<u64>()
        {
            // Partial visual products can still prepare through ordinary tier
            // discovery. The early plan promises the entire donor cohort.
            return None;
        }
        let node = plan.node();
        Some(Self {
            width: node.level().width_meters(),
            cell: node.xz(),
            source_bounds: plan.bounds()?,
            membership: plan.membership(),
            product: input.fingerprint(),
            body: body.into(),
            draws: input.draws().collect(),
            cells,
            node: Some(node),
        })
    }

    fn validate(&self, pages: &PlacementPages) -> Result<HlodNode, WorldError> {
        let level = FAR_FOREST_LEVELS
            .into_iter()
            .find(|level| level.width_meters() == self.width)
            .ok_or_else(|| invalid("invalid visual forest catalogue region width"))?;
        let node = HlodNode::new(level, self.cell)?;
        let mut previous = None;
        let mut represented = 0u64;
        for cell in &self.cells {
            let mut address = HlodNode::new(HlodLevel::Cell256, cell.xz)?;
            while address.level() < level {
                address = address
                    .parent()
                    .ok_or_else(|| invalid("visual forest cell lacks parent"))?;
            }
            if address != node
                || previous.is_some_and(|old| cell.xz <= old)
                || cell.source_rows == 0
                || u64::from(cell.source_rows) > cell.placement_rows
                || cell.placement_rows != placement_rows(pages, cell.xz)
                || cell.donor_bases.is_empty()
                || cell.donor_bases.windows(2).any(|pair| pair[0] >= pair[1])
                || cell.donor_bases.iter().any(|base| {
                    !cell_descriptors(pages, cell.xz)
                        .iter()
                        .any(|page| page.bases.binary_search(base).is_ok())
                })
            {
                return Err(invalid("invalid visual forest catalogue source cohort"));
            }
            represented += u64::from(cell.source_rows);
            previous = Some(cell.xz);
        }
        if self.body.len == 0
            || self.source_rows() == 0
            || represented != u64::from(self.source_rows())
            || self.draws.is_empty()
            || self.draws.windows(2).any(|pair| pair[0] >= pair[1])
            || (0..3).any(|axis| {
                self.source_bounds.min[axis] > self.source_bounds.max[axis]
                    || !self.source_bounds.min[axis].is_finite()
                    || !self.source_bounds.max[axis].is_finite()
            })
        {
            return Err(invalid("invalid visual forest catalogue product"));
        }
        Ok(node)
    }

    fn heap_bytes(&self) -> usize {
        self.draws.capacity() * size_of::<usize>()
            + self.cells.capacity() * size_of::<VisualForestCell>()
            + self
                .cells
                .iter()
                .map(|cell| {
                    cell.donor_bases.capacity() * size_of::<String>()
                        + cell.donor_bases.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
    }
}

fn cell_descriptors(pages: &PlacementPages, xz: [i128; 2]) -> &[mundus_world::PlacementPage] {
    let pages = pages.pages();
    let first = pages.partition_point(|page| page.id.cell < xz);
    let end = pages.partition_point(|page| page.id.cell <= xz);
    &pages[first..end]
}

fn placement_rows(pages: &PlacementPages, xz: [i128; 2]) -> u64 {
    cell_descriptors(pages, xz)
        .iter()
        .map(|page| page.placement_count as u64)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::{PlacementMarker, Pose};

    #[test]
    fn canonical_visual_cohort_keeps_mixed_and_marked_stock() {
        let identity = NodePacketIdentity {
            placements: [3; 32],
            donors: [7; 32],
        };
        let cell = VisualForestCell {
            xz: [22, 2],
            donor_bases: vec!["tree-crown".into(), "tree-trunk".into()],
            identity,
            source_rows: 2,
            placement_rows: 4,
        };
        let encoded = serde_json::to_vec(&cell).unwrap();
        let cell: VisualForestCell = serde_json::from_slice(&encoded).unwrap();
        let mut row = Placement {
            id: "placed-donor".into(),
            pose: Pose::IDENTITY,
            base: "tree-trunk".into(),
            marker: None,
            origin: None,
        };
        assert_eq!(cell.identity(), identity);
        assert_eq!(cell.source_rows(), 2);
        assert!(!cell.covers_entire_cell());
        assert!(cell.contains(&row));
        row.marker = Some(PlacementMarker::Inspectable);
        assert!(!cell.contains(&row));
        row.marker = None;
        row.base = "boulder".into();
        assert!(!cell.contains(&row));
    }
}
