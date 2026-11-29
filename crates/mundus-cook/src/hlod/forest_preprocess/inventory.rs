use super::*;

const VERSION: u32 = 1;
const NAME: &str = "prepared forest dependency inventory";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Address {
    width: u32,
    xz: [i128; 2],
}

impl Address {
    pub(super) fn node(self) -> Result<HlodNode, WorldError> {
        let level = HlodLevel::ALL[1..]
            .iter()
            .copied()
            .find(|level| level.width_meters() == self.width)
            .ok_or_else(|| invalid("forest preparation inventory has an invalid tier address"))?;
        HlodNode::new(level, self.xz)
    }
}

impl From<HlodNode> for Address {
    fn from(node: HlodNode) -> Self {
        Self {
            width: node.level().width_meters(),
            xz: node.xz(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Backing {
    Mounted,
    Private,
}

impl Backing {
    fn rebind(self, sealed_in: Self) -> Self {
        match sealed_in {
            Self::Mounted => Self::Mounted,
            Self::Private => self,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Located<T> {
    pub(super) address: Address,
    pub(super) backing: Backing,
    pub(super) receipt: T,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VisualRecord {
    pub(super) address: Address,
    pub(super) backing: Backing,
    pub(super) product: [u8; 32],
    pub(super) body: NodeTierPayload,
    pub(super) draws: Vec<usize>,
    pub(super) source_rows: u32,
}

impl VisualRecord {
    pub(super) fn prepared(self, sealed_in: Backing) -> PreparedVisual {
        PreparedVisual {
            product: self.product,
            body: ResourceFingerprint {
                len: self.body.len,
                digest: self.body.digest,
            },
            draws: self.draws,
            source_rows: self.source_rows,
            backing: self.backing.rebind(sealed_in),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CanopyState {
    Empty,
    Declined,
    Ready,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inventory {
    version: u32,
    pub(super) stamp: [u8; 32],
    pub(super) slabs: Vec<Located<PreparedSlabReceipt>>,
    pub(super) tiers: Vec<Located<PreparedTierReceipt>>,
    pub(super) split: Vec<Address>,
    pub(super) visual: Vec<VisualRecord>,
    pub(super) no_visual: Vec<Address>,
    pub(super) canopies: Vec<(Address, CanopyState)>,
}

impl Inventory {
    pub(super) fn new(stamp: [u8; 32]) -> Self {
        Self {
            version: VERSION,
            stamp,
            slabs: Vec::new(),
            tiers: Vec::new(),
            split: Vec::new(),
            visual: Vec::new(),
            no_visual: Vec::new(),
            canopies: Vec::new(),
        }
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, WorldError> {
        let value: Self =
            serde_json::from_slice(bytes).map_err(|error| super::super::json(NAME, error))?;
        if value.version != VERSION {
            return Err(WorldError::Version {
                record: NAME,
                found: value.version,
                expected: VERSION,
            });
        }
        Ok(value)
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, WorldError> {
        serde_json::to_vec(self).map_err(|error| super::super::json(NAME, error))
    }

    pub(super) fn ordered(&mut self) {
        self.slabs.sort_unstable_by_key(|entry| entry.address);
        self.tiers.sort_unstable_by_key(|entry| entry.address);
        self.split.sort_unstable();
        self.canopies.sort_unstable_by_key(|entry| entry.0);
        self.visual.sort_unstable_by_key(|entry| entry.address);
        self.no_visual.sort_unstable();
    }

    fn covers(&self, roots: &BTreeSet<HlodNode>) -> Result<bool, WorldError> {
        let split = nodes(self.split.iter().copied())?;
        let tiers = nodes(self.tiers.iter().map(|value| value.address))?;
        let slabs = nodes(self.slabs.iter().map(|value| value.address))?;
        let mut expected_tiers = BTreeSet::new();
        let mut expected_splits = BTreeSet::new();
        let mut pending: Vec<_> = roots.iter().copied().collect();
        while let Some(node) = pending.pop() {
            if split.contains(&node) {
                expected_splits.insert(node);
            } else {
                expected_tiers.insert(node);
            }
            if node.level() > HlodLevel::Cell256 {
                pending.extend(node.children().into_iter().flatten());
            } else if split.contains(&node) {
                return Ok(false);
            }
        }
        Ok(expected_tiers == tiers
            && expected_splits == split
            && tiers
                .iter()
                .filter(|node| node.level() == HlodLevel::Cell256)
                .copied()
                .eq(slabs))
    }
}

fn nodes(addresses: impl IntoIterator<Item = Address>) -> Result<BTreeSet<HlodNode>, WorldError> {
    let mut nodes = BTreeSet::new();
    for address in addresses {
        if !nodes.insert(address.node()?) {
            return Err(invalid("prepared forest has duplicate spatial records"));
        }
    }
    Ok(nodes)
}

pub(super) fn fingerprint(bytes: &[u8]) -> ResourceFingerprint {
    ResourceFingerprint {
        len: bytes.len() as u64,
        digest: *blake3::hash(bytes).as_bytes(),
    }
}

pub(super) fn visual_key(product: [u8; 32]) -> String {
    format!(
        "forest-visual/v1/{}.mesh",
        blake3::Hash::from_bytes(product).to_hex()
    )
}

impl ForestPreprocess<'_> {
    pub(super) fn assemble(
        &self,
        inventory: Inventory,
        sealed_in: Backing,
        current: &impl Fn() -> bool,
    ) -> Result<Option<PreparedForest>, WorldError> {
        if !inventory.covers(&self.roots)? {
            return Ok(None);
        }
        let (assets, world) = self.pages.source();
        let resolver = DonorResolver::new(assets, world);
        let source = NodePacketSource {
            pages: self.pages,
            resolver: &resolver,
            recipe: self.lower.node_packet_recipe(),
        };
        let grant = self.canopy_grant();
        let private = Arc::new(NodePacketReader::new(
            self.open(grant, current)?
                .prepared_product_snapshot()
                .clone(),
            self.lower.target().clone(),
            grant,
        )?);
        let mounted = Arc::new(NodePacketReader::new(
            assets.clone(),
            self.lower.target().clone(),
            grant,
        )?);
        let reader = |side: Backing| match side {
            Backing::Private => &private,
            Backing::Mounted => &mounted,
        };
        let mut slabs = BTreeMap::new();
        let mut tiers = BTreeMap::new();
        for mut entry in inventory.slabs {
            require_current(current)?;
            let node = entry.address.node()?;
            entry.backing = entry.backing.rebind(sealed_in);
            if !reader(entry.backing).prepared_slab_is_present(node, &entry.receipt)? {
                return Ok(None);
            }
            slabs.insert(node, entry);
        }
        for mut entry in inventory.tiers {
            require_current(current)?;
            let node = entry.address.node()?;
            entry.backing = entry.backing.rebind(sealed_in);
            if !reader(entry.backing).prepared_tier_is_present(node, &entry.receipt)? {
                return Ok(None);
            }
            tiers.insert(node, entry);
        }
        let canopies = nodes(inventory.canopies.iter().map(|entry| entry.0))?;
        let canopy = if self.options.canopy {
            if !canopies.into_iter().eq(tiers.keys().copied()) {
                return Ok(None);
            }
            let catalogue = reader(sealed_in).canopy_catalogue(source, self.inventory_grant())?;
            let Some(catalogue) = catalogue else {
                return Ok(None);
            };
            let ready = nodes(inventory.canopies.iter().filter_map(|(address, state)| {
                (*state == CanopyState::Ready).then_some(*address)
            }))?;
            if !catalogue
                .regions()
                .iter()
                .map(|region| region.node())
                .eq(ready)
            {
                return Ok(None);
            }
            Some((reader(sealed_in).clone(), Arc::new(catalogue)))
        } else {
            if !canopies.is_empty() {
                return Ok(None);
            }
            None
        };
        let visual_roster = nodes(
            inventory
                .visual
                .iter()
                .map(|entry| entry.address)
                .chain(inventory.no_visual.iter().copied()),
        )?;
        let mut visual = BTreeMap::new();
        let visual_catalogue = if self.options.visual {
            if !visual_roster.into_iter().eq(tiers.keys().copied()) {
                return Ok(None);
            }
            for record in inventory.visual {
                require_current(current)?;
                let node = record.address.node()?;
                let value = record.prepared(sealed_in);
                let source = reader(value.backing).prepared_product_snapshot();
                let key = visual_key(value.product);
                if !source
                    .resource_fingerprint(&key, 0)
                    .is_ok_and(|file| file.fingerprint == value.body)
                    || !source
                        .resource_len(&key)
                        .is_ok_and(|len| len == value.body.len)
                {
                    return Ok(None);
                }
                visual.insert(node, value);
            }
            let record = VisualForestCatalogue::read(
                reader(sealed_in).prepared_product_snapshot(),
                self.pages,
                self.geometry.fingerprint(),
                self.inventory_grant(),
            )?;
            let Some(record) = record else {
                return Ok(None);
            };
            if record.regions().iter().any(|region| {
                visual
                    .get(&region.node())
                    .is_none_or(|entry| entry.product != region.fingerprint())
            }) {
                return Ok(None);
            }
            Some(Arc::new(record))
        } else {
            if !visual_roster.is_empty() {
                return Ok(None);
            }
            None
        };
        require_current(current)?;
        let bindings =
            PreparedNodeBindings::new(source, |_| Some(source.recipe.donor.tier as usize))?;
        let split = nodes(inventory.split)?;
        Ok(Some(PreparedForest {
            private,
            mounted,
            assets: Arc::new(assets.clone()),
            bindings,
            geometry: self.geometry.clone(),
            slabs,
            tiers,
            split,
            canopy,
            visual_catalogue,
            visual,
            read_grant: self.lower.node_packet_read_grant(),
            tier_grant: self.tiers.node_tier_grant(),
            max_nodes: self.tiers.max_nodes(),
        }))
    }
}
