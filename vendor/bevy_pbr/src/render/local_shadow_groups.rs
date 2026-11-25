use super::{DrawShadowMesh, Shadow};
use crate::{DrawDepthOnlyPrepass, DrawPrepass};
use bevy_asset::AssetId;
use bevy_ecs::prelude::*;
use bevy_mesh::Mesh;
use bevy_render::{
    render_phase::{DrawFunctionId, DrawFunctions, PreparedBinnedItemKind},
    sync_world::{MainEntity, MainEntityHashSet},
};

/// Stock material tuples that bind a static group's actual range in a local shadow pass.
#[derive(Resource)]
pub struct LocalShadowGroupCommands {
    // Each stock command keeps its source material and pipeline when routed to the direct tuple.
    routes: [(DrawFunctionId, DrawFunctionId); 2],
}

impl FromWorld for LocalShadowGroupCommands {
    fn from_world(world: &mut World) -> Self {
        let functions = world.resource::<DrawFunctions<Shadow>>().read();
        Self {
            routes: [
                (
                    functions.id::<DrawPrepass<DrawShadowMesh>>(),
                    functions.id::<DrawPrepass<DrawShadowMesh<true>>>(),
                ),
                (
                    functions.id::<DrawDepthOnlyPrepass<DrawShadowMesh>>(),
                    functions.id::<DrawDepthOnlyPrepass<DrawShadowMesh<true>>>(),
                ),
            ],
        }
    }
}

impl LocalShadowGroupCommands {
    pub(super) fn direct(&self, stock: DrawFunctionId) -> Option<DrawFunctionId> {
        self.routes
            .iter()
            .find(|(from, _)| *from == stock)
            .map(|(_, to)| *to)
    }

    pub(super) fn renders_late(&self, kind: PreparedBinnedItemKind, draw: DrawFunctionId) -> bool {
        kind != PreparedBinnedItemKind::NonMesh || !self.is_group(draw)
    }

    /// Identifies the exact stock phase bins backed by the group's own model rows.
    pub fn is_group(&self, draw: DrawFunctionId) -> bool {
        self.routes.iter().any(|(_, direct)| *direct == draw)
    }
}

/// An actual direct group command encoded into a physical point face or spot shadow view.
#[derive(Clone, Copy, Debug)]
pub struct LocalShadowGroupDraw {
    pub frame: u32,
    pub view: Entity,
    pub group: MainEntity,
    pub mesh: AssetId<Mesh>,
    /// Actual tier in the compact caster product when the draw used compact backing.
    pub compact_tier: Option<crate::CompactShadowProductTier>,
    pub elements: u32,
    pub instances: u32,
}

/// Optional observations of physical local group draws and completed ordinary stock passes.
#[derive(Resource)]
pub struct LocalShadowGroupDrawProbe {
    groups: Option<MainEntityHashSet>,
    record: Box<dyn Fn(LocalShadowGroupDraw) + Send + Sync>,
    stock: Option<Box<dyn Fn(u32, Entity, u64, u64) + Send + Sync>>,
}

impl LocalShadowGroupDrawProbe {
    pub fn new(
        groups: impl IntoIterator<Item = MainEntity>,
        record: impl Fn(LocalShadowGroupDraw) + Send + Sync + 'static,
    ) -> Self {
        Self {
            groups: Some(groups.into_iter().collect()),
            record: Box::new(record),
            stock: None,
        }
    }

    pub fn observe_all(
        record: impl Fn(LocalShadowGroupDraw) + Send + Sync + 'static,
        stock: impl Fn(u32, Entity, u64, u64) + Send + Sync + 'static,
    ) -> Self {
        Self {
            groups: None,
            record: Box::new(record),
            stock: Some(Box::new(stock)),
        }
    }

    pub(super) fn record(&self, draw: LocalShadowGroupDraw) {
        if self
            .groups
            .as_ref()
            .is_none_or(|groups| groups.contains(&draw.group))
        {
            (self.record)(draw);
        }
    }

    pub(super) fn observes_stock(&self) -> bool {
        self.stock.is_some()
    }

    pub(super) fn stock(&self, frame: u32, view: Entity, items: u64, draws: u64) {
        if let Some(record) = &self.stock {
            record(frame, view, items, draws);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ShadowBatchSetKey, ShadowBinKey};
    use bevy_render::{
        batching::gpu_preprocessing::GpuPreprocessingMode,
        render_phase::{BinnedRenderPhaseType, ViewBinnedRenderPhases},
        render_resource::CachedRenderPipelineId,
        view::RetainedViewEntity,
    };

    #[test]
    fn culled_local_phase_issues_only_the_group_direct_and_can_restore_its_stock_bin() {
        let mut world = World::new();
        let group = world.spawn_empty().id();
        let conventional = world.spawn_empty().id();
        let retained = RetainedViewEntity::new(world.spawn_empty().id().into(), None, 0);
        let commands = LocalShadowGroupCommands {
            routes: [
                (DrawFunctionId(1), DrawFunctionId(2)),
                (DrawFunctionId(3), DrawFunctionId(4)),
            ],
        };
        let stock = ShadowBatchSetKey {
            pipeline: CachedRenderPipelineId::INVALID,
            draw_function: DrawFunctionId(1),
            material_bind_group_index: None,
            slabs: Default::default(),
        };
        let bin = ShadowBinKey {
            asset_id: AssetId::<Mesh>::default().untyped(),
        };
        let mut phases = ViewBinnedRenderPhases::<Shadow>::default();
        phases.prepare_for_new_frame(retained, GpuPreprocessingMode::Culling);
        let phase = phases.get_mut(&retained).unwrap();
        phase.add(
            stock.clone(),
            bin.clone(),
            (conventional, conventional.into()),
            Default::default(),
            BinnedRenderPhaseType::MultidrawableMesh,
        );
        let mut direct = stock.clone();
        direct.draw_function = commands.direct(stock.draw_function).unwrap();
        phase.add(
            direct.clone(),
            bin.clone(),
            (group, group.into()),
            Default::default(),
            BinnedRenderPhaseType::NonMesh,
        );
        for _ in 0..2 {
            let members = &phase.non_mesh_items[&(direct.clone(), bin.clone())].entities;
            assert_eq!(members.len(), 1);
            assert_eq!(members.get(&MainEntity::from(group)), Some(&group));
            assert!(!commands.renders_late(PreparedBinnedItemKind::NonMesh, direct.draw_function));
            assert!(phase.has_queued_mesh(conventional.into(), &stock, &bin));
            phase.prepare_for_new_frame();
        }
        assert!(commands.renders_late(PreparedBinnedItemKind::Batchable, stock.draw_function));
        assert!(commands.renders_late(PreparedBinnedItemKind::NonMesh, DrawFunctionId(5)));
        phase.remove(group.into());
        phase.add(
            stock.clone(),
            bin.clone(),
            (group, group.into()),
            Default::default(),
            BinnedRenderPhaseType::MultidrawableMesh,
        );
        assert!(phase.non_mesh_items.is_empty());
        assert!(phase.has_queued_mesh(group.into(), &stock, &bin));
    }
}
