//! Lease one unchanged pose from the palette being uploaded to raster this frame.
mod raster;

use super::{Runtime, view::Published};
use crate::{Pilot, SceneIndex, geometry::MeshStream, render::MainEye, stream::Stream};
use bevy::{
    camera::visibility::RenderLayers,
    mesh::skinning::SkinnedMesh,
    pbr::{SkinUniforms, extract_skins},
    prelude::*,
    render::{Extract, ExtractSchedule, RenderApp},
};
use mundus_world::{BaseGeometry, Bounds, VertexInfluences};
use serde::Deserialize;
use std::{
    collections::HashSet,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, Resource)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub(super) space: String,
    pub(super) placement: String,
    pub(super) settle_ms: NonZeroU32,
    pub(super) max_triangles: NonZeroU32,
    pub(super) proof: Option<ProofSettings>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProofSettings {
    pub(super) held_seconds: f64,
    mode: ProofMode,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProofMode {
    Held,
    Motion,
    Envelope,
}

#[derive(Resource)]
pub(crate) struct Probe {
    mode: ProofMode,
    exact_generation: Option<u64>,
    pub(crate) ready: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Actor {
    root: Entity,
    ordinal: usize,
    revision: u64,
    draw: Entity,
    mesh: AssetId<Mesh>,
    material: AssetId<StandardMaterial>,
    slot: usize,
}

pub(super) struct PoseLease {
    pub(super) generation: u64,
    actor: Actor,
    palette: Arc<[Mat4]>,
}

impl PoseLease {
    pub(super) fn source(&self) -> (usize, usize) {
        (self.actor.ordinal, self.actor.slot)
    }

    pub(super) fn belongs_to(&self, root: Entity, revision: u64) -> bool {
        self.actor.root == root && self.actor.revision == revision
    }

    pub(super) fn positions(
        &self,
        vertices: impl Iterator<Item = ([f32; 3], VertexInfluences)>,
        bounds: Bounds,
    ) -> Option<Vec<[f32; 3]>> {
        vertices
            .map(|(position, influences)| {
                // Same weight order and affine convention as skinning.wesl. The
                // joint rows already include the placement in world coordinates.
                let [a, b, c, d] = influences.joints.map(usize::from);
                let [wa, wb, wc, wd] = influences.weights;
                let blend = *self.palette.get(a)? * wa
                    + *self.palette.get(b)? * wb
                    + *self.palette.get(c)? * wc
                    + *self.palette.get(d)? * wd;
                let point = (blend * Vec3::from_array(position).extend(1.)).truncate();
                let position = point.to_array();
                (point.is_finite() && bounds.contains(position)).then_some(position)
            })
            .collect()
    }
}

#[derive(Clone, Default, Resource)]
pub(super) struct Current(Arc<Mutex<Option<Arc<PoseLease>>>>);

impl Current {
    pub(super) fn lease(&self) -> Option<Arc<PoseLease>> {
        self.0.lock().ok()?.clone()
    }
}

struct Held {
    actor: Actor,
    palette: Vec<Mat4>,
    since: Instant,
}

#[derive(Default)]
struct Tracking {
    lookup: Option<((Entity, u64), Option<Actor>)>,
    held: Option<Held>,
    generation: u64,
    // A modified engine asset has lost its immutable catalog identity for the
    // remainder of that allocation. Retired IDs are removed by asset events.
    modified_meshes: HashSet<AssetId<Mesh>>,
    modified_materials: HashSet<AssetId<StandardMaterial>>,
}

fn revisions<A: Asset>(
    modified: &mut HashSet<AssetId<A>>,
    events: &mut MessageReader<AssetEvent<A>>,
) {
    for event in events.read() {
        match *event {
            AssetEvent::Modified { id } | AssetEvent::Removed { id } => {
                modified.insert(id);
            }
            AssetEvent::Unused { id } => {
                modified.remove(&id);
            }
            _ => {}
        }
    }
}

fn same_palette(a: &[Mat4], b: &[Mat4]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.to_cols_array().map(f32::to_bits) == b.to_cols_array().map(f32::to_bits)
        })
}

impl Tracking {
    fn update(
        &mut self,
        current: &mut Option<Arc<PoseLease>>,
        sample: Option<(Actor, &[Mat4])>,
        now: Instant,
        hold: Duration,
    ) {
        let Some((actor, palette)) = sample else {
            *current = None;
            self.held = None;
            return;
        };
        if let Some(stable) = self
            .held
            .as_ref()
            .filter(|old| old.actor == actor && same_palette(&old.palette, palette))
        {
            if current.is_none()
                && now.duration_since(stable.since) >= hold
                && let Some(generation) = self.generation.checked_add(1)
            {
                self.generation = generation;
                *current = Some(Arc::new(PoseLease {
                    generation,
                    actor,
                    palette: stable.palette.as_slice().into(),
                }));
                info!(
                    "ray_irradiance skin_pose_lease epoch={generation} entity={:?} joints={} room_revision={}",
                    actor.draw,
                    palette.len(),
                    actor.revision
                );
            }
        } else {
            *current = None;
            let mut storage = self.held.take().map_or_else(Vec::new, |old| old.palette);
            storage.clear();
            storage.extend_from_slice(palette);
            self.held = Some(Held {
                actor,
                palette: storage,
                since: now,
            });
        }
    }
}

pub(super) fn install(app: &mut App, settings: Settings) {
    if let Some(proof) = &settings.proof {
        app.insert_resource(crate::skin::SkinClock(proof.held_seconds))
            .insert_resource(Probe {
                mode: proof.mode,
                exact_generation: None,
                ready: false,
            })
            .add_systems(PostUpdate, proof_update.after(super::drive));
        if proof.mode == ProofMode::Envelope {
            return;
        }
    }
    let current = Current::default();
    app.insert_resource(current.clone());
    app.sub_app_mut(RenderApp)
        .insert_resource(current)
        .insert_resource(settings)
        .add_systems(ExtractSchedule, extract_pose.after(extract_skins));
    raster::install(app);
}

fn proof_update(mut probe: ResMut<Probe>, mut commands: Commands, published: Res<Published>) {
    if probe.ready {
        return;
    }
    let Some((generation, volume)) = published.bound_generation().zip(published.volume.as_ref())
    else {
        return;
    };
    if probe.mode == ProofMode::Envelope {
        if volume.owner.skin_pose.is_none() {
            info!("ray_irradiance skin_pose_proof_envelope generation={generation}");
            probe.ready = true;
        }
    } else if let Some(old) = probe.exact_generation {
        if generation > old && published.rejected(old) && volume.owner.skin_pose.is_none() {
            info!("ray_irradiance skin_pose_proof_motion previous={old} generation={generation}");
            probe.ready = true;
        }
    } else if let Some(epoch) = volume.owner.skin_pose {
        info!("ray_irradiance skin_pose_proof_held generation={generation} epoch={epoch}");
        probe.exact_generation = Some(generation);
        if probe.mode == ProofMode::Motion {
            commands.remove_resource::<crate::skin::SkinClock>();
        } else {
            probe.ready = true;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "Extract a bounded actor from the independent raster draw, skin and material owners"
)]
fn extract_pose(
    mut tracking: Local<Tracking>,
    current: Res<Current>,
    settings: Res<Settings>,
    skins: Res<SkinUniforms>,
    rt: Extract<Res<Runtime>>,
    published: Extract<Res<Published>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    index: Extract<Res<SceneIndex>>,
    geometry: Extract<Res<MeshStream>>,
    eyes: Extract<Query<Entity, With<MainEye>>>,
    draws: Extract<
        Query<(
            &Mesh3d,
            &MeshMaterial3d<StandardMaterial>,
            &SkinnedMesh,
            &RenderLayers,
            &InheritedVisibility,
            &GlobalTransform,
        )>,
    >,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    mut mesh_events: Extract<MessageReader<AssetEvent<Mesh>>>,
    mut material_events: Extract<MessageReader<AssetEvent<StandardMaterial>>>,
    frame: Extract<Res<bevy::diagnostic::FrameCount>>,
) {
    revisions(&mut tracking.modified_meshes, &mut mesh_events);
    revisions(&mut tracking.modified_materials, &mut material_events);
    let sample = (|| {
        if pilot.space != settings.space {
            tracking.lookup = None;
            return None;
        }
        let (root, source) = stream.mounted_skin_scene(&pilot.space, eyes.single().ok()?)?;
        let revision = stream.room_revision(&pilot.space);
        let key = (root, revision);
        if tracking.lookup.as_ref().is_none_or(|(old, _)| *old != key) {
            let actor = (|| {
                let placement = stream.mesh_placement(&pilot.space, &settings.placement)?;
                let base = &index.0.render_bases()[source.placements.get(placement.ordinal)?.base];
                let BaseGeometry::Mesh { mesh } = &base.geometry else {
                    return None;
                };
                let slot = *index.2.meshes.get(mesh)?;
                (placement.member.is_none()
                    && base.alpha.is_opaque()
                    && base.base_color_texture.is_none())
                .then_some(Actor {
                    root,
                    ordinal: placement.ordinal,
                    revision,
                    draw: placement.entity,
                    mesh: placement.mesh,
                    material: placement.material,
                    slot,
                })
            })();
            tracking.lookup = Some((key, actor));
        }
        let actor = tracking.lookup?.1?;
        let asset = index.0.meshes().get(actor.slot)?;
        let joint_count = asset.skin?.joint_count as usize;
        let (tier, active) = geometry.selected(actor.slot)?;
        if tier.level != 0
            || active.id() != actor.mesh
            || tracking.modified_meshes.contains(&actor.mesh)
            || tracking.modified_materials.contains(&actor.material)
            || asset.lods.first()?.indices / 3 > settings.max_triangles.get()
        {
            return None;
        }
        let (mesh, material, skin, layers, visible, transform) = draws.get(actor.draw).ok()?;
        let placement = &source.placements[actor.ordinal];
        if mesh.id() != actor.mesh
            || material.id() != actor.material
            || skin.joints.len() != joint_count
            || *layers != stream.layers(&pilot.space)
            || !visible.get()
            || *transform != GlobalTransform::from(crate::skin::placed_transform(placement.pose))
        {
            return None;
        }
        let base = &index.0.render_bases()[placement.base];
        let [r, g, b] = base.color;
        let material = materials.get(actor.material)?;
        if !super::albedo::raster_caster(base.alpha, material)
            || material.unlit
            || material.base_color_texture.is_some()
            || material.base_color != Color::srgba(r, g, b, 1.)
            || material.metallic != 0.
            || material.metallic_roughness_texture.is_some()
            || material.emissive != LinearRgba::BLACK
            || material.emissive_texture.is_some()
        {
            return None;
        }
        let first = skins.skin_index(actor.draw.into())? as usize;
        let palette = skins
            .current_staging_buffer
            .get(first..first.checked_add(joint_count)?)?;
        palette
            .iter()
            .all(|row| row.is_finite())
            .then_some((actor, palette))
    })();
    let Ok(mut lease) = current.0.lock() else {
        if rt.owner.as_ref().is_some_and(|o| o.skin_pose.is_some()) {
            published.reject(rt.serial);
        }
        return;
    };
    tracking.update(
        &mut lease,
        sample,
        Instant::now(),
        Duration::from_millis(settings.settle_ms.get().into()),
    );
    if let Some(epoch) = rt.owner.as_ref().and_then(|o| o.skin_pose)
        && lease.as_ref().is_none_or(|pose| pose.generation != epoch)
        && published.reject(rt.serial)
    {
        info!(
            "ray_irradiance skin_pose_withdraw generation={} epoch={epoch} app_frame={}",
            rt.serial, frame.0
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor() -> Actor {
        Actor {
            root: Entity::PLACEHOLDER,
            ordinal: 1,
            revision: 4,
            draw: Entity::PLACEHOLDER,
            mesh: AssetId::invalid(),
            material: AssetId::invalid(),
            slot: 3,
        }
    }

    #[test]
    fn a_moving_palette_cannot_reuse_a_previously_held_epoch() {
        let mut tracking = Tracking::default();
        let mut current = None;
        let start = Instant::now();
        let hold = Duration::from_millis(20);
        let fixed = [Mat4::IDENTITY];
        let moved = [Mat4::from_translation(Vec3::X)];
        for (time, palette, epoch) in [
            (0, &fixed, None),
            (19, &fixed, None),
            (20, &fixed, Some(1)),
            (21, &moved, None),
            (22, &fixed, None),
            (42, &fixed, Some(2)),
        ] {
            tracking.update(
                &mut current,
                Some((actor(), palette)),
                start + Duration::from_millis(time),
                hold,
            );
            assert_eq!(current.as_ref().map(|lease| lease.generation), epoch);
        }
        tracking.update(&mut current, None, start + Duration::from_millis(43), hold);
        assert!(current.is_none());
    }

    #[test]
    fn deformation_uses_world_palette_once_and_checks_its_envelope() {
        let lease = PoseLease {
            generation: 1,
            actor: actor(),
            palette: Arc::from([
                Mat4::from_translation(Vec3::X),
                Mat4::from_translation(Vec3::Y),
            ]),
        };
        let source = [(
            [0., 0., 0.5],
            VertexInfluences {
                joints: [0, 1, 0, 0],
                weights: [0.25, 0.75, 0., 0.],
            },
        )];
        let bounds = Bounds {
            min: [0.; 3],
            max: [1.; 3],
        };
        assert_eq!(
            lease.positions(source.into_iter(), bounds).unwrap(),
            [[0.25, 0.75, 0.5]]
        );
        assert!(
            lease
                .positions(
                    source.into_iter(),
                    Bounds {
                        max: [0.5; 3],
                        ..bounds
                    }
                )
                .is_none()
        );
    }
}
