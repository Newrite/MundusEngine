//! Stable canonical row addresses for one complete current root.

use std::{num::NonZeroU32, ops::Range};

use bevy::pbr::{
    StaticMeshCanonicalRows, StaticMeshCanonicalRun, StaticMeshCoverageBasis,
    StaticMeshCoverageSlab,
};
use mundus_world::hlod::{HlodLevel, HlodNode, node_packet::tier::NodeTierSlabReceipt};

use crate::forest_tier_startup::CurrentForestTiers;

pub(super) struct CanonicalSlab {
    pub(super) identity: [u8; 32],
    pub(super) rows: NonZeroU32,
    receipt: NodeTierSlabReceipt,
}

/// One basis for the physical model owners under a stable root. The shared
/// table identity depends on the authored source and layout, never the eye.
pub(super) struct CanonicalSlabs {
    slabs: Box<[CanonicalSlab]>,
    basis: StaticMeshCoverageBasis,
}

impl CanonicalSlabs {
    pub(super) fn current(root: HlodNode, tiers: &CurrentForestTiers<'_>) -> Option<Self> {
        if root.level() != HlodLevel::Cell1024 {
            return None;
        }
        let mut slabs = Vec::new();
        for branch in root.children()? {
            for node in branch.children()? {
                let Some(slab) = tiers.slabs.get(&node) else {
                    continue;
                };
                let packet = slab.packet();
                let receipt = *slab.receipt();
                if packet.parent() != node
                    || receipt.cell != node.xz()
                    || !packet.matches_request(tiers.request)
                    || packet.members().len() != receipt.rows as usize
                {
                    return None;
                }
                let Some(rows) = NonZeroU32::new(receipt.rows) else {
                    continue;
                };
                slabs.push(CanonicalSlab {
                    identity: identity(root, tiers, &receipt),
                    rows,
                    receipt,
                });
            }
        }
        Self::new(slabs)
    }

    fn new(mut slabs: Vec<CanonicalSlab>) -> Option<Self> {
        slabs.sort_unstable_by_key(|slab| slab.identity);
        if slabs
            .windows(2)
            .any(|pair| pair[0].identity == pair[1].identity)
        {
            return None;
        }
        let basis = StaticMeshCoverageBasis::new(
            slabs
                .iter()
                .map(|slab| StaticMeshCoverageSlab {
                    identity: slab.identity,
                    rows: slab.rows,
                })
                .collect(),
        )?;
        Some(Self {
            slabs: slabs.into_boxed_slice(),
            basis,
        })
    }

    #[cfg(test)]
    pub(super) fn test_basis() -> Self {
        use mundus_world::hlod::node_packet::tier::NodeTierPayload;
        Self::new(vec![CanonicalSlab {
            identity: [1; 32],
            rows: NonZeroU32::MIN,
            receipt: NodeTierSlabReceipt {
                cell: [0, 0],
                rows: 1,
                membership: [2; 32],
                layout: NodeTierPayload {
                    len: 16,
                    digest: [3; 32],
                },
            },
        }])
        .unwrap()
    }

    pub(super) fn same_basis(&self, other: &Self) -> bool {
        self.basis.same_basis(&other.basis)
    }

    pub(super) fn rows<'a>(
        &self,
        ranges: impl IntoIterator<Item = (&'a NodeTierSlabReceipt, Range<u32>)>,
    ) -> Option<StaticMeshCanonicalRows> {
        let runs = ranges
            .into_iter()
            .map(|(slab, rows)| {
                Some(StaticMeshCanonicalRun {
                    slab: self.address(slab, &rows)?,
                    rows,
                })
            })
            .collect::<Option<Box<[_]>>>()?;
        StaticMeshCanonicalRows::new(&self.basis, runs)
    }

    fn address(&self, slab: &NodeTierSlabReceipt, rows: &Range<u32>) -> Option<u32> {
        if rows.is_empty() || rows.end > slab.rows {
            return None;
        }
        self.slabs
            .iter()
            .position(|entry| entry.receipt == *slab)?
            .try_into()
            .ok()
    }
}

fn identity(
    root: HlodNode,
    tiers: &CurrentForestTiers<'_>,
    slab: &NodeTierSlabReceipt,
) -> [u8; 32] {
    let mut identity = blake3::Hasher::new_derive_key("mundus forest canonical slab v1");
    identity.update(&tiers.room.to_bits().to_le_bytes());
    identity.update(&tiers.authority);
    identity.update(&tiers.request.source_generation.to_le_bytes());
    identity.update(&tiers.request.sequence.to_le_bytes());
    for axis in root.xz().into_iter().chain(slab.cell) {
        identity.update(&axis.to_le_bytes());
    }
    identity.update(&slab.rows.to_le_bytes());
    identity.update(&slab.membership);
    identity.update(&slab.layout.len.to_le_bytes());
    identity.update(&slab.layout.digest);
    *identity.finalize().as_bytes()
}
