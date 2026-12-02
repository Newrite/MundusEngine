//! Prepare a complete forest product inventory against one immutable effective placement cut.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use mundus_vfs::{DeltaPublishStats, PrivatePackScrub, PublicationGuard, ResourceFingerprint, Vfs};
use mundus_world::{
    PlacementPages, WorldError,
    hlod::{
        HlodLevel, HlodNode, HlodRequest,
        donors::DonorResolver,
        forest_canopy::{ForestCanopyCatalogue, ForestCanopyOutcome, ForestCanopyRegionBuild},
        forest_geometry::ForestGeometry,
        forest_visual::{geometry::VisualForestMesh, product_key},
        node_packet::{
            codec::{NodePacketReadGrant, NodePacketSource, PreparedNodeBindings},
            tier::{NodeTierGrant, NodeTierPayload, NodeTierPlan, NodeTierSlab},
        },
        service::{
            HlodProductService, HlodPublicationGrant,
            node_packet::{
                NodePacketReader, NodePacketStore, PreparedSlabReceipt, PreparedTierReceipt,
            },
        },
    },
};
use serde::{Deserialize, Serialize};

use super::{
    forest_packets::{self, ForestPacketPolicy},
    forest_tiers::{
        self, ForestTierPolicy, ForestTierProgress, ForestTierReport, ForestTierWork, canopy,
    },
    forest_visual::{
        VisualForestInput,
        catalogue::{VisualForestCatalogue, VisualForestRegion},
        decode_product, encode_product,
    },
    invalid, io,
};

mod inventory;
mod window;
use inventory::{Address, Backing, Inventory, Located, VisualRecord};

#[derive(Clone, Copy, Debug)]
pub struct ForestPreprocessOptions {
    pub canopy: bool,
    pub visual: bool,
    /// Host memory available to concurrently fitting nodes. Zero uses one
    /// recipe-admitted job at a time when the caller has no memory sample.
    pub host_budget_bytes: u64,
    /// Offline or editor repair of one node. A partial cook is never sealed as
    /// a complete game startup. Only its canopy catalogue entry is replaced.
    pub selected: Option<HlodNode>,
}

#[derive(Debug, Default)]
pub struct ForestPreprocessStats {
    pub validation: Duration,
    pub dependencies: Duration,
    pub fitting: Duration,
    pub visual: Duration,
    pub catalogue: Duration,
    pub serialization: Duration,
    pub writes: Duration,
    pub elapsed: Duration,
    pub reused_slabs: usize,
    pub regenerated_slabs: usize,
    pub reused_tiers: usize,
    pub regenerated_tiers: usize,
    pub reused_canopies: usize,
    pub fitted_canopies: usize,
    pub ready_canopies: usize,
    pub rebuilt_visuals: usize,
    pub reused_visuals: usize,
    pub grant_splits: usize,
    pub peak_fit_bytes: u64,
    pub written_bytes: u64,
    pub reused_completion: bool,
    pub publication_retries: usize,
    pub repaired_windows: usize,
    pub private_scrub: PrivatePackScrub,
}

impl ForestPreprocessStats {
    fn note_write(&mut self, stats: Option<&DeltaPublishStats>) {
        if let Some(stats) = stats {
            self.written_bytes = self
                .written_bytes
                .saturating_add(stats.entries.written_bytes)
                .saturating_add(stats.catalog_bytes);
        }
    }
}

pub struct ForestPreprocessReport {
    /// None only for a scoped offline/editor repair.
    pub prepared: Option<Arc<PreparedForest>>,
    pub window: Option<(PreparedForestWindow, ForestTierReport)>,
    pub stats: ForestPreprocessStats,
}

pub struct ForestPreprocess<'a> {
    pages: &'a PlacementPages,
    lower: &'a ForestPacketPolicy,
    tiers: &'a ForestTierPolicy,
    output: &'a Path,
    options: ForestPreprocessOptions,
    geometry: Arc<ForestGeometry>,
    recipe: Option<canopy::ForestCanopyRecipe>,
    stamp: [u8; 32],
    roots: BTreeSet<HlodNode>,
    previous: Option<Inventory>,
    validated: Option<PreparedForest>,
    stats: ForestPreprocessStats,
    started: Instant,
}

struct Draft {
    inventory: Inventory,
    canopies: BTreeMap<HlodNode, ForestCanopyRegionBuild>,
    visuals: BTreeMap<HlodNode, VisualForestRegion>,
}

impl Draft {
    fn new(stamp: [u8; 32]) -> Self {
        Self {
            inventory: Inventory::new(stamp),
            canopies: BTreeMap::new(),
            visuals: BTreeMap::new(),
        }
    }

    fn append(&mut self, mut window: Self) {
        self.inventory.append(window.inventory);
        self.canopies.append(&mut window.canopies);
        self.visuals.append(&mut window.visuals);
    }

    fn discard(&mut self, windows: &BTreeSet<HlodNode>) {
        let retain = |mut node: HlodNode| loop {
            if windows.contains(&node) {
                return false;
            }
            let Some(parent) = node.parent() else {
                return true;
            };
            node = parent;
        };
        self.inventory.retain_nodes(&retain);
        self.canopies.retain(|&node, _| retain(node));
        self.visuals.retain(|&node, _| retain(node));
    }
}

enum Completion {
    Repair(BTreeSet<HlodNode>),
    Ready(Option<Arc<PreparedForest>>),
}

pub struct PreparedForest {
    private: Arc<NodePacketReader>,
    mounted: Arc<NodePacketReader>,
    assets: Arc<Vfs>,
    bindings: PreparedNodeBindings,
    geometry: Arc<ForestGeometry>,
    slabs: BTreeMap<HlodNode, Located<PreparedSlabReceipt>>,
    tiers: BTreeMap<HlodNode, Located<PreparedTierReceipt>>,
    split: BTreeSet<HlodNode>,
    canopy: Option<(Arc<NodePacketReader>, Arc<ForestCanopyCatalogue>)>,
    visual_catalogue: Option<Arc<VisualForestCatalogue>>,
    visual: BTreeMap<HlodNode, PreparedVisual>,
    read_grant: NodePacketReadGrant,
    tier_grant: NodeTierGrant,
    max_nodes: usize,
}

pub struct PreparedForestWindow {
    pub plans: BTreeMap<HlodNode, NodeTierPlan>,
    pub slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    pub geometry: Arc<ForestGeometry>,
    pub roots: Vec<HlodNode>,
    pub declined: Vec<HlodNode>,
    pub working_bytes: u64,
}

pub struct PreparedVisual {
    pub product: [u8; 32],
    pub body: ResourceFingerprint,
    pub draws: Vec<usize>,
    pub source_rows: u32,
    backing: Backing,
}

impl PreparedForest {
    pub fn geometry(&self) -> &Arc<ForestGeometry> {
        &self.geometry
    }

    pub fn has_canopy(&self) -> bool {
        self.canopy.is_some()
    }

    pub fn canopy(&self) -> Option<(Arc<NodePacketReader>, Arc<ForestCanopyCatalogue>)> {
        self.canopy.clone()
    }

    pub fn visual_catalogue(&self) -> Option<Arc<VisualForestCatalogue>> {
        self.visual_catalogue.clone()
    }

    pub fn visual(&self, node: HlodNode) -> Option<&PreparedVisual> {
        self.visual.get(&node)
    }

    pub fn read_visual(
        &self,
        node: HlodNode,
        max_bytes: u64,
    ) -> Result<VisualForestMesh, WorldError> {
        let item = self
            .visual(node)
            .ok_or_else(|| invalid("unprepared visual forest node"))?;
        let key = product_key(item.product);
        let vfs = match item.backing {
            Backing::Private => self.private.prepared_product_snapshot(),
            Backing::Mounted => &self.assets,
        };
        if item.body.len > max_bytes {
            return Err(WorldError::ReadGrant {
                key,
                required_bytes: item.body.len,
                available_bytes: max_bytes,
            });
        }
        let bytes = vfs
            .read_range_exact_measured(&key, 0..item.body.len, max_bytes)
            .map_err(|error| io(&key, error))?;
        if ResourceFingerprint::from_bytes(&bytes.bytes) != item.body {
            return Err(invalid(
                "prepared visual forest body differs from its inventory",
            ));
        }
        decode_product(item.product, &bytes.bytes)
    }

    pub fn load_window(
        &self,
        roots: &[HlodNode],
        request: HlodRequest,
        shared: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        current: impl Fn() -> bool,
    ) -> Result<Option<PreparedForestWindow>, WorldError> {
        let mut admitted = BTreeSet::new();
        let mut declined = BTreeSet::new();
        let mut pending = roots.to_vec();
        while let Some(node) = pending.pop() {
            if self.split.contains(&node) {
                declined.insert(node);
                pending.extend(
                    node.children()
                        .ok_or_else(|| invalid("invalid prepared forest split"))?,
                );
            } else if self.tiers.contains_key(&node) {
                admitted.insert(node);
            } else {
                declined.insert(node);
            }
        }
        let closure = forest_tiers::local_closure(admitted.iter().copied(), self.max_nodes)?;
        let mut slabs = BTreeMap::new();
        let mut plans = BTreeMap::new();
        for node in closure {
            if !current() {
                return Ok(None);
            }
            if node.level() == HlodLevel::Cell256 {
                let entry = self
                    .slabs
                    .get(&node)
                    .ok_or_else(|| invalid("prepared forest slab missing"))?;
                let reader = self.reader(entry.backing);
                let loaded = if let Some(slab) = shared.get(&node)
                    && slab.packet().matches_request(request)
                    && entry.receipt.matches(slab)
                {
                    slab.clone()
                } else {
                    Arc::new(reader.load_prepared_slab(
                        node,
                        &entry.receipt,
                        &self.bindings,
                        request,
                        self.read_grant,
                    )?)
                };
                slabs.insert(node, loaded);
            }
            let tier = self
                .tiers
                .get(&node)
                .ok_or_else(|| invalid("prepared forest tier missing"))?;
            plans.insert(
                node,
                self.reader(tier.backing).load_prepared_tier(
                    node,
                    &tier.receipt,
                    request,
                    self.tier_grant,
                    &slabs,
                )?,
            );
        }
        let working_bytes = self
            .read_grant
            .working_bytes
            .saturating_mul(slabs.len() as u64);
        Ok(current().then_some(PreparedForestWindow {
            plans,
            slabs,
            geometry: self.geometry.clone(),
            roots: admitted.into_iter().collect(),
            declined: declined.into_iter().collect(),
            working_bytes,
        }))
    }

    pub fn has_tier(&self, node: HlodNode) -> bool {
        self.tiers.contains_key(&node)
    }

    fn reader(&self, backing: Backing) -> &NodePacketReader {
        match backing {
            Backing::Private => &self.private,
            Backing::Mounted => &self.mounted,
        }
    }
}

impl<'a> ForestPreprocess<'a> {
    pub fn validate(
        pages: &'a PlacementPages,
        lower: &'a ForestPacketPolicy,
        tiers: &'a ForestTierPolicy,
        output: &'a Path,
        options: ForestPreprocessOptions,
        current: &(impl Fn() -> bool + Sync),
    ) -> Result<Self, WorldError> {
        let started = Instant::now();
        let (assets, world) = pages.derived_source();
        tiers.validate_source(pages, lower.node_packet_recipe())?;
        let geometry = Arc::new(
            tiers
                .open_geometry(Arc::new(assets.clone()), world.clone())?
                .ok_or_else(|| invalid("forest preprocessing requires prepared far geometry"))?,
        );
        let recipe = if options.canopy {
            Some(
                canopy::ForestCanopyRecipe::read_optional(assets)?.ok_or_else(|| {
                    invalid("forest preprocessing requires the active canopy recipe")
                })?,
            )
        } else {
            None
        };
        let roots = match options.selected {
            Some(node) => BTreeSet::from([node]),
            None => tiers
                .forest_roots(pages, lower)?
                .into_iter()
                .chain(tiers.startup_nodes().iter().copied().map(root))
                .chain(lower.startup_parents().iter().copied().map(root))
                .collect(),
        };
        if !assets.is_packed_snapshot() {
            return Err(invalid(
                "forest preprocessing requires a sealed packed snapshot",
            ));
        }
        let stamp = if options.selected.is_none() {
            let mut hash = blake3::Hasher::new_derive_key("mundus-cook:prepared-forest-input:v1");
            let inputs = assets
                .packed_input_digest("hlod/")
                .ok_or_else(|| invalid("forest preprocessing requires a sealed packed snapshot"))?;
            hash.update(&inputs);
            hash.update(&pages.index_fingerprint().digest);
            hash.update(&geometry.fingerprint().digest);
            hash.update(&[u8::from(options.canopy), u8::from(options.visual)]);
            *hash.finalize().as_bytes()
        } else {
            // A selected repair does not publish an inventory.
            [0; 32]
        };
        let mut state = Self {
            pages,
            lower,
            tiers,
            output,
            options,
            geometry,
            recipe,
            stamp,
            roots,
            previous: None,
            validated: None,
            stats: ForestPreprocessStats::default(),
            started,
        };
        if options.selected.is_none() && current() {
            state.stats.private_scrub =
                mundus_vfs::scrub_private_pack_if_current(assets, output, current)
                    .map_err(|source| io(&output.display().to_string(), source))?;
            let private = Arc::new(state.open(state.canopy_grant(), current)?.into_reader());
            let mounted = NodePacketReader::new(
                assets.clone(),
                lower.target().clone(),
                state.canopy_grant(),
            )?;
            let max_bytes = state.inventory_grant();
            // The private store's catalogue can refer back to cooked bodies in
            // the mount stack. Its seal is just as content checked as a mounted
            // supplied inventory.
            for (store, backing) in [(&*private, Backing::Private), (&mounted, Backing::Mounted)] {
                let entry = store
                    .forest_preparation_bytes(max_bytes)
                    .and_then(|bytes| bytes.map(|bytes| Inventory::decode(&bytes)).transpose());
                match entry {
                    Ok(Some(inventory)) => {
                        if backing == Backing::Private {
                            state.previous = Some(inventory.clone());
                        }
                        if inventory.stamp == stamp {
                            let candidate =
                                state.assemble(inventory, backing, private.clone(), current);
                            if let Ok(Some(ready)) = candidate {
                                state.validated = Some(ready);
                                break;
                            }
                        }
                    }
                    Ok(None)
                    | Err(WorldError::Version { .. })
                    | Err(WorldError::Invalid(_))
                    | Err(WorldError::Json { .. }) => {}
                    Err(WorldError::Io { source, .. })
                        if matches!(
                            source.kind(),
                            ErrorKind::NotFound | ErrorKind::InvalidData
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        require_current(current)?;
        state.stats.validation = started.elapsed();
        Ok(state)
    }

    pub fn generate(
        self,
        request: HlodRequest,
        current: &(impl Fn() -> bool + Sync),
    ) -> Result<ForestPreprocessReport, WorldError> {
        self.generate_with_publication(request, current, || {})
    }

    pub fn generate_with_publication(
        self,
        request: HlodRequest,
        current: &(impl Fn() -> bool + Sync),
        before_publication: impl FnOnce(),
    ) -> Result<ForestPreprocessReport, WorldError> {
        self.generate_checked(request, current, &|| true, before_publication)
    }

    pub fn generate_for_editor(
        self,
        request: HlodRequest,
        current: &(impl Fn() -> bool + Sync),
        verify_source: &impl Fn() -> bool,
    ) -> Result<ForestPreprocessReport, WorldError> {
        self.generate_checked(request, current, verify_source, || {})
    }

    fn generate_checked(
        mut self,
        request: HlodRequest,
        current: &(impl Fn() -> bool + Sync),
        verify_source: &impl Fn() -> bool,
        before_publication: impl FnOnce(),
    ) -> Result<ForestPreprocessReport, WorldError> {
        require_current(current)?;
        if let Some(prepared) = self.validated.take() {
            before_publication();
            self.stats.reused_completion = true;
            self.stats.reused_slabs = prepared.slabs.len();
            self.stats.reused_tiers = prepared.tiers.len();
            self.stats.reused_visuals = prepared.visual.len();
            self.stats.grant_splits = prepared.split.len();
            if let Some((_, catalogue)) = &prepared.canopy {
                self.stats.ready_canopies = catalogue.regions().len();
                self.stats.reused_canopies = self
                    .previous
                    .as_ref()
                    .map_or(self.stats.ready_canopies, |inventory| {
                        inventory.canopies.len()
                    });
            }
            self.stats.elapsed = self.started.elapsed();
            return Ok(ForestPreprocessReport {
                prepared: Some(Arc::new(prepared)),
                window: None,
                stats: self.stats,
            });
        }

        let (assets, world) = self.pages.derived_source();
        let resolver = DonorResolver::new(assets, world);
        let source = NodePacketSource {
            pages: self.pages,
            resolver: &resolver,
            recipe: self.lower.node_packet_recipe(),
        };
        let mut draft = Draft::new(self.stamp);
        let mut selected_window = None;
        let mut pending: Vec<_> = self.roots.iter().rev().copied().collect();
        let mounted = NodePacketReader::new(
            assets.clone(),
            self.lower.target().clone(),
            self.canopy_grant(),
        )?;
        let mut before_publication = Some(before_publication);
        let mut repairs = 0;
        let mut reconciliation = None;
        let prepared = loop {
            while let Some(window) = pending.pop() {
                let mut retries = 0;
                let result = retry_publication(current, &mut retries, || {
                    let before = Instant::now();
                    let data = self.prepare_window(
                        window,
                        source,
                        &mounted,
                        request,
                        current,
                        verify_source,
                    )?;
                    self.stats.dependencies += before.elapsed();
                    let Some(data) = data else {
                        return Ok(None);
                    };
                    let mut staged = Draft::new(self.stamp);
                    self.record_window(
                        source,
                        &data,
                        &mounted,
                        request,
                        current,
                        verify_source,
                        &mut staged,
                    )?;
                    Ok(Some((data, staged)))
                });
                self.stats.publication_retries += retries;
                if let Some((data, staged)) = result? {
                    draft.append(staged);
                    if self.options.selected.is_some() {
                        selected_window =
                            Some(data.into_prepared(window, self.lower.node_packet_read_grant()));
                    }
                } else {
                    if self.options.selected.is_some() {
                        return Err(invalid(format!(
                            "selected forest tier {window:?} exceeds its authored grant"
                        )));
                    }
                    let children = window
                        .children()
                        .filter(|nodes| nodes[0].level() >= HlodLevel::Cell256)
                        .ok_or_else(|| {
                            invalid(format!(
                                "canonical forest slab {window:?} exceeds its authored grant"
                            ))
                        })?;
                    draft.inventory.split.push(Address::from(window));
                    self.stats.grant_splits += 1;
                    pending.extend(children.into_iter().rev());
                }
            }
            if let Some(before) = before_publication.take() {
                before();
            }
            require_current(current)?;
            require_current(verify_source)?;
            let completion = if let Some(node) = self.options.selected {
                self.seal_scoped(node, &draft, source, request, current, verify_source)
            } else {
                draft.inventory.ordered();
                self.seal(&draft, source, &mounted, request, current, verify_source)
            };
            if reconciliation.is_none()
                && match &completion {
                    Ok(Completion::Repair(_)) => true,
                    Err(error) => error.is_publication_conflict(),
                    Ok(Completion::Ready(_)) => false,
                }
            {
                // Another finisher may already be repairing this window. Recheck
                // the catalogue after waiting before discarding any prepared work.
                reconciliation = Some(
                    mundus_vfs::lock_private_pack_reconciliation_if_current(self.output, current)
                        .map_err(|error| io("prepared forest reconciliation", error))?,
                );
                continue;
            }
            match completion? {
                Completion::Ready(snapshot) => break snapshot,
                Completion::Repair(windows) if repairs < 3 => {
                    repairs += 1;
                    self.stats.repaired_windows += windows.len();
                    draft.discard(&windows);
                    pending.extend(windows.into_iter().rev());
                }
                Completion::Repair(_) => {
                    return Err(publication_conflict(
                        "forest dependencies kept changing before inventory publication",
                    ));
                }
            }
        };
        self.stats.elapsed = self.started.elapsed();
        Ok(ForestPreprocessReport {
            prepared,
            window: selected_window,
            stats: self.stats,
        })
    }

    fn seal_scoped(
        &mut self,
        node: HlodNode,
        draft: &Draft,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        current: &impl Fn() -> bool,
        verify_source: &impl Fn() -> bool,
    ) -> Result<Completion, WorldError> {
        if self.recipe.is_none() {
            return Ok(Completion::Ready(None));
        }
        let grant = self.canopy_grant();
        let mut retries = 0;
        let result = retry_publication(current, &mut retries, || {
            require_current(verify_source)?;
            let store = self.open(grant, current)?;
            if !draft
                .inventory
                .superseded_windows(&store, &draft.canopies, current)?
                .is_empty()
            {
                return Ok(Completion::Repair(BTreeSet::from([node])));
            }
            let publication = store.publish_canopy_catalogue(
                source,
                request,
                draft.canopies.values().cloned().collect(),
                Some(node),
                grant.write_bytes,
                PublicationGuard::new(current, verify_source),
            )?;
            self.stats.catalogue += publication.construction;
            self.stats.serialization += publication.serialization;
            self.stats.writes += publication.writing;
            self.note_write(&publication.stats);
            self.open_committed(grant, &publication.stats, current)?;
            Ok(Completion::Ready(None))
        });
        self.stats.publication_retries += retries;
        result
    }

    fn seal(
        &mut self,
        draft: &Draft,
        source: NodePacketSource<'_>,
        mounted: &NodePacketReader,
        request: HlodRequest,
        current: &impl Fn() -> bool,
        verify_source: &impl Fn() -> bool,
    ) -> Result<Completion, WorldError> {
        let before = Instant::now();
        let visual = self
            .options
            .visual
            .then(|| {
                VisualForestCatalogue::encode(
                    self.pages,
                    self.geometry.fingerprint(),
                    draft.visuals.clone(),
                )
            })
            .transpose()?;
        let mut grant = self.canopy_grant();
        let (canopy, catalogue_construction) = self
            .recipe
            .as_ref()
            .map(|_| {
                mounted.encode_full_canopy_catalogue(
                    source,
                    draft.canopies.values().cloned(),
                    grant.write_bytes,
                )
            })
            .transpose()?
            .map_or((None, Duration::ZERO), |(bytes, time)| (Some(bytes), time));
        let bytes = draft.inventory.encode()?;
        self.stats.catalogue += catalogue_construction;
        self.stats.serialization += before.elapsed().saturating_sub(catalogue_construction);
        let payload_bytes = (bytes.len() as u64)
            .saturating_add(visual.as_ref().map_or(0, |bytes| bytes.len() as u64))
            .saturating_add(canopy.as_ref().map_or(0, |bytes| bytes.len() as u64));
        grant.write_bytes = grant
            .write_bytes
            .max(payload_bytes.saturating_add(grant.metadata_bytes));
        let mut retries = 0;
        let result = retry_publication(current, &mut retries, || {
            require_current(verify_source)?;
            let store = self.open(grant, current)?;
            let stale = draft
                .inventory
                .superseded_windows(&store, &draft.canopies, current)?;
            if !stale.is_empty() {
                return Ok(Completion::Repair(stale));
            }
            let before = Instant::now();
            let committed = store.publish_forest_preparation(
                source,
                request,
                &bytes,
                visual.as_deref(),
                canopy.as_deref(),
                PublicationGuard::new(current, verify_source),
            )?;
            self.stats.writes += before.elapsed();
            self.note_write(&committed);
            let readback = self.open_committed(grant, &committed, current)?;
            let ready = self
                .assemble(
                    draft.inventory.clone(),
                    Backing::Private,
                    Arc::new(readback.into_reader()),
                    current,
                )?
                .ok_or_else(|| invalid("complete prepared forest failed immutable readback"))?;
            Ok(Completion::Ready(Some(Arc::new(ready))))
        });
        self.stats.publication_retries += retries;
        result
    }

    fn inventory_grant(&self) -> u64 {
        // The receipt covers a complete spatial work roster. The existing
        // catalogue publication bound grows with the configured write grant.
        self.canopy_grant()
            .write_bytes
            .max(self.options.host_budget_bytes)
    }

    fn upper_grant(&self) -> HlodPublicationGrant {
        self.tiers.publication_grant(self.lower.publication_grant())
    }

    fn canopy_grant(&self) -> HlodPublicationGrant {
        self.recipe.as_ref().map_or(self.upper_grant(), |recipe| {
            recipe.publication_grant(self.upper_grant())
        })
    }

    fn open(
        &self,
        grant: HlodPublicationGrant,
        current: &impl Fn() -> bool,
    ) -> Result<NodePacketStore, WorldError> {
        HlodProductService::open_node_packets_if_current(
            self.output,
            self.lower.target().clone(),
            grant,
            current,
        )
    }

    fn open_committed(
        &self,
        grant: HlodPublicationGrant,
        stats: &DeltaPublishStats,
        current: &impl Fn() -> bool,
    ) -> Result<NodePacketStore, WorldError> {
        let readback = self.open(grant, current)?;
        if readback.catalog_digest() != stats.catalog_digest() {
            return Err(publication_conflict(
                "forest catalogue publication was superseded before readback",
            ));
        }
        Ok(readback)
    }

    fn note_write(&mut self, stats: &DeltaPublishStats) {
        self.stats.note_write(Some(stats));
    }
}

fn root(mut node: HlodNode) -> HlodNode {
    while let Some(parent) = node.parent() {
        node = parent;
    }
    node
}

fn require_current(current: &impl Fn() -> bool) -> Result<(), WorldError> {
    if current() {
        Ok(())
    } else {
        Err(io(
            "prepared forest",
            std::io::Error::new(ErrorKind::Interrupted, "forest source changed"),
        ))
    }
}

fn publication_conflict(message: &'static str) -> WorldError {
    io(
        "prepared forest",
        std::io::Error::new(ErrorKind::WouldBlock, message),
    )
}

fn retry_publication<T>(
    current: &impl Fn() -> bool,
    retries: &mut usize,
    mut attempt: impl FnMut() -> Result<T, WorldError>,
) -> Result<T, WorldError> {
    loop {
        require_current(current)?;
        match attempt() {
            Err(error) if *retries < 3 && error.is_publication_conflict() => *retries += 1,
            result => return result,
        }
    }
}
