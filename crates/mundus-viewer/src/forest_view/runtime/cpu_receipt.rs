//! Renderer-side work for a positively submitted scoped forest cut.

use std::num::NonZeroU64;

use bevy::{
    camera::visibility::{
        CpuVisibilityScopeSection, CpuVisibilityScopeStats, CpuVisibilitySelectionStats,
        VisibilitySystems,
    },
    pbr::{
        PlanarWaterCapture, PlanarWaterLink, StaticMeshPrimaryPacket, StaticMeshPrimarySteady,
        StaticMeshPrimaryWork, StaticMeshSourceReceipt,
    },
    prelude::*,
};
use mundus_world::hlod::HlodNode;
use serde::Serialize;

use crate::{
    forest_view::frontier::ForestFrontierEntry,
    render::{MainEye, alpha_mask_proof::forest_alpha_sample},
    stream::{
        forest_projection::receipts::{self, Node},
        forest_source::ForestSourceDraw,
    },
};

use super::PreparedCut;

pub(super) fn install(app: &mut App) {
    if receipts::requested().is_some() {
        app.add_systems(
            PostUpdate,
            enable_scope_stats.before(VisibilitySystems::CheckVisibility),
        );
    }
}

fn enable_scope_stats(
    unmeasured: Query<
        Entity,
        (
            Or<(With<MainEye>, With<PlanarWaterCapture>)>,
            Without<CpuVisibilityScopeStats>,
        ),
    >,
    mut commands: Commands,
) {
    for camera in &unmeasured {
        commands
            .entity(camera)
            .insert(CpuVisibilityScopeStats::default());
    }
}

#[derive(Serialize)]
struct Counts {
    requested: usize,
    source_visits: usize,
    representative_visits: usize,
    denied: usize,
}

impl From<CpuVisibilitySelectionStats> for Counts {
    fn from(stats: CpuVisibilitySelectionStats) -> Self {
        Self {
            requested: stats.requested,
            source_visits: stats.source_visits,
            representative_visits: stats.list_only_visits,
            denied: stats.denied(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct Cull {
    scope_key: u64,
    update_frame: Option<u32>,
    selected: Option<Counts>,
    residual: Option<Counts>,
    staged: Option<Counts>,
    unclaimed_for_camera: Option<Counts>,
}

/// Borrow the real app visibility check that supplied this extraction.
pub(super) fn visibility(
    stats: Option<&CpuVisibilityScopeStats>,
    key: NonZeroU64,
    update_frame: Option<u32>,
) -> Option<Cull> {
    let stats = stats?;
    let mut sample = Cull {
        scope_key: key.get(),
        update_frame,
        selected: None,
        residual: None,
        staged: None,
        unclaimed_for_camera: stats.unclaimed().map(Counts::from),
    };
    for record in stats.sections().iter().filter(|record| record.key == key) {
        let section = match record.section {
            CpuVisibilityScopeSection::Selected => &mut sample.selected,
            CpuVisibilityScopeSection::Residual => &mut sample.residual,
            CpuVisibilityScopeSection::Staged => &mut sample.staged,
        };
        *section = Some(record.stats.into());
    }
    sample.selected.is_some().then_some(sample)
}

#[derive(Serialize)]
struct Render<'a> {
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
    visibility: Option<&'a Cull>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alpha_scope: Option<AlphaScope>,
    physical: PhysicalFootprint,
}

#[derive(Serialize)]
struct AlphaScope {
    main_entities: Vec<u64>,
    mask_deferred_draws: u32,
    mask_forward_draws: u32,
}

#[derive(Default, Serialize)]
struct PhysicalFootprint {
    individual_rows: u64,
    regional_donor_rows: u64,
    draws: [u64; 6],
    index_references: [u64; 6],
    crossing_ancestor: bool,
}

impl PhysicalFootprint {
    fn observe(
        cut: &PreparedCut,
        footprint: HlodNode,
        render_eye: Entity,
        steady: &StaticMeshPrimarySteady,
    ) -> Self {
        let mut work = Self::default();
        for model in cut.models() {
            let Some(receipt) = steady.receipt(render_eye, model.representative.into()) else {
                continue;
            };
            if receipt.draws == [0; 6] {
                continue;
            }
            if receipts::contains(footprint, model.node) {
                if let Some(product) = model.regional_product() {
                    work.regional_donor_rows += u64::from(product.source_rows);
                } else {
                    work.individual_rows += u64::from(model.rows);
                }
                for phase in 0..6 {
                    work.draws[phase] += u64::from(receipt.draws[phase]);
                    work.index_references[phase] += receipt.index_references[phase];
                }
            } else if receipts::contains(model.node, footprint) {
                work.crossing_ancestor = true;
            }
        }
        work
    }
}

/// Call after the renderer proves this exact packet's full submitted range.
#[expect(
    clippy::too_many_arguments,
    reason = "the exact submitted packet and observed scope work"
)]
pub(super) fn observe(
    cut: &PreparedCut,
    packet: &StaticMeshPrimaryPacket,
    app_frame: u32,
    render_eye: Entity,
    reflected: bool,
    extracted_source_inputs: usize,
    work: StaticMeshPrimaryWork,
    visibility: Option<&Cull>,
    steady: &StaticMeshPrimarySteady,
) {
    let Some(footprint) = receipts::requested() else {
        return;
    };
    let scope = cut.scope();
    if !receipts::contains(scope.root, footprint) && !receipts::contains(footprint, scope.root) {
        return;
    }
    let proxy_tiles = proxy_tiles(cut);
    let proxy_tiles_within_footprint = proxy_tiles
        .clone()
        .all(|tile| receipts::contains(footprint, tile));
    let alpha_scope = (!reflected && forest_alpha_sample(app_frame)).then(|| AlphaScope {
        main_entities: cut
            .models()
            .iter()
            .filter(|model| model.deferred_phase() == 3)
            .map(|model| model.representative.to_bits())
            .collect(),
        // The submission witness already matched the real phase costs and
        // proved that no covered stock command survived in any phase.
        mask_deferred_draws: cut.color_cost()[1].commands,
        mask_forward_draws: 0,
    });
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
        visibility,
        alpha_scope,
        physical: PhysicalFootprint::observe(cut, footprint, render_eye, steady),
    });
}

fn proxy_tiles(cut: &PreparedCut) -> impl Iterator<Item = HlodNode> + Clone + '_ {
    cut.frontier()
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ForestFrontierEntry::Drawable(draw) if draw.member.kind.is_proxy() => {
                Some(draw.member.node)
            }
            _ => None,
        })
}

#[derive(Clone, Copy)]
pub(super) struct StockControl {
    footprint: HlodNode,
    reflected: bool,
}

impl StockControl {
    pub(super) fn requested() -> Option<Self> {
        let value = std::env::var("MUNDUS_FOREST_FOOTPRINT_STOCK_ONLY").ok()?;
        let footprint = receipts::requested();
        match (value.as_str(), footprint) {
            ("main", Some(footprint)) => Some(Self {
                footprint,
                reflected: false,
            }),
            ("reflected", Some(footprint)) => Some(Self {
                footprint,
                reflected: true,
            }),
            _ => {
                warn!(%value, "MUNDUS_FOREST_FOOTPRINT_STOCK_ONLY expects main/reflected and a selected CPU footprint");
                None
            }
        }
    }

    pub(super) fn covers(self, cut: &PreparedCut, reflected: bool) -> bool {
        let mut tiles = proxy_tiles(cut).peekable();
        self.reflected == reflected
            && tiles.peek().is_some()
            && tiles.all(|tile| receipts::contains(self.footprint, tile))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the scoped physical stock submission"
    )]
    pub(super) fn observe(
        self,
        cut: &PreparedCut,
        packet: &StaticMeshPrimaryPacket,
        app_frame: u32,
        render_eye: Entity,
        source: &[ForestSourceDraw],
        (prepared, culled): (usize, usize),
        stock: StaticMeshSourceReceipt,
        link: Option<PlanarWaterLink>,
        visibility: Option<&Cull>,
    ) {
        // No representative offer was issued. The source roster must match
        // the prepared direct draws and the physical deferred-only totals.
        if self.reflected != link.is_some()
            || prepared == 0
            || prepared.checked_add(culled) != Some(source.len())
            || stock.draws[0..2]
                .iter()
                .chain(&stock.draws[4..6])
                .any(|&draws| draws != 0)
            || usize::try_from(u64::from(stock.draws[2]) + u64::from(stock.draws[3])).ok()
                != Some(prepared)
        {
            return;
        }
        let scope = cut.scope();
        let cost = cut.color_cost();
        let alpha_scope = (!self.reflected && forest_alpha_sample(app_frame)).then(|| AlphaScope {
            main_entities: source.iter().map(|draw| draw.entity.to_bits()).collect(),
            mask_deferred_draws: stock.draws[3],
            mask_forward_draws: stock.draws[5],
        });
        receipts::emit(Stock {
            stage: "scoped_stock",
            app_frame,
            camera: scope.eye.to_bits(),
            render_eye: render_eye.to_bits(),
            view: if self.reflected { "reflected" } else { "main" },
            receiver: link.map(|link| link.eye.to_bits()),
            link_generation: link.map(|link| link.revision),
            footprint: self.footprint.into(),
            scope_root: scope.root.into(),
            packet: packet.generation().get(),
            proxy_tiles: proxy_tiles(cut).map(Node::from).collect(),
            source_inputs: source.len(),
            culled,
            stock_draws: stock.draws,
            stock_instances: stock.instances,
            stock_indices: stock.index_references,
            planned_proxy_draws: cost.map(|phase| phase.commands),
            planned_proxy_indices: cost.map(|phase| phase.indices),
            visibility,
            alpha_scope,
        });
    }
}

#[derive(Serialize)]
struct Stock<'a> {
    stage: &'static str,
    app_frame: u32,
    camera: u64,
    render_eye: u64,
    view: &'static str,
    receiver: Option<u64>,
    link_generation: Option<u64>,
    footprint: Node,
    scope_root: Node,
    packet: u64,
    proxy_tiles: Vec<Node>,
    source_inputs: usize,
    culled: usize,
    stock_draws: [u32; 6],
    stock_instances: [u64; 6],
    stock_indices: [u64; 6],
    planned_proxy_draws: [u32; 2],
    planned_proxy_indices: [u64; 2],
    visibility: Option<&'a Cull>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alpha_scope: Option<AlphaScope>,
}
