//! Authored CPU forest packet reconciliation for an already accepted effective source.

use std::io::ErrorKind;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{DeltaPublishStats, Mount, PublicationGuard, Vfs};
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::donors::{DonorRecipe, DonorResolver};
use mundus_world::hlod::node_packet::codec::{
    self, NodePacketIdentity, NodePacketReadGrant, NodePacketSource,
};
use mundus_world::hlod::node_packet::tier::NodeTierSlab;
use mundus_world::hlod::node_packet::{NodePacket, NodePacketGrant, NodePacketRecipe};
use mundus_world::hlod::selection::HlodDistanceBands;
use mundus_world::hlod::service::node_packet::NodePacketStore;
use mundus_world::hlod::service::{HlodProductService, HlodProductTarget, HlodPublicationGrant};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodReadBudget, HlodRequest};
use mundus_world::{PlacementPages, WorldError};
use serde::Deserialize;

use super::{EditorSourceGrant, invalid, io, keyed, read_record};

pub const POLICY_KEY: &str = "settings/forest-node-packets.json";
const VERSION: u32 = 1;
const POLICY_BYTES: u64 = 1 << 20;
const DISTANCE_BANDS_BYTES: u64 = 64 << 10;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    world: String,
    space: String,
    profile: String,
    bases: GroupPlacementBases,
    mesh_lod: u32,
    startup_parents: Vec<[i128; 2]>,
    main_view: Option<MainViewRecord>,
    deferred_singletons_parent: Option<[i128; 2]>,
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MainViewRecord {
    #[serde(default)]
    steady_deferred: bool,
    parent: [i128; 2],
    distance_bands: String,
    parent_geometry: Option<ForestParentGeometry>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForestParentGeometry {
    pub profile: String,
    pub recipe: String,
    pub metadata_bytes: NonZeroU64,
}

#[derive(Clone)]
pub struct ForestMainView {
    pub steady_deferred: bool,
    pub parent: HlodNode,
    pub distance_bands: HlodDistanceBands,
    pub max_rows: NonZeroU32,
    pub parent_geometry: Option<ForestParentGeometry>,
}

struct MainViewPolicy {
    steady_deferred: bool,
    parent: HlodNode,
    bands: String,
    parent_geometry: Option<ForestParentGeometry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    metadata_bytes: NonZeroU64,
    product_bytes: NonZeroU64,
    staged_product_bytes: NonZeroU64,
    write_bytes: NonZeroU64,
    source_payload_bytes: NonZeroU64,
    working_bytes: NonZeroU64,
    max_rows_per_node: NonZeroU32,
    jobs_per_window: NonZeroUsize,
    editor_source: Option<EditorSourceGrant>,
}

pub struct ForestPacketPolicy {
    target: HlodProductTarget,
    bases: GroupPlacementBases,
    mesh_lod: u32,
    startup_parents: Vec<HlodNode>,
    main_view: Option<MainViewPolicy>,
    deferred_singletons_parent: Option<HlodNode>,
    limits: Limits,
}

impl ForestPacketPolicy {
    pub fn read_optional(vfs: &Vfs) -> Result<Option<Self>, WorldError> {
        Self::read_optional_from(vfs, true)
    }

    /// Like the compact editor recipe, a present authored overlay wins over
    /// the editor's loose world source. The cooker still requires packed pages.
    pub fn read_editor_optional(
        source: &Vfs,
        loose_root: Option<&Path>,
    ) -> Result<Option<Self>, WorldError> {
        if let Some(root) = loose_root {
            let mount = Mount::loose(root).map_err(|error| io(POLICY_KEY, error))?;
            if let Some(policy) = Self::read_optional_from(&Vfs::new(vec![mount]), false)? {
                return Ok(Some(policy));
            }
        }
        Self::read_optional_from(source, false)
    }

    fn read_optional_from(vfs: &Vfs, require_packed: bool) -> Result<Option<Self>, WorldError> {
        let len = match vfs.resource_len(POLICY_KEY) {
            Ok(len) => len,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(POLICY_KEY, error)),
        };
        if require_packed && !vfs.is_packed_snapshot() {
            return Err(invalid(
                "forest node packet policy requires an immutable packed source",
            ));
        }
        if len > POLICY_BYTES {
            return Err(WorldError::ReadGrant {
                key: POLICY_KEY.into(),
                required_bytes: len,
                available_bytes: POLICY_BYTES,
            });
        }
        let bytes = vfs
            .read_range_exact_measured(POLICY_KEY, 0..len, len)
            .map_err(|error| io(POLICY_KEY, error))?;
        Self::from_bytes(&bytes.bytes).map(Some)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, WorldError> {
        let record: Record = crate::decode_versioned_json(bytes, POLICY_KEY, VERSION)?;
        let mut startup_parents = record
            .startup_parents
            .into_iter()
            .map(|xz| HlodNode::new(HlodLevel::Cell256, xz))
            .collect::<Result<Vec<_>, _>>()?;
        startup_parents.sort_unstable();
        if startup_parents.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid("duplicate forest startup parent"));
        }
        let main_view = record
            .main_view
            .map(|record| {
                let parent = HlodNode::new(HlodLevel::Cell256, record.parent)?;
                if startup_parents.binary_search(&parent).is_err() {
                    return Err(invalid(
                        "main-view forest parent is outside the startup scope",
                    ));
                }
                mundus_vfs::validate_key(&record.distance_bands)
                    .map_err(|error| io(&record.distance_bands, error))?;
                if let Some(geometry) = &record.parent_geometry {
                    mundus_vfs::validate_key(&geometry.recipe)
                        .map_err(|error| io(&geometry.recipe, error))?;
                }
                Ok(MainViewPolicy {
                    parent,
                    bands: record.distance_bands,
                    steady_deferred: record.steady_deferred,
                    parent_geometry: record.parent_geometry,
                })
            })
            .transpose()?;
        let deferred_singletons_parent = record
            .deferred_singletons_parent
            .map(|cell| {
                let parent = HlodNode::new(HlodLevel::Cell256, cell)?;
                if startup_parents.binary_search(&parent).is_err() {
                    return Err(invalid(
                        "deferred forest singletons parent is outside the startup scope",
                    ));
                }
                Ok(parent)
            })
            .transpose()?;
        if let (Some(main), Some(singletons)) = (&main_view, deferred_singletons_parent)
            && main.parent != singletons
        {
            return Err(invalid(
                "deferred forest singletons must share the main-view parent",
            ));
        }
        let recipe = keyed(
            "mundus-cook:forest-node-packets:v1",
            &(record.version, codec::FORMAT_VERSION, record.mesh_lod),
        )?;
        Ok(Self {
            target: HlodProductTarget {
                world: record.world,
                space: record.space,
                profile: record.profile,
                recipe,
            },
            bases: record.bases,
            mesh_lod: record.mesh_lod,
            startup_parents,
            main_view,
            deferred_singletons_parent,
            limits: record.limits,
        })
    }

    pub fn target(&self) -> &HlodProductTarget {
        &self.target
    }

    pub fn startup_parents(&self) -> &[HlodNode] {
        &self.startup_parents
    }

    pub fn read_main_view(&self, vfs: &Vfs) -> Result<Option<ForestMainView>, WorldError> {
        let Some(main) = &self.main_view else {
            return Ok(None);
        };
        if !vfs.is_packed_snapshot() {
            return Err(invalid(
                "main-view forest distance bands require the packed source",
            ));
        }
        let bytes = read_record(vfs, &main.bands, DISTANCE_BANDS_BYTES)?;
        Ok(Some(ForestMainView {
            parent: main.parent,
            distance_bands: HlodDistanceBands::from_bytes(&bytes)?,
            max_rows: self.limits.max_rows_per_node,
            steady_deferred: main.steady_deferred,
            parent_geometry: main.parent_geometry.clone(),
        }))
    }

    pub fn placement_bases(&self) -> &GroupPlacementBases {
        &self.bases
    }

    pub fn deferred_singletons_parent(&self) -> Option<HlodNode> {
        self.deferred_singletons_parent
    }

    pub fn includes_base(&self, base: &str) -> bool {
        self.bases.contains(base)
    }

    pub fn editor_source_grant(&self) -> Option<EditorSourceGrant> {
        self.limits.editor_source
    }

    pub fn node_packet_recipe(&self) -> NodePacketRecipe<'_> {
        NodePacketRecipe {
            donor: DonorRecipe {
                name: "forest-node-packet",
                version: VERSION,
                profile: &self.target.profile,
                tier: self.mesh_lod,
            },
            bases: &self.bases,
        }
    }

    pub fn node_packet_read_grant(&self) -> NodePacketReadGrant {
        NodePacketReadGrant {
            product_bytes: self.limits.product_bytes.get(),
            max_rows: self.limits.max_rows_per_node.get(),
            working_bytes: self.limits.working_bytes.get(),
        }
    }

    pub fn publication_grant(&self) -> HlodPublicationGrant {
        HlodPublicationGrant {
            metadata_bytes: self.limits.metadata_bytes.get(),
            product_bytes: self.limits.product_bytes.get(),
            staged_product_bytes: self.limits.staged_product_bytes.get(),
            write_bytes: self.limits.write_bytes.get(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ForestPacketNode {
    pub parent: HlodNode,
    pub rows: usize,
    pub identity: NodePacketIdentity,
}

pub struct ForestPacketReport {
    pub request: HlodRequest,
    pub hits: usize,
    pub nodes: Vec<ForestPacketNode>,
    pub placement_payload_bytes: u64,
    pub publication: Option<DeltaPublishStats>,
    pub retained: Option<RetainedForestPacket>,
}

/// One decoder-admitted packet, with its full working allowance reserved as
/// a conservative retained charge. Other verified startup nodes are summaries.
pub struct RetainedForestPacket {
    pub slab: Arc<NodeTierSlab>,
    pub charged_bytes: u64,
}

/// Reopen an exact requested set against an immutable room, cook only misses,
/// and verify the complete CPU product set after an atomic publication.
/// The cheap generation predicate is used throughout, including under pack locks.
/// The source owner can revalidate file witnesses once before publication.
pub fn reconcile(
    pages: &PlacementPages,
    policy: &ForestPacketPolicy,
    parents: &[HlodNode],
    output: &Path,
    request: HlodRequest,
    current: impl Fn() -> bool,
    verify_source: impl Fn() -> bool,
) -> Result<ForestPacketReport, WorldError> {
    reconcile_with_retention(
        pages,
        policy,
        parents,
        output,
        request,
        None,
        current,
        verify_source,
    )
}

/// Keep one exact packet from the final verified reopen. The selected parent
/// is decoded last so it cannot overlap another packet's decode workspace.
pub fn reconcile_with_retention(
    pages: &PlacementPages,
    policy: &ForestPacketPolicy,
    parents: &[HlodNode],
    output: &Path,
    request: HlodRequest,
    retain: Option<HlodNode>,
    current: impl Fn() -> bool,
    verify_source: impl Fn() -> bool,
) -> Result<ForestPacketReport, WorldError> {
    reconcile_in_store(
        pages,
        policy,
        parents,
        request,
        retain,
        &current,
        verify_source,
        || {
            HlodProductService::open_node_packets_if_current(
                output,
                policy.target.clone(),
                policy.publication_grant(),
                &current,
            )
        },
    )
}

/// Reconcile against a caller-funded store. Reopen the same target after a
/// publication, using a fresh catalog snapshot and its current write allowance.
pub fn reconcile_in_store(
    pages: &PlacementPages,
    policy: &ForestPacketPolicy,
    parents: &[HlodNode],
    request: HlodRequest,
    retain: Option<HlodNode>,
    current: impl Fn() -> bool,
    verify_source: impl Fn() -> bool,
    open: impl Fn() -> Result<NodePacketStore, WorldError>,
) -> Result<ForestPacketReport, WorldError> {
    if !parents.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(invalid("forest requested parents must be strictly ordered"));
    }
    let plan_bytes = (size_of::<ForestPacketNode>() + size_of::<HlodNode>()) as u64;
    if parents.len() as u64 > policy.limits.metadata_bytes.get() / plan_bytes {
        return Err(invalid(
            "forest requested parents exceed the metadata grant",
        ));
    }
    if retain.is_some_and(|parent| parents.binary_search(&parent).is_err()) {
        return Err(invalid(
            "retained forest parent is outside the reconcile scope",
        ));
    }
    require_current(&current)?;
    let (assets, world) = pages.derived_source();
    let resolver = DonorResolver::new(assets, world);
    let source = NodePacketSource {
        pages,
        resolver: &resolver,
        recipe: policy.node_packet_recipe(),
    };
    let select = |_: &str| Some(policy.mesh_lod as usize);
    let read = policy.node_packet_read_grant();
    let reopen = |store: &NodePacketStore| -> Result<ReopenedPackets, WorldError> {
        let mut result = ReopenedPackets::default();
        let ordered = parents
            .iter()
            .copied()
            .filter(|&parent| Some(parent) != retain)
            .chain(retain);
        for parent in ordered {
            require_current(&current)?;
            if Some(parent) == retain {
                match store.reopen_tier_slab(source, parent, request, read, select)? {
                    Some(slab) => {
                        result.nodes.push(summarize(slab.packet()));
                        result.retained = Some(RetainedForestPacket {
                            slab: Arc::new(slab),
                            charged_bytes: read.working_bytes,
                        });
                    }
                    None => result.missed.push(parent),
                }
            } else if let Some(packet) = store.reopen(source, parent, request, read, select)? {
                result.nodes.push(summarize(&packet));
            } else {
                result.missed.push(parent);
            }
        }
        if retain.is_some() {
            result.nodes.sort_unstable_by_key(|node| node.parent);
        }
        Ok(result)
    };
    let attempt = || {
        let store = open()?;
        let mut verified = reopen(&store)?;
        let hits = verified.nodes.len();
        let mut payloads = HlodReadBudget::new(policy.limits.source_payload_bytes.get());
        let publication = if verified.missed.is_empty() {
            None
        } else {
            let missed = std::mem::take(&mut verified.missed);
            verified.retained = None;
            let mut batch = store.prepare_batch(source, request, missed)?;
            while batch.pending() != 0 {
                batch.advance(
                    policy.limits.jobs_per_window.get(),
                    select,
                    &current,
                    |parent| {
                        NodePacket::build(
                            pages,
                            &resolver,
                            parent,
                            request,
                            source.recipe,
                            select,
                            NodePacketGrant {
                                shard_reads: &mut payloads,
                                max_rows: read.max_rows,
                            },
                        )
                    },
                )?;
            }
            let prepared = batch.finish()?;
            require_current(&current)?;
            let committed = prepared
                .publish_guarded(request, PublicationGuard::new(&current, &verify_source))?;
            let readback = open()?;
            verified = reopen(&readback)?;
            if !verified.missed.is_empty() {
                if readback.catalog_digest() != committed.stats.catalog_digest() {
                    return Err(io(
                        "forest packet readback",
                        std::io::Error::new(
                            ErrorKind::WouldBlock,
                            "publication was superseded before packet readback",
                        ),
                    ));
                }
                return Err(invalid("current forest packet missing after publication"));
            }
            Some(committed.stats)
        };
        require_current(&current)?;
        Ok(ForestPacketReport {
            request,
            nodes: verified.nodes,
            hits,
            placement_payload_bytes: payloads.used_bytes(),
            publication,
            retained: verified.retained,
        })
    };
    // Concurrent Game, Editor, and offline cooks may share a store. Reopen
    // and recheck dependencies after a changed predecessor or readback.
    let mut retries = 3;
    loop {
        match attempt() {
            Err(error) if retries > 0 && error.is_publication_conflict() => {
                require_current(&current)?;
                retries -= 1;
            }
            result => return result,
        }
    }
}

#[derive(Default)]
struct ReopenedPackets {
    nodes: Vec<ForestPacketNode>,
    missed: Vec<HlodNode>,
    retained: Option<RetainedForestPacket>,
}

fn summarize(packet: &NodePacket) -> ForestPacketNode {
    ForestPacketNode {
        parent: packet.parent(),
        rows: packet.members().len(),
        identity: codec::identity(packet),
    }
}

fn require_current(current: &impl Fn() -> bool) -> Result<(), WorldError> {
    if current() {
        Ok(())
    } else {
        Err(invalid("forest packet request was withdrawn"))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use mundus_world::{CookOptions, WORLD_INDEX_KEY, WorldIndex};
    use std::fs;
    use std::io::Write;

    fn policy_record() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "world": "world",
            "space": "coast",
            "profile": "forest",
            "bases": ["oak-crown", "oak-trunk"],
            "mesh_lod": 2,
            "startup_parents": [[3, 1], [-4, 6]],
            "limits": {
                "metadata_bytes": 65536,
                "product_bytes": 262144,
                "staged_product_bytes": 1048576,
                "write_bytes": 2097152,
                "source_payload_bytes": 1048576,
                "working_bytes": 2097152,
                "max_rows_per_node": 4096,
                "jobs_per_window": 1
            }
        })
    }

    #[test]
    fn forest_policy_is_optional_and_demand_does_not_rekey_packet_products() {
        assert!(
            ForestPacketPolicy::read_optional(&Vfs::new(vec![]))
                .unwrap()
                .is_none()
        );
        let mut record = policy_record();
        let parse = |record: &serde_json::Value| {
            ForestPacketPolicy::from_bytes(&serde_json::to_vec(record).unwrap())
        };
        let original = parse(&record).unwrap();
        assert_eq!(original.startup_parents()[0].xz(), [-4, 6]);
        record["startup_parents"] = serde_json::json!([[2, 1]]);
        record["bases"] = serde_json::json!(["oak-crown", "oak-trunk", "fir-crown"]);
        assert_eq!(parse(&record).unwrap().target(), original.target());
        record["main_view"] = serde_json::json!({
            "parent": [2, 1], "distance_bands": "settings/forest-distance-bands.json"
        });
        assert_eq!(parse(&record).unwrap().target(), original.target());
        assert!(!parse(&record).unwrap().main_view.unwrap().steady_deferred);
        record["main_view"]["steady_deferred"] = serde_json::json!(true);
        assert!(parse(&record).unwrap().main_view.unwrap().steady_deferred);
        record["main_view"]["parent_geometry"] = serde_json::json!({
            "profile": "forest-far", "recipe": "settings/forest-far-lods.json", "metadata_bytes": 131072
        });
        assert_eq!(parse(&record).unwrap().target(), original.target());
        record["main_view"]["parent_geometry"]["recipe"] =
            serde_json::json!("../forest-far-lods.json");
        assert!(parse(&record).is_err());
        record["main_view"]["parent_geometry"]["recipe"] =
            serde_json::json!("settings/forest-far-lods.json");
        record["main_view"]["parent"] = serde_json::json!([3, 1]);
        assert!(parse(&record).is_err());
        record["main_view"]["parent"] = serde_json::json!([2, 1]);
        record["main_view"]["distance_bands"] = serde_json::json!("../distance-bands.json");
        assert!(parse(&record).is_err());
        record["main_view"] = serde_json::Value::Null;
        record["deferred_singletons_parent"] = serde_json::json!([2, 1]);
        let source_only = parse(&record).unwrap();
        assert_eq!(
            source_only.deferred_singletons_parent().unwrap().xz(),
            [2, 1]
        );
        assert_eq!(source_only.target(), original.target());
        record["deferred_singletons_parent"] = serde_json::json!([3, 1]);
        assert!(parse(&record).is_err());
        record["deferred_singletons_parent"] = serde_json::Value::Null;
        record["startup_parents"] = serde_json::json!([[2, 1], [2, 1]]);
        assert!(parse(&record).is_err());
        record["version"] = serde_json::json!(0);
        assert!(matches!(
            parse(&record),
            Err(WorldError::Version { found: 0, .. })
        ));
    }

    fn packed_forest_fixture(root: &Path) -> (Vfs, PlacementPages, ForestPacketPolicy) {
        packed_forest_fixture_at_height(root, 0.9, false)
    }

    pub(in crate::hlod) fn packed_forest_fixture_at_height(
        root: &Path,
        height: f32,
        include_east: bool,
    ) -> (Vfs, PlacementPages, ForestPacketPolicy) {
        const SPACE: &str = "courtyard";
        const BANDS: &str = "settings/forest-distance-bands.json";
        let mut record = policy_record();
        record["world"] = "portal-lab".into();
        record["space"] = SPACE.into();
        record["bases"] = serde_json::json!(["sculpture"]);
        record["startup_parents"] = serde_json::json!([[-1, 0], [0, 0]]);
        record["main_view"] = serde_json::json!({ "parent": [-1, 0], "distance_bands": BANDS });
        let stage = root.join("loose");
        let file = |key: &str| {
            let path = stage.join(key);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::File::create(path)
        };
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let source = Vfs::new(vec![Mount::loose(&source).unwrap()]);
        CookOptions {
            placement_pages: true,
        }
        .cook_to_with_catalog(
            |key| {
                let bytes = source.read(key)?;
                if key != "world/portal-lab/spaces/courtyard.json" {
                    return Ok(bytes);
                }
                let mut scene: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let rows = scene["placements"].as_array_mut().unwrap();
                rows.retain(|row| {
                    row["id"] == "sculpture-west" || include_east && row["id"] == "sculpture-east"
                });
                let west = rows
                    .iter_mut()
                    .find(|row| row["id"] == "sculpture-west")
                    .unwrap();
                west.as_object_mut().unwrap().remove("marker");
                west["pose"]["translation"][1] = serde_json::json!(height);
                scene.as_object_mut().unwrap().remove("terrain");
                scene["grass_patches"] = serde_json::json!([]);
                Ok(serde_json::to_vec(&scene).unwrap())
            },
            |key, bytes| file(key)?.write_all(bytes),
            |key, len| {
                source.copy_exact_to(key, len, &mut file(key)?)?;
                Ok(())
            },
            |header| {
                crate::records::authoring_world_view(&source, header)
                    .map(|world| world.catalog().clone())
                    .map_err(|error| WorldError::Invalid(error.to_string()))
            },
        )
        .unwrap();
        file(POLICY_KEY)
            .unwrap()
            .write_all(record.to_string().as_bytes())
            .unwrap();
        file(BANDS)
            .unwrap()
            .write_all(
                br#"{
            "version": 2,
            "cell_128": {"enter_meters": 100, "exit_meters": 80,
                         "prefetch_enter_meters": 90, "prefetch_exit_meters": 90},
            "cell_256": {"enter_meters": 250, "exit_meters": 220,
                         "prefetch_enter_meters": 235, "prefetch_exit_meters": 235},
            "cell_512": {"enter_meters": 500, "exit_meters": 440,
                         "prefetch_enter_meters": 470, "prefetch_exit_meters": 470},
            "cell_1024": {"enter_meters": 1000, "exit_meters": 900,
                          "prefetch_enter_meters": 950, "prefetch_exit_meters": 950}
        }"#,
            )
            .unwrap();
        let packed = root.join("packed");
        crate::records::stage_authored_fixture(&source, &stage);
        mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&stage).unwrap()]), &packed).unwrap();
        let vfs = Vfs::new(vec![Mount::packed(&packed).unwrap()]);
        let world = WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let world = crate::records::cooked_world_view(&vfs, &Arc::new(world)).unwrap();
        let pages = PlacementPages::read(&vfs, world, SPACE).unwrap();
        let policy = ForestPacketPolicy::read_optional(&vfs).unwrap().unwrap();
        (vfs, pages, policy)
    }

    #[test]
    fn forest_reconcile_retains_only_the_authored_verified_packet() {
        let root = tempfile::tempdir().unwrap();
        let (vfs, pages, policy) = packed_forest_fixture(root.path());
        let main = policy.read_main_view(&vfs).unwrap().unwrap();
        assert_eq!(main.parent.xz(), [-1, 0]);
        assert_eq!(
            main.distance_bands.band(HlodLevel::Cell256).exit_meters(),
            220.0
        );
        let output = root.path().join("derived");
        let request = |sequence| HlodRequest {
            source_generation: 1,
            sequence,
        };
        let retained = |sequence| {
            reconcile_with_retention(
                &pages,
                &policy,
                policy.startup_parents(),
                &output,
                request(sequence),
                Some(main.parent),
                || true,
                || true,
            )
            .unwrap()
        };
        let mut cold = retained(1);
        assert_eq!(cold.hits, 0);
        assert!(cold.publication.is_some());
        assert_eq!(
            cold.retained.take().unwrap().slab.packet().parent(),
            main.parent
        );
        let warm = retained(2);
        assert_eq!(warm.hits, 2);
        assert_eq!(warm.placement_payload_bytes, 0);
        assert!(warm.publication.is_none());
        assert_eq!(warm.nodes, cold.nodes);
        let retained = warm.retained.unwrap();
        assert_eq!(retained.charged_bytes, policy.limits.working_bytes.get());
        assert_eq!(retained.slab.packet().parent(), main.parent);
        assert!(retained.slab.packet().matches_request(request(2)));
        assert_eq!(retained.slab.packet().members()[0].id, "sculpture-west");
        assert!(retained.slab.packet().buckets()[0].parent.bounds.is_some());
        assert_eq!(
            codec::identity(retained.slab.packet()),
            warm.nodes[0].identity
        );
        let (assets, world) = pages.derived_source();
        let resolver = DonorResolver::new(assets, world);
        let source = NodePacketSource {
            pages: &pages,
            resolver: &resolver,
            recipe: policy.node_packet_recipe(),
        };
        let store = HlodProductService::open_node_packets(
            &output,
            policy.target().clone(),
            policy.publication_grant(),
        )
        .unwrap();
        assert!(
            store
                .retained_tier_slab_is_current(source, &retained.slab, request(2))
                .unwrap()
        );
        assert!(
            !store
                .retained_tier_slab_is_current(source, &retained.slab, request(3))
                .unwrap()
        );
        assert!(std::ptr::eq(
            retained.slab.packet(),
            retained.slab.packet_arc().as_ref()
        ));
        let stats = reconcile(
            &pages,
            &policy,
            policy.startup_parents(),
            &output,
            request(3),
            || true,
            || true,
        )
        .unwrap();
        assert_eq!(stats.nodes, warm.nodes);
        assert!(stats.retained.is_none());
    }

    #[test]
    fn forest_reconcile_recovers_when_a_competing_source_wins_readback() {
        let root = tempfile::tempdir().unwrap();
        let (vfs, pages, policy) = packed_forest_fixture(root.path());
        let mut competing_recipe: serde_json::Value =
            serde_json::from_slice(&vfs.read(POLICY_KEY).unwrap()).unwrap();
        competing_recipe["mesh_lod"] = serde_json::json!(0);
        let competing =
            ForestPacketPolicy::from_bytes(&competing_recipe.to_string().into_bytes()).unwrap();
        assert_eq!(
            [
                &policy.target.world,
                &policy.target.space,
                &policy.target.profile
            ],
            [
                &competing.target.world,
                &competing.target.space,
                &competing.target.profile
            ]
        );
        assert_ne!(policy.target.recipe, competing.target.recipe);
        let output = root.path().join("derived");
        let request = |sequence| HlodRequest {
            source_generation: 1,
            sequence,
        };
        let opens = std::cell::Cell::new(0);
        let open = || {
            if opens.replace(opens.get() + 1) == 1 {
                // Run a full independent publication after our successful CAS
                // and before selecting the active catalogue for readback.
                let winner = reconcile(
                    &pages,
                    &competing,
                    competing.startup_parents(),
                    &output,
                    request(2),
                    || true,
                    || true,
                )?;
                assert!(winner.publication.is_some());
            }
            HlodProductService::open_node_packets(
                &output,
                policy.target().clone(),
                policy.publication_grant(),
            )
        };
        let parent = policy.startup_parents()[0];
        let receipt = reconcile_in_store(
            &pages,
            &policy,
            &[parent],
            request(1),
            Some(parent),
            || true,
            || true,
            open,
        )
        .expect("the original source can recover after its readback was superseded");
        assert_eq!(receipt.request, request(1));
        assert_eq!(receipt.retained.unwrap().slab.packet().parent(), parent);
        let control = reconcile(
            &pages,
            &competing,
            &competing.startup_parents()[1..],
            &output,
            request(3),
            || true,
            || true,
        )
        .unwrap();
        assert_eq!(control.hits, 1);
        assert!(control.publication.is_none());
    }
}
