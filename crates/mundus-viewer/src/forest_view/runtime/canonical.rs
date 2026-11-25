//! Stable canonical row addresses for one complete current root.

use std::{num::NonZeroU32, ops::Range};

use bevy::pbr::{
    StaticMeshCanonicalRows, StaticMeshCanonicalRun, StaticMeshCoverageBasis,
    StaticMeshCoverageSlab,
};
use mundus_world::hlod::{HlodNode, node_packet::tier::NodeTierSlabReceipt};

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
    pub(super) fn from_receipts(
        root: HlodNode,
        tiers: &CurrentForestTiers<'_>,
        receipts: impl IntoIterator<Item = NodeTierSlabReceipt>,
    ) -> Option<Self> {
        Self::new(
            receipts
                .into_iter()
                .filter_map(|receipt| {
                    Some(CanonicalSlab {
                        identity: identity(root, tiers, &receipt),
                        rows: NonZeroU32::new(receipt.rows)?,
                        receipt,
                    })
                })
                .collect(),
        )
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

    pub(super) fn includes(&self, receipt: &NodeTierSlabReceipt) -> bool {
        receipt.rows == 0 || self.slabs.iter().any(|slab| slab.receipt == *receipt)
    }

    /// Readdress the exact ordered rows without allocating another physical model.
    pub(super) fn readdress(
        &self,
        source: &Self,
        rows: &StaticMeshCanonicalRows,
    ) -> Option<StaticMeshCanonicalRows> {
        if !source.basis.same_basis(rows.basis()) {
            return None;
        }
        if self.same_basis(source) {
            return Some(rows.clone());
        }
        let runs = rows
            .runs()
            .iter()
            .map(|run| {
                let source_slab = source.slabs.get(run.slab as usize)?;
                let slab = self.address(&source_slab.receipt, &run.rows)?;
                // The receipt's layout is identical and belongs to the same mounted authority.
                if self.slabs[slab as usize].identity != source_slab.identity {
                    return None;
                }
                Some(StaticMeshCanonicalRun {
                    slab,
                    rows: run.rows.clone(),
                })
            })
            .collect::<Option<Box<[_]>>>()?;
        StaticMeshCanonicalRows::new(&self.basis, runs)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn larger_row_table_readdresses_models_and_preserves_the_incumbent_proof() {
        let incumbent = CanonicalSlabs::test_basis();
        let existing = &incumbent.slabs[0];
        let row = incumbent.rows([(&existing.receipt, 0..1)]).unwrap();
        let added = NodeTierSlabReceipt {
            cell: [1, 0],
            ..existing.receipt
        };
        let wider = CanonicalSlabs::new(vec![
            CanonicalSlab {
                identity: [0; 32],
                rows: existing.rows,
                receipt: added,
            },
            CanonicalSlab {
                identity: existing.identity,
                rows: existing.rows,
                receipt: existing.receipt,
            },
        ])
        .unwrap();

        assert_eq!(row.runs()[0].slab, 0);
        let readdressed = wider.readdress(&incumbent, &row).unwrap();
        assert_eq!(readdressed.runs()[0].slab, 1);
        assert!(incumbent.basis.same_basis(row.basis()));
        assert!(wider.basis.same_basis(readdressed.basis()));
        assert!(wider.rows([(&added, 0..1)]).is_some());
        assert!(incumbent.rows([(&added, 0..1)]).is_none());

        let changed = CanonicalSlabs::new(vec![CanonicalSlab {
            identity: [2; 32],
            rows: existing.rows,
            receipt: NodeTierSlabReceipt {
                membership: [3; 32],
                ..existing.receipt
            },
        }])
        .unwrap();
        assert!(changed.readdress(&incumbent, &row).is_none());
        let foreign = CanonicalSlabs::new(vec![CanonicalSlab {
            identity: [3; 32],
            rows: existing.rows,
            receipt: existing.receipt,
        }])
        .unwrap();
        assert!(foreign.readdress(&incumbent, &row).is_none());
    }
}
