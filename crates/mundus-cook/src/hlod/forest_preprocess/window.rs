use super::*;
use inventory::CanopyState;

pub(super) struct Window {
    report: ForestTierReport,
    slabs: BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    backing: Backing,
}

impl Window {
    pub(super) fn into_prepared(
        self,
        root: HlodNode,
        grant: NodePacketReadGrant,
    ) -> (PreparedForestWindow, ForestTierReport) {
        let working_bytes = grant.working_bytes.saturating_mul(self.slabs.len() as u64);
        let window = PreparedForestWindow {
            plans: self.report.plans.clone(),
            slabs: self.slabs,
            geometry: self.report.geometry.clone(),
            roots: vec![root],
            declined: Vec::new(),
            working_bytes,
        };
        (window, self.report)
    }
}

impl ForestPreprocess<'_> {
    pub(super) fn prepare_window(
        &mut self,
        root: HlodNode,
        source: NodePacketSource<'_>,
        mounted: &NodePacketReader,
        request: HlodRequest,
        current: &impl Fn() -> bool,
        verify_source: &impl Fn() -> bool,
    ) -> Result<Option<Window>, WorldError> {
        let closure = match self.tiers.dependency_window([root]) {
            Ok(closure) => closure,
            Err(WorldError::Invalid(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let new_work = || {
            ForestTierWork::with_geometry(
                self.tiers,
                source,
                [root],
                request,
                self.geometry.clone(),
            )
        };
        let read_grant = self.lower.node_packet_read_grant();
        let lod = |_: &str| Some(source.recipe.donor.tier as usize);
        let lower_grant = self.lower.publication_grant();
        let mut work = new_work()?;
        let mut slabs = BTreeMap::new();
        let mut mounted_slabs = BTreeSet::new();
        for &node in work.required_slabs() {
            require_current(current)?;
            if let Some(slab) = mounted.reopen_tier_slab(source, node, request, read_grant, lod)? {
                slabs.insert(node, Arc::new(slab));
                mounted_slabs.insert(node);
            }
        }
        // A scoped canopy repair must restore its ordinary closure in the same
        // store. The active private tiers can still describe the edited source.
        let repair_canopy = self.options.selected.is_some() && self.recipe.is_some();
        if !repair_canopy
            && slabs.len() == work.required_slabs().len()
            && closure.iter().all(|&node| mounted.has_tier(node))
        {
            if !fits(self.tiers, &slabs) {
                return Ok(None);
            }
            advance(&mut work, mounted, &slabs, current)?;
            if let Some(report) = work.finish_mounted() {
                self.stats.reused_slabs += slabs.len();
                self.stats.reused_tiers += report.plans.len();
                return Ok(Some(Window {
                    report,
                    slabs,
                    backing: Backing::Mounted,
                }));
            }
            work = new_work()?;
        }
        let open_lower = || self.open(lower_grant, current);
        let open_upper = || self.open(self.upper_grant(), current);
        let mut mounted_imports = 0_usize;
        let mut reused = 0_usize;
        let mut regenerated = 0_usize;
        let mut writes = Vec::new();
        for &node in work.required_slabs() {
            require_current(current)?;
            let store = open_lower()?;
            if let Some(slab) = store.reopen_tier_slab(source, node, request, read_grant, lod)? {
                slabs.insert(node, Arc::new(slab));
                reused += 1;
            } else if mounted_slabs.contains(&node) {
                // A changed root can still depend on unchanged mounted rows.
                // Publish the authenticated pose packet without reading its
                // canonical placement payload or resolving donors a second time.
                require_current(verify_source)?;
                let write = store.publish_guarded(
                    source,
                    slabs[&node].packet(),
                    request,
                    lod,
                    PublicationGuard::new(current, verify_source),
                )?;
                let readback = open_lower()?;
                let slab = readback
                    .reopen_tier_slab(source, node, request, read_grant, lod)?
                    .ok_or_else(|| {
                        if readback.catalog_digest() != write.stats.catalog_digest() {
                            publication_conflict(
                                "imported forest slab was superseded before readback",
                            )
                        } else {
                            invalid("imported forest slab missing from private readback")
                        }
                    })?;
                writes.push(write.stats);
                slabs.insert(node, Arc::new(slab));
                mounted_imports += 1;
            } else {
                let report = forest_packets::reconcile_in_store(
                    self.pages,
                    self.lower,
                    &[node],
                    request,
                    Some(node),
                    current,
                    verify_source,
                    open_lower,
                )?;
                reused += report.hits;
                regenerated += report.nodes.len() - report.hits;
                if let Some(write) = report.publication {
                    writes.push(write);
                }
                let retained = report
                    .retained
                    .ok_or_else(|| invalid("current forest slab missing from checkpoint"))?;
                slabs.insert(node, retained.slab);
            }
        }
        if !fits(self.tiers, &slabs) {
            for write in writes {
                self.note_write(&write);
            }
            self.stats.reused_slabs += reused + mounted_imports;
            self.stats.regenerated_slabs += regenerated;
            return Ok(None);
        }
        let upper_store = open_upper()?;
        advance(&mut work, &upper_store, &slabs, current)?;
        let report = work.publish(open_upper, verify_source, current)?;
        for write in writes {
            self.note_write(&write);
        }
        if let Some(write) = &report.publication {
            self.note_write(write);
        }
        self.stats.reused_slabs += reused + mounted_imports;
        self.stats.regenerated_slabs += regenerated;
        self.stats.reused_tiers += report.warm;
        self.stats.regenerated_tiers += report.plans.len() - report.warm;
        Ok(Some(Window {
            report,
            slabs,
            backing: Backing::Private,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_window(
        &mut self,
        source: NodePacketSource<'_>,
        Window {
            report,
            slabs,
            backing,
        }: &Window,
        mounted: &NodePacketReader,
        request: HlodRequest,
        current: &(impl Fn() -> bool + Sync),
        verify_source: &impl Fn() -> bool,
        draft: &mut Draft,
    ) -> Result<(), WorldError> {
        let inventory = &mut draft.inventory;
        let grant = self.tiers.node_tier_grant();
        let reader = &report.reader;
        for (&node, slab) in slabs {
            inventory.slabs.push(Located {
                address: Address::from(node),
                backing: *backing,
                receipt: reader.prepared_slab_receipt(slab)?,
            });
        }
        for (&node, plan) in &report.plans {
            require_current(current)?;
            inventory.tiers.push(Located {
                address: Address::from(node),
                backing: *backing,
                receipt: reader.prepared_tier_receipt(plan, grant)?,
            });
        }
        let selected = self.options.selected;
        let plans: Vec<_> = report
            .plans
            .iter()
            .rev()
            .filter(|(node, _)| selected.is_none_or(|selected| **node == selected))
            .collect();
        if self.recipe.is_some() {
            self.prepare_canopies(
                source,
                report,
                slabs,
                &plans,
                mounted,
                current,
                verify_source,
                inventory,
                &mut draft.canopies,
            )?;
        }
        for (&node, plan) in plans {
            if self.options.visual {
                let before = Instant::now();
                let visual = self.prepare_visual(
                    node,
                    plan,
                    slabs,
                    source,
                    request,
                    current,
                    verify_source,
                )?;
                match visual {
                    Some((record, region)) => {
                        inventory.visual.push(record);
                        if let Some(region) = region {
                            draft.visuals.insert(node, region);
                        }
                    }
                    None => inventory.no_visual.push(Address::from(node)),
                }
                self.stats.visual += before.elapsed();
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_canopies(
        &mut self,
        source: NodePacketSource<'_>,
        report: &ForestTierReport,
        slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        plans: &[(&HlodNode, &NodeTierPlan)],
        mounted: &NodePacketReader,
        current: &(impl Fn() -> bool + Sync),
        verify_source: &impl Fn() -> bool,
        inventory: &mut Inventory,
        canopies: &mut BTreeMap<HlodNode, ForestCanopyRegionBuild>,
    ) -> Result<(), WorldError> {
        let recipe = self.recipe.as_ref().expect("checked canopy recipe");
        let canopy_grant = self.canopy_grant();
        let grant = self.tiers.node_tier_grant();
        let private = self.open(canopy_grant, current)?;
        let mut pending = std::collections::VecDeque::new();
        for &(&node, plan) in plans {
            require_current(current)?;
            let before = Instant::now();
            if plan.bounds().is_none() {
                inventory.canopies.push((node.into(), CanopyState::Empty));
                self.stats.validation += before.elapsed();
                continue;
            }
            if let Some(outcome) =
                private.reopen_canopy_outcome(source, plan, &report.geometry, grant)?
            {
                self.stats.validation += before.elapsed();
                self.stats.reused_canopies += 1;
                record_canopy(plan, slabs, outcome, inventory, canopies, &mut self.stats)?;
                continue;
            }
            if let Some(outcome) =
                mounted.prepared_canopy_outcome(source, plan, &report.geometry, grant)?
            {
                self.stats.validation += before.elapsed();
                use mundus_world::hlod::forest_canopy::ForestCanopyBuild;
                let build = match outcome {
                    ForestCanopyOutcome::Declined => None,
                    ForestCanopyOutcome::Ready(proxy) => Some(ForestCanopyBuild {
                        mesh: mounted.read_canopy_mesh(&proxy, canopy_grant.product_bytes)?,
                        origin: proxy.mesh.origin,
                        quality: proxy.quality,
                        source_draws: proxy.source_draws,
                    }),
                };
                let (mut outcomes, writes) = canopy::publish_fits(
                    self.tiers,
                    source,
                    report,
                    recipe,
                    &[(plan, build)],
                    || self.open(canopy_grant, current),
                    current,
                    verify_source,
                )?;
                self.stats.reused_canopies += 1;
                note_canopy_writes(&mut self.stats, writes);
                let outcome = outcomes.pop().expect("single canopy outcome");
                record_canopy(plan, slabs, outcome, inventory, canopies, &mut self.stats)?;
                continue;
            }
            let bytes = recipe
                .working_bytes(plan, slabs)
                .ok_or_else(|| invalid("prepared canopy fit has no working memory bound"))?;
            pending.push_back((plan, bytes));
            self.stats.validation += before.elapsed();
        }
        let budget = self.options.host_budget_bytes;
        let workers = if budget == 0 {
            1
        } else {
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
        };
        while let Some((first, bytes)) = pending.pop_front() {
            if budget != 0 && bytes > budget {
                return Err(io(
                    "prepared forest canopy",
                    std::io::Error::new(
                        ErrorKind::OutOfMemory,
                        format!("canopy fit requires {bytes} host bytes"),
                    ),
                ));
            }
            let mut reserved = bytes;
            let mut batch = vec![first];
            while batch.len() < workers {
                let Some(&(_, bytes)) = pending.front() else {
                    break;
                };
                if bytes > budget - reserved {
                    break;
                }
                let (plan, _) = pending.pop_front().expect("checked pending fit");
                reserved += bytes;
                batch.push(plan);
            }
            self.stats.peak_fit_bytes = self.stats.peak_fit_bytes.max(reserved);
            let before = Instant::now();
            let fit = |plan| canopy::fit_node(source, report, plan, slabs, recipe, current);
            let results = if batch.len() == 1 {
                vec![fit(batch[0])?]
            } else {
                std::thread::scope(|scope| {
                    let jobs: Vec<_> = batch
                        .iter()
                        .map(|&plan| scope.spawn(move || fit(plan)))
                        .collect();
                    jobs.into_iter()
                        .map(|job| {
                            job.join()
                                .map_err(|_| invalid("canopy fit worker panicked"))?
                        })
                        .collect::<Result<Vec<_>, _>>()
                })?
            };
            self.stats.fitting += before.elapsed();
            self.stats.fitted_canopies += results.len();
            let fits: Vec<_> = batch.iter().copied().zip(results).collect();
            let (outcomes, writes) = canopy::publish_fits(
                self.tiers,
                source,
                report,
                recipe,
                &fits,
                || self.open(canopy_grant, current),
                current,
                verify_source,
            )?;
            note_canopy_writes(&mut self.stats, writes);
            for (plan, outcome) in batch.into_iter().zip(outcomes) {
                record_canopy(plan, slabs, outcome, inventory, canopies, &mut self.stats)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_visual(
        &mut self,
        node: HlodNode,
        plan: &NodeTierPlan,
        slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
        source: NodePacketSource<'_>,
        request: HlodRequest,
        current: &impl Fn() -> bool,
        verify_source: &impl Fn() -> bool,
    ) -> Result<Option<(VisualRecord, Option<VisualForestRegion>)>, WorldError> {
        let geometry = self.geometry.clone();
        let Some(input) = VisualForestInput::new(plan, slabs, &geometry)? else {
            return Ok(None);
        };
        let (assets, _) = self.pages.source();
        let private = self.open(self.upper_grant(), current)?;
        let previous = self
            .previous
            .as_ref()
            .and_then(|inventory| {
                inventory
                    .visual
                    .binary_search_by_key(&Address::from(node), |entry| entry.address)
                    .ok()
                    .map(|index| &inventory.visual[index])
            })
            .filter(|entry| entry.product == input.fingerprint());
        let key = input.key();
        let mut reused = None;
        for (backing, vfs) in [
            (Backing::Mounted, assets),
            (Backing::Private, private.prepared_product_snapshot()),
        ] {
            let receipt = match vfs.resource_fingerprint(&key, 0) {
                Ok(read) => read.fingerprint,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(io(&key, error)),
            };
            let current_seal = previous
                .is_some_and(|record| record.backing == backing && record.body == receipt.into())
                && vfs.resource_len(&key).is_ok_and(|len| len == receipt.len);
            if current_seal
                || input
                    .read(vfs, receipt.len)
                    .is_ok_and(|value| value.is_some())
            {
                reused = Some((backing, receipt));
                break;
            }
        }
        let (backing, body) = if let Some(current) = reused {
            self.stats.reused_visuals += 1;
            current
        } else {
            let working_bytes = input.working_bytes()?;
            if self.options.host_budget_bytes != 0 && working_bytes > self.options.host_budget_bytes
            {
                return Err(io(
                    "prepared visual forest",
                    std::io::Error::new(
                        ErrorKind::OutOfMemory,
                        format!("visual forest fit requires {working_bytes} host bytes"),
                    ),
                ));
            }
            let cache = self.output.join("visual");
            let mesh = match input.read_cached(&cache, working_bytes)? {
                Some(mesh) => mesh,
                None => {
                    let Some(mesh) = input.build(assets, working_bytes, current)? else {
                        return Ok(None);
                    };
                    self.stats.rebuilt_visuals += 1;
                    mesh
                }
            };
            let serialize = Instant::now();
            let bytes = encode_product(input.fingerprint(), &mesh, working_bytes)?;
            self.stats.serialization += serialize.elapsed();
            let mut grant = self.upper_grant();
            grant.write_bytes = grant
                .write_bytes
                .max((bytes.len() as u64).saturating_add(grant.metadata_bytes));
            let write = Instant::now();
            require_current(verify_source)?;
            let mut retries = 0;
            let stats = retry_publication(current, &mut retries, || {
                self.open(grant, current)?.publish_prepared_visual(
                    source,
                    request,
                    input.fingerprint(),
                    &bytes,
                    PublicationGuard::new(current, verify_source),
                )
            })?;
            self.stats.publication_retries += retries;
            self.stats.writes += write.elapsed();
            self.note_write(&stats);
            (Backing::Private, ResourceFingerprint::from_bytes(&bytes))
        };
        let catalogue = Instant::now();
        let region = VisualForestRegion::from_input(self.pages, plan, &input, body);
        self.stats.catalogue += catalogue.elapsed();
        Ok(Some((
            VisualRecord {
                address: Address::from(node),
                backing,
                product: input.fingerprint(),
                body: body.into(),
                draws: input.draws().collect(),
                source_rows: u32::try_from(input.source_rows())
                    .map_err(|_| invalid("prepared visual source rows exceed u32"))?,
            },
            region,
        )))
    }
}

fn note_canopy_writes(
    stats: &mut ForestPreprocessStats,
    writes: Vec<mundus_world::hlod::service::node_packet::PublishedCanopies>,
) {
    for write in writes {
        stats.serialization += write.serialization;
        stats.writes += write.writing;
        stats.note_write(Some(&write.stats));
    }
}

fn record_canopy(
    plan: &NodeTierPlan,
    slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    outcome: ForestCanopyOutcome,
    inventory: &mut Inventory,
    canopies: &mut BTreeMap<HlodNode, ForestCanopyRegionBuild>,
    stats: &mut ForestPreprocessStats,
) -> Result<(), WorldError> {
    let state = match outcome {
        ForestCanopyOutcome::Declined => CanopyState::Declined,
        ForestCanopyOutcome::Ready(proxy) => {
            let before = Instant::now();
            canopies.insert(
                plan.node(),
                ForestCanopyRegionBuild::from_cooked(&proxy, plan, slabs)?,
            );
            stats.catalogue += before.elapsed();
            stats.ready_canopies += 1;
            CanopyState::Ready
        }
    };
    inventory.canopies.push((plan.node().into(), state));
    Ok(())
}

fn fits(policy: &ForestTierPolicy, slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>) -> bool {
    slabs
        .values()
        .map(|slab| u64::from(slab.receipt().rows))
        .sum::<u64>()
        <= u64::from(policy.max_rows_per_node())
}

fn advance(
    work: &mut ForestTierWork<'_>,
    store: &NodePacketReader,
    slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    current: &impl Fn() -> bool,
) -> Result<(), WorldError> {
    loop {
        match work.advance(store, slabs, current)? {
            ForestTierProgress::Ready => return Ok(()),
            ForestTierProgress::More => {}
            ForestTierProgress::Cancelled => return require_current(current),
            ForestTierProgress::WaitingForSlab(_) => {
                return Err(invalid(
                    "complete forest preparation lost a required pose slab",
                ));
            }
        }
    }
}
