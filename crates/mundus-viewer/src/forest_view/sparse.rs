//! Admission of each color view's Update cut and ordinary fallback.

use super::*;
use crate::stream::forest_projection::{
    ForestProjectionCache, ForestProjectionCompletion, ForestProjectionPass, ForestStandbyGrant,
    ForestViewCut,
};
use crate::{render::water, stream::PlacementDemand};
use bevy::{
    camera::Hdr,
    core_pipeline::prepass::DepthPrepass,
    pbr::{PlanarWaterCapture, PlanarWaterReceiver},
};

pub(super) fn install(app: &mut App, main: bool, reflected: bool) {
    app.init_resource::<ForestProjectionCache>().add_systems(
        Update,
        restore_if_revoked
            .after(crate::texture::update)
            .before(crate::geometry::update),
    );
    if main {
        app.add_systems(
            Update,
            select_main
                .after(crate::render::update_views)
                .before(crate::stream::update_placement_demand),
        );
    }
    if reflected {
        app.add_systems(
            Update,
            select_reflected
                .after(water::PreparePlanarDemand)
                .before(crate::stream::update_placement_demand),
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the exact live packet and standby asset owners"
)]
fn select_main(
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
    let pass = ForestProjectionPass::Main;
    cache.clear_current(pass);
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
                let coverage = match wanted {
                    Coverage::Parent => ForestSourceCoverage::Parent,
                    Coverage::Children => ForestSourceCoverage::Children([true; 4]),
                    Coverage::Source => return None,
                };
                let cut = ForestViewCut {
                    source_eye: eye,
                    room: node.root,
                    space: input.space,
                    packet: input.packet,
                    coverage,
                    renderer_frontier: wanted.frontier()?,
                };
                // Texture floors belong to the wanted authored cut. Material or
                // visibility recovery can temporarily restore stock projection
                // without turning this same cut's shared tail demand off.
                cache.retain_texture_scope(pass, &cut, proof, &stream)?;
                let Some((completed_frame, completed)) = installed.packet.completed_frontier()
                else {
                    return Some(());
                };
                let age = frame.0.wrapping_sub(completed_frame);
                if age == 0
                    || age >= (1_u32 << 31)
                    || wanted != previous
                    || cut.renderer_frontier != completed
                {
                    return Some(());
                }
                let Some(aliases) = installed
                    .slot(wanted)
                    .and_then(|slot| installed.tiers()[slot])
                else {
                    return Some(());
                };
                if aliases.bindings.len() != node.packet.buckets().len()
                    || !aliases.bindings.iter().zip(node.packet.buckets()).all(
                        |(binding, bucket)| {
                            binding
                                .image(bucket, &geometry, &textures, &materials)
                                .is_some()
                        },
                    )
                {
                    return Some(());
                }
                let _ = cache.select(
                    pass,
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
                    ForestProjectionCompletion::Renderer(installed.packet.clone(), completed),
                );
                Some(())
            })
            .flatten()
    })();
    if eligible.is_none() {
        cache.withdraw(pass);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the exact reflected view and source owners"
)]
fn select_reflected(
    mut cache: ResMut<ForestProjectionCache>,
    owner: Res<ForestView>,
    startup: Res<ForestStartup>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    frame: Res<FrameCount>,
    mirror: Option<Res<water::Mirror>>,
    terrain: Res<crate::terrain::TerrainStream>,
    eyes: Query<
        (
            &Camera,
            &GlobalTransform,
            &PlanarWaterCapture,
            &RenderTarget,
        ),
        (
            With<Hdr>,
            With<DeferredPrepass>,
            With<DepthPrepass>,
            With<NoIndirectDrawing>,
        ),
    >,
    receivers: Query<(&Camera, &PlanarWaterReceiver, &RenderTarget), (With<MainEye>, With<Hdr>)>,
    index: Res<SceneIndex>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
    mut trace: Local<ReflectedGateTrace>,
) {
    let pass = ForestProjectionPass::Reflected;
    cache.clear_current(pass);
    let mut keep_scope = false;
    let result = (|| -> Result<u32, &'static str> {
        let capture = mirror
            .ok_or("ordinary mirror resource unavailable")?
            .forest_capture_for_demand(&stream, &terrain, &pilot)?;
        let camera = eyes
            .get(capture.link.mirror)
            .map_err(|_| "mirror camera unavailable")?;
        let receiver = receivers
            .get(capture.link.eye)
            .map_err(|_| "mirror receiver unavailable")?;
        let node = owner.node.as_ref().ok_or("forest node unavailable")?;
        let Partition::Ready { proof, .. } = &node.source else {
            return Err("ordinary forest source partition unready");
        };
        startup
            .with_current_main_packet(&stream, |input| {
                if input.space != pilot.space || !Arc::ptr_eq(input.packet, &node.packet) {
                    return Err("current forest packet or room changed");
                }
                let (cut, submission) = node.reflection.sparse_cut(
                    node,
                    capture,
                    frame.0,
                    input.space,
                    camera,
                    receiver,
                )?;
                cache
                    .retain_texture_scope(pass, &cut, proof, &stream)
                    .ok_or("current forest source coverage unavailable")?;
                keep_scope = true;
                let witness = submission?;
                let submitted_frame = witness.frame();
                if !node.reflection.tier_is_ready(
                    cut.renderer_frontier,
                    &node.packet,
                    &geometry,
                    &textures,
                    &materials,
                ) {
                    return Err("current reflected tier assets unready");
                }
                cache
                    .select(
                        pass,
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
                        ForestProjectionCompletion::Reflected(witness),
                    )
                    .ok_or("exact source standby unavailable")?;
                Ok(submitted_frame)
            })
            .ok_or("current authored forest packet unavailable")?
    })();
    if !keep_scope {
        cache.withdraw(pass);
    }
    if owner.trace_frames {
        trace.record(frame.0, result);
    }
}

#[derive(Default)]
struct ReflectedGateTrace {
    status: Option<&'static str>,
    emitted: u8,
}

impl ReflectedGateTrace {
    fn record(&mut self, update_frame: u32, result: Result<u32, &'static str>) {
        let status = result.err().unwrap_or("admitted");
        if self.status != Some(status) && self.emitted < 32 {
            self.status = Some(status);
            self.emitted += 1;
            let proof_frame = result.ok();
            info!(
                update_frame,
                status,
                ?proof_frame,
                "forest reflected Update admission"
            );
        }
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
    let revoked = ForestProjectionPass::ALL.map(|pass| {
        let rejected = cache
            .current(pass)
            .is_some_and(|cut| !cut.backing_is_current(&stream, &geometry, &textures, &materials));
        if rejected {
            cache.revoke_current(pass);
        }
        rejected
    });
    if revoked.contains(&true) {
        demand.restore_forest_sources(&stream, revoked);
    }
}
