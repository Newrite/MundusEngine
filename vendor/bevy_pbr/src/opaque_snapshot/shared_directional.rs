use super::{PlanarWaterCapture, PlanarWaterReceiver};
use crate::{
    DirectionalShadowLayer, ExtractedDirectionalLight, LightEntity, Shadow, ViewLightEntities,
    ViewShadowBindings,
};
use bevy_camera::{
    Camera, Projection,
    visibility::{RenderLayers, VisibilityRange},
};
use bevy_core_pipeline::schedule::Core3d;
use bevy_ecs::{
    entity::{ContainsEntity, EntityHashMap},
    prelude::*,
    schedule::ScheduleLabel,
};
use bevy_light::{
    CascadeShadowConfig, Cascades, DirectionalLight, DirectionalLightShadowMap, NotShadowCaster,
    TransmittedShadowReceiver, cascade::fit_directional_cascade_pair,
};
use bevy_math::Mat4;
use bevy_mesh::Mesh3d;
use bevy_platform::collections::HashSet;
use bevy_render::{
    camera::{DirtySpecializations, ExtractedCamera, SortedCameras},
    occlusion_culling::OcclusionCulling,
    render_phase::ViewBinnedRenderPhases,
    sync_world::MainEntity,
    view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
};
use bevy_transform::components::GlobalTransform;
use std::sync::atomic::{AtomicBool, Ordering};

/// A planar capture whose directional shadow receivers use their own camera split distances.
#[derive(Component)]
pub struct ShareDirectionalCascades;

pub(super) fn fit(
    size: Res<DirectionalLightShadowMap>,
    captures: Query<(Entity, &PlanarWaterCapture), With<ShareDirectionalCascades>>,
    receivers: Query<&PlanarWaterReceiver>,
    cameras: Query<
        (
            &Camera,
            &Projection,
            &GlobalTransform,
            Option<&RenderLayers>,
        ),
        With<NoIndirectDrawing>,
    >,
    mut lights: Query<
        (
            &GlobalTransform,
            &DirectionalLight,
            &CascadeShadowConfig,
            &mut Cascades,
            Option<&RenderLayers>,
        ),
        Without<OcclusionCulling>,
    >,
    ranged: Query<
        Option<&RenderLayers>,
        (
            With<VisibilityRange>,
            With<Mesh3d>,
            Without<NotShadowCaster>,
        ),
    >,
    transmitted: Query<(), With<TransmittedShadowReceiver>>,
) {
    if captures.is_empty() || !transmitted.is_empty() {
        return;
    }
    for (mirror, capture) in &captures {
        let link = capture.0;
        if mirror != link.mirror
            || mirror == link.eye
            || !link.plane_height.is_finite()
            || !receivers.get(link.eye).is_ok_and(|r| r.0 == link)
        {
            continue;
        }
        let Ok(
            [
                (eye_camera, eye_projection, eye_pose, eye_layers),
                (mirror_camera, mirror_projection, mirror_pose, mirror_layers),
            ],
        ) = cameras.get_many([link.eye, mirror])
        else {
            continue;
        };
        if !eye_camera.is_active
            || !mirror_camera.is_active
            || eye_layers.unwrap_or_default() != mirror_layers.unwrap_or_default()
            || !matches!(eye_projection, Projection::Perspective(_))
            || !matches!(mirror_projection, Projection::Perspective(_))
        {
            continue;
        }
        for (sun_pose, light, config, mut maps, light_layers) in &mut lights {
            let layers = light_layers.unwrap_or_default();
            if !light.shadow_maps_enabled
                || !layers.intersects(eye_layers.unwrap_or_default())
                || ranged
                    .iter()
                    .any(|r| layers.intersects(r.unwrap_or_default()))
            {
                continue;
            }
            #[cfg(feature = "experimental_pbr_pcss")]
            if light.soft_shadow_size.unwrap_or_default() != 0. {
                continue;
            }
            let world_from_light = Mat4::from_quat(sun_pose.rotation());
            let [Some(a), Some(b)] = maps.cascades.get_disjoint_mut([&link.eye, &mirror]) else {
                continue;
            };
            let mut near = config.minimum_distance;
            for ((a, b), &far) in a.iter_mut().zip(b).zip(&config.bounds) {
                let guard = light.shadow_depth_bias.abs()
                    + a.texel_size.max(b.texel_size)
                        * (4. + core::f32::consts::SQRT_2 * light.shadow_normal_bias.abs());
                fit_directional_cascade_pair(
                    [
                        (
                            link.eye,
                            eye_projection.get_frustum_corners(-near, -far),
                            eye_pose.to_matrix(),
                            a,
                        ),
                        (
                            mirror,
                            mirror_projection.get_frustum_corners(-near, -far),
                            mirror_pose.to_matrix(),
                            b,
                        ),
                    ],
                    world_from_light,
                    size.size as f32,
                    guard,
                );
                near = far * (1. - config.overlap_proportion);
            }
        }
    }
}

pub(crate) struct SharedPass {
    pub mirror: Entity,
    pub primary: Entity,
    pub recorded: AtomicBool,
}

#[derive(Resource, Default)]
pub(crate) struct SharedDirectionalPasses {
    pub owners: EntityHashMap<SharedPass>,
    dormant: HashSet<RetainedViewEntity>,
}

struct Alias {
    primary: Entity,
    mirror: Entity,
    owner: Entity,
    index: usize,
    dormant: RetainedViewEntity,
}

fn compatible(
    world: &World,
    primary: Entity,
    mirror: Entity,
    owner: Entity,
    secondary: Entity,
) -> Option<RetainedViewEntity> {
    let LightEntity::Directional {
        light_entity: sun,
        cascade_index: index,
    } = world.get::<LightEntity>(owner)?
    else {
        return None;
    };
    let LightEntity::Directional {
        light_entity: other_sun,
        cascade_index: other_index,
    } = world.get::<LightEntity>(secondary)?
    else {
        return None;
    };
    if sun != other_sun || index != other_index {
        return None;
    }
    let light = world.get::<ExtractedDirectionalLight>(*sun)?;
    let eye = world.get::<MainEntity>(primary)?.id();
    let mirror_eye = world.get::<MainEntity>(mirror)?.id();
    let a = light.cascades.get(&primary)?.get(*index)?;
    let b = light.cascades.get(&mirror)?.get(*index)?;
    let (left, right) = (
        world.get::<DirectionalShadowLayer>(owner)?,
        world.get::<DirectionalShadowLayer>(secondary)?,
    );
    let left_view = world.get::<ExtractedView>(owner)?;
    let right_view = world.get::<ExtractedView>(secondary)?;
    if a.shared_with != Some(mirror_eye)
        || b.shared_with != Some(eye)
        || a.clip_from_world != b.clip_from_world
        || left_view.clip_from_world != Some(a.clip_from_world)
        || right_view.clip_from_world != Some(b.clip_from_world)
        || left_view.viewport != right_view.viewport
        || left.frame != right.frame
        || !left.direct
        || !right.direct
        || left.occlusion_culling
        || right.occlusion_culling
        || left.layer != right.layer
        || left.stock_texture != right.stock_texture
        || world
            .get::<ViewShadowBindings>(primary)?
            .directional_light_depth_texture
            .id()
            != left.stock_texture
        || world
            .get::<ViewShadowBindings>(mirror)?
            .directional_light_depth_texture
            .id()
            != right.stock_texture
    {
        return None;
    }
    Some(right_view.retained_view_entity)
}

pub(super) fn prepare(world: &mut World) {
    let mut aliases = Vec::new();
    for cameras in world.resource::<SortedCameras>().0.windows(2) {
        let [a, b] = cameras else { continue };
        let (mirror, primary) = (a.entity, b.entity);
        if world.get::<PlanarWaterCapture>(mirror).is_none()
            || !crate::linked_planar_camera(world, primary, mirror)
            || [primary, mirror].iter().any(|e| {
                world
                    .get::<ExtractedCamera>(*e)
                    .is_none_or(|c| c.schedule != Core3d.intern())
            })
        {
            continue;
        }
        let (Some(main_lights), Some(mirror_lights)) = (
            world.get::<ViewLightEntities>(primary),
            world.get::<ViewLightEntities>(mirror),
        ) else {
            continue;
        };
        for (index, (&owner, &secondary)) in main_lights
            .lights
            .iter()
            .zip(&mirror_lights.lights)
            .enumerate()
        {
            if let Some(dormant) = compatible(world, primary, mirror, owner, secondary) {
                aliases.push(Alias {
                    primary,
                    mirror,
                    owner,
                    index,
                    dormant,
                });
            }
        }
    }
    world.resource_scope(|world, mut state: Mut<SharedDirectionalPasses>| {
        state.owners.clear();
        let previous = core::mem::take(&mut state.dormant);
        for alias in aliases {
            world
                .get_mut::<ViewLightEntities>(alias.mirror)
                .unwrap()
                .lights[alias.index] = alias.owner;
            world
                .resource_mut::<ViewBinnedRenderPhases<Shadow>>()
                .remove(&alias.dormant);
            state.dormant.insert(alias.dormant);
            state.owners.insert(
                alias.owner,
                SharedPass {
                    primary: alias.primary,
                    mirror: alias.mirror,
                    recorded: AtomicBool::new(false),
                },
            );
        }
        // A returning independent phase needs its whole visible population even when
        // no individual mesh moved and therefore no visibility delta was published.
        world
            .resource_mut::<DirtySpecializations>()
            .views
            .extend(previous.difference(&state.dormant).copied());
    });
}

impl SharedPass {
    pub fn complete(&self) -> bool {
        self.recorded.load(Ordering::Relaxed)
    }
    pub fn publish(&self) {
        self.recorded.store(true, Ordering::Relaxed);
    }
}
