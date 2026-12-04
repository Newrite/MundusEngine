//! Bounded forest tier cooking over current, authenticated 256 m pose slabs.

pub mod canopy;

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;

use mundus_vfs::{DeltaPublishStats, PublicationGuard, Vfs};
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::forest_geometry::{
    FAR_FOREST_LEVELS, FOREST_SOURCE_LOD, ForestGeometry, far_forest_level,
};
use mundus_world::hlod::node_packet::NodePacketRecipe;
use mundus_world::hlod::node_packet::codec::NodePacketSource;
use mundus_world::hlod::node_packet::tier::{
    NodeTierBinding, NodeTierGrant, NodeTierInputs, NodeTierPlan, NodeTierSlab, NodeTierVariant,
};
use mundus_world::hlod::service::HlodPublicationGrant;
use mundus_world::hlod::service::node_packet::{NodePacketReader, NodePacketStore};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{LodCategories, PlacementPages, WorldError};
use serde::Deserialize;

use super::{invalid, io};

const NAME: &str = "forest tier policy";
const VERSION: u32 = 1;
const POLICY_BYTES: u64 = 1 << 20;
pub const POLICY_KEY: &str = "settings/forest-tiers.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyRecord {
    #[serde(rename = "version")]
    _version: u32,
    world: String,
    space: String,
    category: String,
    geometry_profile: String,
    geometry_recipe: String,
    startup_nodes: Vec<NodeAddress>,
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeAddress {
    width_meters: u32,
    xz: [i128; 2],
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    max_nodes: NonZeroUsize,
    jobs_per_window: NonZeroUsize,
    rows_per_window: NonZeroU32,
    max_rows_per_node: NonZeroU32,
    max_runs_per_node: NonZeroU32,
    record_bytes_per_node: NonZeroU64,
    geometry_record_bytes: NonZeroU64,
    metadata_bytes: NonZeroU64,
    write_bytes: NonZeroU64,
}

impl Limits {
    fn node_grant(self) -> NodeTierGrant {
        NodeTierGrant {
            max_rows: self.max_rows_per_node.get(),
            max_runs: self.max_runs_per_node.get(),
            record_bytes: self.record_bytes_per_node.get(),
        }
    }
}

pub struct ForestTierPolicy {
    world: String,
    space: String,
    category: String,
    geometry_profile: String,
    geometry_recipe: String,
    startup_nodes: Vec<HlodNode>,
    limits: Limits,
}

impl ForestTierPolicy {
    pub fn read_optional(vfs: &Vfs) -> Result<Option<Self>, WorldError> {
        let len = match vfs.resource_len(POLICY_KEY) {
            Ok(len) => len,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(POLICY_KEY, error)),
        };
        Self::read_sized(vfs, POLICY_KEY, len).map(Some)
    }

    pub fn read(vfs: &Vfs, key: &str) -> Result<Self, WorldError> {
        let len = vfs.resource_len(key).map_err(|error| io(key, error))?;
        Self::read_sized(vfs, key, len)
    }

    fn read_sized(vfs: &Vfs, key: &str, len: u64) -> Result<Self, WorldError> {
        if len > POLICY_BYTES {
            return Err(WorldError::ReadGrant {
                key: key.into(),
                required_bytes: len,
                available_bytes: POLICY_BYTES,
            });
        }
        let read = vfs
            .read_range_exact_measured(key, 0..len, len)
            .map_err(|error| io(key, error))?;
        Self::from_bytes(&read.bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        if bytes.len() as u64 > POLICY_BYTES {
            return Err(WorldError::ReadGrant {
                key: NAME.into(),
                required_bytes: bytes.len() as u64,
                available_bytes: POLICY_BYTES,
            });
        }
        let record: PolicyRecord = crate::decode_versioned_json(bytes, NAME, VERSION)?;
        if record.limits.rows_per_window < record.limits.max_rows_per_node {
            return Err(invalid("forest tier window must admit the node row grant"));
        }
        mundus_vfs::validate_key(&record.geometry_recipe)
            .map_err(|error| io(&record.geometry_recipe, error))?;
        let mut startup_nodes = Vec::new();
        for address in record.startup_nodes {
            let level = far_forest_level(address.width_meters)
                .ok_or_else(|| invalid("forest tier policy requires a 256, 512, or 1024 m node"))?;
            startup_nodes.push(HlodNode::new(level, address.xz)?);
        }
        startup_nodes.sort_unstable();
        if startup_nodes.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("duplicate forest startup tier"));
        }
        local_closure(startup_nodes.iter().copied(), record.limits.max_nodes.get())?;
        Ok(Self {
            world: record.world,
            space: record.space,
            category: record.category,
            geometry_profile: record.geometry_profile,
            geometry_recipe: record.geometry_recipe,
            startup_nodes,
            limits: record.limits,
        })
    }

    pub fn scope(&self) -> (&str, &str) {
        (&self.world, &self.space)
    }

    /// The stock grouping and tier cook must use the same effective rigid
    /// source category and canonical lower recipe.
    pub fn validate_source(
        &self,
        pages: &PlacementPages,
        recipe: NodePacketRecipe<'_>,
    ) -> Result<(), WorldError> {
        let (vfs, world) = pages.derived_source();
        if self.world != world.id || self.space != pages.space().id {
            return Err(invalid(
                "forest tier policy belongs to another world or space",
            ));
        }
        let categories = LodCategories::read(world, |key| vfs.read(key))?
            .ok_or_else(|| invalid("forest tier policy requires current LOD categories"))?;
        let category = categories
            .category(&self.category)
            .ok_or_else(|| invalid(format!("unknown forest tier category {}", self.category)))?;
        let bases = GroupPlacementBases::try_from(
            category.base_ids().iter().cloned().collect::<BTreeSet<_>>(),
        )?;
        if recipe.bases != &bases || recipe.donor.tier as usize != FOREST_SOURCE_LOD {
            return Err(invalid(
                "forest tier policy requires canonical LOD2 slabs for its exact category",
            ));
        }
        Ok(())
    }

    pub fn startup_nodes(&self) -> &[HlodNode] {
        &self.startup_nodes
    }

    /// Effective geometry profile, recipe key, and combined record read grant.
    pub fn geometry_source(&self) -> (&str, &str, u64) {
        (
            &self.geometry_profile,
            &self.geometry_recipe,
            self.limits.geometry_record_bytes.get(),
        )
    }

    pub fn open_geometry(
        &self,
        vfs: Arc<Vfs>,
        world: Arc<mundus_world::NativeWorld>,
    ) -> Result<Option<ForestGeometry>, WorldError> {
        ForestGeometry::open(
            vfs,
            world,
            &self.geometry_profile,
            &self.geometry_recipe,
            self.limits.geometry_record_bytes.get(),
        )
    }

    pub fn max_nodes(&self) -> usize {
        self.limits.max_nodes.get()
    }

    pub fn max_rows_per_node(&self) -> u32 {
        self.limits.max_rows_per_node.get()
    }

    pub fn node_tier_grant(&self) -> NodeTierGrant {
        self.limits.node_grant()
    }

    /// Ordered, deduplicated roots and local dependencies within the authored grant.
    pub fn dependency_window(
        &self,
        roots: impl IntoIterator<Item = HlodNode>,
    ) -> Result<Vec<HlodNode>, WorldError> {
        local_closure(roots, self.max_nodes())
    }

    /// Use the canonical packet target and cache. Tier receipt metadata and
    /// publication have authored grants of their own.
    pub fn publication_grant(&self, lower: HlodPublicationGrant) -> HlodPublicationGrant {
        HlodPublicationGrant {
            metadata_bytes: self.limits.metadata_bytes.get(),
            write_bytes: self.limits.write_bytes.get(),
            ..lower
        }
    }

    /// Supply the output of an exact old/new placement-cell diff to the caller's
    /// dirty queue, then schedule an authored-size window at a time.
    pub fn affected_tiers(cell: [i128; 2]) -> Result<[HlodNode; 3], WorldError> {
        let lower = HlodNode::new(HlodLevel::Cell256, cell)?;
        let middle = lower.parent().expect("256 m node has a parent");
        let upper = middle.parent().expect("512 m node has a parent");
        Ok([lower, middle, upper])
    }

    pub fn forest_roots(
        &self,
        pages: &PlacementPages,
        lower: &super::forest_packets::ForestPacketPolicy,
    ) -> Result<BTreeSet<HlodNode>, WorldError> {
        pages
            .pages()
            .iter()
            .filter(|page| page.bases.iter().any(|base| lower.includes_base(base)))
            .map(|page| Self::affected_tiers(page.id.cell).map(|[_, _, root]| root))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForestTierProgress {
    WaitingForSlab(HlodNode),
    More,
    Ready,
    Cancelled,
}

pub struct ForestTierWork<'source> {
    source: NodePacketSource<'source>,
    geometry: Arc<ForestGeometry>,
    limits: Limits,
    request: HlodRequest,
    ordered: Vec<HlodNode>,
    lower_count: usize,
    planning_reader: Option<NodePacketReader>,
    plans: BTreeMap<HlodNode, NodeTierPlan>,
    missing: Vec<HlodNode>,
    planned_rows: u64,
    cancelled: bool,
}

pub struct ForestTierReport {
    pub request: HlodRequest,
    pub plans: BTreeMap<HlodNode, NodeTierPlan>,
    pub geometry: Arc<ForestGeometry>,
    /// The exact snapshot which authenticated the plan and lower dependencies.
    pub reader: NodePacketReader,
    pub warm: usize,
    /// Rows assembled in requested tier plans, counting distinct tier work.
    pub planned_rows: u64,
    pub publication: Option<DeltaPublishStats>,
}

impl<'source> ForestTierWork<'source> {
    /// Prepare a local dependency window. None means the authored far geometry
    /// manifest has not been mounted yet and the current frontier can stay active.
    pub fn start(
        policy: &ForestTierPolicy,
        source: NodePacketSource<'source>,
        requested: impl IntoIterator<Item = HlodNode>,
        request: HlodRequest,
    ) -> Result<Option<Self>, WorldError> {
        policy.validate_source(source.pages, source.recipe)?;
        let (vfs, world) = source.pages.derived_source();
        let Some(geometry) = policy.open_geometry(Arc::new(vfs.clone()), world.clone())? else {
            return Ok(None);
        };
        Self::with_geometry(policy, source, requested, request, Arc::new(geometry)).map(Some)
    }

    pub(super) fn with_geometry(
        policy: &ForestTierPolicy,
        source: NodePacketSource<'source>,
        requested: impl IntoIterator<Item = HlodNode>,
        request: HlodRequest,
        geometry: Arc<ForestGeometry>,
    ) -> Result<Self, WorldError> {
        let ordered = policy.dependency_window(requested)?;
        let lower_count = ordered.partition_point(|node| node.level() == HlodLevel::Cell256);
        Ok(Self {
            source,
            geometry,
            limits: policy.limits,
            request,
            ordered,
            lower_count,
            planning_reader: None,
            plans: BTreeMap::new(),
            missing: Vec::new(),
            planned_rows: 0,
            cancelled: false,
        })
    }

    /// Fetch these authenticated lower packets from the ordinary packet store.
    /// An empty cell needs its own current slab receipt.
    pub fn required_slabs(&self) -> &[HlodNode] {
        &self.ordered[..self.lower_count]
    }

    /// Accept a complete closure read from shipped immutable resources.
    pub fn finish_mounted(self) -> Option<ForestTierReport> {
        let reader = self.planning_reader?;
        (!self.cancelled && self.missing.is_empty() && self.plans.len() == self.ordered.len())
            .then_some(ForestTierReport {
                request: self.request,
                plans: self.plans,
                geometry: self.geometry,
                reader,
                warm: self.ordered.len(),
                planned_rows: self.planned_rows,
                publication: None,
            })
    }

    /// Compile one authored work window. Previously compiled nodes are retained
    /// so a missing slab or an exhausted row window does not restart the job.
    pub fn advance(
        &mut self,
        store: &NodePacketReader,
        available: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        current: impl Fn() -> bool,
    ) -> Result<ForestTierProgress, WorldError> {
        let mut remaining = u64::from(self.limits.rows_per_window.get());
        for _ in 0..self.limits.jobs_per_window.get() {
            if self.cancelled || !current() {
                self.cancelled = true;
                return Ok(ForestTierProgress::Cancelled);
            }
            let Some(&node) = self.ordered.get(self.plans.len()) else {
                return Ok(ForestTierProgress::Ready);
            };
            let mut local = Vec::new();
            for slab_node in node_slabs(node) {
                let Some(slab) = available.get(&slab_node) else {
                    return Ok(ForestTierProgress::WaitingForSlab(slab_node));
                };
                if slab.packet().parent() != slab_node
                    || !slab.packet().matches_request(self.request)
                {
                    return Err(invalid("forest tier work received a stale or foreign slab"));
                }
                local.push(slab.as_ref());
            }
            let work_rows: u64 = local
                .iter()
                .map(|slab| u64::from(slab.receipt().rows))
                .sum();
            if work_rows > u64::from(self.limits.max_rows_per_node.get()) {
                return Err(invalid("forest tier node exceeds its row grant"));
            }
            if work_rows > remaining {
                return Ok(ForestTierProgress::More);
            }
            let plan = self.prepare(node, &local)?;
            let reader = self.planning_reader.get_or_insert_with(|| store.clone());
            let warm = reader
                .reopen_tier(self.source, &plan, self.limits.node_grant())?
                .is_some();
            if !current() {
                self.cancelled = true;
                return Ok(ForestTierProgress::Cancelled);
            }
            remaining -= work_rows;
            self.planned_rows += work_rows;
            if !warm {
                self.missing.push(node);
            }
            self.plans.insert(node, plan);
        }
        Ok(if self.plans.len() == self.ordered.len() {
            ForestTierProgress::Ready
        } else {
            ForestTierProgress::More
        })
    }

    fn prepare(&self, node: HlodNode, local: &[&NodeTierSlab]) -> Result<NodeTierPlan, WorldError> {
        for slab in local {
            let packet = slab.packet();
            for base in packet.bases() {
                let variant = self
                    .geometry
                    .variant(&base.id, node.level())
                    .ok_or_else(|| {
                        invalid(format!("missing forest geometry variant for {}", base.id))
                    })?;
                if !variant
                    .asset
                    .matches_bucket(&packet.buckets()[base.bucket as usize])
                {
                    return Err(invalid(format!(
                        "forest geometry and canonical slab disagree for {}",
                        base.id
                    )));
                }
            }
        }
        let inputs = if node.level() == HlodLevel::Cell256 {
            NodeTierInputs::Slab(local[0])
        } else {
            let nodes = node.children().expect("forest tier has aligned children");
            let children = nodes.map(|child| &self.plans[&child]);
            NodeTierInputs::Children {
                children,
                slabs: local,
            }
        };
        NodeTierPlan::build(
            node,
            self.request,
            inputs,
            self.limits.node_grant(),
            |base, level| {
                let variant = self.geometry.variant(base, level)?;
                let mesh = &variant.asset.mesh;
                let lod = variant.level.variant_lod;
                Some(NodeTierVariant {
                    binding: NodeTierBinding {
                        mesh: mesh.id.clone(),
                        variant_lod: u32::try_from(lod).ok()?,
                        mesh_body: variant.asset.mesh_body.resource().into(),
                        material: variant.asset.source_material,
                        indices: NonZeroU32::new(mesh.lods.get(lod)?.indices)?,
                    },
                    local_bounds: mesh.bounds,
                })
            },
        )
    }

    /// Publish a complete current window through the ordinary packet store, then
    /// verify every requested plan from a fresh immutable snapshot.
    pub fn publish(
        mut self,
        open_store: impl Fn() -> Result<NodePacketStore, WorldError>,
        verify_source: impl Fn() -> bool,
        current: impl Fn() -> bool,
    ) -> Result<ForestTierReport, WorldError> {
        if self.cancelled
            || self.plans.len() != self.ordered.len()
            || !current()
            || !verify_source()
        {
            return Err(invalid(
                "forest tier publication is incomplete or no longer current",
            ));
        }
        let grant = self.limits.node_grant();
        let publication = if self.missing.is_empty() {
            None
        } else {
            Some(open_store()?.publish_tiers(
                self.source,
                self.missing.iter().map(|node| &self.plans[node]),
                self.request,
                grant,
                PublicationGuard::new(&current, &verify_source),
            )?)
        };
        let current_store = open_store()?;
        let plan_catalogue = publication
            .as_ref()
            .and_then(DeltaPublishStats::catalog_digest)
            .or_else(|| {
                self.planning_reader
                    .as_ref()
                    .and_then(NodePacketReader::catalog_digest)
            });
        for plan in self.plans.values_mut() {
            if !current() {
                return Err(invalid("forest tier readback is no longer current"));
            }
            *plan = current_store
                .reopen_tier(self.source, plan, grant)?
                .ok_or_else(|| {
                    let node = plan.node();
                    if plan_catalogue
                        .is_some_and(|digest| current_store.catalog_digest() == Some(digest))
                    {
                        return invalid(format!(
                            "forest tier {node:?} is missing from its verified catalogue"
                        ));
                    }
                    io(
                        &format!("forest tier {node:?}"),
                        std::io::Error::new(
                            ErrorKind::WouldBlock,
                            "tier changed before publication readback",
                        ),
                    )
                })?;
        }
        if !current() {
            return Err(invalid("forest tier readback is no longer current"));
        }
        Ok(ForestTierReport {
            request: self.request,
            plans: self.plans,
            geometry: self.geometry,
            reader: current_store.into_reader(),
            warm: self.ordered.len() - self.missing.len(),
            planned_rows: self.planned_rows,
            publication,
        })
    }
}

pub(super) fn local_closure(
    requested: impl IntoIterator<Item = HlodNode>,
    max_nodes: usize,
) -> Result<Vec<HlodNode>, WorldError> {
    fn add(
        node: HlodNode,
        nodes: &mut BTreeSet<HlodNode>,
        max_nodes: usize,
    ) -> Result<(), WorldError> {
        if !FAR_FOREST_LEVELS.contains(&node.level()) {
            return Err(invalid("forest tier work only owns 256–1024 m nodes"));
        }
        if nodes.contains(&node) {
            return Ok(());
        }
        if nodes.len() == max_nodes {
            return Err(invalid(
                "forest tier dependency window exceeds its node grant",
            ));
        }
        nodes.insert(node);
        if node.level() != HlodLevel::Cell256 {
            for child in node.children().expect("forest tier has children") {
                add(child, nodes, max_nodes)?;
            }
        }
        Ok(())
    }
    let mut nodes = BTreeSet::new();
    for node in requested {
        add(node, &mut nodes, max_nodes)?;
    }
    Ok(nodes.into_iter().collect())
}

fn node_slabs(node: HlodNode) -> Vec<HlodNode> {
    match node.level() {
        HlodLevel::Cell256 => vec![node],
        HlodLevel::Cell512 => node.children().expect("512 m tier has children").into(),
        HlodLevel::Cell1024 => node
            .children()
            .expect("1024 m tier has children")
            .into_iter()
            .flat_map(|child| child.children().expect("512 m tier has children"))
            .collect(),
        HlodLevel::Cell128 => unreachable!("forest tier work only owns 256–1024 m nodes"),
    }
}

#[cfg(test)]
mod tests;
