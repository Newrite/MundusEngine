//! Shared CPU preparation of one current forest tier window.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use mundus_cook::hlod::forest_packets::{self, ForestPacketPolicy};
use mundus_cook::hlod::forest_tiers::{
    ForestTierPolicy, ForestTierProgress, ForestTierReport, ForestTierWork,
};
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::forest_canopy::{FOREST_CANOPY_RECIPE_KEY, ForestCanopyProxy};
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::node_packet::tier::NodeTierSlab;
use mundus_world::hlod::service::HlodProductService;
use mundus_world::hlod::{HlodNode, HlodRequest};
use mundus_world::{PlacementPages, WorldError};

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
    pub(crate) fn into_report(self) -> (ForestTierReport, u64) {
        (self.report, self.slabs.source_placement_bytes)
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
