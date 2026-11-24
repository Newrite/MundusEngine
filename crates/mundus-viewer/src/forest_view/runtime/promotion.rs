//! Prepare a wider forest cut while the incumbent and new stock still draw.

use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{
    camera::visibility::{CpuVisibilitySelection, ManagedVisibilityCandidate},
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
    emitting: AtomicBool,
    promoted: AtomicBool,
}

impl Preview {
    pub(super) fn install(
        cut: &mut StaticMeshPrimaryCut,
        key: StaticMeshCutScope,
        outgoing: &PreparedCut,
        submitted: &StaticMeshSubmittedCover,
        target: Arc<PreparedCut>,
        declared_stock: &mut BTreeSet<Entity>,
        commands: &mut Commands,
    ) -> Option<Self> {
        let delta = target.delta(outgoing)?;
        let proposal = Arc::new(StaticMeshPromotionCoverage::new(
            submitted,
            delta.witness(),
        )?);
        let added: Vec<_> = target
            .stock()
            .iter()
            .copied()
            .filter(|entity| !declared_stock.contains(entity))
            .collect();
        if !added.is_empty() {
            if !cut.extend_stock(key, CpuVisibilitySelection::new(added.iter().copied())) {
                return None;
            }
            for &entity in &added {
                commands
                    .entity(entity)
                    .insert_if_new(ManagedVisibilityCandidate);
            }
            declared_stock.extend(added);
        }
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
            emitting: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
        })
    }

    pub(super) fn submitted_frame(&self) -> Option<u32> {
        self.candidate.completed_promotion()
    }

    pub(super) fn request(
        &self,
        cut: &mut StaticMeshPrimaryCut,
        key: StaticMeshCutScope,
        frame: u32,
    ) {
        cut.request_promotion(key, frame, &self.candidate);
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
        let inputs = if self.emitting.load(Ordering::Acquire) {
            Vec::new()
        } else {
            self.delta
                .inputs(stream, self.target.scope().tier.request)?
        };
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
    pub(super) fn cut(&self) -> &PreparedCut {
        &self.target.target
    }

    pub(super) fn prepare(
        &mut self,
        steady: &mut StaticMeshPrimarySteady,
        rows: &StaticMeshInstanceBuffers,
        phases: &StaticMeshPacketPhases,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        images: &RenderAssets<GpuImage>,
    ) {
        let emitting = steady
            .promotion_status(&self.target.candidate)
            .is_some_and(|status| status.emitting);
        self.target.emitting.store(emitting, Ordering::Release);
        if emitting || self.inputs.is_empty() {
            return;
        }
        if self.models.iter().all(|(model, image)| {
            model
                .prepared_binding(Some(*image), rows, meshes, allocator, images)
                .is_some()
        }) {
            let inputs = || {
                self.inputs
                    .iter()
                    .map(|draw| (draw.entity.into(), draw.mesh, draw.material, draw.instances))
            };
            self.prepared =
                steady.prepared_promotion(&self.target.candidate, rows, phases, inputs());
            if self.prepared.is_some() {
                steady.stage_promotion(&self.target.candidate, rows, phases, inputs());
            }
        }
    }

    pub(super) fn observe(
        &self,
        steady: &StaticMeshPrimarySteady,
        rows: &StaticMeshInstanceBuffers,
    ) {
        let candidate = &self.target.candidate;
        let outgoing = candidate.proposal().outgoing();
        if let Some(status) = steady.promotion_status(candidate)
            && status.emitting
        {
            if let Some(phase_cost) = self.target.target.alias_receipt(outgoing.eye(), steady)
                && rows
                    .promotion_stock_receipt(outgoing.eye(), candidate)
                    .is_some_and(|stock| stock.draws == [0; 6])
                && !self.target.promoted.swap(true, Ordering::AcqRel)
            {
                info!(root = ?self.target.target.scope().root, eye = ?outgoing.eye(),
                    app_frame = status.application_frame, ?phase_cost, ?status,
                    "forest runtime promoted cut physically emitted");
            }
            return;
        }
        self.target.promoted.store(false, Ordering::Release);
        let Some(prepared) = &self.prepared else {
            return;
        };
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
