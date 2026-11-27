//! Native opt-in witness for current visual cuts across editor pose history.

use bevy::{diagnostic::FrameCount, prelude::*};
use mundus_world::{
    Pose,
    hlod::{HlodLevel, HlodNode, HlodRequest},
};
use serde::Deserialize;

use super::ForestRuntime;
use crate::{SceneIndex, editor::Editor, render::MainEye, stream::Stream};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    space: String,
    placement: String,
    translation: [f32; 3],
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Baseline,
    Moved,
    Undone,
    Redone,
}

struct Receipt {
    product: [u8; 32],
    pose: Pose,
    request: HlodRequest,
}

#[derive(Resource)]
struct Proof {
    fixture: Fixture,
    phase: Phase,
    initial: Option<Receipt>,
    moved: Option<Receipt>,
    prior_sequence: Option<u64>,
}

pub(super) fn install(app: &mut App) {
    let Some(path) = std::env::var_os("MUNDUS_VISUAL_FOREST_EDITOR_FIXTURE") else {
        return;
    };
    let fixture = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            serde_json::from_slice::<Fixture>(&bytes).map_err(|error| error.to_string())
        });
    let fixture = match fixture {
        Ok(fixture) => fixture,
        Err(error) => {
            error!(%error, "invalid visual forest editor fixture");
            return;
        }
    };
    app.insert_resource(Proof {
        fixture,
        phase: Phase::Baseline,
        initial: None,
        moved: None,
        prior_sequence: None,
    })
    .add_systems(Update, advance.after(crate::editor::poll_hlod));
}

fn advance(
    mut proof: ResMut<Proof>,
    runtime: Res<ForestRuntime>,
    editor: Option<ResMut<Editor>>,
    mut index: ResMut<SceneIndex>,
    mut stream: ResMut<Stream>,
    frame: Res<FrameCount>,
    eye: Single<Entity, With<MainEye>>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(mut editor) = editor else { return };
    let Some(source) = editor.current_canopy() else {
        return;
    };
    let request = source.request;
    if proof
        .prior_sequence
        .is_some_and(|prior| request.sequence <= prior)
    {
        return;
    }
    let fixtures = &proof.fixture;
    let Some(placement) = editor
        .world
        .scene(&fixtures.space)
        .and_then(|scene| scene.placements.iter().find(|p| p.id == fixtures.placement))
    else {
        return;
    };
    let pose = placement.pose;
    let [x, _, z] = pose.translation;
    let active = runtime.active_cuts().find_map(|cut| {
        let applied = cut.completed_frame()?;
        let scope = cut.cut().scope();
        if scope.eye != *eye
            || scope.tier.request != request
            || frame.0.wrapping_sub(applied) > 8
            || !cut.cut().current(&stream)
        {
            return None;
        }
        cut.cut().models().iter().find_map(|model| {
            let product = model.regional_product()?;
            let node = HlodNode::from_world_xz(model.node.level(), [x, z]).ok()?;
            if model.node != node || !product.current() {
                return None;
            }
            let covered = editor
                .with_current_visual_forest(scope.tier.room, |_, tiers, _| {
                    let Some(plan) = tiers.plans.get(&node) else {
                        return false;
                    };
                    product
                        .draws
                        .iter()
                        .filter_map(|&ordinal| plan.draws().get(ordinal))
                        .flat_map(|draw| &draw.runs)
                        .any(|run| {
                            let Some(slab) = plan
                                .slabs()
                                .get(usize::from(run.slab))
                                .and_then(|slab| HlodNode::new(HlodLevel::Cell256, slab.cell).ok())
                                .and_then(|node| tiers.slabs.get(&node))
                            else {
                                return false;
                            };
                            let packet = slab.packet();
                            (run.rows.start as usize..run.rows.end as usize).any(|row| {
                                let actual = packet.poses()[row];
                                packet.members()[row].id == fixtures.placement
                                    && actual.translation == pose.translation
                                    && actual.rotation == pose.rotation
                            })
                        })
                })
                .unwrap_or(false);
            covered.then_some((node, product, applied, cut.packet().generation()))
        })
    });
    let Some((node, product, applied, generation)) = active else {
        return;
    };
    let id = product.identity;
    let same = |prior: &Receipt| {
        prior.product == id
            && prior.pose.translation == pose.translation
            && prior.pose.rotation == pose.rotation
            && prior.request.source_generation < request.source_generation
    };
    let valid = match proof.phase {
        Phase::Baseline => pose.translation != proof.fixture.translation,
        Phase::Moved => proof.initial.as_ref().is_some_and(|initial| {
            initial.product != id
                && pose.translation == proof.fixture.translation
                && pose.rotation == initial.pose.rotation
                && initial.request.source_generation < request.source_generation
        }),
        Phase::Undone => proof.initial.as_ref().is_some_and(same),
        Phase::Redone => proof.moved.as_ref().is_some_and(same),
    };
    if !valid {
        error!(phase = ?proof.phase, ?pose, ?request, "visual forest editor receipt differs from pose history");
        exit.write(AppExit::error());
        return;
    }
    info!(
        phase = ?proof.phase, frame = frame.0, applied, ?request, ?generation, ?node,
        product = %blake3::Hash::from_bytes(id).to_hex(), source_rows = product.source_rows,
        indices = %product.index_count, pose = ?pose.translation, "visual forest editor proof",
    );
    proof.prior_sequence = Some(request.sequence);
    let receipt = Receipt {
        product: id,
        pose,
        request,
    };
    let changed = match proof.phase {
        Phase::Baseline => {
            proof.initial = Some(receipt);
            let next = Pose {
                translation: proof.fixture.translation,
                ..pose
            };
            let change = editor.world.set_placement_pose(
                &proof.fixture.space,
                &proof.fixture.placement,
                next,
            );
            editor.feedback(change, &mut index, &mut stream)
        }
        Phase::Moved => {
            proof.moved = Some(receipt);
            editor.undo(&mut index, &mut stream)
        }
        Phase::Undone => editor.redo(&mut index, &mut stream),
        Phase::Redone => {
            exit.write(AppExit::Success);
            return;
        }
    };
    if !changed {
        error!(phase = ?proof.phase, "visual forest editor command did not change the placement");
        exit.write(AppExit::error());
        return;
    }
    proof.phase = match proof.phase {
        Phase::Baseline => Phase::Moved,
        Phase::Moved => Phase::Undone,
        Phase::Undone => Phase::Redone,
        Phase::Redone => unreachable!(),
    };
}
