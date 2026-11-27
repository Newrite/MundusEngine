//! Shared CPU preparation of one current forest tier window.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicU64};

use bevy::prelude::Entity;
use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy};
use mundus_cook::hlod::forest_tiers::{
    ForestTierPolicy, ForestTierProgress, ForestTierReport, ForestTierWork,
};
use mundus_vfs::Vfs;
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::forest_canopy::{FOREST_CANOPY_RECIPE_KEY, ForestCanopyProxy};
use mundus_world::hlod::forest_geometry::ForestGeometry;
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::node_packet::tier::{NodeTierPlan, NodeTierSlab};
use mundus_world::hlod::service::HlodProductService;
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PlacementPages, WorldError};

use super::CurrentForestTiers;

pub(crate) struct Window<'a> {
    pub(crate) policy: &'a ForestTierPolicy,
    pub(crate) lower: &'a ForestPacketPolicy,
    pub(crate) output: &'a Path,
    pub(crate) roots: &'a [HlodNode],
}

pub(crate) struct Prepared {
    pub(crate) report: ForestTierReport,
    pub(super) slabs: Slabs,
    pub(super) canopies: BTreeMap<HlodNode, Arc<ForestCanopyProxy>>,
}

impl Prepared {
    #[cfg(test)]
    pub(crate) fn into_report(self) -> (ForestTierReport, u64) {
        (self.report, self.slabs.source_placement_bytes)
    }

    pub(crate) fn source_placement_bytes(&self) -> u64 {
        self.slabs.source_placement_bytes
    }
}

/// The current editor demand owns only its prepared root plans. Shared slab
/// handles are assembled once per publication, then borrowed by frame selection.
#[derive(Default)]
pub(crate) struct EditorWindows {
    roots: Vec<HlodNode>,
    geometry: Option<Arc<ForestGeometry>>,
    plans: BTreeMap<HlodNode, NodeTierPlan>,
    slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    canopies: BTreeMap<HlodNode, Arc<ForestCanopyProxy>>,
    bytes: BTreeMap<HlodNode, u64>,
    working_bytes: u64,
}

impl EditorWindows {
    pub(crate) fn contains(&self, node: HlodNode) -> bool {
        self.bytes.contains_key(&node)
    }

    pub(crate) fn insert(&mut self, root: HlodNode, prepared: Prepared) -> ForestTierReport {
        let Prepared { report, slabs, .. } = prepared;
        assert!(!self.contains(root), "one accepted edition per visual root");
        debug_assert!(
            self.geometry
                .as_ref()
                .is_none_or(|previous| { previous.fingerprint() == report.geometry.fingerprint() })
        );
        self.geometry = Some(report.geometry.clone());
        self.roots.push(root);
        self.plans.extend(
            report
                .plans
                .iter()
                .map(|(&node, plan)| (node, plan.clone())),
        );
        self.slabs.extend(slabs.by_node);
        self.bytes.insert(root, slabs.working_bytes);
        self.working_bytes = self.working_bytes.saturating_add(slabs.working_bytes);
        report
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
        let (_, world) = pages.source();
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
                plans: &self.plans,
                slabs: &self.slabs,
                canopies: &self.canopies,
                slab_working_bytes: self.working_bytes,
                cache,
                editor_sequence: Some(sequence),
            },
        ))
    }
}

impl Window<'_> {
    pub(crate) fn reconcile(
        self,
        pages: &PlacementPages,
        request: HlodRequest,
        shared: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        current: impl Fn() -> bool,
        verify_source: impl Fn() -> bool,
    ) -> Result<Option<Prepared>, WorldError> {
        if !current() {
            return Ok(None);
        }
        let (assets, world) = pages.source();
        let resolver = DonorResolver::new(assets, world);
        let source = NodePacketSource {
            pages,
            resolver: &resolver,
            recipe: self.lower.node_packet_recipe(),
        };
        let Some(mut work) =
            ForestTierWork::start(self.policy, source, self.roots.iter().copied(), request)?
        else {
            return Ok(None);
        };
        let Some(slabs) = open_slabs(
            source,
            self.lower,
            work.required_slabs(),
            self.output,
            request,
            shared,
            &current,
            &verify_source,
        )?
        else {
            return Ok(None);
        };

        let open = || {
            HlodProductService::open_node_packets_if_current(
                self.output,
                self.lower.target().clone(),
                self.policy
                    .publication_grant(self.lower.publication_grant()),
                &current,
            )
        };
        let store = open()?;
        loop {
            match work.advance(&store, &slabs.by_node, &current)? {
                ForestTierProgress::More => {}
                ForestTierProgress::Ready => break,
                ForestTierProgress::Cancelled => return Ok(None),
                ForestTierProgress::WaitingForSlab(node) => {
                    return Err(invalid(format!(
                        "current canonical forest slab {node:?} is missing"
                    )));
                }
            }
        }
        drop(store);
        let report = work.publish(open, verify_source, &current)?;
        let mut canopies = BTreeMap::new();
        if assets.resource_len(FOREST_CANOPY_RECIPE_KEY).is_ok() {
            match open() {
                Ok(store) => {
                    for (&node, plan) in &report.plans {
                        if !current() {
                            return Ok(None);
                        }
                        match store.reopen_canopy(
                            source,
                            plan,
                            &report.geometry,
                            self.policy.node_tier_grant(),
                        ) {
                            Ok(Some(canopy)) => {
                                canopies.insert(node, Arc::new(canopy));
                            }
                            Ok(None) => {}
                            Err(error) => {
                                bevy::log::debug!(?node, %error, "cached canopy unavailable")
                            }
                        }
                    }
                }
                Err(error) => bevy::log::debug!(%error, "canopy store unavailable"),
            }
        }
        Ok(Some(Prepared {
            report,
            slabs,
            canopies,
        }))
    }
}

pub(super) struct Slabs {
    pub(super) by_node: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    pub(super) working_bytes: u64,
    pub(super) cold_count: usize,
    pub(super) shared_count: usize,
    pub(super) source_placement_bytes: u64,
}

fn open_slabs(
    source: NodePacketSource<'_>,
    lower: &ForestPacketPolicy,
    nodes: &[HlodNode],
    output: &Path,
    request: HlodRequest,
    shared: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    current: impl Fn() -> bool,
    verify_source: &impl Fn() -> bool,
) -> Result<Option<Slabs>, WorldError> {
    let read = lower.node_packet_read_grant();
    let open = || {
        HlodProductService::open_node_packets_if_current(
            output,
            lower.target().clone(),
            lower.publication_grant(),
            &current,
        )
    };
    let select = |_: &str| Some(source.recipe.donor.tier as usize);
    let working_bytes = read
        .working_bytes
        .checked_mul(nodes.len() as u64)
        .ok_or_else(|| invalid("forest slab working-set accounting overflow"))?;
    let mut slabs = Slabs {
        by_node: BTreeMap::new(),
        working_bytes,
        cold_count: 0,
        shared_count: 0,
        source_placement_bytes: 0,
    };
    let mut store = open()?;
    for &node in nodes {
        if !current() {
            return Ok(None);
        }
        if let Some(shared) = shared.get(&node)
            && store.retained_tier_slab_is_current(source, shared, request)?
        {
            slabs.by_node.insert(node, shared.clone());
            slabs.shared_count += 1;
            continue;
        }
        let slab = match store.reopen_tier_slab(source, node, request, read, select)? {
            Some(slab) => slab,
            None => {
                // Each miss has the original source-byte/write grants of one
                // reconcile window, even when the requested tier spans many cells.
                drop(store);
                let report = forest_packets::reconcile(
                    source.pages,
                    lower,
                    &[node],
                    output,
                    request,
                    &current,
                    verify_source,
                )?;
                slabs.cold_count += report.nodes.len() - report.hits;
                slabs.source_placement_bytes = slabs
                    .source_placement_bytes
                    .checked_add(report.placement_payload_bytes)
                    .ok_or_else(|| invalid("forest source-read accounting overflow"))?;
                if !current() {
                    return Ok(None);
                }
                store = open()?;
                store
                    .reopen_tier_slab(source, node, request, read, select)?
                    .ok_or_else(|| {
                        invalid(format!("current canonical forest slab {node:?} is missing"))
                    })?
            }
        };
        slabs.by_node.insert(node, Arc::new(slab));
    }
    Ok(Some(slabs))
}

fn invalid(message: impl Into<String>) -> WorldError {
    WorldError::Invalid(message.into())
}
