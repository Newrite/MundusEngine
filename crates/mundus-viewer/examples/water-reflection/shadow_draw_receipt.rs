//! One stock shadow submission, including a fixture-only tuple that deliberately skips.
use bevy::{
    app::SubApp,
    pbr::{Shadow, ShadowLayerDrawProbe, ShadowLayerDrawReceipt, ShadowOverlayView, ShadowView},
    prelude::*,
    render::{
        Render, RenderSystems,
        render_phase::{
            AddRenderCommand, BinnedRenderPhaseType, DrawFunctions, RenderCommand,
            RenderCommandResult, TrackedRenderPass, ViewBinnedRenderPhases,
        },
        sync_world::MainEntity,
    },
};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Requested {
        mirror: MainEntity,
        caster: MainEntity,
    },
    Waiting {
        target: ShadowOverlayView,
        ticket: Arc<OnceLock<ShadowLayerDrawReceipt>>,
    },
}

#[derive(Resource, Default, Clone)]
pub(super) struct Witness(Arc<Mutex<State>>);

impl Witness {
    pub(super) fn request(&self, mirror: Entity, caster: Entity) {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, State::Idle) {
            *state = State::Requested {
                mirror: mirror.into(),
                caster: caster.into(),
            };
        }
    }

    pub(super) fn verify(&self) -> bool {
        let state = self.0.lock().unwrap();
        let State::Waiting { target, ticket } = &*state else {
            return false;
        };
        let Some(receipt) = ticket.get() else {
            return false;
        };
        println!("mirror stock shadow receipt {receipt:?}");
        assert_eq!(&receipt.producer, target);
        assert!(receipt.phase_ok && receipt.raster_rect.is_some());
        assert!(receipt.items.issued_success > 0 && receipt.items.skipped > 0);
        assert!(receipt.items.success_without_draw > 0);
        assert_eq!(receipt.items.skipped_after_draw, 0);
        assert_eq!(
            receipt.items.untracked
                + receipt.items.unreported
                + receipt.items.failed
                + receipt.items.missing,
            0
        );
        assert!(receipt.commands.direct_draws > 0);
        assert_eq!(receipt.commands.direct_draws, receipt.commands.draws);
        assert_eq!(receipt.commands.raw_accesses, 0);
        true
    }
}

struct SkipControl;
impl RenderCommand<Shadow> for SkipControl {
    type Param = ();
    type ViewQuery = ();
    type ItemQuery = ();

    fn render<'w>(
        _: &Shadow,
        _: (),
        _: Option<()>,
        _: (),
        _: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        RenderCommandResult::Skip
    }
}

pub(super) fn install(render: &mut SubApp, witness: Witness) {
    render
        .insert_resource(witness)
        .add_render_command::<Shadow, SkipControl>()
        .add_render_command::<Shadow, ()>()
        .add_systems(
            Render,
            request
                .in_set(RenderSystems::Queue)
                .after(RenderSystems::QueueMeshes)
                .before(RenderSystems::QueueSweep),
        )
        .add_systems(Render, remove_control.in_set(RenderSystems::Cleanup));
}

#[derive(Resource)]
struct QueuedControl(ShadowOverlayView);

fn request(world: &mut World) {
    let witness = world.resource::<Witness>().clone();
    let mut state = witness.0.lock().unwrap();
    let State::Requested { mirror, caster } = *state else {
        return;
    };
    let mut views = world.query_filtered::<Entity, With<ShadowView>>();
    let phases = world.resource::<ViewBinnedRenderPhases<Shadow>>();
    let Some((target, mut key, bin)) = views
        .iter(world)
        .filter_map(|view| {
            let target = ShadowOverlayView::current(world, view)?;
            if target.retained.auxiliary_entity != Some(mirror) {
                return None;
            }
            let phase = phases.get(&target.retained)?;
            let caster_key = phase.queued_batch(caster)?;
            let (_, bin) = phase
                .batchable_meshes
                .keys()
                .chain(phase.unbatchable_meshes.keys())
                .find(|(key, _)| key == caster_key)?;
            Some((target, caster_key.clone(), bin.clone()))
        })
        .min_by_key(|(target, _, _)| target.retained.subview_index)
    else {
        return;
    };
    // A different real layer of the same stock texture cannot satisfy this producer identity.
    let other = views
        .iter(world)
        .find_map(|entity| {
            let sibling = ShadowOverlayView::current(world, entity)?;
            (sibling.retained.auxiliary_entity == target.retained.auxiliary_entity
                && sibling.retained.main_entity == target.retained.main_entity
                && sibling.stock_texture == target.stock_texture
                && sibling.layer != target.layer)
                .then(|| {
                    world
                        .get::<ShadowView>(entity)
                        .unwrap()
                        .depth_attachment
                        .clone()
                })
        })
        .expect("a second physical far cascade");
    let original = std::mem::replace(
        &mut world
            .get_mut::<ShadowView>(target.view)
            .unwrap()
            .depth_attachment,
        other,
    );
    assert!(ShadowOverlayView::current(world, target.view).is_none());
    world
        .get_mut::<ShadowView>(target.view)
        .unwrap()
        .depth_attachment = original;
    assert_eq!(
        ShadowOverlayView::current(world, target.view).as_ref(),
        Some(&target)
    );
    let (skip, noop) = {
        let commands = world.resource::<DrawFunctions<Shadow>>().read();
        (commands.id::<SkipControl>(), commands.id::<()>())
    };
    {
        let mut phases = world.resource_mut::<ViewBinnedRenderPhases<Shadow>>();
        let phase = phases.get_mut(&target.retained).unwrap();
        // Camera and light have no meshes in this fixture. Remove both controls after the pass.
        for (command, entity) in [(skip, mirror), (noop, target.retained.main_entity)] {
            assert!(phase.queued_batch(entity).is_none());
            key.draw_function = command;
            phase.add(
                key.clone(),
                bin.clone(),
                (target.view, entity),
                default(),
                BinnedRenderPhaseType::NonMesh,
            );
        }
    }
    let probe = ShadowLayerDrawProbe::new(target.clone());
    *state = State::Waiting {
        target: target.clone(),
        ticket: probe.receipt(),
    };
    world.insert_resource(QueuedControl(target));
    world.insert_resource(probe);
}

fn remove_control(world: &mut World) {
    let Some(QueuedControl(target)) = world.remove_resource::<QueuedControl>() else {
        return;
    };
    if let Some(phase) = world
        .resource_mut::<ViewBinnedRenderPhases<Shadow>>()
        .get_mut(&target.retained)
    {
        phase.remove(target.retained.auxiliary_entity.unwrap());
        phase.remove(target.retained.main_entity);
    }
    world.remove_resource::<ShadowLayerDrawProbe>();
}
