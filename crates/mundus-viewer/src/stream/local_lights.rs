//! Publishes local light poses and their conservative paged caster coverage together.

use std::{collections::BTreeMap, sync::Arc};

use bevy::{
    camera::visibility::VisibilitySystems, ecs::query::AnyOf, light::SimulationLightSystems,
    prelude::*, transform::TransformSystems,
};
use mundus_world::Bounds;

use super::{
    Preparation, Stream,
    placement_pages::{LocalLightDemand, PageRoom},
};
use crate::render::local_spot_shadows::{ManagedSpot, Policy};

#[derive(SystemSet, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PublishLocalShadowCoverage;

pub(crate) fn install(app: &mut App) {
    app.add_systems(
        PostUpdate,
        (
            prepare_poses.before(TransformSystems::Propagate),
            publish_coverage
                .in_set(PublishLocalShadowCoverage)
                .after(VisibilitySystems::VisibilityPropagate)
                .after(TransformSystems::Propagate)
                .before(SimulationLightSystems::AssignLightsToClusters),
        ),
    );
}

/// A light mounted directly below a streamed room's identity transform.
#[derive(Component)]
pub(crate) struct RoomLight {
    space: Arc<str>,
    applied: Option<LightPose>,
    pending: Option<LightPose>,
    current_shadow: bool,
    requested_shadow: bool,
    written_shadow: Option<bool>,
}

impl RoomLight {
    pub(super) fn new(space: Arc<str>, shadows: bool) -> Self {
        Self {
            space,
            applied: None,
            pending: None,
            current_shadow: false,
            requested_shadow: shadows,
            written_shadow: None,
        }
    }

    /// Observe gameplay shadow flags, excluding writes made by our coverage gate.
    pub(crate) fn unmanaged_request(&self, observed: bool) -> bool {
        if self.written_shadow == Some(observed) {
            self.requested_shadow
        } else {
            observed
        }
    }

    fn pages<'a>(&self, stream: &'a Stream, owner: Entity) -> Option<(&'a PageRoom, Preparation)> {
        let room = stream.resident.get(self.space.as_ref())?;
        if room.root != owner {
            return None;
        }
        Some((room.pages.as_ref()?, room.preparation))
    }

    fn plan_pose(
        &mut self,
        observed: LightPose,
        transform_changed: bool,
        visible: bool,
        ready: impl FnOnce(Bounds) -> bool,
    ) -> LightPose {
        let applied = self.applied.unwrap_or(observed);
        let mut target = self.pending.take().unwrap_or(applied);
        if transform_changed || observed.transform != applied.transform {
            target.transform = observed.transform;
        }
        if observed.range != applied.range {
            target.range = observed.range;
        }
        if self.current_shadow
            && visible
            && let Some(bounds) = target.bounds()
            && applied.bounds() != Some(bounds)
            && !ready(bounds)
        {
            self.pending = Some(target);
            return applied;
        }
        self.applied = Some(target);
        target
    }
}

#[derive(Clone, Copy)]
struct LightPose {
    transform: Transform,
    range: f32,
}

impl LightPose {
    fn bounds(self) -> Option<Bounds> {
        let position = self.transform.translation;
        let range = self.range;
        if !position.is_finite()
            || !self.transform.rotation.is_finite()
            || !self.transform.scale.is_finite()
            || range <= 0.0
            || !(range * range).is_finite()
        {
            return None;
        }
        // Round outward after double-precision arithmetic. Saturate only at
        // the representable limits of the page geometry coordinates.
        let radius = f64::from(range);
        let position = position.to_array().map(f64::from);
        Some(Bounds {
            min: position.map(|v| ((v - radius) as f32).next_down().max(f32::MIN)),
            max: position.map(|v| ((v + radius) as f32).next_up().min(f32::MAX)),
        })
    }
}

type LightComponents = AnyOf<(&'static mut PointLight, &'static mut SpotLight)>;

enum Light<'a> {
    Point(Mut<'a, PointLight>),
    Spot(Mut<'a, SpotLight>),
}

impl<'a> Light<'a> {
    fn from_components(
        components: (Option<Mut<'a, PointLight>>, Option<Mut<'a, SpotLight>>),
    ) -> Self {
        match components {
            (Some(light), _) => Self::Point(light),
            (_, Some(light)) => Self::Spot(light),
            (None, None) => unreachable!("room light query requires a punctual light"),
        }
    }

    fn range(&self) -> f32 {
        match self {
            Self::Point(light) => light.range,
            Self::Spot(light) => light.range,
        }
    }

    fn set_range(&mut self, range: f32) {
        if self.range().to_bits() != range.to_bits() {
            match self {
                Self::Point(light) => light.range = range,
                Self::Spot(light) => light.range = range,
            }
        }
    }

    fn shadows(&self) -> bool {
        match self {
            Self::Point(light) => light.shadow_maps_enabled,
            Self::Spot(light) => light.shadow_maps_enabled,
        }
    }

    fn set_shadows(&mut self, shadows: bool) {
        if self.shadows() != shadows {
            match self {
                Self::Point(light) => light.shadow_maps_enabled = shadows,
                Self::Spot(light) => light.shadow_maps_enabled = shadows,
            }
        }
    }

    fn valid_projection(&self) -> bool {
        match self {
            Self::Point(light) => {
                light.shadow_map_near_z.is_finite() && light.shadow_map_near_z > 0.
            }
            Self::Spot(light) => {
                light.shadow_map_near_z.is_finite()
                    && light.shadow_map_near_z > 0.
                    && light.outer_angle.is_finite()
                    && light.outer_angle > 0.
            }
        }
    }
}

fn prepare_poses(
    stream: Res<Stream>,
    mut lights: Query<(
        &ChildOf,
        &Visibility,
        &InheritedVisibility,
        &mut RoomLight,
        &mut Transform,
        LightComponents,
        Has<ManagedSpot>,
    )>,
) {
    for (parent, visibility, inherited, mut authority, mut transform, light, managed) in &mut lights
    {
        let Some((pages, preparation)) = authority.pages(&stream, parent.parent()) else {
            continue;
        };
        let mut light = Light::from_components(light);
        let observed = LightPose {
            transform: *transform,
            range: light.range(),
        };
        let can_hold = *visibility != Visibility::Hidden
            && inherited.get()
            && light.valid_projection()
            && (managed || authority.unmanaged_request(light.shadows()));
        let pose = authority.plan_pose(observed, transform.is_changed(), can_hold, |bounds| {
            pages.local_light_ready(bounds, preparation)
        });
        if pose.transform != *transform
            && pose.transform.translation.is_finite()
            && pose.transform.rotation.is_finite()
            && pose.transform.scale.is_finite()
        {
            *transform = pose.transform;
        }
        light.set_range(pose.range);
    }
}

fn publish_coverage(
    mut stream: ResMut<Stream>,
    managed: Option<Res<Policy>>,
    mut next: Local<BTreeMap<Entity, LocalLightDemand>>,
    mut lights: Query<(
        Entity,
        &ChildOf,
        &InheritedVisibility,
        &mut RoomLight,
        LightComponents,
        Has<ManagedSpot>,
    )>,
) {
    if lights.is_empty() && next.is_empty() {
        return;
    }
    for demand in next.values_mut() {
        demand.active.clear();
        demand.pending.clear();
    }
    for (entity, parent, visible, mut authority, light, managed_spot) in &mut lights {
        let owner = parent.parent();
        let mut light = Light::from_components(light);
        let Some((pages, preparation)) = authority.pages(&stream, owner) else {
            if authority.applied.take().is_some() {
                if !managed_spot {
                    light.set_shadows(authority.unmanaged_request(light.shadows()));
                }
                authority.current_shadow = false;
                authority.pending = None;
                authority.written_shadow = None;
            }
            continue;
        };
        let requested = if managed_spot {
            managed
                .as_ref()
                .is_some_and(|policy| policy.admits(entity, owner))
        } else {
            authority.unmanaged_request(light.shadows())
        };
        authority.requested_shadow = requested;
        let influence = authority.applied.and_then(LightPose::bounds);
        let enabled = if let Some(bounds) =
            influence.filter(|_| requested && visible.get() && light.valid_projection())
        {
            let demand = next.entry(owner).or_default();
            let ready = authority.current_shadow || pages.local_light_ready(bounds, preparation);
            if ready {
                demand.active.push(bounds);
                if let Some(pending) = authority.pending.and_then(LightPose::bounds) {
                    demand.pending.push(pending);
                }
            } else {
                demand.pending.push(bounds);
            }
            authority.current_shadow = ready;
            ready
        } else {
            authority.current_shadow = false;
            requested
        };
        light.set_shadows(enabled);
        authority.written_shadow = Some(enabled);
    }

    next.retain(|_, demand| !demand.active.is_empty() || !demand.pending.is_empty());
    for room in stream.resident.values_mut() {
        if let Some(pages) = &mut room.pages {
            if let Some(demand) = next.get_mut(&room.root) {
                sort_bounds(&mut demand.active);
                sort_bounds(&mut demand.pending);
                pages.set_local_lights(demand);
            } else {
                pages.set_local_lights(&mut LocalLightDemand::default());
            }
        }
    }
}

fn sort_bounds(bounds: &mut Vec<Bounds>) {
    bounds.sort_unstable_by_key(|b| (b.min.map(f32::to_bits), b.max.map(f32::to_bits)));
    bounds.dedup();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pose(x: f32, range: f32) -> LightPose {
        LightPose {
            transform: Transform::from_xyz(x, 0., -25.),
            range,
        }
    }

    #[test]
    fn motion_holds_the_published_transform_and_range_until_coverage_is_prepared() {
        let mut light = RoomLight::new(Arc::from("room"), true);
        let old = pose(-10., 3.);
        let proposed = pose(10., 6.);
        light.plan_pose(old, true, true, |_| false);
        light.current_shadow = true;

        let held = light.plan_pose(proposed, true, true, |bounds| {
            assert_eq!(Some(bounds), proposed.bounds());
            false
        });
        assert_eq!(held.transform, old.transform);
        assert_eq!(held.range, old.range);
        let zoom = pose(-10., 8.);
        assert_eq!(
            light.plan_pose(zoom, false, true, |_| false).range,
            old.range
        );
        let applied = light.plan_pose(old, false, true, |bounds| {
            assert_eq!(Some(bounds), pose(10., 8.).bounds());
            true
        });
        assert_eq!(applied.transform, proposed.transform);
        assert_eq!(applied.range, zoom.range);
        assert!(light.pending.is_none());
    }

    #[test]
    fn disabled_hidden_and_invalid_lights_do_not_wait_for_shadow_coverage() {
        let mut light = RoomLight::new(Arc::from("room"), true);
        let initial = pose(-10., 3.);
        let moved = pose(10., 6.);
        let unseen = pose(30., 6.);
        let invalid = pose(40., f32::NAN);
        let no_caster_check = |_| panic!("this light must move without a coverage check");
        light.plan_pose(initial, true, true, no_caster_check);
        assert_eq!(
            light
                .plan_pose(moved, true, true, no_caster_check)
                .transform,
            moved.transform
        );
        light.current_shadow = true;
        assert_eq!(
            light
                .plan_pose(unseen, true, false, no_caster_check)
                .transform,
            unseen.transform
        );
        assert_eq!(
            light
                .plan_pose(invalid, true, true, no_caster_check)
                .transform,
            invalid.transform
        );
        assert!(light.pending.is_none());
        assert!(invalid.bounds().is_none());
        let extreme = pose(f32::MAX, 1.0).bounds().unwrap();
        assert!(extreme.max[0].is_finite());
        assert_eq!(extreme.max[0], f32::MAX);
    }
}
