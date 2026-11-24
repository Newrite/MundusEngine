//! Prepare a wider forest cut while the incumbent and new stock still draw.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use bevy::{
    pbr::{
        StaticMeshCutScope, StaticMeshInstanceBuffers, StaticMeshPacketPhases,
        StaticMeshPrimaryCut, StaticMeshPrimarySteady, StaticMeshPromotionCandidate,
        StaticMeshPromotionCoverage, StaticMeshPromotionPreparation, StaticMeshSubmittedCover,
    },
    prelude::*,
    render::{
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
        texture::GpuImage,
    },
};

use crate::{
    geometry::MeshStream,
    stream::{Stream, forest_source::ForestSourceDraw},
    texture::TextureStream,
};

use super::super::upper::models::{Model, ModelImage};
use super::{PreparedCut, source::SourceDelta};

pub(super) struct Preview {
    pub(super) target: Arc<PreparedCut>,
    candidate: StaticMeshPromotionCandidate,
    delta: SourceDelta,
    observed: AtomicBool,
}

impl Preview {
    pub(super) fn install(
        cut: &mut StaticMeshPrimaryCut,
        key: StaticMeshCutScope,
        outgoing: &PreparedCut,
        submitted: &StaticMeshSubmittedCover,
        target: Arc<PreparedCut>,
        commands: &mut Commands,
    ) -> Option<Self> {
        let delta = target.delta(outgoing)?;
        let proposal = Arc::new(StaticMeshPromotionCoverage::new(
            submitted,
            delta.witness(),
        )?);
        let candidate =
            cut.preview_promotion(key, proposal, target.aliases().map(Into::into).collect())?;
        for alias in target.aliases() {
            commands.entity(alias).insert(Visibility::Visible);
        }
        Some(Self {
            target,
            candidate,
            delta,
            observed: AtomicBool::new(false),
        })
    }

    pub(super) fn withdraw(
        &self,
        cut: &mut StaticMeshPrimaryCut,
        key: StaticMeshCutScope,
        commands: &mut Commands,
    ) {
        cut.cancel_promotion(key);
        for alias in self.target.aliases() {
            if let Ok(mut entity) = commands.get_entity(alias) {
                entity.insert(Visibility::Hidden);
            }
        }
    }

    pub(super) fn extract(
        self: &Arc<Self>,
        stream: &Stream,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> Option<ExtractedPreview> {
        if !self.target.current(stream) {
            return None;
        }
        let inputs = self
            .delta
            .inputs(stream, self.target.scope().tier.request)?;
        let models = self
            .target
            .models()
            .iter()
            .map(|model| {
                Some((
                    model.clone(),
                    model.confirmed_image(geometry, textures, materials)?,
                ))
            })
            .collect::<Option<Box<[_]>>>()?;
        Some(ExtractedPreview {
            target: self.clone(),
            inputs,
            models,
            prepared: None,
        })
    }
}

pub(super) struct ExtractedPreview {
    target: Arc<Preview>,
    inputs: Vec<ForestSourceDraw>,
    models: Box<[(Arc<Model>, ModelImage)]>,
    prepared: Option<StaticMeshPromotionPreparation>,
}

impl ExtractedPreview {
    pub(super) fn prepare(
        &mut self,
        steady: &StaticMeshPrimarySteady,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        images: &RenderAssets<GpuImage>,
    ) {
        if self.models.iter().all(|(model, image)| {
            model
                .prepared_binding(Some(*image), rows, meshes, allocator, images)
                .is_some()
        }) {
            self.prepared = steady.prepared_promotion(
                &self.target.candidate,
                rows,
                phases,
                self.inputs
                    .iter()
                    .map(|draw| (draw.entity.into(), draw.mesh, draw.material, draw.instances)),
            );
        }
    }

    pub(super) fn observe(
        &self,
        steady: &StaticMeshPrimarySteady,
        rows: &StaticMeshInstanceBuffers,
    ) {
        let Some(prepared) = &self.prepared else {
            return;
        };
        let candidate = &self.target.candidate;
        let outgoing = candidate.proposal().outgoing();
        if !steady.submitted_current(outgoing.eye(), outgoing.packet(), rows) {
            return;
        }
        let Some(stock) = rows.promotion_stock_receipt(outgoing.eye(), candidate) else {
            return;
        };
        if (stock.draws[2] + stock.draws[3]) as usize != prepared.visible_stock
            || self
                .target
                .observed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        info!(
            root = ?self.target.target.scope().root,
            eye = ?outgoing.eye(),
            ?prepared, delta_draws = ?stock.draws, delta_indices = ?stock.index_references,
            "forest runtime wider cut prepared with incumbent and ordinary delta receipts"
        );
    }
}
