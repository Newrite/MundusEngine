//! Scripted native proof through the ordinary editor commands and C3 receipts.

use bevy::diagnostic::FrameCount;
use mundus_world::hlod::HlodLevel;
use serde::Deserialize;

use crate::editor::Editor;

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    space: String,
    placement: String,
    translation: [f32; 3],
    control_cell: [i128; 2],
}

#[derive(Resource)]
struct Proof {
    fixture: Fixture,
    control: HlodNode,
    phase: Phase,
    baseline_product: Option<[u8; 32]>,
}

#[derive(Debug)]
enum Phase {
    Baseline,
    Moved { target: HlodNode },
    Undone { target: HlodNode },
    Redone { target: HlodNode },
}

pub(super) fn install(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let Some(path) = std::env::var_os("MUNDUS_CANOPY_EDITOR_FIXTURE") else {
        return Ok(());
    };
    let fixture: Fixture = serde_json::from_slice(&std::fs::read(path)?)?;
    let control = HlodNode::new(HlodLevel::Cell1024, fixture.control_cell)?;
    app.insert_resource(Proof {
        fixture,
        control,
        phase: Phase::Baseline,
        baseline_product: None,
    })
    .add_systems(Update, advance.after(crate::editor::poll_hlod));
    Ok(())
}

fn advance(
    mut proof: ResMut<Proof>,
    regions: Res<RegionalCanopies>,
    mut editor: ResMut<Editor>,
    mut index: ResMut<SceneIndex>,
    mut stream: ResMut<Stream>,
    frame: Res<FrameCount>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(source) = editor.current_canopy() else {
        return;
    };
    if source.catalogue_rebuilding {
        return;
    }
    let Some(catalogue) = regions.catalogue.as_ref().filter(|catalogue| {
        Arc::ptr_eq(source.pages, &catalogue.source)
            && catalogue.editor_revision == Some(source.catalogue_revision)
    }) else {
        return;
    };
    let Some(placement) = editor.world.scene(&proof.fixture.space).and_then(|scene| {
        scene
            .placements
            .iter()
            .find(|p| p.id == proof.fixture.placement)
    }) else {
        return;
    };
    let [x, _, z] = placement.pose.translation;
    let target = match proof.phase {
        Phase::Baseline => HlodNode::from_world_xz(HlodLevel::Cell1024, [x, z]).unwrap(),
        Phase::Moved { target } | Phase::Undone { target } | Phase::Redone { target } => target,
    };
    let issued = |node| {
        let slot = catalogue
            .products
            .regions()
            .iter()
            .position(|region| region.node() == node)?;
        let entry = regions.entries.get(&slot)?;
        let previous = entry.receipt.frame()?;
        (frame.0.wrapping_sub(previous) <= 8).then_some(previous)
    };
    let Some(control_frame) = issued(proof.control) else {
        return;
    };
    let target_frame = issued(target);
    let target_product = catalogue
        .products
        .regions()
        .iter()
        .find(|region| region.node() == target)
        .map(|region| region.fingerprint().digest);
    if matches!(proof.phase, Phase::Baseline | Phase::Undone { .. }) {
        if target_frame.is_none() {
            return;
        }
    } else {
        if target_product.is_some() && target_frame.is_none() {
            return;
        }
        if target_product.is_some() && target_product == proof.baseline_product {
            error!(?target, "edited canopy retained the baseline product");
            exit.write(AppExit::error());
            return;
        }
    }
    info!(
        phase = ?proof.phase, frame = frame.0, request = ?source.request, ?target_frame,
        control_frame, pose = ?placement.pose.translation, "canopy editor proof",
    );
    let changed = match proof.phase {
        Phase::Baseline => {
            let pose = mundus_world::Pose {
                translation: proof.fixture.translation,
                ..placement.pose
            };
            let change = editor.world.set_placement_pose(
                &proof.fixture.space,
                &proof.fixture.placement,
                pose,
            );
            editor.feedback(change, &mut index, &mut stream)
        }
        Phase::Moved { .. } => editor.undo(&mut index, &mut stream),
        Phase::Undone { .. } => editor.redo(&mut index, &mut stream),
        Phase::Redone { .. } => {
            exit.write(AppExit::Success);
            return;
        }
    };
    if !changed {
        error!("canopy editor proof command did not change the placement");
        exit.write(AppExit::error());
        return;
    }
    if matches!(proof.phase, Phase::Baseline) {
        proof.baseline_product = target_product;
    }
    proof.phase = match proof.phase {
        Phase::Baseline => Phase::Moved { target },
        Phase::Moved { .. } => Phase::Undone { target },
        Phase::Undone { .. } => Phase::Redone { target },
        Phase::Redone { .. } => unreachable!(),
    };
}
