use bevy::{math::DVec3, prelude::*};
use mundus_world::Primitive;

use crate::{portal::Candidate, transform};

#[derive(Clone, Copy)]
pub struct SubjectBounds {
    pub center: Vec3,
    pub radius: f32,
    corners: [Vec3; 8],
}

impl SubjectBounds {
    /// Enclose the actual rounded corners that the pixel oracle projects.
    pub(crate) fn world_bounds(&self) -> [Vec3; 2] {
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        for corner in self.corners {
            if !corner.is_finite() {
                return [Vec3::splat(f32::NEG_INFINITY), Vec3::splat(f32::INFINITY)];
            }
            min = min.min(corner);
            max = max.max(corner);
        }
        [min, max]
    }

    pub fn new(pose: Transform, primitive: Primitive) -> Self {
        Self::from_half_extent(pose, Self::primitive_half_extent(primitive))
    }

    pub(crate) fn primitive_half_extent(primitive: Primitive) -> Vec3 {
        match primitive {
            Primitive::Box { size } => Vec3::from_array(size) * 0.5,
            Primitive::Cylinder { radius, height } => Vec3::new(radius, height * 0.5, radius),
            Primitive::Sphere { radius } => Vec3::splat(radius),
        }
    }

    fn from_half_extent(pose: Transform, half: Vec3) -> Self {
        let corners = std::array::from_fn(|i| {
            let coord = |bit: usize| if i & (1 << bit) != 0 { 1.0 } else { -1.0 };
            pose.transform_point(half * Vec3::new(coord(0), coord(1), coord(2)))
        });
        Self {
            center: pose.translation,
            radius: half.length(),
            corners,
        }
    }

    pub(crate) fn authored_mesh(pose: Transform, bounds: mundus_world::Bounds) -> Self {
        let min = Vec3::from_array(bounds.min);
        let max = Vec3::from_array(bounds.max);
        let low = min.as_dvec3();
        let high = max.as_dvec3();
        let corners = std::array::from_fn(|i| {
            let local = Vec3::from_array(std::array::from_fn(|axis| {
                if i & (1 << axis) == 0 {
                    min[axis]
                } else {
                    max[axis]
                }
            }));
            pose.transform_point(local)
        });
        // Keep the authored endpoints through the pose transform. The center and
        // radius are metadata and use a widened span so large finite boxes fit.
        Self {
            center: pose.transform_point(low.midpoint(high).as_vec3()),
            radius: ((high - low) * 0.5).length() as f32,
            corners,
        }
    }

    pub fn mesh(pose: Transform, bounds: mundus_world::Bounds) -> Self {
        let min = Vec3::from_array(bounds.min);
        let max = Vec3::from_array(bounds.max);
        Self::from_half_extent(
            Transform {
                translation: pose.transform_point(min.midpoint(max)),
                ..pose
            },
            (max - min) * 0.5,
        )
    }
}

#[derive(Clone, PartialEq)]
pub struct TextureView {
    eye: Transform,
    size: Vec2,
    focal: f32,
    crop: Rect,
    near: f32,
    plane: Option<(Vec3, Vec3)>,
    pub prefetch: bool,
}

impl TextureView {
    fn same_lens(&self, other: &Self) -> bool {
        self.size == other.size
            && self.focal == other.focal
            && self.crop == other.crop
            && self.near == other.near
            && self.plane == other.plane
            && !self.prefetch
            && !other.prefetch
    }

    pub(crate) fn same_position_projection(&self, other: &Self) -> bool {
        self.eye.translation == other.eye.translation
            && self.eye.scale == other.eye.scale
            && self.same_lens(other)
    }

    pub(crate) fn translation_from(&self, anchor: &Self) -> Option<f64> {
        (self.same_lens(anchor) && self.eye.scale == anchor.eye.scale).then(|| {
            self.eye
                .translation
                .as_dvec3()
                .distance(anchor.eye.translation.as_dvec3())
        })
    }

    /// A perspective sample is reusable only while its projection is unchanged.
    pub(crate) fn motion_from(&self, anchor: &Self) -> Option<(f64, f64)> {
        let distance = self.translation_from(anchor)?;
        let current = self.eye.rotation.xyz().as_dvec3();
        let previous = anchor.eye.rotation.xyz().as_dvec3();
        let w = f64::from(self.eye.rotation.w);
        let anchor_w = f64::from(anchor.eye.rotation.w);
        let chord = (current.distance_squared(previous) + (w - anchor_w).powi(2))
            .min((current + previous).length_squared() + (w + anchor_w).powi(2))
            .sqrt()
            * 2.0;
        Some((distance, chord))
    }

    pub(crate) fn culling_volume(&self) -> Option<CullingVolume> {
        if self.prefetch
            || !self.eye.translation.is_finite()
            || !self.eye.rotation.is_normalized()
            || !self.crop.min.is_finite()
            || !self.crop.max.is_finite()
            || !self.focal.is_finite()
            || self.focal <= 0.0
        {
            return None;
        }
        let axis = |v: Vec3| (self.eye.rotation * v).as_dvec3();
        let depth = axis(Vec3::NEG_Z);
        let right = axis(Vec3::X);
        let up = axis(Vec3::Y);
        Some(CullingVolume {
            eye: self.eye.translation.as_dvec3(),
            near: self.near.into(),
            depth,
            right,
            up,
            max_axis_length: right.length().max(up.length()).max(depth.length()),
            focal: self.focal.into(),
            crop: self.crop,
            window: self.size.max_element().ceil() as u32,
            entrance: self
                .plane
                .map(|(origin, normal)| (origin.as_dvec3(), normal.as_dvec3())),
        })
    }

    /// The color LOD estimate models a centered, symmetric perspective frustum.
    /// Only accept the actual capture projection when its X/Y rows match that model.
    pub(crate) fn planar_culling_volume(&self, projection: Mat4) -> Option<CullingVolume> {
        let mut volume = self.culling_volume()?;
        let x = projection.row(0);
        let y = projection.row(1);
        let focal_x = f64::from(x.x) * f64::from(self.size.x) * 0.5;
        let focal_y = f64::from(y.y) * f64::from(self.size.y) * 0.5;
        let tolerance = volume.focal * 16.0 * f64::from(f32::EPSILON);
        if !projection.is_finite()
            || x.y != 0.
            || x.z != 0.
            || x.w != 0.
            || y.x != 0.
            || y.z != 0.
            || y.w != 0.
            || projection.row(3) != -Vec4::Z
            || (focal_x - volume.focal).abs() > tolerance
            || (focal_y - volume.focal).abs() > tolerance
        {
            return None;
        }
        volume.focal = volume.focal.max(focal_x).max(focal_y);
        Some(volume)
    }

    pub fn main(eye: Transform, size: UVec2) -> Self {
        let size = size.max(UVec2::ONE).as_vec2();
        Self {
            eye,
            size,
            focal: size.y * 0.5 / (PerspectiveProjection::default().fov * 0.5).tan(),
            crop: Rect::from_corners(-size * 0.5, size * 0.5),
            near: crate::portal::MAIN_NEAR,
            plane: None,
            prefetch: false,
        }
    }

    pub(crate) fn reflected(eye: Transform, size: UVec2, fov: f32, height: f32) -> Self {
        let mut view = Self::main(eye, size);
        view.focal = view.size.y * 0.5 / (fov * 0.5).tan();
        view.near = 1e-5;
        view.plane = Some((Vec3::Y * height, Vec3::Y));
        view
    }

    pub fn portal(&self, candidate: &Candidate<'_>, mapped: Transform) -> Option<Self> {
        let dest = transform(candidate.target.pose);
        let mut view = Self {
            eye: mapped,
            plane: Some((dest.translation, dest.rotation * Vec3::Z)),
            prefetch: !candidate.visible,
            near: 1e-5,
            ..self.clone()
        };
        if candidate.visible {
            let [w, h] = candidate.portal.half_size;
            let aperture = SubjectBounds::from_half_extent(
                transform(candidate.source.pose),
                Vec3::new(w, h, 0.),
            );
            view.crop = self.screen_bounds(&aperture.corners, 1e-5)?;
        }
        Some(view)
    }

    // Clip box edges to the near plane before projecting. Clamping the depth
    // of a corner behind the eye would artificially enlarge narrow objects.
    fn screen_bounds(&self, corners: &[Vec3; 8], near: f32) -> Option<Rect> {
        let rotation = self.eye.rotation.inverse();
        let eye = corners.map(|p| rotation * (p - self.eye.translation));
        let mut low = Vec2::splat(f32::INFINITY);
        let mut high = -low;
        let mut include = |p: Vec3| {
            let xy = p.truncate() * (self.focal / -p.z);
            low = low.min(xy);
            high = high.max(xy);
        };
        if eye.iter().all(|p| p.z <= -near) {
            for p in eye {
                include(p);
            }
        } else {
            for (i, &p) in eye.iter().enumerate().filter(|(_, p)| p.z <= -near) {
                include(p);
                for bit in [1, 2, 4] {
                    let q = eye[i ^ bit];
                    if q.z > -near {
                        include(p.lerp(q, (-near - p.z) / (q.z - p.z)));
                    }
                }
            }
        }
        let min = low.max(self.crop.min);
        let max = high.min(self.crop.max);
        (min.cmplt(max).all()).then_some(Rect { min, max })
    }

    pub fn pixels(&self, bounds: &SubjectBounds) -> Option<u32> {
        if self.prefetch {
            return Some(1);
        }
        if let Some((origin, normal)) = self.plane
            && bounds.corners.iter().all(|p| normal.dot(*p - origin) < 0.)
        {
            return None;
        }
        let rect = self.screen_bounds(&bounds.corners, self.near)?;
        Some(rect.size().min(self.size).max_element().ceil() as u32)
    }
}

pub(crate) struct CullingVolume {
    eye: DVec3,
    near: f64,
    depth: DVec3,
    right: DVec3,
    up: DVec3,
    max_axis_length: f64,
    focal: f64,
    crop: Rect,
    window: u32,
    entrance: Option<(DVec3, DVec3)>,
}

/// Screen size estimate for streaming around an eye, independent of heading.
#[derive(Clone, Copy)]
pub(crate) struct RadialDemand {
    eye: DVec3,
    near: f64,
    focal: f64,
    window: u32,
    entrance: Option<(DVec3, DVec3)>,
}

impl RadialDemand {
    pub(crate) fn distance(&self, [min, max]: [Vec3; 2]) -> f64 {
        self.eye
            .distance(self.eye.clamp(min.as_dvec3(), max.as_dvec3()))
    }

    pub(crate) fn pixels(&self, bounds: [Vec3; 2], diameter: f64, translation: f64) -> u32 {
        if let Some((origin, normal)) = self.entrance {
            let [min, max] = bounds.map(|point| point.as_dvec3());
            let offset = min.midpoint(max) - origin;
            let half = (max - min) * 0.5;
            let farthest = normal.dot(offset) + normal.abs().dot(half);
            let pad = 64.0 * f64::from(f32::EPSILON) * (offset.abs() + half).max_element();
            if farthest < -pad {
                return 0;
            }
        }
        self.pixels_at_distance(self.distance(bounds), diameter, translation)
    }

    pub(crate) fn pixels_at_distance(&self, distance: f64, diameter: f64, translation: f64) -> u32 {
        let distance = (distance - translation).max(self.near);
        ((self.focal * diameter / distance).ceil() as u32).clamp(1, self.window)
    }

    pub(crate) fn threshold_window(&self) -> Option<u32> {
        (self.entrance.is_none() && self.near.is_finite() && self.near > 0.0 && self.window > 1)
            .then_some(self.window)
    }

    pub(crate) fn threshold_distance(&self, diameter: f64, pixels: u32) -> Option<f64> {
        debug_assert!(pixels > 0 && pixels < self.window);
        let distance = self.focal * diameter / f64::from(pixels);
        (distance >= self.near).then_some(distance)
    }

    pub(crate) fn threshold_motion_from(&self, anchor: &Self) -> Option<f64> {
        (self.threshold_window() == Some(anchor.window)
            && self.focal == anchor.focal
            && self.near == anchor.near)
            .then(|| self.eye.distance(anchor.eye))
    }
}

impl CullingVolume {
    pub(crate) fn eye_position(&self) -> DVec3 {
        self.eye
    }

    pub(crate) fn radial_demand(&self) -> RadialDemand {
        RadialDemand {
            eye: self.eye,
            near: self.near,
            focal: self.focal,
            window: self.window,
            entrance: self.entrance,
        }
    }

    /// Upper bound on a projected displacement in the uncropped reflected image.
    /// Both endpoints are inside the batch's cooked all-tier world AABB.
    pub(crate) fn planar_pixels_per_meter(&self, bounds: [Vec3; 2]) -> Option<f64> {
        let [min, max] = bounds.map(|v| v.as_dvec3());
        if !min.is_finite()
            || !max.is_finite()
            || !min.cmple(max).all()
            || self.outside_crop(bounds)
        {
            return None;
        }
        let center = min.midpoint(max);
        let half = (max - min) * 0.5;
        let offset = center - self.eye;
        let pad = 64.0 * f64::from(f32::EPSILON) * (offset.abs() + half).max_element().max(1.0);
        if let Some((origin, normal)) = self.entrance
            && normal.dot(center - origin) - normal.abs().dot(half) <= pad
        {
            return None;
        }
        let closest = self.depth.dot(offset) - self.depth.abs().dot(half) - pad;
        if closest <= self.near {
            return None;
        }
        // For q=x/z, |Δq| ≤ (|Δx| + max|q| |Δz|) / min(z).
        // The row bounds combine into a conservative Euclidean pixel distance.
        let row = |axis: DVec3| {
            let extent = axis.dot(offset).abs() + axis.abs().dot(half) + pad;
            axis.length() + extent / closest * self.depth.length()
        };
        let bound = self.focal / closest * row(self.right).hypot(row(self.up));
        (bound.is_finite() && bound > 0.0).then_some(bound)
    }

    /// Keep nearby casters detailed even when their triangles are outside the
    /// color frustum. Use the nearest point of the draw and one member's span.
    pub(crate) fn draw_pixels(
        &self,
        bounds: [Vec3; 2],
        widths: Vec3,
        diameter: f64,
        shadows: bool,
    ) -> (u32, u32) {
        let color = self.color_draw_pixels(bounds, widths, diameter);
        let combined = if shadows {
            self.with_shadow_draw_floor(bounds, diameter, color)
        } else {
            color
        };
        (color, combined)
    }

    pub(crate) fn color_draw_pixels(&self, bounds: [Vec3; 2], widths: Vec3, diameter: f64) -> u32 {
        let (depth, mut visible) = self.pixel_bound(bounds, diameter, widths);
        if depth <= self.near && visible == self.window && self.outside_crop(bounds) {
            visible = 0;
        }
        visible
    }

    pub(crate) fn with_shadow_draw_floor(
        &self,
        bounds: [Vec3; 2],
        diameter: f64,
        visible: u32,
    ) -> u32 {
        self.shadow_floor_with_motion(bounds, diameter, visible, 0.0)
    }

    pub(crate) fn shadow_floor_with_motion(
        &self,
        bounds: [Vec3; 2],
        diameter: f64,
        visible: u32,
        translation: f64,
    ) -> u32 {
        if visible == self.window {
            return visible;
        }
        let nearest = self.eye.clamp(bounds[0].as_dvec3(), bounds[1].as_dvec3());
        let distance = (self.eye.distance(nearest) - translation).max(self.near);
        visible.max(((self.focal * diameter / distance).ceil() as u32).min(self.window))
    }

    // A batch crossing near can be kilometres to the side. Test the four
    // crop planes before accepting pixel_bound's conservative full window.
    // This only narrows the color bound; casters still use their radial bound.
    fn outside_crop(&self, [min, max]: [Vec3; 2]) -> bool {
        let min = min.as_dvec3();
        let max = max.as_dvec3();
        let offset = min.midpoint(max) - self.eye;
        let half = (max - min) * 0.5;
        let scale = (offset.abs() + half).max_element().max(1.0);
        if !scale.is_finite() || scale > 1e30 {
            return false;
        }
        self.outside_crop_padded(offset, half, 128.0 * f64::from(f32::EPSILON) * scale)
    }

    fn outside_crop_padded(&self, offset: DVec3, half: DVec3, pad: f64) -> bool {
        let outside = |axis: DVec3, edge: f32, sign: f64| {
            let slope = f64::from(edge) / self.focal;
            let inward = sign * (axis - slope * self.depth);
            inward.dot(offset) + inward.abs().dot(half) < -pad * (1.0 + slope.abs())
        };
        outside(self.right, self.crop.min.x, 1.0)
            || outside(self.right, self.crop.max.x, -1.0)
            || outside(self.up, self.crop.min.y, 1.0)
            || outside(self.up, self.crop.max.y, -1.0)
    }

    /// Lower camera depth for traversal order and an inclusive upper bound on leaf pixels.
    pub(crate) fn pixel_bound(
        &self,
        bounds: [Vec3; 2],
        max_diameter: f64,
        max_widths: Vec3,
    ) -> (f64, u32) {
        let (depth, pixels, _) = self.swept_footprint(bounds, max_diameter, max_widths, 0.0, 0.0);
        (depth, pixels)
    }

    /// Bound projections under a translation radius and a bound on the change
    /// of each camera axis. The flag requires the whole box to stay in the crop.
    pub(crate) fn swept_footprint(
        &self,
        [min, max]: [Vec3; 2],
        max_diameter: f64,
        max_widths: Vec3,
        translation: f64,
        angular_chord: f64,
    ) -> (f64, u32, bool) {
        if !min.is_finite() || !max.is_finite() {
            return (0.0, self.window, false);
        }
        let min = min.as_dvec3();
        let max = max.as_dvec3();
        let center = (max + min) * 0.5;
        let half = (max - min) * 0.5;
        let offset = center - self.eye;
        // Bound f32 subtraction, quaternion rotation and the final projection in pixels().
        // A scale based on the input components also covers cancellation in a dot product.
        const ROUNDING: f64 = 64.0 * f32::EPSILON as f64;
        let scale = (offset.abs() + half).max_element().max(1.0);
        // At extreme magnitudes the oracle can overflow intermediate f32 products or
        // underflow its reciprocal depth. Let it decide those cases individually.
        if scale > 1e30 {
            return (0.0, self.window, false);
        }
        if let Some((origin, normal)) = self.entrance {
            let delta = center - origin;
            let magnitude = normal.abs().dot(delta.abs() + half);
            if (delta.abs() + half).max_element() < 1e30
                && normal.dot(delta) + normal.abs().dot(half) < -ROUNDING * magnitude.max(1.0)
            {
                return (0.0, 0, false);
            }
        }
        let depth = self.depth.dot(offset);
        let abs_depth = self.depth.abs();
        let radius = abs_depth.dot(half);
        let rounding = ROUNDING * scale;
        let motion = if angular_chord == 0.0 {
            self.max_axis_length * translation
        } else {
            self.max_axis_length * translation + angular_chord * (offset.abs() + half).length()
        };
        let pad = rounding + motion;
        let closest = depth - radius - pad;
        let farthest = depth + radius + pad;
        if farthest < self.near {
            return (closest, 0, false);
        }
        if closest <= self.near {
            if motion > 0.0 && self.outside_crop_padded(offset, half, 2.0 * rounding + motion) {
                return (closest, 0, false);
            }
            // Intersecting edges are clipped by f32 lerp before perspective division.
            // Keep this node rather than approximating the rounded near-plane intersection.
            return (closest, self.window, false);
        }
        // Every corner is in front of near, so pixels() projects corners without lerping.
        // Bound the numerator on each camera axis and divide by the positive depth interval.
        let span_pad = 2.0 * rounding + angular_chord * max_diameter;
        let subject_span = (self.max_axis_length + angular_chord) * max_diameter + 2.0 * rounding;
        let widths = max_widths.as_dvec3();
        let depth_span = (abs_depth.dot(widths) + span_pad).min(subject_span);
        let extent = |axis: DVec3, crop_min: f32, crop_max: f32| {
            let center = axis.dot(offset);
            let abs_axis = axis.abs();
            let radius = abs_axis.dot(half) + pad;
            let lo = center - radius;
            let hi = center + radius;
            let lo = self.focal * lo / if lo < 0.0 { closest } else { farthest };
            let hi = self.focal * hi / if hi < 0.0 { farthest } else { closest };
            let max_screen = lo.abs().max(hi.abs());
            if max_screen >= f64::from(f32::MAX) * 0.5 {
                return (self.window as f32, false);
            }
            // Cover the oracle's f32 perspective division and multiplication. Narrowing
            // enclosing endpoints to f32 and clipping/subtracting as in pixels() is monotone.
            let error = 4.0 * f64::from(f32::EPSILON) * max_screen.max(1.0);
            let clipped = ((hi + error) as f32).min(crop_max) - ((lo - error) as f32).max(crop_min);
            // For two corners of ONE subject, q=x/z gives
            // |q1-q2| <= (|x1-x2| + |q2|*|z2-z1|) / z1.
            // Project the maximum individual world widths onto the two camera axes.
            // Include a pad for each independently rounded endpoint. The diameter also
            // bounds either difference regardless of orientation.
            let axis_span = (abs_axis.dot(widths) + span_pad).min(subject_span);
            let span = (self.focal * axis_span + max_screen * depth_span)
                .min((self.focal + max_screen) * subject_span);
            let subject = span / closest + 2.0 * error;
            let inside = motion > 0.0
                && lo - error >= f64::from(crop_min)
                && hi + error <= f64::from(crop_max);
            (clipped.min(subject as f32), inside)
        };
        let (width, x_inside) = extent(self.right, self.crop.min.x, self.crop.max.x);
        if width <= 0.0 {
            return (closest, 0, false);
        }
        let (height, y_inside) = extent(self.up, self.crop.min.y, self.crop.max.y);
        let upper = if height <= 0.0 {
            0
        } else {
            (width.max(height).ceil() as u32).min(self.window)
        };
        (closest, upper, upper > 0 && x_inside && y_inside)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swept_pixels_enclose_main_and_reflected_samples() {
        let size = UVec2::new(960, 600);
        let translation = 3.0;
        let angle = 0.016;
        let focal = PerspectiveProjection::default().fov;
        for reflected in [false, true] {
            let view = |eye| {
                if reflected {
                    TextureView::reflected(eye, size, focal, 0.0)
                } else {
                    TextureView::main(eye, size)
                }
            };
            let anchor = view(Transform::IDENTITY);
            let volume = anchor.culling_volume().unwrap();
            for x in [-201., -141., -30., 0., 30., 141., 201.] {
                for y in [-4., 0., 8., 55.] {
                    for z in [-880., -100., -20., -3., 0., 12.] {
                        let subject = SubjectBounds::new(
                            Transform::from_xyz(x, y, z).with_rotation(Quat::from_rotation_y(0.7)),
                            Primitive::Box {
                                size: [0.7, 3.0, 1.5],
                            },
                        );
                        let bounds = subject.world_bounds();
                        let widths = (bounds[1] - bounds[0]).as_dvec3();
                        let (_, upper, in_crop) = volume.swept_footprint(
                            bounds,
                            widths.length(),
                            Vec3::from_array(widths.as_vec3().to_array().map(f32::next_up)),
                            translation,
                            angle,
                        );
                        for (offset, axis) in [
                            (Vec3::X, Vec3::Y),
                            (-Vec3::X, -Vec3::Y),
                            (Vec3::Y, Vec3::X),
                            (Vec3::Z, -Vec3::X),
                            (-Vec3::Z, Vec3::Y),
                            (-Vec3::Y, Vec3::Z),
                        ] {
                            let sample = view(
                                Transform::from_translation(offset * 2.99)
                                    .with_rotation(Quat::from_axis_angle(axis, 0.0159)),
                            );
                            let (distance, chord) = sample.motion_from(&anchor).unwrap();
                            assert!(distance <= translation && chord <= angle);
                            assert!(
                                upper >= sample.pixels(&subject).unwrap_or(0),
                                "bound for {x}, {y}, {z}"
                            );
                            if in_crop {
                                let sample_volume = sample.culling_volume().unwrap();
                                assert!(
                                    sample_volume.color_draw_pixels(
                                        bounds,
                                        widths.as_vec3(),
                                        widths.length()
                                    ) > 0
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn mirror_uses_full_perspective_error_at_the_crop_edge() {
        let volume = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600))
            .culling_volume()
            .unwrap();
        let edge = volume.crop.max.x as f64 * 100.0 / volume.focal;
        let bounds = [
            Vec3::new(edge as f32 - 0.02, 0.0, -101.0),
            Vec3::new(edge as f32 + 1.0, 1.0, -99.0),
        ];
        let bound = volume.planar_pixels_per_meter(bounds).unwrap();
        // Endpoints on opposite sides of the screen edge have an uncropped displacement.
        let a = DVec3::new(edge, 0.1, -100.0);
        let b = DVec3::new(edge + 0.8, 0.6, -99.5);
        let screen = |p: DVec3| p.truncate() * (-volume.focal / p.z);
        assert!(screen(b).distance(screen(a)) <= bound * a.distance(b));
        assert!(
            volume
                .planar_pixels_per_meter([
                    Vec3::new(500.0, 0.0, -101.0),
                    Vec3::new(501.0, 1.0, -99.0)
                ])
                .is_none()
        );
        assert!(
            volume
                .planar_pixels_per_meter([-Vec3::ONE, Vec3::ONE])
                .is_none()
        );
        let reflected = TextureView::reflected(Transform::IDENTITY, UVec2::new(900, 600), 0.8, 0.)
            .culling_volume()
            .unwrap();
        assert!(
            reflected
                .planar_pixels_per_meter([Vec3::new(-1., -1., -100.), Vec3::new(1., 1., -98.)])
                .is_none()
        );
    }

    #[test]
    fn near_plane_crossing_outside_the_crop_uses_only_the_shadow_bound() {
        let volume = TextureView::main(Transform::IDENTITY, UVec2::new(900, 600))
            .culling_volume()
            .unwrap();
        let widths = Vec3::splat(2.);
        let diameter = widths.as_dvec3().length();
        for (center, near) in [
            (Vec3::X * 9., true),
            (Vec3::X * 10_000., false),
            (Vec3::Y * -10_000., false),
        ] {
            let bounds = [center - Vec3::ONE, center + Vec3::ONE];
            assert_eq!(volume.draw_pixels(bounds, widths, diameter, false), (0, 0));
            let (color, caster) = volume.draw_pixels(bounds, widths, diameter, true);
            assert_eq!(color, 0);
            if near {
                assert!(caster > 10 && caster < volume.window);
            } else {
                assert_eq!(caster, 1);
            }
        }
        // A box that crosses both near and a side plane still covers pixels.
        let bounds = [-Vec3::ONE, Vec3::ONE];
        assert_eq!(
            volume.draw_pixels(bounds, widths, diameter, false),
            (volume.window, volume.window)
        );
    }

    #[test]
    fn projected_demand_falls_with_distance_and_culls_behind_or_outside() {
        let view = TextureView::main(Transform::IDENTITY, UVec2::new(960, 600));
        let size = Primitive::Sphere { radius: 0.5 };
        let pixels = |x, z| view.pixels(&SubjectBounds::new(Transform::from_xyz(x, 0., z), size));
        assert!(pixels(0., -2.).unwrap() > pixels(0., -20.).unwrap() * 8);
        assert_eq!(pixels(0., 2.), None);
        assert_eq!(pixels(10., -2.), None);
        assert!(pixels(0., 0.).is_some());
    }
    #[test]
    fn projected_boxes_preserve_near_edges_and_portal_crop() {
        let view = TextureView {
            eye: Transform::IDENTITY,
            focal: 8.0,
            size: Vec2::splat(128.0),
            crop: Rect::from_corners(Vec2::splat(-64.0), Vec2::splat(64.0)),
            near: 1.0,
            plane: None,
            prefetch: false,
        };
        let box_at = |z, half_depth| {
            SubjectBounds::from_half_extent(
                Transform::from_xyz(0.0, 0.0, z),
                Vec3::new(1.0, 2.0, half_depth),
            )
        };
        // Perspective scale is 8/depth. The nearest retained face, or its
        // intersection with the near plane, sets the projected height.
        assert_eq!(view.pixels(&box_at(-3.0, 1.0)), Some(16));
        assert_eq!(view.pixels(&box_at(-2.0, 1.0)), Some(32));
        assert_eq!(view.pixels(&box_at(-1.0, 1.0)), Some(32));
        assert_eq!(view.pixels(&box_at(2.0, 0.5)), None);
        let portal = TextureView {
            crop: Rect::from_corners(Vec2::new(-3.0, -5.0), Vec2::new(2.0, 3.0)),
            plane: Some((Vec3::new(0.0, 0.0, -2.0), Vec3::Z)),
            ..view
        };
        assert_eq!(portal.pixels(&box_at(-2.0, 1.0)), Some(8));
        assert_eq!(portal.pixels(&box_at(-5.0, 1.0)), None);
    }
}
