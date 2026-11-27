//! Open standalone catalogue snapshots for the game and for live authoring.

use bevy::tasks::IoTaskPool;
use mundus_world::hlod::donors::DonorResolver;
use mundus_world::hlod::node_packet::codec::NodePacketSource;

use crate::editor::RegionalCanopySource;

use super::*;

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

    fn read(&self, account: Account) -> CatalogueTask {
        let pages = self.pages().clone();
        match self {
            Self::Game(owner, _) => {
                let reader = owner.canopy_reader();
                let lower = owner.job.lower.clone();
                IoTaskPool::get().spawn(async move {
                    let store = HlodProductService::open_node_packets_if_current(
                        &reader.output, reader.target, reader.grant,
                        || reader.current.load(Ordering::Acquire),
                    )?;
                    load(pages, &lower, store, account)
                })
            }
            Self::Editor(source) => {
                let output = source.output.to_owned();
                let lower = source.policy.clone();
                let grant = source.grant;
                let request = source.request.sequence;
                let sequence = source.sequence.clone();
                IoTaskPool::get().spawn(async move {
                    let store = HlodProductService::open_node_packets_if_current(
                        &output, lower.target().clone(), grant,
                        || sequence.load(Ordering::Acquire) == request,
                    )?;
                    load(pages, &lower, store, account)
                })
            }
        }
    }
}

impl RegionalCanopies {
    pub(super) fn poll_catalogue(&mut self, input: &CatalogueInput<'_>, now: Instant) -> bool {
        let pages = input.pages();
        if self.catalogue.as_ref().is_some_and(|catalogue| Arc::ptr_eq(&catalogue.source, pages)) {
            return true;
        }
        if self.requested_source.as_ref().is_none_or(|requested| !Arc::ptr_eq(requested, pages)) {
            self.catalogue_task = None;
            self.catalogue_started = None;
            self.catalogue_after = now;
            self.requested_source = Some(pages.clone());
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
        false
    }

    fn publish_catalogue(&mut self, catalogue: Catalogue) {
        self.stock_coverage.reset_source();
        // Editor snapshots can differ in just one cell. Retain only bodies
        // with the same authenticated product identity in the new catalogue.
        if let Some(previous) = &self.catalogue {
            let by_product: HashMap<_, _> = catalogue.products.regions().iter().enumerate()
                .map(|(index, region)| (region.fingerprint().digest, index)).collect();
            self.entries = self.entries.drain().filter_map(|(index, entry)| {
                let identity = previous.products.regions()[index].fingerprint().digest;
                by_product.get(&identity).map(|&index| (index, entry))
            }).collect();
            self.reads = self.entries.iter().filter_map(|(&index, entry)| {
                matches!(entry.body, Body::Reading(_)).then_some(index)
            }).collect();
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
    lower: &ForestPacketPolicy,
    store: NodePacketStore,
    account: Account,
) -> Result<Option<Catalogue>, WorldError> {
    let Some(bytes) = store.canopy_catalogue_bytes()? else {
        return Ok(None);
    };
    let peak = bytes.saturating_mul(8);
    let Some(mut lease) = account.reserve_staged(0, peak, 0) else {
        return Ok(None);
    };
    let (vfs, world) = pages.source();
    let resolver = DonorResolver::new(vfs, world);
    let source = NodePacketSource { pages: &pages, resolver: &resolver, recipe: lower.node_packet_recipe() };
    let Some(products) = store.canopy_catalogue(source, bytes)? else {
        return Ok(None);
    };
    let index = CoverageIndex::new(products.regions().len(), |i| {
        products.regions()[i].source_bounds()
    });
    let retained = products.retained_bytes().saturating_add(index.retained_bytes());
    if retained > peak {
        return Err(WorldError::Invalid(
            "regional canopy catalogue exceeded its staging reservation".into(),
        ));
    }
    lease.confirm_upload(retained, 0);
    Ok(Some(Catalogue { source: pages, store: Arc::new(store), products, index, _lease: lease }))
}
