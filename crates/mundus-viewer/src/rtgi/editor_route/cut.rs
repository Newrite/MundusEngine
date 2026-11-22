//! Per-render-frame proof of the main camera's active volume while a cut is recovering.
use super::super::{Dispatch, Published};
use crate::render::viewport_depth::HdrPhases;
use bevy::{
    core_pipeline::schedule::camera_driver,
    diagnostic::FrameCount,
    light::IrradianceVolume,
    pbr::RenderViewLightProbes,
    prelude::*,
    render::{
        RenderApp,
        extract_resource::{ExtractResource, ExtractResourcePlugin},
        render_asset::RenderAssets,
        renderer::RenderGraph,
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, RetainedViewEntity},
    },
};

#[derive(Resource, Default, Clone, ExtractResource)]
#[extract_app(RenderApp)]
pub(super) struct Window(Option<Change>);

#[derive(Clone)]
struct Change {
    stage: &'static str,
    space: String,
    previous: u64,
    eye: Entity,
    pose: mundus_world::Pose,
    crossing: u32,
}

impl Window {
    pub fn start(
        &mut self,
        stage: &'static str,
        previous: u64,
        eye: Entity,
        pilot: &crate::Pilot,
        clock: &HdrPhases,
    ) {
        info!(
            "ray_editor change stage={stage} previous={previous} space={} crossing={} issued_us={}",
            pilot.space,
            pilot.crossings,
            clock.elapsed_us()
        );
        self.0 = Some(Change {
            stage,
            space: pilot.space.clone(),
            previous,
            eye,
            pose: pilot.pose,
            crossing: pilot.crossings,
        });
    }
}

pub(super) fn install(app: &mut App) {
    app.init_resource::<Window>()
        .add_plugins(ExtractResourcePlugin::<Window>::default());
    app.sub_app_mut(RenderApp)
        .add_systems(RenderGraph, audit.after(camera_driver));
}

fn audit(
    window: Res<Window>,
    clock: Res<HdrPhases>,
    frame: Res<FrameCount>,
    published: Res<Published>,
    writing: Res<Dispatch>,
    images: Res<RenderAssets<GpuImage>>,
    views: Query<(
        &ExtractedView,
        Option<&RenderViewLightProbes<IrradianceVolume>>,
    )>,
) {
    let Some(change) = &window.0 else { return };
    let Some((view, probes)) = views.iter().find(|(v, _)| {
        v.retained_view_entity == RetainedViewEntity::new(change.eye.into(), None, 0)
    }) else {
        return;
    };
    let matches_pose = view
        .world_from_view
        .translation()
        .distance(Vec3::from_array(change.pose.translation))
        < 1e-4
        && view
            .world_from_view
            .rotation()
            .dot(Quat::from_array(change.pose.rotation))
            .abs()
            > 0.99999;
    let owner = published.volume.as_ref().filter(|v| {
        v.owner.space == change.space
            && v.owner.crossing == change.crossing
            && v.generation > change.previous
            && published.diagnostic_volume(change.eye).is_some()
    });
    let mut active = 0;
    let mut compatible = 0;
    let mut writing_bound = false;
    if let Some(probes) = probes {
        for &entity in probes.main_entity_to_render_light_probe_index.keys() {
            for &atlas in &probes.binding_index_to_textures {
                if probes.active_coverage_probe(entity, atlas).is_none() {
                    continue;
                }
                active += 1;
                let image = images.get(atlas);
                if owner.is_some_and(|v| {
                    MainEntity::from(v.probe) == entity
                        && v.atlas == atlas
                        && v.physical.matches(image)
                }) {
                    compatible += 1
                }
                if writing.0.as_ref().is_some_and(|job| {
                    job.atlas.id() == atlas
                        || job
                            .physical
                            .get()
                            .is_some_and(|p| image.is_some_and(|i| i.texture.id() == p.texture))
                }) {
                    writing_bound = true
                }
            }
        }
    }
    info!(
        "ray_editor binding stage={} frame={} target_pose={matches_pose} previous={} active={active} compatible={compatible} writing_bound={writing_bound} write_generation={:?} published={:?} observed_us={}",
        change.stage,
        frame.0,
        change.previous,
        writing.0.as_ref().map(|j| j.id),
        owner.map(|v| v.generation),
        clock.elapsed_us()
    );
}
