//! Retained editor windows for the current placement edition.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicU64};

use bevy::prelude::Entity;
use mundus_cook::hlod::forest_packets::ForestPacketPolicy;
use mundus_cook::hlod::forest_preprocess::PreparedForestWindow;
use mundus_vfs::Vfs;
use mundus_world::PlacementPages;
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::{HlodNode, HlodRequest};

use super::CurrentForestTiers;

/// The current editor demand owns only its prepared root plans. Shared slab
/// handles are assembled once per publication, then borrowed by frame selection.
#[derive(Default)]
pub(crate) struct EditorWindows {
    roots: Vec<HlodNode>,
    geometry: Option<Arc<ForestGeometry>>,
    plans: BTreeMap<HlodNode, NodeTierPlan>,
    slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    bytes: BTreeMap<HlodNode, u64>,
    working_bytes: u64,
}

impl EditorWindows {
    pub(crate) fn contains(&self, node: HlodNode) -> bool {
        self.bytes.contains_key(&node)
    }

    pub(crate) fn insert(&mut self, root: HlodNode, prepared: PreparedForestWindow) {
        assert!(!self.contains(root), "one accepted edition per visual root");
        debug_assert!(
            self.geometry
                .as_ref()
                .is_none_or(|previous| previous.fingerprint() == prepared.geometry.fingerprint())
        );
        self.geometry = Some(prepared.geometry);
        self.roots.push(root);
        self.plans.extend(prepared.plans);
        self.slabs.extend(prepared.slabs);
        self.bytes.insert(root, prepared.working_bytes);
        self.working_bytes = self.working_bytes.saturating_add(prepared.working_bytes);
    }

    pub(crate) fn retain(&mut self, wanted: &BTreeSet<HlodNode>) {
        let before = self.roots.len();
        self.roots.retain(|root| wanted.contains(root));
        if self.roots.len() == before {
            return;
        }
        self.bytes.retain(|node, _| wanted.contains(node));
        let retained = |mut node: HlodNode| {
            while let Some(parent) = node.parent() {
                node = parent;
            }
            wanted.contains(&node)
        };
        self.plans.retain(|&node, _| retained(node));
        self.slabs.retain(|&node, _| retained(node));
        self.working_bytes = self.bytes.values().copied().sum();
    }

    pub(crate) fn tiers<'a>(
        &'a self,
        room: Entity,
        authority: [u8; 32],
        request: HlodRequest,
        pages: &'a Arc<PlacementPages>,
        vfs: &'a Arc<Vfs>,
        lower: &'a ForestPacketPolicy,
        cache: &'a Path,
        sequence: &'a Arc<AtomicU64>,
    ) -> Option<(&'a [HlodNode], CurrentForestTiers<'a>)> {
        if self.roots.is_empty() {
            return None;
        }
        let geometry = self.geometry.as_ref()?;
        let (_, world) = pages.derived_source();
        Some((
            &self.roots,
            CurrentForestTiers {
                space: &pages.space().id,
                room,
                source: pages,
                bases: lower.placement_bases(),
                max_rows: lower.node_packet_read_grant().max_rows as usize,
                authority,
                request,
                vfs,
                world,
                geometry_manifest: geometry.fingerprint(),
                geometry,
                spatial: None,
                plans: super::TierRecords::new(&self.plans),
                slabs: super::TierRecords::new(&self.slabs),
                prepared: None,
                slab_working_bytes: self.working_bytes,
                cache,
                editor_sequence: Some(sequence),
            },
        ))
    }
}
