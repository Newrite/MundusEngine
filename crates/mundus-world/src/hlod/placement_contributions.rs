//! Authored static placement contributions to 128 m HLOD leaves.

use std::collections::BTreeMap;

use mundus_vfs::ResourceFingerprint;

use super::donors::geometry::GroupPlacementBases;
use super::{HlodLevel, HlodNode, HlodReadBudget, hash_string};
use crate::{Placement, PlacementPageId, PlacementPages, Pose, WorldError, invalid};

/// Current storage provenance within the supplied world and space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacementShardProvenance {
    pub page: PlacementPageId,
    pub body: ResourceFingerprint,
}

/// A complete partition of one placement page's selected static rows.
pub struct PlacementShardContributions {
    provenance: PlacementShardProvenance,
    leaves: Vec<LeafPlacementContribution>,
}

impl PlacementShardContributions {
    /// Authenticate the packed winner, then admit and decode exactly one shard.
    /// A warm caller can check its trusted provenance using `page_fingerprint`
    /// and reuse its complete partition without reading the body again.
    pub fn read(
        pages: &PlacementPages,
        id: PlacementPageId,
        bases: &GroupPlacementBases,
        budget: &mut HlodReadBudget,
    ) -> Result<Self, WorldError> {
        let body = pages.page_fingerprint(id, 0)?.fingerprint;
        let provenance = PlacementShardProvenance { page: id, body };
        budget.charge(&pages.page_key(id), body.len)?;
        let mut leaves = BTreeMap::<HlodNode, Vec<Placement>>::new();
        for placement in pages.read_page(id)? {
            if placement.marker.is_some() || !bases.contains(&placement.base) {
                continue;
            }
            let mut meshes = pages.placement_meshes(&placement)?;
            if meshes.len() != 1
                || meshes
                    .next()
                    .transpose()?
                    .is_none_or(|mesh| mesh.skin.is_some())
            {
                return Err(invalid(format!(
                    "HLOD placement {} must reference a rigid mesh",
                    placement.id
                )));
            }
            let [x, _, z] = placement.pose.translation;
            let leaf = HlodNode::from_world_xz(HlodLevel::Cell128, [x, z])?;
            if leaf.parent().map(HlodNode::xz) != Some(id.cell) {
                return Err(invalid(format!(
                    "HLOD leaf {leaf:?} is outside placement page {id:?}"
                )));
            }
            leaves.entry(leaf).or_default().push(placement);
        }
        Ok(Self {
            provenance,
            leaves: leaves
                .into_iter()
                .map(|(leaf, placements)| LeafPlacementContribution { leaf, placements })
                .collect(),
        })
    }

    pub fn provenance(&self) -> PlacementShardProvenance {
        self.provenance
    }

    pub fn leaves(&self) -> &[LeafPlacementContribution] {
        &self.leaves
    }

    pub fn into_leaves(self) -> Vec<LeafPlacementContribution> {
        self.leaves
    }
}

/// Canonical authored rows for a single leaf, ordered by stable placement ID.
/// Ownership follows the placement origin even when its geometry crosses an edge.
pub struct LeafPlacementContribution {
    leaf: HlodNode,
    placements: Vec<Placement>,
}

impl LeafPlacementContribution {
    pub fn leaf(&self) -> HlodNode {
        self.leaf
    }

    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    pub(super) fn into_placements(self) -> Vec<Placement> {
        self.placements
    }

    /// Reassemble contributions to one leaf from the same current world and space.
    pub fn merge(
        contributions: impl IntoIterator<Item = Self>,
    ) -> Result<Option<Self>, WorldError> {
        let mut contributions = contributions.into_iter();
        let Some(mut merged) = contributions.next() else {
            return Ok(None);
        };
        for contribution in contributions {
            if contribution.leaf != merged.leaf {
                return Err(invalid(
                    "cannot merge placement contributions from different HLOD leaves",
                ));
            }
            merged.placements.extend(contribution.placements);
        }
        merged.placements.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        if let Some(pair) = merged
            .placements
            .windows(2)
            .find(|pair| pair[0].id == pair[1].id)
        {
            return Err(invalid(format!(
                "duplicate placement ID in HLOD leaf: {}",
                pair[0].id
            )));
        }
        Ok(Some(merged))
    }

    /// Hash the leaf address, stable member IDs, base IDs and complete poses.
    /// Geometry and material dependencies, storage shards and source provenance
    /// have separate fingerprints. Merge a leaf's shards before keying a bake.
    pub fn membership_fingerprint(&self) -> [u8; 32] {
        leaf_membership_fingerprint(
            self.leaf,
            self.placements
                .iter()
                .map(|row| (row.id.as_str(), row.base.as_str(), row.pose)),
        )
    }
}

pub(super) fn leaf_membership_fingerprint<'a>(
    leaf: HlodNode,
    rows: impl ExactSizeIterator<Item = (&'a str, &'a str, Pose)>,
) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("mundus-world:hlod-leaf-placement-membership:v1");
    for coordinate in leaf.xz() {
        hash.update(&coordinate.to_le_bytes());
    }
    hash.update(&(rows.len() as u64).to_le_bytes());
    for (id, base, pose) in rows {
        hash_string(&mut hash, id);
        hash_string(&mut hash, base);
        for value in pose.translation.into_iter().chain(pose.rotation) {
            hash.update(&value.to_bits().to_le_bytes());
        }
    }
    *hash.finalize().as_bytes()
}
