//! Exact dependencies of the four atmosphere compute entry points. The camera owns each output.
use bevy_app::{App, Plugin};
use bevy_ecs::{
    entity::Entity,
    prelude::{IntoScheduleConfigs, Res, ResMut, Resource},
};
use bevy_platform::collections::HashMap;
use bevy_render::{
    render_resource::{ComputePipelineId, SamplerId, TextureId, TextureViewId},
    renderer::{
        PendingCommandBuffers, PendingSubmitBoundary, RenderGraph, RenderGraphSystems, RenderQueue,
    },
    view::PreparedViewRays,
    ExtractSchedule, RenderApp,
};

pub struct AtmosphereLutReusePlugin;

impl Plugin for AtmosphereLutReusePlugin {
    fn build(&self, app: &mut App) {
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .init_resource::<AtmosphereLutReuse>()
                .init_resource::<PreparedViewRays>()
                .add_systems(ExtractSchedule, begin)
                .add_systems(
                    RenderGraph,
                    (
                        before_submit
                            .after(RenderGraphSystems::Render)
                            .before(RenderGraphSystems::Submit),
                        confirm
                            .after(RenderGraphSystems::Submit)
                            .before(RenderGraphSystems::Finish),
                    ),
                );
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct BoundLuts {
    pub medium: [TextureViewId; 2],
    pub samplers: [SamplerId; 2],
    pub outputs: [(TextureId, TextureViewId); 4],
}

#[derive(Clone, PartialEq)]
pub(super) struct Inputs {
    pub bound: BoundLuts,
    pub pipes: [ComputePipelineId; 4],
    pub size: [[u32; 3]; 4],
    pub samples: [u32; 4],
    pub radii: [u32; 2],
    pub ground: [u32; 3],
    pub world_to_atmosphere: [u32; 16],
    pub eye: [u32; 3],
    pub lights: Option<Vec<[u32; 6]>>,
    pub rays: Option<[[u32; 16]; 2]>,
    pub stable_aerial_rays: bool,
    pub aerial_distance: u32,
}

impl Inputs {
    fn dispatches(&self, last: &Self) -> [bool; 4] {
        let target = |i: usize| {
            self.bound.outputs[i] != last.bound.outputs[i]
                || self.pipes[i] != last.pipes[i]
                || self.size[i] != last.size[i]
                || self.samples[i] != last.samples[i]
        };
        let trans = target(0)
            || self.radii != last.radii
            || self.bound.medium[0] != last.bound.medium[0]
            || self.bound.samplers[0] != last.bound.samplers[0];
        let multi = trans
            || target(1)
            || self.ground != last.ground
            || self.bound.samplers[1] != last.bound.samplers[1];
        let local = multi
            || self.bound.medium[1] != last.bound.medium[1]
            || self.eye != last.eye
            || self.world_to_atmosphere != last.world_to_atmosphere
            || self.lights.is_none()
            || self.lights != last.lights;
        [
            trans,
            multi,
            local || target(2),
            local
                || target(3)
                || self.stable_aerial_rays != last.stable_aerial_rays
                || self.aerial_distance != last.aerial_distance
                || self.rays.is_none()
                || self.rays != last.rays,
        ]
    }
}

/// Counts cameras entering the producer, those with all four ready pipelines, and dispatches per LUT.
#[derive(Resource, Clone, Copy, Debug, Default)]
pub struct AtmosphereLutCounts {
    pub views: u32,
    pub ready: u32,
    pub dispatched: [u32; 4],
}

impl AtmosphereLutCounts {
    pub const OWNER: &'static str = "atmosphere_lut";
    pub const STAGES: [&'static str; 4] = [
        "atmosphere_transmittance_lut",
        "atmosphere_multiscattering_lut",
        "atmosphere_sky_view_lut",
        "atmosphere_aerial_view_lut",
    ];
}

#[derive(Resource, Default)]
pub struct AtmosphereLutReuse {
    pub(crate) epoch: u64,
    views: HashMap<Entity, (u64, Inputs)>,
    start: Option<PendingSubmitBoundary>,
    before: Option<PendingSubmitBoundary>,
    confirmed_queue: Option<(u64, u64)>,
}

impl AtmosphereLutReuse {
    pub(super) fn plan(&mut self, owner: Entity, inputs: Option<Inputs>) -> [bool; 4] {
        let Some(inputs) = inputs else {
            self.views.remove(&owner);
            return [true; 4];
        };
        let dirty = self
            .views
            .get(&owner)
            .filter(|(epoch, _)| {
                self.confirmed_queue.is_some() && self.epoch.checked_sub(1) == Some(*epoch)
            })
            .map_or([true; 4], |(_, old)| inputs.dispatches(old));
        self.views.insert(owner, (self.epoch, inputs));
        dirty
    }
}

fn begin(
    mut reuse: ResMut<AtmosphereLutReuse>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    let last_epoch = reuse.epoch;
    reuse.views.retain(|_, (epoch, _)| *epoch == last_epoch);
    reuse.epoch += 1;
    let start = PendingSubmitBoundary::observe(&mut queue, &mut pending);
    reuse.start = Some(start);
    if reuse.confirmed_queue != Some((last_epoch, start.queue_id())) {
        reuse.confirmed_queue = None;
    }
    reuse.before = None;
}

fn before_submit(
    mut reuse: ResMut<AtmosphereLutReuse>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    reuse.before = PendingSubmitBoundary::snapshot(&queue, &pending);
}

fn confirm(
    mut reuse: ResMut<AtmosphereLutReuse>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    let after = PendingSubmitBoundary::snapshot(&queue, &pending);
    reuse.confirmed_queue =
        PendingSubmitBoundary::submitted_batch(reuse.start, reuse.before, after)
            .ok()
            .map(|s| (reuse.epoch, s.queue_id));
}
#[cfg(test)]
mod tests {
    use super::*;
    fn inputs() -> Inputs {
        Inputs {
            bound: BoundLuts {
                medium: core::array::from_fn(|_| TextureViewId::new()),
                samplers: core::array::from_fn(|_| SamplerId::new()),
                outputs: core::array::from_fn(|_| (TextureId::new(), TextureViewId::new())),
            },
            pipes: core::array::from_fn(|_| ComputePipelineId::new()),
            size: [[16, 16, 1]; 4],
            samples: [8; 4],
            radii: [1, 2],
            ground: [3; 3],
            world_to_atmosphere: [4; 16],
            eye: [5; 3],
            lights: Some(vec![[6; 6]]),
            rays: Some([[7; 16]; 2]),
            stable_aerial_rays: false,
            aerial_distance: 8,
        }
    }

    #[test]
    fn optical_and_dynamic_changes_regenerate_their_exact_dependents() {
        let original = inputs();
        let check = |expected, change: fn(&mut Inputs)| {
            let mut next = original.clone();
            change(&mut next);
            assert_eq!(next.dispatches(&original), expected);
        };
        let all = [true; 4];
        let multi = [false, true, true, true];
        let local = [false, false, true, true];
        let sky = [false, false, true, false];
        let air = [false, false, false, true];
        check([false; 4], |_| {});
        check(all, |i| i.radii[0] += 1);
        check(all, |i| i.bound.medium[0] = TextureViewId::new());
        check(all, |i| i.bound.samplers[0] = SamplerId::new());
        check(all, |i| i.samples[0] += 1);
        check(multi, |i| i.ground[2] += 1);
        check(multi, |i| i.bound.samplers[1] = SamplerId::new());
        check(multi, |i| i.bound.outputs[1].0 = TextureId::new());
        check(local, |i| i.bound.medium[1] = TextureViewId::new());
        check(local, |i| i.lights.as_mut().unwrap()[0][1] += 1);
        check(local, |i| i.lights.as_mut().unwrap()[0][5] += 1);
        check(local, |i| i.lights = None);
        check(local, |i| i.eye[1] += 1);
        check(local, |i| i.world_to_atmosphere[12] += 1);
        check(sky, |i| i.size[2][0] *= 2);
        check(sky, |i| i.pipes[2] = ComputePipelineId::new());
        check(air, |i| i.rays.as_mut().unwrap()[0][0] += 1); // camera turn
        check(air, |i| i.rays.as_mut().unwrap()[1][8] += 1); // jitter or projection
        check(air, |i| i.rays = None);
        check(air, |i| i.stable_aerial_rays = true);
        check(air, |i| i.aerial_distance += 1);
        check(air, |i| i.size[3][2] *= 2);
        check(air, |i| i.bound.outputs[3].1 = TextureViewId::new());
    }

    #[test]
    fn stable_camera_holds_ignore_jitter_and_five_cuts_refresh_aerial() {
        use crate::atmosphere::aerial_rays::AerialRayMapping;
        use bevy_math::{Mat4, Vec2};
        use bevy_render::camera::TemporalJitter;

        let project = Mat4::perspective_infinite_reverse_rh(0.78, 3440.0 / 1440.0, 0.05);
        let packed = |world, offset| {
            let mut jittered = project;
            TemporalJitter { offset }.jitter_projection(&mut jittered, Vec2::new(3440., 1440.));
            let stable = AerialRayMapping::new(project, jittered).unwrap();
            [world, stable.view_from_clip].map(|m| m.to_cols_array().map(f32::to_bits))
        };
        let mut last = inputs();
        last.stable_aerial_rays = true;
        last.rays = Some(packed(Mat4::from_rotation_y(0.0), Vec2::ZERO));
        for cut in 0..=5 {
            let world = Mat4::from_rotation_y(0.7 * cut as f32);
            let mut at_cut = last.clone();
            at_cut.rays = Some(packed(world, Vec2::new(0.5, -0.25)));
            assert_eq!(at_cut.dispatches(&last), [false, false, false, cut > 0]);
            let mut held = at_cut.clone();
            held.rays = Some(packed(world, Vec2::new(-0.25, 0.5)));
            assert_eq!(held.dispatches(&at_cut), [false; 4]);
            last = held;
        }
    }

    #[test]
    fn owner_gap_unconfirmed_submission_and_replacement_force_full_generation() {
        let one = Entity::from_raw_u32(1).unwrap();
        let two = Entity::from_raw_u32(2).unwrap();
        let mut reuse = AtmosphereLutReuse::default();
        let inputs = inputs();
        let all = [true; 4];
        let none = [false; 4];
        let plan = |r: &mut AtmosphereLutReuse, owner| r.plan(owner, Some(inputs.clone()));
        reuse.epoch = 1;
        assert_eq!(plan(&mut reuse, one), all);
        reuse.epoch = 2; // preceding encode has no confirmed submit
        assert_eq!(plan(&mut reuse, one), all);
        reuse.epoch = 3;
        reuse.confirmed_queue = Some((2, 1));
        assert_eq!(plan(&mut reuse, one), none);
        assert_eq!(plan(&mut reuse, two), all);
        assert_eq!(plan(&mut reuse, one), all); // same-frame output is pending
        reuse.epoch = 5;
        reuse.confirmed_queue = Some((4, 1));
        assert_eq!(plan(&mut reuse, one), all);
        reuse.epoch = 6;
        reuse.confirmed_queue = Some((5, 1));
        assert_eq!(reuse.plan(one, None), all);
        reuse.epoch = 7;
        reuse.confirmed_queue = Some((6, 1));
        assert_eq!(plan(&mut reuse, one), all);
    }
}
