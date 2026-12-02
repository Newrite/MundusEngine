//! Open standalone catalogue snapshots for the game and for live authoring.

use bevy::tasks::IoTaskPool;
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::node_packet::codec::NodePacketSource;

use crate::editor::RegionalCanopySource;

use super::*;

#[cfg(test)]
mod tests;

pub(super) enum CatalogueInput<'a> {
    Game(&'a ForestTierStartup, &'a Arc<PlacementPages>),
    Editor(RegionalCanopySource<'a>),
}

pub(super) type CatalogueTask = Task<Result<Option<Catalogue>, WorldError>>;

impl CatalogueInput<'_> {
    fn pages(&self) -> &Arc<PlacementPages> {
        match self {
            Self::Game(_, pages) => pages,
            Self::Editor(source) => source.pages,
        }
    }

    fn editor_revision(&self) -> Option<u64> {
        match self {
            Self::Game(..) => None,
            Self::Editor(source) => Some(source.catalogue_revision),
        }
    }

    fn read(&self, account: Account) -> CatalogueTask {
        let pages = self.pages().clone();
        match self {
            Self::Game(owner, _) => {
                let prepared = owner.prepared().canopy();
                IoTaskPool::get().spawn(async move {
                    let Some((store, products)) = prepared else {
                        return Ok(None);
                    };
                    let bytes = products.retained_bytes();
                    let Some(lease) = account.reserve_staged(0, bytes.saturating_mul(8), 0) else {
                        return Ok(None);
                    };
                    index_catalogue(pages, None, store, products, lease, bytes.saturating_mul(8))
                        .map(Some)
                })
            }
            Self::Editor(source) => {
                let output = source.output.to_owned();
                let lower = source.policy.clone();
                let grant = source.grant;
                let request = source.request.sequence;
                let sequence = source.sequence.clone();
                let revision = source.catalogue_revision;
                IoTaskPool::get().spawn(async move {
                    let store = HlodProductService::open_node_packets_if_current(
                        &output,
                        lower.target().clone(),
                        grant,
                        || sequence.load(Ordering::Acquire) == request,
                    )?;
                    load(pages, revision, &lower, store, account)
                })
            }
        }
    }
}

impl RegionalCanopies {
    pub(super) fn poll_catalogue(&mut self, input: &CatalogueInput<'_>, now: Instant) -> bool {
        let pages = input.pages();
        let editor_revision = input.editor_revision();
        let checked_source = self
            .catalogue
            .as_ref()
            .filter(|catalogue| Arc::ptr_eq(&catalogue.source, pages));
        if checked_source.is_some_and(|catalogue| catalogue.editor_revision == editor_revision) {
            return true;
        }
        let keep_current_coverage = checked_source.is_some();
        if self
            .requested_source
            .as_ref()
            .is_none_or(|requested| !Arc::ptr_eq(requested, pages))
            || self.requested_catalogue_revision != editor_revision
        {
            self.catalogue_task = None;
            self.catalogue_started = None;
            self.catalogue_after = now;
            self.requested_source = Some(pages.clone());
            self.requested_catalogue_revision = editor_revision;
        }
        if let Some(task) = &mut self.catalogue_task {
            if let Some(result) = block_on(poll_once(task)) {
                self.catalogue_task = None;
                self.catalogue_started = None;
                self.catalogue_after = now + Duration::from_secs(5);
                match result {
                    Ok(Some(catalogue)) => {
                        self.publish_catalogue(catalogue);
                        return true;
                    }
                    Ok(None) => {}
                    Err(error) => debug!(%error, "independent forest canopy catalogue unavailable"),
                }
            }
        } else if now >= self.catalogue_after && self.account.allows_growth() {
            self.catalogue_task = Some(input.read(self.account.clone()));
            self.catalogue_started = Some(now);
        }
        keep_current_coverage
    }

    fn publish_catalogue(&mut self, catalogue: Catalogue) {
        self.stock_coverage.reset_source();
        // Editor snapshots can differ in just one cell. A prepared body with
        // the same authenticated product identity can keep its live allocation.
        // Pending and failed reads still refer to the prior store's physical
        // locations, so the replacement must be allowed to read them afresh.
        if let Some(previous) = &self.catalogue {
            let by_product: HashMap<_, _> = catalogue
                .products
                .regions()
                .iter()
                .enumerate()
                .map(|(index, region)| (region.fingerprint().digest, index))
                .collect();
            self.entries = self
                .entries
                .drain()
                .filter_map(|(index, entry)| {
                    if !matches!(entry.body, Body::Ready { .. }) {
                        return None;
                    }
                    let identity = previous.products.regions()[index].fingerprint().digest;
                    by_product.get(&identity).map(|&index| (index, entry))
                })
                .collect();
            self.reads.clear();
        }
        info!(
            regions = catalogue.products.regions().len(),
            bytes = catalogue.products.retained_bytes(),
            "independent forest canopy catalogue ready"
        );
        self.catalogue = Some(Arc::new(catalogue));
    }
}

fn load(
    pages: Arc<PlacementPages>,
    revision: u64,
    lower: &ForestPacketPolicy,
    store: NodePacketStore,
    account: Account,
) -> Result<Option<Catalogue>, WorldError> {
    let Some(bytes) = store.canopy_catalogue_bytes()? else {
        return Ok(None);
    };
    let peak = bytes.saturating_mul(8);
    let Some(lease) = account.reserve_staged(0, peak, 0) else {
        return Ok(None);
    };
    let (vfs, world) = pages.derived_source();
    let resolver = DonorResolver::new(vfs, world);
    let source = NodePacketSource {
        pages: &pages,
        resolver: &resolver,
        recipe: lower.node_packet_recipe(),
    };
    let Some(products) = store.canopy_catalogue(source, bytes)? else {
        return Ok(None);
    };
    index_catalogue(
        pages,
        Some(revision),
        Arc::new(store.into_reader()),
        Arc::new(products),
        lease,
        peak,
    )
    .map(Some)
}

fn index_catalogue(
    pages: Arc<PlacementPages>,
    editor_revision: Option<u64>,
    store: Arc<NodePacketReader>,
    products: Arc<ForestCanopyCatalogue>,
    mut lease: Lease,
    peak: u64,
) -> Result<Catalogue, WorldError> {
    let index = CoverageIndex::new(products.regions().len(), |i| {
        products.regions()[i].source_bounds()
    });
    let retained = products
        .retained_bytes()
        .saturating_add(index.retained_bytes());
    if retained > peak {
        return Err(WorldError::Invalid(
            "regional canopy catalogue exceeded its staging reservation".into(),
        ));
    }
    lease.confirm_upload(retained, 0);
    Ok(Catalogue {
        source: pages,
        editor_revision,
        store,
        products,
        index,
        _lease: lease,
    })
}
