use super::Mirror;
use crate::{
    Pilot,
    geometry::{MeshStream, PlanarLodLeases},
    stream::{PlacementDemand, Stream},
    texture::TextureView,
};
use bevy::{
    pbr::{PlanarMeshLods, PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver},
    prelude::*,
    render::{Extract, ExtractSchedule, RenderApp},
};

pub(super) fn install(app: &mut App) {
    app.world_mut().resource_mut::<Stream>().planar_lods = true;
    app.world_mut().resource_mut::<MeshStream>().planar_sources = Some(default());
    app.add_systems(PostUpdate, revoke.after(bevy::asset::AssetEventSystems));
    app.sub_app_mut(RenderApp)
        .add_systems(ExtractSchedule, extract);
}

fn revoke(mut events: MessageReader<AssetEvent<Mesh>>, mut stream: ResMut<MeshStream>) {
    for event in events.read() {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = *event
            && let Some(sources) = &mut stream.planar_sources
        {
            sources.remove(&id);
        }
    }
}

#[derive(PartialEq)]
struct Snapshot {
    link: PlanarWaterLink,
    transform: Mat4,
    projection: Mat4,
    extent: UVec2,
    demand: u64,
    tiers: Vec<(usize, PlanarLodLeases)>,
}

fn extract(
    mirror: Extract<Res<Mirror>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    meshes: Extract<Res<MeshStream>>,
    demand: Extract<Res<PlacementDemand>>,
    cameras: Extract<Query<(&Camera, &GlobalTransform, &Projection, &PlanarWaterCapture)>>,
    receivers: Extract<Query<(&Camera, &PlanarWaterReceiver)>>,
    mut previous: Local<Option<Snapshot>>,
    mut choices: ResMut<PlanarMeshLods>,
) {
    let snapshot = (|| {
        let producer = mirror.producer.as_ref()?;
        let eye = producer.camera?;
        let (camera, transform, projection, capture) = cameras.get(eye).ok()?;
        let (receiver_camera, receiver) = receivers.get(capture.0.eye).ok()?;
        let Projection::Perspective(perspective) = projection else {
            return None;
        };
        if !camera.is_active
            || !receiver_camera.is_active
            || receiver.0 != capture.0
            || capture.0.mirror != eye
            || capture.0.mirror_target != producer.target.id()
            || camera.viewport.is_some()
            || camera.physical_viewport_size()? != producer.size
        {
            return None;
        }
        let view = TextureView::reflected(
            transform.compute_transform(),
            producer.size,
            perspective.fov,
            capture.0.plane_height,
        );
        Some((
            Snapshot {
                link: capture.0,
                transform: transform.to_matrix(),
                projection: camera.clip_from_view(),
                extent: producer.size,
                demand: demand.revision,
                tiers: meshes.planar_tier_signature(),
            },
            view.planar_culling_volume(camera.clip_from_view())?,
        ))
    })();
    let Some((snapshot, volume)) = snapshot else {
        if previous.take().is_some() {
            choices.clear();
        }
        return;
    };
    if previous.as_ref() == Some(&snapshot) {
        return;
    }
    let started = std::time::Instant::now();
    choices.begin(
        snapshot.link,
        snapshot.transform,
        snapshot.projection,
        snapshot.extent,
    );
    stream.planar_draw_lods(&pilot.space, &meshes, &volume, &mut choices);
    debug!(
        generation = snapshot.link.revision,
        candidates = choices.len(),
        cpu_us = started.elapsed().as_micros(),
        "reflected authored LOD choices rebuilt"
    );
    *previous = Some(snapshot);
}
