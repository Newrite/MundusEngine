//! Optional rigid geometry selection for the main exterior sun's fourth cascade.
use super::Surface;
use crate::{
    Pilot,
    config::StaticShadowLod,
    geometry::{MeshStream, RigidShadowLevels},
    stream::Stream,
};
use bevy::{
    pbr::{
        ExtractedDirectionalLight, LightEntity, ShadowView, StaticMeshShadowLods, ViewLightEntities,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        mesh::{RenderMesh, allocator::MeshAllocator},
        occlusion_culling::OcclusionCulling,
        render_asset::RenderAssets,
        sync_world::MainEntity,
        view::{ExtractedView, NoIndirectDrawing},
    },
};

#[derive(Resource)]
struct Candidates {
    policy: StaticShadowLod,
    camera_sun: Option<(Entity, Entity)>,
    assets: Vec<(usize, RigidShadowLevels)>,
    capture_frame: Option<u64>,
}

#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone)]
pub(super) struct PrepareShadowLods;

pub(crate) fn install(app: &mut App, policy: StaticShadowLod) {
    app.add_systems(
        PostUpdate,
        crate::geometry::track_shadow_mesh_edits.after(bevy::asset::AssetEventSystems),
    );
    crate::geometry::shadow::install(app, &policy);
    app.sub_app_mut(RenderApp)
        .insert_resource(Candidates {
            assets: Vec::with_capacity(policy.mesh_ids.len()),
            policy,
            camera_sun: None,
            capture_frame: None,
        })
        .init_resource::<StaticMeshShadowLods>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            prepare
                .in_set(PrepareShadowLods)
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

fn extract(
    surface: Extract<Option<Res<Surface>>>,
    pilot: Extract<Res<Pilot>>,
    stream: Extract<Res<Stream>>,
    meshes: Extract<Res<MeshStream>>,
    capture: Extract<Option<Res<crate::spawn_capture::SpawnCapture>>>,
    mut candidates: ResMut<Candidates>,
) {
    let c = &mut *candidates;
    c.assets.clear();
    c.capture_frame = capture
        .as_ref()
        .and_then(|c| c.requested_frame())
        .filter(|&frame| frame == meshes.frame());
    c.camera_sun = surface
        .as_ref()
        .and_then(|s| Some((s.main_camera, stream.exterior_sun(&pilot.space)?)));
    if c.camera_sun.is_some() {
        c.assets.extend(
            c.policy
                .mesh_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| Some((i, meshes.rigid_shadow_levels(id)?))),
        );
    }
}

// Both errors are relative to the authored reference mesh. With rigid poses
// the conservative world-space displacement bound is their sum.
pub(crate) fn within_error(source: f32, target: f32, texel: f32, budget: f32) -> bool {
    texel.is_finite()
        && texel > 0.
        && f64::from(source) + f64::from(target) <= f64::from(texel) * f64::from(budget)
}

// Confirmed levels are unique and coarsest first. Only earlier entries can
// reduce a source draw. An unprepared target falls through to the next level.
fn select(
    levels: &[Option<(AssetId<Mesh>, f32)>],
    texel: f32,
    budget: f32,
    mut prepare: impl FnMut(AssetId<Mesh>, AssetId<Mesh>) -> bool,
) {
    for (i, &entry) in levels.iter().enumerate() {
        let Some((source, source_error)) = entry else {
            continue;
        };
        for &(target, target_error) in levels[..i].iter().flatten() {
            if within_error(source_error, target_error, texel, budget) && prepare(source, target) {
                break;
            }
        }
    }
}

type DirectShadow = (
    With<ShadowView>,
    With<NoIndirectDrawing>,
    Without<OcclusionCulling>,
);

fn prepare(
    c: Res<Candidates>,
    mut choices: ResMut<StaticMeshShadowLods>,
    cameras: Query<(Entity, &MainEntity, &ViewLightEntities)>,
    views: Query<(&LightEntity, &ExtractedView), DirectShadow>,
    lights: Query<&ExtractedDirectionalLight>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
) {
    choices.begin(None);
    let Some((main, sun)) = c.camera_sun else {
        return;
    };
    if c.assets.is_empty() {
        return;
    }
    let Some((owner, _, assigned)) = cameras.iter().find(|(_, id, _)| id.id() == main) else {
        return;
    };
    for &entity in &assigned.lights {
        let Ok((
            LightEntity::Directional {
                light_entity,
                cascade_index: 3,
            },
            view,
        )) = views.get(entity)
        else {
            continue;
        };
        let id = view.retained_view_entity;
        if id.main_entity.id() != sun
            || id.auxiliary_entity.map(|c| c.id()) != Some(main)
            || id.subview_index != 3
        {
            continue;
        }
        let Some(texel) = lights
            .get(*light_entity)
            .ok()
            .and_then(|light| light.cascades.get(&owner)?.get(3))
            .map(|cascade| cascade.texel_size)
        else {
            continue;
        };
        choices.begin(Some(entity));
        for (i, levels) in &c.assets {
            select(
                levels,
                texel,
                c.policy.max_error_texels,
                |source, target| {
                    let accepted = choices.try_insert(source, target, &meshes, &allocator);
                    if accepted && let Some(frame) = c.capture_frame {
                        let error = |id| {
                            levels
                                .iter()
                                .flatten()
                                .find(|(mesh, _)| *mesh == id)
                                .unwrap()
                                .1
                        };
                        info!(
                            "spawn capture shadow mesh_frame={frame} mesh={} cascade=3 source={} effective={} source_error_m={} target_error_m={} texel_m={texel}",
                            c.policy.mesh_ids[*i],
                            crate::geometry::handle_text(source),
                            crate::geometry::handle_text(target),
                            error(source),
                            error(target)
                        );
                    }
                    accepted
                },
            );
        }
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_only_confirmed_coarser_prepared_levels_within_budget() {
        let [coarse, mid, fine] = [1, 2, 3].map(|i| AssetId::Uuid {
            uuid: bevy::asset::uuid::Uuid::from_u128(i),
        });
        let levels = [Some((coarse, 2.)), Some((mid, 1.)), Some((fine, 0.))];
        let mut attempts = Vec::new();
        select(&levels, 4., 0.5, |s, t| {
            attempts.push((s, t));
            t == mid
        });
        assert_eq!(attempts, [(fine, coarse), (fine, mid)]);
        attempts.clear();
        select(&[None, levels[1], levels[2]], 4., 0.5, |s, t| {
            attempts.push((s, t));
            true
        });
        assert_eq!(attempts, [(fine, mid)]);
        select(&[None, None, levels[2]], 4., 0.5, |_, _| {
            panic!("no alternate")
        });
    }
    #[test]
    fn reference_errors_add_at_the_actual_texel_boundary() {
        assert!(within_error(0.125, 0.375, 1., 0.5));
        assert!(!within_error(0.25, 0.375, 1., 0.5));
        for invalid in [0., -1., f32::NAN, f32::INFINITY] {
            assert!(!within_error(0., 0., invalid, 0.5));
        }
    }
}
