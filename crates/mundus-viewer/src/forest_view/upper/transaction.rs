//! One fully visible, authenticated upper node in the stock primary eye.

use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{
    camera::visibility::{
        CpuVisibilitySelection, CpuVisibilitySelectionStats, ManagedVisibilityCandidate,
        VisibilitySystems,
    },
    diagnostic::FrameCount,
    pbr::{
        StaticMeshInstanceBuffers, StaticMeshPacketPhases, StaticMeshPrimaryPacket,
        StaticMeshRangeFrontier,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        render_resource::{BufferId, PipelineCache},
        renderer::RenderQueue,
        sync_world::RenderEntity,
    },
};
use mundus_world::hlod::HlodNode;

use crate::{
    forest_tier_startup::ForestTierStartup,
    render::MainEye,
    stream::{DeferredReadiness, Stream, forest_source::ForestSourceDraw},
};

use super::{
    ForestTierScope, UpperLayouts,
    models::{self, ExtractedModels, Model, NodeModels, UpperModels},
    source::{SlabPartitions, SourceUnion},
};

#[derive(Resource, Default)]
pub(super) struct UpperCut {
    control: bool,
    scope: Option<(Entity, ForestTierScope)>,
    last_generation: u64,
    slabs: SlabPartitions,
    installed: Option<Arc<Cut>>,
    wants_proxy: bool,
}

impl UpperCut {
    pub(super) fn retains(&self, node: HlodNode) -> bool {
        self.installed
            .as_ref()
            .is_some_and(|cut| cut.node == node && cut.applied.load(Ordering::Acquire))
    }
}

struct Cut {
    camera: Entity,
    scope: ForestTierScope,
    node: HlodNode,
    source: SourceUnion,
    source_entities: Box<[Entity]>,
    aliases: Box<[Arc<Model>]>,
    packet: StaticMeshPrimaryPacket,
    applied: AtomicBool,
}

impl Cut {
    fn matches_models(&self, models: &NodeModels) -> bool {
        self.aliases.len() == models.bindings.len()
            && self
                .aliases
                .iter()
                .zip(models.bindings.values())
                .all(|(prior, now)| Arc::ptr_eq(prior, now))
    }

    fn withdraw(&self, commands: &mut Commands) {
        self.packet.withdraw_steady();
        if let Ok(mut camera) = commands.get_entity(self.camera) {
            camera.remove::<(
                StaticMeshPrimaryPacket,
                CpuVisibilitySelection,
                CpuVisibilitySelectionStats,
            )>();
        }
        for &source in &self.source_entities {
            if let Ok(mut entity) = commands.get_entity(source) {
                entity.remove::<ManagedVisibilityCandidate>();
            }
        }
        for model in &self.aliases {
            if let Ok(mut entity) = commands.get_entity(model.representative) {
                entity.insert(Visibility::Hidden);
            }
        }
    }

    fn install(&self, commands: &mut Commands) {
        for &source in &self.source_entities {
            commands.entity(source).insert(ManagedVisibilityCandidate);
        }
        for model in &self.aliases {
            commands
                .entity(model.representative)
                .insert(Visibility::Visible);
        }
        commands.entity(self.camera).insert((
            self.packet.clone(),
            self.packet.overlap_selection(),
            CpuVisibilitySelectionStats::default(),
        ));
    }
}

pub(super) fn install(app: &mut App) {
    let control = std::env::var("MUNDUS_FOREST_UPPER_CONTROL").as_deref() == Ok("1");
    app.insert_resource(UpperCut {
        control,
        ..Default::default()
    })
    .add_systems(
        PostUpdate,
        update
            .after(models::stage)
            .before(VisibilitySystems::VisibilityPropagate),
    );
    app.sub_app_mut(RenderApp)
        .init_resource::<RenderCut>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            (
                publish
                    .after(models::observe_models)
                    .after(bevy::pbr::deferred::prepare_deferred_lighting_pipelines)
                    .in_set(RenderSystems::PrepareBindGroups),
                observe
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
}

fn update(
    layouts: Res<UpperLayouts>,
    models: Res<UpperModels>,
    mut owner: ResMut<UpperCut>,
    startup: Option<Res<ForestTierStartup>>,
    mut stream: ResMut<Stream>,
    mut commands: Commands,
) {
    let scope = layouts
        .0
        .as_ref()
        .map(|current| (current.eye, current.scope));
    if owner.scope != scope {
        withdraw(&mut owner, &mut commands);
        owner.slabs = SlabPartitions::default();
        owner.scope = scope;
    }
    let (Some(current), Some(startup)) = (&layouts.0, startup) else {
        return;
    };
    let candidates = || {
        current.layouts.values().filter_map(|entry| {
            let (layout, projected) = entry.as_ref()?;
            let projection = projected.as_ref()?;
            projection
                .visibility?
                .all_inside
                .then_some((layout, projection))
        })
    };
    // An applied node keeps its residency through the authored exit band.
    // A foreign scope, lost member, or grazing view restores ordinary stock.
    let previous = owner.installed.as_ref().and_then(|cut| {
        let (layout, projected) = candidates().find(|(layout, _)| layout.node == cut.node)?;
        let models = models.nodes.get(&cut.node)?;
        (cut.source.current(&stream, current.scope.request) && cut.matches_models(models))
            .then_some((layout, projected, cut.applied.load(Ordering::Acquire)))
    });
    if owner.installed.is_some()
        && previous.is_none_or(|(_, projected, applied)| !applied && !projected.enter)
    {
        withdraw(&mut owner, &mut commands);
    }
    owner.wants_proxy = previous
        .is_some_and(|(_, projected, applied)| projected.enter || (applied && projected.stay));
    let applied = previous
        .filter(|(_, _, applied)| *applied)
        .map(|(layout, _, _)| layout.node);
    let Some((target, _)) = candidates()
        .filter(|(layout, projected)| {
            projected.enter || (applied == Some(layout.node) && projected.stay)
        })
        .max_by_key(|(layout, _)| (layout.node.level().width_meters(), layout.node))
    else {
        if owner.installed.is_none() {
            owner.slabs = SlabPartitions::default();
        }
        return;
    };
    if owner
        .installed
        .as_ref()
        .is_some_and(|cut| cut.node == target.node)
    {
        return;
    }
    let current_layout = previous.map(|(layout, _, _)| layout);
    owner
        .slabs
        .retain(target, current_layout, &stream, current.scope.request);
    let completed = startup
        .with_current_tiers(&stream, |input| {
            if input
                .spatial
                .is_none_or(|spatial| spatial.scope() != current.scope)
            {
                return None;
            }
            owner.slabs.advance(target, &input, &stream)
        })
        .flatten();
    if let Some(completed) = completed {
        owner.slabs.publish(completed, &mut stream);
    }
    let Some(models) = models.nodes.get(&target.node) else {
        return;
    };
    if !models.ready.load(Ordering::Acquire) {
        return;
    }
    let Some(source) = owner.slabs.whole(target) else {
        return;
    };
    if owner
        .installed
        .as_ref()
        .is_some_and(|cut| cut.applied.load(Ordering::Acquire))
    {
        // Different footprints cannot share one primary packet. Restore the
        // outgoing footprint's complete stock cut before admitting this one.
        owner.wants_proxy = false;
        return;
    }
    let Some(members) = source.draws(&stream, current.scope.request) else {
        return;
    };
    let Some(generation) = owner
        .last_generation
        .checked_add(1)
        .and_then(NonZeroU64::new)
    else {
        return;
    };
    let aliases: Box<[Arc<Model>]> = models.bindings.values().cloned().collect();
    let Some(packet) = StaticMeshPrimaryPacket::with_tier_aliases(
        generation,
        members.iter().map(|draw| draw.entity.into()),
        std::iter::empty(),
        aliases.iter().map(|model| model.representative.into()),
    ) else {
        return;
    };
    let next = Cut {
        camera: current.eye,
        scope: current.scope,
        node: target.node,
        source,
        source_entities: members.into_iter().map(|draw| draw.entity).collect(),
        aliases,
        packet,
        applied: AtomicBool::new(false),
    };
    let replaced_scope = owner.installed.as_ref().map(|cut| cut.node);
    withdraw(&mut owner, &mut commands);
    next.install(&mut commands);
    info!(node = ?next.node, ?replaced_scope, request = ?next.scope.request, source_draws = next.source.draws,
        source_rows = next.source.rows, source_metadata_bytes = next.source.bytes,
        coalesced_bindings = next.aliases.len(), "forest upper complete source union");
    owner.last_generation = generation.get();
    owner.installed = Some(Arc::new(next));
    owner.wants_proxy = true;
}

fn withdraw(owner: &mut UpperCut, commands: &mut Commands) {
    if let Some(previous) = owner.installed.take() {
        previous.withdraw(commands);
    }
    owner.wants_proxy = false;
}

#[derive(Resource, Default)]
struct RenderCut {
    last: Option<Arc<Cut>>,
    target: Option<(Entity, CpuVisibilitySelectionStats)>,
    app_frame: u32,
    control: bool,
    eye_position: [f32; 3],
    wants_proxy: bool,
    source: Vec<ForestSourceDraw>,
    source_ready: Option<(usize, usize)>,
    selected_proxy: bool,
}

fn extract(
    mut frame: ResMut<RenderCut>,
    owner: Extract<Res<UpperCut>>,
    stream: Extract<Res<Stream>>,
    cameras: Extract<
        Query<
            (
                &RenderEntity,
                &CpuVisibilitySelectionStats,
                &GlobalTransform,
            ),
            With<MainEye>,
        >,
    >,
    app_frame: Extract<Res<FrameCount>>,
    queue: Res<RenderQueue>,
) {
    frame.target = None;
    frame.source.clear();
    frame.source_ready = None;
    frame.selected_proxy = false;
    frame.app_frame = app_frame.0;
    frame.control = owner.control;
    frame.wants_proxy = owner.wants_proxy;
    let same = match (&frame.last, &owner.installed) {
        (Some(old), Some(current)) => Arc::ptr_eq(old, current),
        (None, None) => true,
        _ => false,
    };
    if !same {
        let outgoing = std::mem::replace(&mut frame.last, owner.installed.clone());
        if let Some(outgoing) = outgoing {
            queue.on_submitted_work_done(move || drop(outgoing));
        }
    }
    let Some(cut) = owner.installed.as_ref() else {
        return;
    };
    let Ok((eye, visits, transform)) = cameras.get(cut.camera) else {
        return;
    };
    if !cut.source.current(&stream, cut.scope.request) {
        cut.applied.store(false, Ordering::Release);
        return;
    }
    if !owner.wants_proxy && cut.applied.load(Ordering::Acquire) {
        let Some(source) = cut.source.draws(&stream, cut.scope.request) else {
            return;
        };
        frame.source = source;
    }
    frame.target = Some((eye.id(), *visits));
    frame.eye_position = transform.translation().to_array();
}

fn publish(
    mut frame: ResMut<RenderCut>,
    models: Res<ExtractedModels>,
    mut rows: ResMut<StaticMeshInstanceBuffers>,
    phases: StaticMeshPacketPhases,
    view: DeferredReadiness,
    pipeline: Res<PipelineCache>,
) {
    let (Some((eye, _)), Some(cut)) = (frame.target, frame.last.as_ref()) else {
        return;
    };
    let previous = cut.applied.load(Ordering::Acquire);
    let source_ready = if !frame.wants_proxy && previous {
        phases.source_ready(
            eye,
            &cut.packet,
            &rows,
            frame
                .source
                .iter()
                .map(|draw| (draw.entity.into(), draw.mesh, draw.material, draw.instances)),
        )
    } else {
        None
    };
    let selected = !frame.control
        && (frame.wants_proxy || (previous && source_ready.is_none()))
        && view.geometry_view_ready(eye, cut.camera)
        && view.view_ready(cut.camera, &pipeline) == Ok(true)
        && models.ready_for(eye, cut.node, &cut.aliases)
        && rows.commit_primary_ranges(eye, &cut.packet, StaticMeshRangeFrontier::Parent, &phases);
    frame.source_ready = source_ready;
    frame.selected_proxy = selected;
}

fn observe(frame: Res<RenderCut>, rows: Res<StaticMeshInstanceBuffers>) {
    let (Some((eye, visits)), Some(cut)) = (frame.target, frame.last.as_ref()) else {
        return;
    };
    let source = rows.primary_source_receipt(eye, &cut.packet);
    let receipt = frame
        .selected_proxy
        .then(|| alias_receipt(cut, eye, &rows))
        .flatten();
    let complete = receipt.is_some() && source.is_some_and(|source| source.draws == [0; 6]);
    let previous = cut.applied.swap(complete, Ordering::AcqRel);
    let recorded = source.as_ref().is_some_and(|source| source.draws != [0; 6]);
    if complete || previous || frame.selected_proxy || recorded {
        info!(
            node = ?cut.node, scope = ?cut.scope, eye = ?eye, app_frame = frame.app_frame,
            main_camera_bits = cut.camera.to_bits(), render_eye_bits = eye.to_bits(),
            control = frame.control, eye_position = ?frame.eye_position,
            ?previous, wants_proxy = frame.wants_proxy, selected_proxy = frame.selected_proxy,
            applied_proxy = complete,
            ?visits, source_ready = ?frame.source_ready, ?source, ?receipt,
            "forest upper primary physical frame"
        );
    }
}

#[derive(Debug, Default)]
struct UpperReceipt {
    buffers: BTreeSet<BufferId>,
    draws: [u32; 6],
    instances: [u64; 6],
    indices: [u64; 6],
    model_writes: u64,
    model_bytes_written: u64,
}

fn alias_receipt(
    cut: &Cut,
    eye: Entity,
    models: &StaticMeshInstanceBuffers,
) -> Option<UpperReceipt> {
    let mut out = UpperReceipt::default();
    for model in &cut.aliases {
        let receipt = models.partition_receipt(model.representative.into(), eye)?;
        let phase = receipt.draws.iter().position(|&draws| draws != 0)?;
        let count = u64::from(model.indices_per_instance) * u64::from(model.rows);
        if phase != model.deferred_phase()
            || receipt.draws.iter().sum::<u32>() != 1
            || receipt.masks[phase] != 16
            || receipt.index_references[phase] != count
            || !out.buffers.insert(receipt.model_buffer)
        {
            return None;
        }
        out.draws[phase] += 1;
        out.instances[phase] += u64::from(model.rows);
        out.indices[phase] += count;
        out.model_writes += receipt.model_writes;
        out.model_bytes_written += receipt.model_bytes_written;
    }
    Some(out)
}
