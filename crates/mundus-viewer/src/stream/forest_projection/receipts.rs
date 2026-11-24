//! Opt-in work counters from the iterators used by placement Update.

use std::sync::OnceLock;

use bevy::prelude::*;
use mundus_world::{
    PlacementPageId,
    hlod::{HlodLevel, HlodNode},
};
use serde::Serialize;

use super::{ForestProjectionPass, ForestProjectionVisits, ForestSourceCoverage};

pub(crate) fn alpha_calibration_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MUNDUS_ALPHA_MASK_FOOTPRINT").as_deref() == Ok("1"))
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Node {
    width_meters: u32,
    xz: [i128; 2],
}

impl From<HlodNode> for Node {
    fn from(node: HlodNode) -> Self {
        Self {
            width_meters: node.level().width_meters(),
            xz: node.xz(),
        }
    }
}

pub(crate) fn requested() -> Option<HlodNode> {
    static NODE: OnceLock<Option<HlodNode>> = OnceLock::new();
    *NODE.get_or_init(|| {
        let value = std::env::var("MUNDUS_FOREST_FOOTPRINT_CPU").ok()?;
        let mut fields = value.split(':');
        let mut parse = || -> Option<HlodNode> {
            let width: u32 = fields.next()?.parse().ok()?;
            let level = HlodLevel::ALL
                .into_iter()
                .find(|level| level.width_meters() == width)?;
            let x = fields.next()?.parse().ok()?;
            let z = fields.next()?.parse().ok()?;
            (fields.next().is_none()).then_some(())?;
            HlodNode::new(level, [x, z]).ok()
        };
        let node = parse();
        if node.is_none() {
            warn!(%value, "MUNDUS_FOREST_FOOTPRINT_CPU expects width:x:z");
        }
        node
    })
}

pub(crate) fn contains(outer: HlodNode, mut inner: HlodNode) -> bool {
    while inner.level() < outer.level() {
        let Some(parent) = inner.parent() else {
            return false;
        };
        inner = parent;
    }
    inner == outer
}

#[derive(Serialize)]
pub(in crate::stream) struct Applied {
    root: Node,
    camera: u64,
    packet: u64,
    completed_frame: u32,
    leaf_mask: [bool; 4],
}

impl Applied {
    pub(in crate::stream) fn new(
        root: HlodNode,
        camera: Entity,
        packet: u64,
        completed_frame: u32,
        coverage: ForestSourceCoverage,
    ) -> Self {
        Self {
            root: root.into(),
            camera: camera.to_bits(),
            packet,
            completed_frame,
            leaf_mask: [0, 1, 2, 3].map(|child| coverage.includes(child)),
        }
    }
}

#[derive(Serialize)]
pub(in crate::stream) struct Page {
    app_frame: u32,
    revision: u64,
    view: &'static str,
    camera: Option<u64>,
    footprint: Node,
    measurement_cell: Node,
    page: PlacementPageId,
    page_root: u64,
    applied: Option<Applied>,
}

impl Page {
    pub(in crate::stream) fn new(
        frame: u32,
        revision: u64,
        pass: ForestProjectionPass,
        camera: Option<Entity>,
        id: PlacementPageId,
        page_root: Entity,
        applied: impl FnOnce() -> Option<Applied>,
    ) -> Option<Self> {
        let footprint = requested()?;
        let cell = HlodNode::new(HlodLevel::Cell256, id.cell).ok()?;
        if !contains(footprint, cell) && !contains(cell, footprint) {
            return None;
        }
        let view = match pass {
            ForestProjectionPass::Main => "main",
            ForestProjectionPass::Reflected => "reflected",
        };
        Some(Self {
            app_frame: frame,
            revision,
            view,
            camera: camera.map(Entity::to_bits),
            footprint: footprint.into(),
            measurement_cell: cell.into(),
            page: id,
            page_root: page_root.to_bits(),
            applied: applied(),
        })
    }

    pub(in crate::stream) fn demand(&self, original: usize, selected: usize, visited: usize) {
        emit(Demand {
            stage: "demand",
            page: self,
            original_subjects: original,
            selected_subjects: selected,
            visited_subject_bounds: visited,
        });
    }

    pub(in crate::stream) fn binding(
        &self,
        original_draws: usize,
        selected_draws: usize,
        before: ForestProjectionVisits,
        after: ForestProjectionVisits,
    ) {
        emit(Binding {
            stage: "binding",
            page: self,
            original_draws,
            selected_draws,
            original_binding_draws: after.main_original_binding_draws
                - before.main_original_binding_draws,
            residual_binding_draws: after.main_residual_binding_draws
                - before.main_residual_binding_draws,
            original_color_draws: after.main_original_color_draws
                - before.main_original_color_draws,
            residual_color_draws: after.main_residual_color_draws
                - before.main_residual_color_draws,
            shared_binding_draws: after.shared_binding_draws - before.shared_binding_draws,
            shadow_shared_binding_draws: after.shadow_shared_binding_draws
                - before.shadow_shared_binding_draws,
        });
    }
}

#[derive(Serialize)]
struct Demand<'a> {
    stage: &'static str,
    #[serde(flatten)]
    page: &'a Page,
    original_subjects: usize,
    selected_subjects: usize,
    visited_subject_bounds: usize,
}

#[derive(Serialize)]
struct Binding<'a> {
    stage: &'static str,
    #[serde(flatten)]
    page: &'a Page,
    original_draws: usize,
    selected_draws: usize,
    original_binding_draws: usize,
    residual_binding_draws: usize,
    original_color_draws: usize,
    residual_color_draws: usize,
    shared_binding_draws: usize,
    shadow_shared_binding_draws: usize,
}

pub(crate) fn emit(record: impl Serialize) {
    match serde_json::to_string(&record) {
        Ok(json) => info!(%json, "forest footprint CPU receipt"),
        Err(error) => warn!(%error, "cannot encode forest footprint CPU receipt"),
    }
}

pub(in crate::stream) fn update_frame(frame: u32, camera: Entity, revision: u64, rebuilt: bool) {
    emit(serde_json::json!({
        "stage": "update",
        "app_frame": frame,
        "camera": camera.to_bits(),
        "revision": revision,
        "demand_rebuilt": rebuilt,
    }));
}
