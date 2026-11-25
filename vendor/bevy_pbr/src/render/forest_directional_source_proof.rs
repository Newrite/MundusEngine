//! Current stock facts shared by competing offers in one directional view.

use super::*;
use crate::render::light::SpecializedShadowMaterialViewPipelineCache;
use bevy_render::view::visibility::RenderVisibleEntitiesClass;
use std::sync::LazyLock;

pub(super) struct StockSourceView<'a> {
    pub stamp: &'a ShadowOverlayView,
    pub visible: &'a RenderVisibleEntitiesClass,
    pub stock: &'a StockShadowQueue<'a>,
    pub specialized: &'a SpecializedShadowMaterialViewPipelineCache,
    pub layers: &'a RenderLayers,
    pub models: &'a StaticMeshInstanceBuffers,
    pub lods: Option<&'a StaticMeshShadowLods>,
}

pub(super) struct ProvenStockSource {
    pub batch: crate::ShadowBatchSetKey,
    pub bin: ShadowBinKey,
    pub effective: AssetId<Mesh>,
}

impl StockSourceView<'_> {
    fn prove(&self, member: &ForestShadowMember) -> Option<ProvenStockSource> {
        if self
            .models
            .direct_shadow_source_with_poses(member.main, member.poses.as_ref()?)?
            != member.source
            || self.stock.material_instances.mesh_material(member.main)?
                != member.source.material.untyped()
        {
            return None;
        }
        let StockShadowQueueResult::Ready(batch, bin, _, BinnedRenderPhaseType::UnbatchableMesh) =
            self.stock
                .classify(member.main, self.specialized, self.layers)
        else {
            return None;
        };
        if bin.asset_id != member.source.mesh.untyped() {
            return None;
        }
        // A later selector retains ordinary draws until it can publish a
        // current view's authored LOD choices before Queue.
        let effective = match self.lods {
            Some(lods) => {
                lods.queue_candidate(self.stamp.view, self.stamp.frame, member.source.mesh)?
            }
            None => member.source.mesh,
        };
        Some(ProvenStockSource {
            batch,
            bin,
            effective,
        })
    }
}

struct SourceProbe<'a> {
    render: Entity,
    visible: bool,
    // The visibility probe pays for this claim. The stock result is filled on demand.
    claim: &'a ForestShadowMember,
    stock: Option<Option<ProvenStockSource>>,
}

impl<'source> SourceProbe<'source> {
    fn prove(
        &mut self,
        member: &'source ForestShadowMember,
        grant: &mut SourceGrant,
        stats: &mut Option<SourceProofStats>,
        check: impl FnOnce() -> Option<ProvenStockSource>,
    ) -> Option<&ProvenStockSource> {
        if !self.visible || self.render != member.render {
            return None;
        }
        let changed = !same_claim(self.claim, member);
        if changed && !grant.fresh_check() {
            return None;
        }
        let shared = !changed && self.stock.is_some();
        if let Some(stats) = stats {
            stats.stock_requests += 1;
            stats.stock_checks += usize::from(!shared);
            stats.changed_claims += usize::from(changed && self.stock.is_some());
        }
        if !shared {
            self.claim = member;
            self.stock = Some(check());
        }
        self.stock.as_ref()?.as_ref()
    }
}

fn same_claim(a: &ForestShadowMember, b: &ForestShadowMember) -> bool {
    a.source == b.source
        && match (&a.poses, &b.poses) {
            (Some(a), Some(b)) => std::ptr::eq(a.as_ptr(), b.as_ptr()),
            (None, None) => true,
            _ => false,
        }
}

#[derive(Debug, Default)]
pub(super) struct SourceProofStats {
    visibility_requests: usize,
    visibility_checks: usize,
    render_remaps: usize,
    stock_requests: usize,
    stock_checks: usize,
    changed_claims: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GrantLimit {
    Nominal,
    Fresh,
    Traversal,
}

#[derive(Debug, Default)]
pub(super) struct GrantRefusals {
    nominal: usize,
    fresh: usize,
    traversal: usize,
}

impl GrantRefusals {
    pub(super) fn record(&mut self, limit: GrantLimit) {
        match limit {
            GrantLimit::Nominal => self.nominal += 1,
            GrantLimit::Fresh => self.fresh += 1,
            GrantLimit::Traversal => self.traversal += 1,
        }
    }
}

pub(super) struct SourceGrant {
    fresh_mode: bool,
    limit: usize,
    remaining: usize,
    visits_remaining: usize,
    refusal: Option<GrantLimit>,
}

impl SourceGrant {
    fn new(limit: usize, fresh_mode: bool) -> Self {
        Self {
            fresh_mode,
            limit,
            remaining: limit,
            // The configured grant bounds fresh source work. One further grant
            // of member visits allows reuse without walking every overlapping roster.
            visits_remaining: limit.saturating_add(limit),
            refusal: None,
        }
    }

    pub(super) fn begin_candidate(
        &mut self,
        nominal_cost: impl FnOnce() -> usize,
    ) -> Result<(), GrantLimit> {
        self.refusal = None;
        if self.fresh_mode {
            if self.visits_remaining == 0 {
                return Err(GrantLimit::Traversal);
            }
        } else {
            let cost = nominal_cost();
            let Some(remaining) = self.remaining.checked_sub(cost) else {
                return Err(GrantLimit::Nominal);
            };
            self.remaining = remaining;
        }
        Ok(())
    }

    pub(super) fn visit(&mut self) -> bool {
        if self.fresh_mode {
            let Some(remaining) = self.visits_remaining.checked_sub(1) else {
                self.refusal = Some(GrantLimit::Traversal);
                return false;
            };
            self.visits_remaining = remaining;
        }
        true
    }

    fn fresh_check(&mut self) -> bool {
        if self.fresh_mode {
            let Some(remaining) = self.remaining.checked_sub(1) else {
                self.refusal = Some(GrantLimit::Fresh);
                return false;
            };
            self.remaining = remaining;
        }
        true
    }

    pub(super) fn refusal(&self) -> Option<GrantLimit> {
        self.refusal
    }

    pub(super) fn nominal_checks(&self) -> usize {
        if self.fresh_mode {
            0
        } else {
            self.limit - self.remaining
        }
    }

    pub(super) fn fresh_checks(&self) -> usize {
        if self.fresh_mode {
            self.limit - self.remaining
        } else {
            0
        }
    }

    pub(super) fn bounded_visits(&self) -> usize {
        if self.fresh_mode {
            self.limit.saturating_add(self.limit) - self.visits_remaining
        } else {
            0
        }
    }

    pub(super) fn mode(&self) -> &'static str {
        if self.fresh_mode { "fresh" } else { "nominal" }
    }
}

pub(super) struct SourceProofs<'source, 'view> {
    view: StockSourceView<'view>,
    probes: MainEntityHashMap<SourceProbe<'source>>,
    shared: bool,
    direct: Option<ProvenStockSource>,
    pub stats: Option<SourceProofStats>,
    pub grant: SourceGrant,
}

impl<'source, 'view> SourceProofs<'source, 'view> {
    pub(super) fn new(view: StockSourceView<'view>, limit: usize, measure: bool) -> Self {
        static SHARED: LazyLock<bool> = LazyLock::new(|| {
            std::env::var("MUNDUS_FOREST_VIEW_SOURCE_PROOF").as_deref() == Ok("1")
        });
        static FRESH_GRANT: LazyLock<bool> =
            LazyLock::new(|| std::env::var("MUNDUS_FOREST_SOURCE_GRANT").as_deref() == Ok("fresh"));
        let fresh_grant = *FRESH_GRANT;
        Self {
            view,
            probes: MainEntityHashMap::default(),
            shared: fresh_grant || *SHARED,
            direct: None,
            stats: measure.then(SourceProofStats::default),
            grant: SourceGrant::new(limit, fresh_grant),
        }
    }

    pub(super) fn visible(&mut self, member: &'source ForestShadowMember) -> Option<bool> {
        if let Some(probe) = self.probes.get(&member.main)
            && probe.render == member.render
        {
            if let Some(stats) = &mut self.stats {
                stats.visibility_requests += 1;
            }
            return Some(probe.visible);
        }
        if !self.grant.fresh_check() {
            return None;
        }
        if let Some(stats) = &mut self.stats {
            stats.visibility_requests += 1;
            stats.visibility_checks += 1;
        }
        let visible = self
            .view
            .visible
            .entity_pair_is_visible(member.render, member.main);
        if !self.shared {
            return Some(visible);
        }
        let previous = self.probes.insert(
            member.main,
            SourceProbe {
                render: member.render,
                visible,
                claim: member,
                stock: None,
            },
        );
        if let Some(stats) = &mut self.stats {
            stats.render_remaps += usize::from(previous.is_some());
        }
        Some(visible)
    }

    pub(super) fn next_visible(
        &mut self,
        members: &mut impl Iterator<Item = &'source ForestShadowMember>,
    ) -> Option<Option<&'source ForestShadowMember>> {
        for member in members {
            if !self.grant.visit() {
                return None;
            }
            if self.visible(member)? {
                return Some(Some(member));
            }
        }
        Some(None)
    }

    pub(super) fn prove(
        &mut self,
        member: &'source ForestShadowMember,
    ) -> Option<&ProvenStockSource> {
        if !self.shared {
            if let Some(stats) = &mut self.stats {
                stats.stock_requests += 1;
                stats.stock_checks += 1;
            }
            self.direct = self.view.prove(member);
            return self.direct.as_ref();
        }
        let view = &self.view;
        self.probes
            .get_mut(&member.main)?
            .prove(member, &mut self.grant, &mut self.stats, || {
                view.prove(member)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_shares_only_the_same_visible_pair_and_cooked_source() {
        let mut world = World::new();
        let main = world.spawn_empty().id().into();
        let render = world.spawn_empty().id();
        let remapped = world.spawn_empty().id();
        let old: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY]);
        let new: Arc<[Affine3A]> = Arc::from([Affine3A::IDENTITY]);
        let source = OpaqueShadowSource {
            mesh: AssetId::default(),
            material: AssetId::default(),
            members: 1,
        };
        let claim = |render, source, poses: &Arc<[Affine3A]>| ForestShadowMember {
            main,
            render,
            source,
            poses: Some(Arc::downgrade(poses)),
        };
        let stale_pose = claim(render, source, &old);
        let same_stale_pose = claim(render, source, &old);
        let current = claim(render, source, &new);
        let other_render = claim(remapped, source, &new);
        let other_material = claim(
            render,
            OpaqueShadowSource {
                material: AssetId::invalid(),
                ..source
            },
            &new,
        );
        let mut probe = SourceProbe {
            render,
            visible: true,
            claim: &stale_pose,
            stock: None,
        };
        let mut grant = SourceGrant::new(2, true);
        assert!(grant.fresh_check()); // The first exact pair needed a visibility probe.
        let mut stats = Some(SourceProofStats::default());
        assert!(
            probe
                .prove(&stale_pose, &mut grant, &mut stats, || None)
                .is_none()
        );
        assert!(
            probe
                .prove(&same_stale_pose, &mut grant, &mut stats, || panic!(
                    "rechecked exact rejection"
                ))
                .is_none()
        );
        let ready = || {
            Some(ProvenStockSource {
                batch: crate::ShadowBatchSetKey {
                    pipeline: CachedRenderPipelineId::INVALID,
                    draw_function: DrawFunctionId(0),
                    material_bind_group_index: None,
                    slabs: Default::default(),
                },
                bin: ShadowBinKey {
                    asset_id: source.mesh.untyped(),
                },
                effective: AssetId::invalid(),
            })
        };
        assert_eq!(
            probe
                .prove(&current, &mut grant, &mut stats, ready)
                .unwrap()
                .effective,
            AssetId::invalid()
        );
        assert_eq!(
            probe
                .prove(&current, &mut grant, &mut stats, || panic!(
                    "rechecked exact ready proof"
                ))
                .unwrap()
                .effective,
            AssetId::invalid()
        );
        assert!(
            probe
                .prove(&other_render, &mut grant, &mut stats, || panic!(
                    "inspected a different render pair"
                ))
                .is_none()
        );
        assert_eq!(grant.refusal(), None);
        assert!(
            probe
                .prove(&other_material, &mut grant, &mut stats, || {
                    panic!("ran stock proof after fresh grant exhaustion")
                })
                .is_none()
        );
        assert_eq!(grant.refusal(), Some(GrantLimit::Fresh));
        assert_eq!(grant.fresh_checks(), 2);
        assert_eq!(
            grant.begin_candidate(|| panic!("read nominal cost in fresh mode")),
            Ok(())
        );
        assert!(
            probe
                .prove(&current, &mut grant, &mut stats, || {
                    panic!("budget refusal displaced an exact proof")
                })
                .is_some()
        );
        assert_eq!(grant.refusal(), None);
        let stats = stats.unwrap();
        assert_eq!(
            (
                stats.stock_requests,
                stats.stock_checks,
                stats.changed_claims
            ),
            (5, 2, 1)
        );
    }

    #[test]
    fn grants_bound_fresh_work_and_replay_without_debiting_skipped_nominal_offers() {
        let mut nominal = SourceGrant::new(2, false);
        assert_eq!(nominal.begin_candidate(|| 3), Err(GrantLimit::Nominal));
        assert_eq!(nominal.begin_candidate(|| 2), Ok(()));
        assert_eq!(nominal.nominal_checks(), 2);
        assert_eq!(nominal.begin_candidate(|| 1), Err(GrantLimit::Nominal));

        let mut fresh = SourceGrant::new(2, true);
        assert_eq!(fresh.begin_candidate(|| 3), Ok(()));
        assert!(fresh.visit());
        assert!(fresh.fresh_check());
        assert!(fresh.visit());
        assert!(fresh.fresh_check());
        assert!(fresh.visit());
        assert!(!fresh.fresh_check());
        assert_eq!(fresh.refusal(), Some(GrantLimit::Fresh));
        assert_eq!(fresh.begin_candidate(|| 3), Ok(()));
        assert!(fresh.visit());
        assert!(!fresh.visit());
        assert_eq!(fresh.refusal(), Some(GrantLimit::Traversal));
        assert_eq!(fresh.begin_candidate(|| 3), Err(GrantLimit::Traversal));
        assert_eq!(fresh.fresh_checks(), 2);
        assert_eq!(fresh.bounded_visits(), 4);
    }
}
