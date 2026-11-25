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
    stock: Option<(&'a ForestShadowMember, Option<ProvenStockSource>)>,
}

impl<'source> SourceProbe<'source> {
    fn prove(
        &mut self,
        member: &'source ForestShadowMember,
        stats: &mut Option<SourceProofStats>,
        check: impl FnOnce() -> Option<ProvenStockSource>,
    ) -> Option<&ProvenStockSource> {
        if !self.visible || self.render != member.render {
            return None;
        }
        let shared = self
            .stock
            .as_ref()
            .is_some_and(|(tested, _)| same_claim(tested, member));
        if let Some(stats) = stats {
            stats.stock_requests += 1;
            stats.stock_checks += usize::from(!shared);
            stats.changed_claims += usize::from(!shared && self.stock.is_some());
        }
        if !shared {
            self.stock = Some((member, check()));
        }
        self.stock.as_ref()?.1.as_ref()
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

pub(super) struct SourceProofs<'source, 'view> {
    view: StockSourceView<'view>,
    probes: MainEntityHashMap<SourceProbe<'source>>,
    shared: bool,
    direct: Option<ProvenStockSource>,
    pub stats: Option<SourceProofStats>,
}

impl<'source, 'view> SourceProofs<'source, 'view> {
    pub(super) fn new(view: StockSourceView<'view>, measure: bool) -> Self {
        // Compare the identical queue and diagnostics with direct checks.
        static SHARED: LazyLock<bool> = LazyLock::new(|| {
            std::env::var("MUNDUS_FOREST_VIEW_SOURCE_PROOF").as_deref() != Ok("0")
        });
        Self {
            view,
            probes: MainEntityHashMap::default(),
            shared: *SHARED,
            direct: None,
            stats: measure.then(SourceProofStats::default),
        }
    }

    pub(super) fn visible(&mut self, member: &ForestShadowMember) -> bool {
        if let Some(stats) = &mut self.stats {
            stats.visibility_requests += 1;
        }
        if let Some(probe) = self.probes.get(&member.main)
            && probe.render == member.render
        {
            return probe.visible;
        }
        let visible = self
            .view
            .visible
            .entity_pair_is_visible(member.render, member.main);
        if !self.shared {
            if let Some(stats) = &mut self.stats {
                stats.visibility_checks += 1;
            }
            return visible;
        }
        let previous = self.probes.insert(
            member.main,
            SourceProbe {
                render: member.render,
                visible,
                stock: None,
            },
        );
        if let Some(stats) = &mut self.stats {
            stats.visibility_checks += 1;
            stats.render_remaps += usize::from(previous.is_some());
        }
        visible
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
            .prove(member, &mut self.stats, || view.prove(member))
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
            stock: None,
        };
        let mut stats = Some(SourceProofStats::default());
        assert!(probe.prove(&stale_pose, &mut stats, || None).is_none());
        assert!(
            probe
                .prove(&same_stale_pose, &mut stats, || panic!(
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
            probe.prove(&current, &mut stats, ready).unwrap().effective,
            AssetId::invalid()
        );
        assert_eq!(
            probe
                .prove(&current, &mut stats, || panic!(
                    "rechecked exact ready proof"
                ))
                .unwrap()
                .effective,
            AssetId::invalid()
        );
        assert!(
            probe
                .prove(&other_render, &mut stats, || panic!(
                    "inspected a different render pair"
                ))
                .is_none()
        );
        assert!(probe.prove(&other_material, &mut stats, || None).is_none());
        let stats = stats.unwrap();
        assert_eq!(
            (
                stats.stock_requests,
                stats.stock_checks,
                stats.changed_claims
            ),
            (5, 3, 2)
        );
    }
}
