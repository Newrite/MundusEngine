//! Per-render-frame proof of the main camera's active volume while a cut is recovering.
use super::super::{Dispatch, Published, atlas::Physical, authored};
use crate::render::viewport_depth::HdrPhases;
use crate::{
    Pilot,
    editor::Editor,
    stream::{PlacementIdentity, Stream},
};
use bevy::{
    core_pipeline::schedule::camera_driver,
    diagnostic::FrameCount,
    light::IrradianceVolume,
    pbr::RenderViewLightProbes,
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        render_asset::RenderAssets,
        renderer::RenderGraph,
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, RetainedViewEntity},
    },
};

#[derive(Resource, Default)]
pub(super) struct Window(Option<Change>);

#[derive(Clone)]
struct Change {
    stage: &'static str,
    issued_us: u128,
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
        app_frame: u32,
    ) {
        let issued_us = clock.elapsed_us();
        info!(
            "ray_editor change stage={stage} previous={previous} space={} crossing={} issued_us={} app_frame={app_frame}",
            pilot.space, pilot.crossings, issued_us
        );
        self.0 = Some(Change {
            stage,
            issued_us,
            space: pilot.space.clone(),
            previous,
            eye,
            pose: pilot.pose,
            crossing: pilot.crossings,
        });
    }
}

#[derive(Resource, Default)]
struct DrawFrame(Option<FrameOwner>);

struct FrameOwner {
    change: Change,
    extracted_us: u128,
    frame: u32,
    source_generation: u64,
    room_revision: u64,
    editor_revision: u64,
    authored_donor: Option<[f32; 3]>,
    raster_donor: Option<[f32; 3]>,
    owner: Option<(u64, Entity, AssetId<Image>, Physical)>,
}

pub(super) fn install(app: &mut App) {
    app.init_resource::<Window>();
    app.sub_app_mut(RenderApp)
        .init_resource::<DrawFrame>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(RenderGraph, audit.after(camera_driver));
}

// Extraction owns the main world here. The next app update can withdraw a
// generation while this frame is still rendering. Never consult its mutable
// rejection watermark when interpreting this already extracted geometry.
fn extract(
    window: Extract<Res<Window>>,
    frame: Extract<Res<FrameCount>>,
    clock: Res<HdrPhases>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    editor: Extract<Res<Editor>>,
    authored: Extract<Res<authored::State>>,
    published: Extract<Res<Published>>,
    placements: Extract<Query<(&PlacementIdentity, &GlobalTransform)>>,
    mut out: ResMut<DrawFrame>,
) {
    out.0 = window.0.as_ref().map(|change| {
        let space = change.space.as_str();
        let room_revision = stream.room_revision(space);
        let editor_revision = editor.world.scene_revision(space);
        let authored_pose = editor.world.scene(space).and_then(|s| {
            s.placements
                .iter()
                .find(|p| p.id == super::DONOR)
                .map(|p| p.pose)
        });
        let mut donors = placements
            .iter()
            .filter(|(id, _)| &*id.space == space && id.record.id == super::DONOR);
        let raster = donors.next().map(|(_, transform)| transform);
        let donor_current = donors.next().is_none()
            && authored_pose.zip(raster).is_some_and(|(pose, raster)| {
                raster
                    .translation()
                    .distance(Vec3::from_array(pose.translation))
                    < 1e-4
                    && raster.rotation().dot(Quat::from_array(pose.rotation)).abs() > 0.99999
            });
        let source_current = stream
            .authored_ray_scene(space)
            .zip(authored.ready.as_deref())
            .is_some_and(|((root, manifest), input)| {
                input.owns_editor_scene(root, editor_revision, manifest)
            });
        let owner = published
            .volume
            .as_ref()
            .filter(|v| {
                donor_current
                    && source_current
                    && pilot.space == change.space
                    && pilot.crossings == change.crossing
                    && v.owner.space == change.space
                    && v.owner.crossing == change.crossing
                    && v.owner.revision == room_revision
                    && v.owner.exterior_revision == authored.serial
                    && v.generation > change.previous
                    && published.diagnostic_volume(change.eye).is_some()
            })
            .map(|v| (v.generation, v.probe, v.atlas, v.physical));
        FrameOwner {
            change: change.clone(),
            extracted_us: clock.elapsed_us(),
            frame: frame.0,
            source_generation: authored.serial,
            room_revision,
            editor_revision,
            authored_donor: authored_pose.map(|p| p.translation),
            raster_donor: raster.map(|t| t.translation().to_array()),
            owner,
        }
    });
}

fn audit(
    extracted: Res<DrawFrame>,
    clock: Res<HdrPhases>,
    frame: Res<FrameCount>,
    writing: Res<Dispatch>,
    images: Res<RenderAssets<GpuImage>>,
    views: Query<(
        &ExtractedView,
        Option<&RenderViewLightProbes<IrradianceVolume>>,
    )>,
) {
    let Some(snapshot) = &extracted.0 else { return };
    let change = &snapshot.change;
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
    let mut active = 0;
    let mut compatible = 0;
    let mut writing_bound = false;
    let mut bound_probe = None;
    let mut bound_texture = None;
    if let Some(probes) = probes {
        for &entity in probes.main_entity_to_render_light_probe_index.keys() {
            for &atlas in &probes.binding_index_to_textures {
                if probes.active_coverage_probe(entity, atlas).is_none() {
                    continue;
                }
                active += 1;
                let image = images.get(atlas);
                bound_probe = Some(entity.id());
                bound_texture = image.map(|gpu| gpu.texture.id());
                if snapshot.owner.is_some_and(|(_, probe, asset, physical)| {
                    MainEntity::from(probe) == entity && asset == atlas && physical.matches(image)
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
        "ray_editor binding stage={} frame={} target_pose={matches_pose} previous={} active={active} compatible={compatible} writing_bound={writing_bound} write_generation={:?} published={:?} bound_probe={bound_probe:?} bound_texture={bound_texture:?} source_generation={} room_revision={} editor_revision={} authored_donor={:?} raster_donor={:?} extracted_frame={} issued_us={} extracted_us={} observed_us={}",
        change.stage,
        frame.0,
        change.previous,
        writing.0.as_ref().map(|j| j.id),
        snapshot.owner.map(|v| v.0),
        snapshot.source_generation,
        snapshot.room_revision,
        snapshot.editor_revision,
        snapshot.authored_donor,
        snapshot.raster_donor,
        snapshot.frame,
        change.issued_us,
        snapshot.extracted_us,
        clock.elapsed_us()
    );
}
