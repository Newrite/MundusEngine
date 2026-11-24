//! Renderer-side work for a positively submitted scoped forest cut.

use bevy::{
    pbr::{StaticMeshPrimaryPacket, StaticMeshPrimaryWork},
    prelude::*,
};
use serde::Serialize;

use crate::{
    forest_view::frontier::{ForestFrontierEntry, ForestFrontierKind},
    stream::forest_projection::receipts::{self, Node},
};

use super::PreparedCut;

#[derive(Serialize)]
struct Render {
    stage: &'static str,
    app_frame: u32,
    camera: u64,
    render_eye: u64,
    view: &'static str,
    footprint: Node,
    scope_root: Node,
    packet: u64,
    proxy_tiles: Vec<Node>,
    proxy_tiles_within_footprint: bool,
    extracted_source_inputs: usize,
    source_binding_checks: usize,
    stage_source_inputs: usize,
    recovery_candidates: usize,
    full_eye_recheck: bool,
}

/// Call after the renderer proves this exact packet's full submitted range.
pub(super) fn observe(
    cut: &PreparedCut,
    packet: &StaticMeshPrimaryPacket,
    app_frame: u32,
    render_eye: Entity,
    reflected: bool,
    extracted_source_inputs: usize,
    work: StaticMeshPrimaryWork,
) {
    let Some(footprint) = receipts::requested() else {
        return;
    };
    let scope = cut.scope();
    if !receipts::contains(scope.root, footprint) && !receipts::contains(footprint, scope.root) {
        return;
    }
    let proxy_tiles = cut
        .frontier()
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ForestFrontierEntry::Drawable(draw)
                if draw.member.kind == ForestFrontierKind::Proxy =>
            {
                Some(draw.member.node)
            }
            _ => None,
        });
    let proxy_tiles_within_footprint = proxy_tiles
        .clone()
        .all(|tile| receipts::contains(footprint, tile));
    receipts::emit(Render {
        stage: "render_admission",
        app_frame,
        camera: scope.eye.to_bits(),
        render_eye: render_eye.to_bits(),
        view: if reflected { "reflected" } else { "main" },
        footprint: footprint.into(),
        scope_root: scope.root.into(),
        packet: packet.generation().get(),
        proxy_tiles: proxy_tiles.map(Node::from).collect(),
        proxy_tiles_within_footprint,
        extracted_source_inputs,
        source_binding_checks: work.source_binding_checks,
        stage_source_inputs: work.stage_source_inputs,
        recovery_candidates: work.recovery_candidates,
        full_eye_recheck: work.full_eye_recheck,
    });
}
