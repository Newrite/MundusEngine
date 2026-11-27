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
    node: HlodNode,
    product: [u8; 32],
    pose: Pose,
}

#[derive(Resource)]
struct Proof {
    fixture: Fixture,
    phase: Phase,
    initial: Option<Receipt>,
    moved: Option<Receipt>,
    prior_request: Option<HlodRequest>,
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
        prior_request: None,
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
    let fixtures = &proof.fixture;
    let Some(scene) = editor.world.scene(&fixtures.space) else {
        return;
    };
    let Some(placement) = scene.placements.iter().find(|p| p.id == fixtures.placement) else {
        error!(phase = ?proof.phase, placement = %fixtures.placement, "visual forest editor placement is missing");
        exit.write(AppExit::error());
        return;
    };
    let pose = placement.pose;
    let scene_generation = editor.world.scene_revision(&fixtures.space);
    let prior = match proof.phase {
        Phase::Baseline => None,
        Phase::Moved | Phase::Undone => proof.initial.as_ref(),
        Phase::Redone => proof.moved.as_ref(),
    };
    let valid_history = match proof.phase {
        Phase::Baseline => pose.translation != fixtures.translation,
        _ => prior.is_some_and(|prior| {
            let mut expected = prior.pose;
            if matches!(proof.phase, Phase::Moved) {
                expected.translation = fixtures.translation;
            }
            pose == expected
        }),
    };
    if !valid_history
        || proof
            .prior_request
            .is_some_and(|prior| scene_generation <= prior.source_generation)
    {
        error!(phase = ?proof.phase, ?pose, scene_generation, "visual forest editor state differs from pose history");
        exit.write(AppExit::error());
        return;
    }

    let Some(source) = editor.current_canopy() else {
        return;
    };
    let request = source.request;
    if proof
        .prior_request
        .is_some_and(|prior| request.sequence <= prior.sequence)
    {
        return;
    }
    if request.source_generation != scene_generation {
        error!(phase = ?proof.phase, ?request, scene_generation, "visual forest editor request differs from current scene generation");
        exit.write(AppExit::error());
        return;
    }

    // A different ready tier can cover the correct pose while the previously
    // submitted product is being selected again.
    let expected_product = match proof.phase {
        Phase::Undone | Phase::Redone => prior,
        _ => None,
    };
    let record_preferred_product = matches!(proof.phase, Phase::Baseline | Phase::Moved);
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
            if model.node != node
                || !product.current()
                || (record_preferred_product && cut.cut().frontier().is_coarse_fallback(node))
                || expected_product.is_some_and(|prior| {
                    prior.node != model.node || prior.product != product.identity
                })
            {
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
                                packet.members()[row].id == fixtures.placement
                                    && packet.poses()[row] == pose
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
    if matches!(proof.phase, Phase::Moved) && prior.is_some_and(|prior| prior.product == id) {
        error!(phase = ?proof.phase, ?pose, ?request, "visual forest editor receipt reused the product at the old pose");
        exit.write(AppExit::error());
        return;
    }
    info!(
        phase = ?proof.phase, frame = frame.0, applied, ?request, ?generation, ?node,
        product = %blake3::Hash::from_bytes(id).to_hex(), source_rows = product.source_rows,
        indices = %product.index_count, pose = ?pose.translation, "visual forest editor proof",
    );
    proof.prior_request = Some(request);
    let receipt = Receipt {
        node,
        product: id,
        pose,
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
