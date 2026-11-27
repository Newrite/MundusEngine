//! Conservative demand over world-space page bounds. A missing caster
//! can be behind the camera: only reject it when no point on its light ray
//! can reach the receiver frustum.
use bevy::{math::DVec3, prelude::*};
use mundus_world::{Bounds, Pose};

#[derive(Clone, Copy, PartialEq)]
pub(in crate::stream) struct ViewSettings {
    pub aspect: f32,
    pub far: f32,
    pub mirror_height: Option<f32>,
    pub sun: Option<([f32; 3], f32)>,
    pub proposed_sun: Option<[f32; 3]>,
    pub motion_sun: Option<MotionSunCoverage>,
    pub shadow_map_size: usize,
    pub all: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(in crate::stream) struct MotionSunCoverage {
    pub receiver_far: f32,
    pub sample_cascade_far: f32,
}

struct Frustum {
    eye: DVec3,
    planes: [(DVec3, f64); 6],
}

impl Frustum {
    fn new(eye: Transform, aspect: f32, far: f32) -> Self {
        let forward = (*eye.forward()).as_dvec3();
        let right = (*eye.right()).as_dvec3();
        let up = (*eye.up()).as_dvec3();
        let slope_y = f64::from((PerspectiveProjection::default().fov * 0.5).tan());
        let slope_x = slope_y * f64::from(aspect);
        // Include the near plane and its neighborhood for motion, portal and
        // oblique reflection views. False positives only widen page demand.
        Self {
            eye: eye.translation.as_dvec3(),
            planes: [
                (forward, 0.),
                (-forward, f64::from(far)),
                (forward * slope_x + right, 0.),
                (forward * slope_x - right, 0.),
                (forward * slope_y + up, 0.),
                (forward * slope_y - up, 0.),
            ],
        }
    }

    fn reaches(&self, bounds: Bounds, direction: DVec3, margin: f64) -> bool {
        let low = DVec3::from_array(bounds.min.map(f64::from));
        let high = DVec3::from_array(bounds.max.map(f64::from));
        let center = low.midpoint(high) - self.eye;
        let half = (high - low) * 0.5;
        let pad =
            margin + 32. * f64::from(f32::EPSILON) * (center.abs() + half).max_element().max(1.);
        let mut enter: f64 = 0.;
        let mut leave = f64::INFINITY;
        for (normal, offset) in self.planes {
            let support = normal.dot(center) + normal.abs().dot(half + DVec3::splat(pad)) + offset;
            let travel = normal.dot(direction);
            if travel > 0. {
                enter = enter.max(-support / travel);
            } else if travel < 0. {
                leave = leave.min(-support / travel);
            } else if support < 0. {
                return false;
            }
            if enter > leave {
                return false;
            }
        }
        true
    }
}

struct Eye {
    color: Frustum,
    shadow: Option<DirectionalReceivers>,
}

impl Eye {
    fn sees(&self, bounds: Bounds) -> bool {
        self.color.reaches(bounds, DVec3::ZERO, 0.)
    }

    fn needs_caster(&self, bounds: Bounds) -> bool {
        self.shadow
            .as_ref()
            .is_some_and(|receiver| receiver.needs_caster(bounds))
    }
}

struct DirectionalReceivers {
    view: Frustum,
    rays: DVec3,
    proposed_rays: Option<DVec3>,
    margin: f64,
}

impl DirectionalReceivers {
    fn needs_caster(&self, bounds: Bounds) -> bool {
        self.view.reaches(bounds, self.rays, self.margin)
            || self
                .proposed_rays
                .is_some_and(|rays| self.view.reaches(bounds, rays, self.margin))
    }
}

pub(super) struct Volume {
    eyes: Vec<Eye>,
    local_lights: Vec<Bounds>,
    all: bool,
}

#[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PageCoverage {
    pub main_color: bool,
    pub mirror_color: bool,
    pub directional_shadow: bool,
    pub local_shadow: bool,
}

impl Volume {
    pub(super) fn new(pose: Pose, settings: ViewSettings, local_lights: &[Bounds]) -> Self {
        Self::with_receiver_limit(pose, settings, local_lights, None)
    }

    pub(super) fn with_receiver_limit(
        pose: Pose,
        settings: ViewSettings,
        local_lights: &[Bounds],
        limit: Option<MotionSunCoverage>,
    ) -> Self {
        let camera = crate::transform(pose);
        let make = |eye| {
            let color = Frustum::new(eye, settings.aspect, settings.far);
            let shadow = settings.sun.map(|(rays, distance)| {
                let far = distance.min(settings.far);
                let slope_y = f64::from((PerspectiveProjection::default().fov * 0.5).tan());
                let sample_far = limit.map_or(far, |limit| limit.sample_cascade_far);
                let span =
                    f64::from(sample_far) * (1. + 2. * slope_y * (1. + f64::from(settings.aspect)));
                // Cover cascade stabilization, the normal bias, and the stock
                // shadow filter footprint at the most distant split.
                let margin = 16. * span / settings.shadow_map_size.max(1) as f64;
                let receiver_far = limit.map_or(far, |limit| far.min(limit.receiver_far));
                DirectionalReceivers {
                    view: Frustum::new(eye, settings.aspect, receiver_far),
                    rays: DVec3::from_array(rays.map(f64::from)),
                    proposed_rays: settings
                        .proposed_sun
                        .filter(|next| *next != rays)
                        .map(|next| DVec3::from_array(next.map(f64::from))),
                    margin,
                }
            });
            Eye { color, shadow }
        };
        let mut eyes = vec![make(camera)];
        if let Some(height) = settings.mirror_height {
            let projection = PerspectiveProjection {
                near: crate::portal::MAIN_NEAR,
                far: settings.far,
                aspect_ratio: settings.aspect,
                ..default()
            };
            if let Some((mirror, _)) = bevy_water::horizontal_mirror(camera, &projection, height) {
                eyes.push(make(mirror));
            }
        }
        let mut volume = Self {
            eyes,
            local_lights: Vec::new(),
            all: settings.all,
        };
        volume.local_lights = local_lights
            .iter()
            .copied()
            .filter(|&light| volume.sees_local_light(light))
            .collect();
        volume
    }

    pub(super) fn sees_local_light(&self, bounds: Bounds) -> bool {
        self.eyes.iter().any(|eye| eye.sees(bounds))
    }

    pub(super) fn sees_main(&self, bounds: Bounds) -> bool {
        self.eyes[0].sees(bounds)
    }

    pub(super) fn includes(&self, bounds: Bounds) -> bool {
        self.all
            || self
                .eyes
                .iter()
                .any(|eye| eye.sees(bounds) || eye.needs_caster(bounds))
            || self.reaches_local_light(bounds)
    }

    fn reaches_local_light(&self, bounds: Bounds) -> bool {
        self.local_lights
            .iter()
            .any(|&light| intersects(light, bounds))
    }

    /// For a leaf already admitted by the union query, retain every independent
    /// reason for materialization. A regional color grant only replaces eye 0.
    pub(super) fn needs_stock(&self, bounds: Bounds, regional_color: bool) -> bool {
        !regional_color
            || self.all
            || self.eyes.iter().any(|eye| eye.needs_caster(bounds))
            || self.eyes.iter().skip(1).any(|eye| eye.sees(bounds))
            || self.reaches_local_light(bounds)
    }

    /// Foreground stock keeps every earlier cascade and secondary view. The
    /// upstream caster may lie well outside the nearer receiver's eye frustum.
    pub(super) fn main_c3_only(&self, bounds: Bounds, near: &Self) -> bool {
        let (main, mirrors) = self.eyes.split_first().expect("main coverage eye");
        !self.all
            && main.needs_caster(bounds)
            && !near.eyes[0].needs_caster(bounds)
            && !mirrors.iter().any(|eye| eye.sees(bounds) || eye.needs_caster(bounds))
            && !self.reaches_local_light(bounds)
    }

    pub(super) fn page_coverage(&self, bounds: Bounds) -> PageCoverage {
        let (main, mirrors) = self.eyes.split_first().expect("main coverage eye");
        PageCoverage {
            main_color: main.sees(bounds),
            mirror_color: mirrors.iter().any(|eye| eye.sees(bounds)),
            directional_shadow: self.eyes.iter().any(|eye| eye.needs_caster(bounds)),
            local_shadow: self.reaches_local_light(bounds),
        }
    }
}

pub(super) fn intersects(a: Bounds, b: Bounds) -> bool {
    (0..3).all(|i| a.max[i] >= b.min[i] && a.min[i] <= b.max[i])
}

struct Node {
    bounds: Bounds,
    range: std::ops::Range<usize>,
    children: Option<[usize; 2]>,
}

/// Catalog descriptors are already ordered by spatial cell, then shard.
/// Keep that order and enclose actual geometry, including cell-crossing bounds.
pub(crate) struct Index(Vec<Node>);

impl Index {
    pub(crate) fn new(len: usize, bounds_at: impl Fn(usize) -> Bounds) -> Self {
        let mut tree = Self(Vec::new());
        if len != 0 {
            tree.build(&bounds_at, 0..len);
        }
        tree
    }

    fn build(
        &mut self,
        bounds_at: &impl Fn(usize) -> Bounds,
        range: std::ops::Range<usize>,
    ) -> usize {
        let slot = self.0.len();
        let mut bounds = bounds_at(range.start);
        self.0.push(Node {
            bounds,
            range: range.clone(),
            children: None,
        });
        let children = if range.len() > 8 {
            let mid = range.start + range.len() / 2;
            let children = [
                self.build(bounds_at, range.start..mid),
                self.build(bounds_at, mid..range.end),
            ];
            bounds = union(self.0[children[0]].bounds, self.0[children[1]].bounds);
            Some(children)
        } else {
            for index in range.start + 1..range.end {
                bounds = union(bounds, bounds_at(index));
            }
            None
        };
        self.0[slot].bounds = bounds;
        self.0[slot].children = children;
        slot
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        (self.0.capacity() * size_of::<Node>()) as u64
    }

    pub(super) fn refit(&mut self, index: usize, bounds_at: impl Fn(usize) -> Bounds) {
        fn update(
            nodes: &mut [Node],
            slot: usize,
            index: usize,
            bounds_at: &impl Fn(usize) -> Bounds,
        ) {
            let bounds = if let Some([left, right]) = nodes[slot].children {
                let target = if nodes[left].range.contains(&index) {
                    left
                } else {
                    right
                };
                update(nodes, target, index, bounds_at);
                union(nodes[left].bounds, nodes[right].bounds)
            } else {
                nodes[slot]
                    .range
                    .clone()
                    .map(bounds_at)
                    .reduce(union)
                    .expect("coverage leaf")
            };
            nodes[slot].bounds = bounds;
        }
        update(&mut self.0, 0, index, &bounds_at);
    }

    pub(super) fn visit(
        &self,
        volume: &Volume,
        bounds_at: impl Fn(usize) -> Bounds,
        visit: impl FnMut(usize) -> bool,
    ) -> bool {
        self.visit_matching(|bounds| volume.includes(bounds), bounds_at, visit)
    }

    pub(super) fn visit_local_lights(
        &self,
        lights: &[Bounds],
        bounds_at: impl Fn(usize) -> Bounds,
        visit: impl FnMut(usize) -> bool,
    ) -> bool {
        self.visit_matching(
            |bounds| lights.iter().any(|&light| intersects(light, bounds)),
            bounds_at,
            visit,
        )
    }

    pub(crate) fn visit_matching(
        &self,
        includes: impl Fn(Bounds) -> bool,
        bounds_at: impl Fn(usize) -> Bounds,
        mut visit: impl FnMut(usize) -> bool,
    ) -> bool {
        self.visit_lanes(
            1,
            |bounds, lanes| if includes(bounds) { lanes } else { 0 },
            bounds_at,
            |index, _| visit(index),
        )
    }

    /// Reject the whole subtree when none of the incoming light frusta reaches
    /// its bounds. Descendants only test frusta that survived their ancestors.
    pub(super) fn visit_lanes(
        &self,
        lanes: u8,
        intersect: impl Fn(Bounds, u8) -> u8,
        bounds_at: impl Fn(usize) -> Bounds,
        mut visit: impl FnMut(usize, u8) -> bool,
    ) -> bool {
        fn walk(
            tree: &Index,
            slot: usize,
            lanes: u8,
            intersect: &impl Fn(Bounds, u8) -> u8,
            bounds_at: &impl Fn(usize) -> Bounds,
            visit: &mut impl FnMut(usize, u8) -> bool,
        ) -> bool {
            let node = &tree.0[slot];
            let lanes = intersect(node.bounds, lanes);
            if lanes == 0 {
                return true;
            }
            if let Some([left, right]) = node.children {
                walk(tree, left, lanes, intersect, bounds_at, visit)
                    && walk(tree, right, lanes, intersect, bounds_at, visit)
            } else {
                node.range.clone().all(|index| {
                    let lanes = intersect(bounds_at(index), lanes);
                    lanes == 0 || visit(index, lanes)
                })
            }
        }
        self.0.is_empty() || walk(self, 0, lanes, &intersect, &bounds_at, &mut visit)
    }
}

pub(super) fn union(a: Bounds, b: Bounds) -> Bounds {
    Bounds {
        min: std::array::from_fn(|i| a.min[i].min(b.min[i])),
        max: std::array::from_fn(|i| a.max[i].max(b.max[i])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> ViewSettings {
        ViewSettings {
            far: 18_000.,
            aspect: 1.,
            shadow_map_size: 2048,
            mirror_height: None,
            sun: None,
            proposed_sun: None,
            motion_sun: None,
            all: false,
        }
    }

    #[test]
    fn motion_receiver_limit_preserves_visible_pages_and_upstream_near_casters() {
        let settings = ViewSettings {
            far: 1000.,
            sun: Some(([1., 0., 0.], 1000.)),
            ..settings()
        };
        let full = Volume::new(Pose::IDENTITY, settings, &[]);
        let motion = Volume::with_receiver_limit(
            Pose::IDENTITY,
            settings,
            &[],
            Some(MotionSunCoverage {
                receiver_far: 200.,
                sample_cascade_far: 400.,
            }),
        );
        let distant_caster = cube([-600., 0., -400.]);
        assert!(full.includes(distant_caster));
        assert!(!motion.includes(distant_caster));
        assert!(motion.includes(cube([-600., 0., -40.])));
        assert!(motion.includes(cube([0., 0., -400.])));
    }

    #[test]
    fn motion_padding_includes_the_blended_cascade_without_the_far_cascade_halo() {
        let settings = ViewSettings {
            sun: Some(([1., 0., 0.], 5800.)),
            ..settings()
        };
        let limit = MotionSunCoverage {
            receiver_far: 200.,
            sample_cascade_far: 1100.,
        };
        let motion = Volume::with_receiver_limit(Pose::IDENTITY, settings, &[], Some(limit));
        assert!(motion.includes(cube([-1200., 0., -212.])));

        let behind_eye = cube([-1200., 0., 50.]);
        assert!(!motion.includes(behind_eye));
        let full = Volume::new(Pose::IDENTITY, settings, &[]);
        assert!(full.includes(behind_eye));
    }

    #[test]
    fn main_c3_partition_preserves_upstream_near_and_independent_casters() {
        let settings = ViewSettings {
            far: 1000.,
            sun: Some(([1., 0., 0.], 1000.)),
            ..settings()
        };
        let near = Volume::with_receiver_limit(
            Pose::IDENTITY,
            settings,
            &[],
            Some(MotionSunCoverage { receiver_far: 200., sample_cascade_far: 200. }),
        );
        let full = Volume::new(Pose::IDENTITY, settings, &[]);
        let distant_caster = cube([-600., 0., -400.]);
        assert!(full.main_c3_only(distant_caster, &near));
        assert!(!full.main_c3_only(cube([-600., 0., -40.]), &near));
        let spot = Bounds { min: [-650., -2., -410.], max: [1., 2., -390.] };
        let local = Volume::new(Pose::IDENTITY, settings, &[spot]);
        assert!(!local.main_c3_only(distant_caster, &near));
        let mirror = Volume::new(Pose::IDENTITY, ViewSettings { mirror_height: Some(-1.), ..settings }, &[]);
        assert!(!mirror.main_c3_only(distant_caster, &near));
    }

    fn cube(center: [f32; 3]) -> Bounds {
        Bounds {
            min: center.map(|v| v - 1.),
            max: center.map(|v| v + 1.),
        }
    }

    #[test]
    fn a_sunlit_receiver_requires_its_offscreen_upstream_caster() {
        let color = Volume::new(Pose::IDENTITY, settings(), &[]);
        let lit = Volume::new(
            Pose::IDENTITY,
            ViewSettings {
                sun: Some(([-1., 0., 0.], 100.)),
                ..settings()
            },
            &[],
        );
        let upstream = cube([2048., 0., -40.]);
        assert!(!color.includes(upstream));
        assert!(lit.includes(upstream));
        assert_eq!(
            lit.page_coverage(upstream),
            PageCoverage {
                directional_shadow: true,
                ..default()
            },
        );
        assert!(!lit.includes(cube([-2048., 0., -40.])));
        let edit = Volume::new(
            Pose::IDENTITY,
            ViewSettings {
                sun: Some(([-1., 0., 0.], 100.)),
                proposed_sun: Some([1., 0., 0.]),
                ..settings()
            },
            &[],
        );
        assert!(edit.includes(upstream) && edit.includes(cube([-2048., 0., -40.])));
        assert!(!lit.includes(cube([2048., 0., 40.])));
        assert!(!lit.includes(cube([2048., 0., -300.])));
        assert!(lit.includes(Bounds {
            min: [-500., -2., -44.],
            max: [-1., 2., -38.]
        }));
    }

    #[test]
    fn promoted_pose_and_reflection_preserve_distinct_color_coverage() {
        let ordinary = Volume::new(Pose::IDENTITY, settings(), &[]);
        let witness = cube([0., 0., 350.]);
        assert!(!ordinary.includes(witness));
        let turned = Pose {
            rotation: Quat::from_rotation_y(std::f32::consts::PI).to_array(),
            ..Pose::IDENTITY
        };
        assert!(Volume::new(turned, settings(), &[]).includes(witness));
        let camera = Pose {
            translation: [0., 10., 0.],
            rotation: Quat::from_rotation_x(-0.55).to_array(),
        };
        let above_water = cube([0., 42., -80.]);
        assert!(!Volume::new(camera, settings(), &[]).includes(above_water));
        let mirrored = Volume::new(
            camera,
            ViewSettings {
                mirror_height: Some(0.),
                ..settings()
            },
            &[],
        );
        assert!(mirrored.includes(above_water));
        assert_eq!(
            mirrored.page_coverage(above_water),
            PageCoverage {
                mirror_color: true,
                ..default()
            },
        );
        assert!(
            Volume::new(
                Pose::IDENTITY,
                ViewSettings {
                    all: true,
                    ..settings()
                },
                &[]
            )
            .includes(witness)
        );
    }

    #[test]
    fn shadowed_spot_reaching_the_view_keeps_its_offscreen_source() {
        let spot = Bounds {
            min: [-1., -10., -60.],
            max: [101., 10., -30.],
        };
        let upstream = cube([85., 0., -45.]);
        assert!(!Volume::new(Pose::IDENTITY, settings(), &[]).includes(upstream));
        let local = Volume::new(Pose::IDENTITY, settings(), &[spot]);
        assert!(local.includes(upstream));
        assert_eq!(
            local.page_coverage(upstream),
            PageCoverage {
                local_shadow: true,
                ..default()
            },
        );
        let both = Volume::new(
            Pose::IDENTITY,
            ViewSettings {
                sun: Some(([-1., 0., 0.], 100.)),
                ..settings()
            },
            &[spot],
        );
        assert_eq!(
            both.page_coverage(cube([0., 0., -45.])),
            PageCoverage {
                main_color: true,
                directional_shadow: true,
                local_shadow: true,
                ..default()
            },
        );
    }
}
