//! Bounded optional canopy fitting over already-published forest tiers.

use std::time::Duration;

use bevy::tasks::IoTaskPool;

use mundus_cook::hlod::forest_tiers::{
    ForestTierReport,
    canopy::{ForestCanopyCooked, ForestCanopyRecipe, cook_node},
};
use mundus_world::hlod::{
    HlodLevel, donors::DonorResolver, forest_canopy::ForestCanopyOutcome,
    node_packet::codec::NodePacketSource,
};

use crate::memory::{BackingKind, Consumer, Memory};

use super::*;

#[derive(Resource, Default)]
pub(crate) struct CanopyJobs {
    recipe: Option<Arc<ForestCanopyRecipe>>,
    recipe_check: Option<Task<Result<Option<ForestCanopyRecipe>, WorldError>>>,
    next_recipe_check: Option<Instant>,
    wanted: Vec<HlodNode>,
    worker: Option<Worker>,
    completed: BTreeMap<HlodNode, Completion>,
}

struct Worker {
    key: InputKey,
    active: Arc<AtomicBool>,
    task: Task<Result<ForestCanopyCooked, WorldError>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
struct InputKey {
    plan: NodeTierPlan,
    geometry: ResourceFingerprint,
    request: HlodRequest,
    authority: [u8; 32],
    room: Entity,
}

impl InputKey {
    fn new(tiers: &CurrentForestTiers<'_>, node: HlodNode) -> Option<Self> {
        Some(Self {
            plan: tiers.plans.get(&node)?.clone(),
            geometry: tiers.geometry_manifest,
            request: tiers.request,
            authority: tiers.authority,
            room: tiers.room,
        })
    }

    fn matches_scope(&self, scope: &ForestTierRequestScope) -> bool {
        self.request == scope.request
            && self.authority == scope.authority
            && self.room == scope.room
    }

    fn matches_plan(&self, tiers: &CurrentForestTiers<'_>) -> bool {
        self.request == tiers.request
            && self.authority == tiers.authority
            && self.room == tiers.room
            && self.geometry == tiers.geometry_manifest
            && tiers.plans.get(&self.plan.node()).is_some_and(|plan| {
                (std::ptr::eq(plan.draws(), self.plan.draws())
                    && std::ptr::eq(plan.slabs(), self.plan.slabs()))
                    || (plan.draws() == self.plan.draws() && plan.slabs() == self.plan.slabs())
            })
    }
}

struct Completion {
    key: InputKey,
    result: Outcome,
}

enum Outcome {
    Ready(Arc<ForestCanopyProxy>),
    Declined,
    RetryAfter(Instant),
}

impl CanopyJobs {
    pub(super) fn from_source(vfs: &Vfs) -> Self {
        let recipe = match ForestCanopyRecipe::read_optional(vfs) {
            Ok(recipe) => recipe,
            Err(error) => {
                warn!(%error, "regional canopy recipe unavailable");
                None
            }
        };
        Self {
            recipe: recipe.map(Arc::new),
            ..Default::default()
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.recipe.is_some()
    }

    pub(crate) fn fitting(&self, scope: &ForestTierRequestScope) -> Option<HlodNode> {
        let worker = self.worker.as_ref()?;
        (worker.key.matches_scope(scope) && worker.active.load(Ordering::Acquire))
            .then_some(worker.key.plan.node())
    }

    pub(crate) fn accepts(&self, product: &ForestCanopyProxy) -> bool {
        self.recipe
            .as_ref()
            .is_some_and(|recipe| recipe.fingerprint() == product.recipe_fingerprint())
    }

    pub(crate) fn set_wanted(&mut self, nodes: Vec<HlodNode>) {
        self.wanted = nodes;
    }

    pub(crate) fn ready(
        &self,
        tiers: &CurrentForestTiers<'_>,
        node: HlodNode,
    ) -> Option<Arc<ForestCanopyProxy>> {
        if let Some(warm) = tiers.canopies.get(&node).filter(|warm| self.accepts(warm)) {
            return Some(warm.clone());
        }
        let completion = self.completed.get(&node)?;
        if completion.key.matches_plan(tiers)
            && let Outcome::Ready(product) = &completion.result
            && self.accepts(product)
        {
            Some(product.clone())
        } else {
            None
        }
    }

    pub(crate) fn needs_fit(&self, tiers: &CurrentForestTiers<'_>, node: HlodNode) -> bool {
        self.enabled()
            && tiers.canopies.get(&node).is_none_or(|warm| !self.accepts(warm))
            && self.completed.get(&node).is_none_or(|completion| {
                !completion.key.matches_plan(tiers)
                    || matches!(completion.result, Outcome::RetryAfter(until) if Instant::now() >= until)
            })
    }

    pub(super) fn invalidate(&mut self) {
        if let Some(worker) = &self.worker {
            worker.active.store(false, Ordering::Release);
        }
        self.completed.clear();
        self.wanted.clear();
    }

    fn refresh_recipe(&mut self, vfs: &Arc<Vfs>) {
        if vfs.is_packed_snapshot() {
            return;
        }
        if let Some(task) = &mut self.recipe_check
            && let Some(result) = block_on(poll_once(task))
        {
            self.recipe_check = None;
            self.next_recipe_check = Some(Instant::now() + Duration::from_secs(1));
            let recipe = match result {
                Ok(recipe) => recipe,
                Err(error) => {
                    debug!(%error, "current regional canopy recipe unavailable");
                    None
                }
            };
            let old = self.recipe.as_ref().map(|recipe| recipe.fingerprint());
            let next = recipe.as_ref().map(ForestCanopyRecipe::fingerprint);
            if old != next {
                self.invalidate();
                self.recipe = recipe.map(Arc::new);
            }
        }
        if self.recipe_check.is_none()
            && self
                .next_recipe_check
                .is_none_or(|next| Instant::now() >= next)
        {
            let vfs = vfs.clone();
            self.recipe_check = Some(
                IoTaskPool::get().spawn(async move { ForestCanopyRecipe::read_optional(&vfs) }),
            );
        }
    }

    pub(super) fn poll(
        &mut self,
        owner: &ForestTierStartup,
        stream: &Stream,
        memory: &Memory,
        may_start: bool,
    ) {
        let scope = owner.request_scope(stream);
        if scope.is_some() {
            self.refresh_recipe(&owner.vfs);
        }
        if let Some(worker) = &mut self.worker {
            if scope
                .as_ref()
                .is_none_or(|scope| !worker.key.matches_scope(scope))
            {
                worker.active.store(false, Ordering::Release);
            }
            if let Some(result) = block_on(poll_once(&mut worker.task)) {
                let worker = self.worker.take().expect("current canopy worker");
                if worker.active.load(Ordering::Acquire) {
                    self.complete(worker.key.clone(), result);
                }
            }
        }
        let Some(recipe) = self.recipe.clone() else {
            return;
        };
        let Some(window) = owner.current_window(stream) else {
            self.completed.clear();
            return;
        };
        window.with_current(stream, |tiers| {
            // Disk keeps toolchain refusals and the product. Only the current
            // window needs an in-process copy of those attestations.
            self.completed
                .retain(|node, _| tiers.plans.contains_key(node));
        });
        if !may_start || self.worker.is_some() || scope.is_none() || self.wanted.is_empty() {
            return;
        }
        let input = window
            .with_current(stream, |tiers| {
                let node = self
                    .wanted
                    .iter()
                    .copied()
                    .find(|&node| self.needs_fit(&tiers, node))?;
                let key = InputKey::new(&tiers, node)?;
                let slabs = key
                    .plan
                    .slabs()
                    .iter()
                    .map(|receipt| {
                        let node = HlodNode::new(HlodLevel::Cell256, receipt.cell).ok()?;
                        Some((node, tiers.slabs.get(&node)?.clone()))
                    })
                    .collect::<Option<BTreeMap<_, _>>>()?;
                let report = ForestTierReport {
                    request: tiers.request,
                    plans: BTreeMap::from([(node, key.plan.clone())]),
                    geometry: tiers.geometry.clone(),
                    warm: 1,
                    planned_rows: 0,
                    publication: None,
                };
                Some((key, report, slabs, tiers.source.clone()))
            })
            .flatten();
        let Some((key, report, slabs, pages)) = input else {
            return;
        };
        let Some(bytes) = recipe.working_bytes(&key.plan, &slabs) else {
            return;
        };
        let account = memory.account(Consumer::Shadow, BackingKind::Dedicated);
        if account.pressure() > 0 {
            return;
        }
        let Some(staging) = account.reserve_staged(0, bytes, 0) else {
            return;
        };
        let active = Arc::new(AtomicBool::new(true));
        let running = active.clone();
        let room_current = owner.current.clone();
        let job = owner.job.clone();
        let node = key.plan.node();
        debug!(
            ?node,
            host_grant_bytes = bytes,
            "regional canopy fit started"
        );
        self.worker = Some(Worker {
            key,
            active,
            task: AsyncComputeTaskPool::get().spawn(async move {
                let _staging = staging;
                let current =
                    || running.load(Ordering::Acquire) && room_current.load(Ordering::Acquire);
                let (assets, world) = pages.source();
                let resolver = DonorResolver::new(assets, world);
                let source = NodePacketSource {
                    pages: &pages,
                    resolver: &resolver,
                    recipe: job.lower.node_packet_recipe(),
                };
                let grant = recipe
                    .publication_grant(job.policy.publication_grant(job.lower.publication_grant()));
                cook_node(
                    &job.policy,
                    source,
                    &report,
                    node,
                    &slabs,
                    &recipe,
                    || {
                        HlodProductService::open_node_packets_if_current(
                            &job.output,
                            job.lower.target().clone(),
                            grant,
                            current,
                        )
                    },
                    current,
                )
            }),
        });
    }

    fn complete(&mut self, key: InputKey, result: Result<ForestCanopyCooked, WorldError>) {
        let node = key.plan.node();
        let result = match result {
            Ok(cooked) => {
                let ready = matches!(&cooked.outcome, ForestCanopyOutcome::Ready(_));
                debug!(
                    ?node,
                    ready,
                    cold = cooked.cold.is_some(),
                    "regional canopy fit complete"
                );
                match cooked.outcome {
                    ForestCanopyOutcome::Ready(proxy) => Outcome::Ready(Arc::new(proxy)),
                    ForestCanopyOutcome::Declined => Outcome::Declined,
                }
            }
            Err(error) => {
                let retry = !matches!(error, WorldError::ReadGrant { .. })
                    && super::requests::transient(&error);
                debug!(?node, %error, retry, "regional canopy fit unavailable");
                if retry {
                    Outcome::RetryAfter(Instant::now() + Duration::from_secs(1))
                } else {
                    Outcome::Declined
                }
            }
        };
        self.completed.insert(node, Completion { key, result });
    }
}
