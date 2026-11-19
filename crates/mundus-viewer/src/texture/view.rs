use bevy::prelude::*;
use mundus_world::Primitive;

use crate::{portal::Candidate, transform};

#[derive(Clone, Copy)]
pub struct SubjectBounds {
    pub center: Vec3,
    pub radius: f32,
    corners: [Vec3; 8],
}

impl SubjectBounds {
    pub fn new(pose: Transform, primitive: Primitive) -> Self {
        let half = match primitive {
            Primitive::Box { size } => Vec3::from_array(size) * 0.5,
            Primitive::Cylinder { radius, height } => Vec3::new(radius, height * 0.5, radius),
            Primitive::Sphere { radius } => Vec3::splat(radius),
        };
        Self::from_half_extent(pose, half)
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

#[derive(Clone)]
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
    pub fn eye(&self) -> Vec3 {
        self.eye.translation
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
        let eye = corners.map(|p| self.eye.rotation.inverse() * (p - self.eye.translation));
        let mut low = Vec2::splat(f32::INFINITY);
        let mut high = -low;
        let mut include = |p: Vec3| {
            let xy = p.truncate() * (self.focal / -p.z);
            low = low.min(xy);
            high = high.max(xy);
        };
        for (i, &p) in eye.iter().enumerate().filter(|(_, p)| p.z <= -near) {
            include(p);
            for bit in [1, 2, 4] {
                let q = eye[i ^ bit];
                if q.z > -near {
                    include(p.lerp(q, (-near - p.z) / (q.z - p.z)));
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
