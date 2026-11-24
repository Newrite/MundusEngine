//! Admission of the primary Update cut and its ordinary fallback.

use super::*;
use crate::stream::PlacementDemand;
use crate::stream::forest_projection::{ForestMainCut, ForestProjectionCache, ForestStandbyGrant};

pub(super) fn install(app: &mut App) {
    app.init_resource::<ForestProjectionCache>().add_systems(
        Update,
        (
            select
                .after(crate::render::update_views)
                .before(crate::stream::update_placement_demand),
            restore_if_revoked
                .after(crate::texture::update)
                .before(crate::geometry::update),
        ),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "the exact live packet and standby asset owners"
)]
fn select(
    mut cache: ResMut<ForestProjectionCache>,
    owner: Res<ForestView>,
    startup: Res<ForestStartup>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    frame: Res<FrameCount>,
    eyes: Query<
        (Entity, &Camera, &RenderTarget, &Transform),
        (
            With<MainEye>,
            With<DeferredPrepass>,
            With<NoIndirectDrawing>,
        ),
    >,
    index: Res<SceneIndex>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
) {
    cache.current = None;
    let eligible = (|| {
        let node = owner.node.as_ref()?;
        let installed = node.installed.as_ref()?;
        let Partition::Ready { proof, .. } = &node.source else {
            return None;
        };
        let (eye, camera, target, position) = eyes.single().ok()?;
        if eye != node.eye
            || !camera.is_active
            || !matches!(target, RenderTarget::Window(WindowRef::Primary))
        {
            return None;
        }
        let previous = Coverage::load(&installed.applied);
        let (completed_frame, completed) = installed.packet.completed_frontier()?;
        let age = frame.0.wrapping_sub(completed_frame);
        if age == 0 || age >= (1_u32 << 31) {
            return None;
        }
        startup
            .with_current_main_packet(&stream, |input| {
                if input.space != pilot.space || !Arc::ptr_eq(input.packet, &node.packet) {
                    return None;
                }
                let wanted = node
                    .footprint
                    .demand(
                        position.translation.to_array(),
                        input.distance_bands,
                        input.request,
                        previous,
                    )?
                    .coverage;
                if wanted != previous || wanted.frontier()? != completed {
                    return None;
                }
                let aliases = installed.tiers()[installed.slot(wanted)?]?;
                if aliases.bindings.len() != node.packet.buckets().len()
                    || !aliases.bindings.iter().zip(node.packet.buckets()).all(
                        |(binding, bucket)| {
                            binding
                                .image(bucket, &geometry, &textures, &materials)
                                .is_some()
                        },
                    )
                {
                    return None;
                }
                let coverage = match wanted {
                    Coverage::Parent => ForestSourceCoverage::Parent,
                    Coverage::Children => ForestSourceCoverage::Children([true; 4]),
                    Coverage::Source => return None,
                };
                let cut = ForestMainCut {
                    eye,
                    room: node.root,
                    space: input.space,
                    packet: input.packet,
                    coverage,
                    renderer_packet: &installed.packet,
                    renderer_frontier: completed,
                };
                let _ = cache.select(
                    &cut,
                    proof,
                    &stream,
                    &geometry,
                    &textures,
                    &materials,
                    &index.2,
                    ForestStandbyGrant {
                        max_source_draws: input.max_rows,
                        max_retained_bytes: stream.static_mesh_batch_gpu_bytes,
                    },
                );
                Some(())
            })
            .flatten()
    })();
    if eligible.is_none() {
        cache.withdraw();
    }
}

fn restore_if_revoked(
    mut cache: ResMut<ForestProjectionCache>,
    mut demand: ResMut<PlacementDemand>,
    stream: Res<Stream>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
) {
    if cache
        .current
        .as_ref()
        .is_some_and(|cut| !cut.backing_is_current(&stream, &geometry, &textures, &materials))
    {
        cache.revoke_current();
        demand.restore_forest_source(&stream);
    }
}
