//! Projection and styling shared by the Editor and headless spatial maps.
use super::{CameraAtFrame, Mode};
use bevy::prelude::*;
use serde::Serialize;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Class {
    Lod0,
    Lod1,
    Lod2,
    Lod3Plus,
    Hlod256,
    Hlod512,
    Hlod1024,
    Unknown,
    TerrainCoarse,
    TerrainFine,
    TerrainOverview,
    FinePending,
    BoundUnconfirmed,
    Unbound,
    CasterGroup,
    CasterComparison,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Style {
    pub label: &'static str,
    pub rgb: [u8; 3],
    pub dashed: bool,
    pub width: f32,
}

impl Class {
    pub(super) fn lod(level: Option<usize>) -> Self {
        match level {
            Some(0) => Self::Lod0,
            Some(1) => Self::Lod1,
            Some(2) => Self::Lod2,
            Some(_) => Self::Lod3Plus,
            None => Self::Unknown,
        }
    }

    pub(super) fn hlod(width: u32) -> Self {
        match width {
            256 => Self::Hlod256,
            512 => Self::Hlod512,
            1024 => Self::Hlod1024,
            _ => Self::Unknown,
        }
    }

    pub(super) fn style(self) -> Style {
        let (label, rgb) = match self {
            Self::Lod0 => ("LOD 0", [77, 212, 252]),
            Self::Lod1 => ("LOD 1", [171, 238, 92]),
            Self::Lod2 => ("LOD 2", [255, 190, 71]),
            Self::Lod3Plus => ("LOD 3+", [255, 106, 157]),
            Self::Hlod256 => ("HLOD 256 m", [123, 123, 255]),
            Self::Hlod512 => ("HLOD 512 m", [213, 127, 247]),
            Self::Hlod1024 => ("HLOD 1024 m", [255, 120, 115]),
            Self::Unknown => ("Submitted group · tier unknown", [182, 183, 189]),
            Self::TerrainCoarse => ("Coarse submitted", [77, 212, 252]),
            Self::TerrainFine => ("Fine submitted", [171, 238, 92]),
            Self::TerrainOverview => ("Overview submitted", [203, 140, 255]),
            Self::FinePending => ("Coarse submitted · fine pending", [255, 190, 71]),
            Self::BoundUnconfirmed => ("Bound · no confirmed submission", [207, 208, 215]),
            Self::Unbound => ("Reusable · unbound", [123, 158, 194]),
            Self::CasterGroup => ("Confirmed caster group", [120, 209, 250]),
            Self::CasterComparison => ("Compared source bounds", [255, 190, 71]),
        };
        Style {
            label,
            rgb,
            dashed: matches!(self, Self::Unknown | Self::BoundUnconfirmed | Self::Unbound),
            width: if self == Self::Unbound { 3. } else { 1.5 },
        }
    }
}

pub(super) fn legend(mode: Mode) -> (&'static str, &'static [Class]) {
    match mode {
        Mode::MainLod => (
            "Submitted group bounds · use Instance ID to inspect the visible pixel",
            &[
                Class::Lod0,
                Class::Lod1,
                Class::Lod2,
                Class::Lod3Plus,
                Class::Hlod256,
                Class::Hlod512,
                Class::Hlod1024,
                Class::Unknown,
            ],
        ),
        Mode::TerrainResidency => (
            "Streamed terrain page bounds",
            &[
                Class::TerrainCoarse,
                Class::TerrainFine,
                Class::TerrainOverview,
                Class::FinePending,
                Class::BoundUnconfirmed,
                Class::Unbound,
            ],
        ),
        Mode::ShadowLod => ("Light-space depth and caster group bounds", &[Class::CasterGroup, Class::CasterComparison]),
        _ => unreachable!("spatial map mode"),
    }
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub(super) enum Location {
    Group { pass: usize, draw: usize },
    Page { page: usize },
    ShadowWitness,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Mark {
    pub location: Location,
    pub class: Class,
    /// Normalized viewport coordinates, origin at the top left.
    pub screen_bounds: [[f32; 2]; 2],
    first_edge: usize,
    edge_count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Projection {
    Mapped,
    Tiny,
    NoVisibleEdges,
    InvalidBounds,
}

#[derive(Default, Serialize)]
pub(super) struct Map {
    pub marks: Vec<Mark>,
    edges: Vec<[[f32; 2]; 2]>,
    pub projection_cpu_us: u128,
}

impl Map {
    pub(super) fn paint_edges(&self) -> impl Iterator<Item = (Class, [Vec2; 2])> + '_ {
        self.marks.iter().flat_map(|&mark| self.edges(mark).map(move |edge| (mark.class, edge)))
    }

    pub(super) fn edges(&self, mark: Mark) -> impl Iterator<Item = [Vec2; 2]> + '_ {
        self.edges[mark.first_edge..mark.first_edge + mark.edge_count]
            .iter()
            .map(|edge| edge.map(Vec2::from_array))
    }

    pub(super) fn hit(&self, pixel: Vec2, size: Vec2) -> Option<Mark> {
        self.marks
            .iter()
            .copied()
            .rev()
            .filter_map(|mark| {
                let [min, max] = mark.screen_bounds.map(|p| Vec2::from_array(p) * size);
                let close = if matches!(mark.location, Location::Page { .. }) {
                    self.edges(mark)
                        .any(|line| distance_to_edge(pixel, line.map(|p| p * size)) <= 6.)
                } else {
                    pixel.cmpge(min - Vec2::splat(3.)).all()
                        && pixel.cmple(max + Vec2::splat(3.)).all()
                };
                close.then_some((pixel.distance_squared((min + max) / 2.), mark))
            })
            .min_by(|(a, _), (b, _)| a.total_cmp(b))
            .map(|(_, mark)| mark)
    }

    pub(super) fn add(
        &mut self,
        projector: &Projector,
        location: Location,
        class: Class,
        world_bounds: [[f32; 3]; 2],
    ) -> Projection {
        let [lo, hi] = world_bounds.map(Vec3::from_array);
        if !lo.is_finite() || !hi.is_finite() || !lo.cmple(hi).all() {
            return Projection::InvalidBounds;
        }
        let mut edges = projector.edges(world_bounds).peekable();
        if edges.peek().is_none() {
            return Projection::NoVisibleEdges;
        }
        let first_edge = self.edges.len();
        let mut min = Vec2::ONE;
        let mut max = Vec2::ZERO;
        let group = matches!(location, Location::Group { .. } | Location::ShadowWitness);
        for edge in edges {
            for point in edge {
                min = min.min(point);
                max = max.max(point);
            }
            if !group && edge[0].distance_squared(edge[1]) > f32::EPSILON {
                self.edges.push(edge.map(|point| point.to_array()));
            }
        }
        if group {
            // Tiny groups have no legible brackets. Keep their full native
            // command in the detailed view and avoid obscuring larger groups.
            let extent = (max - min) * projector.size;
            if matches!(location, Location::Group { .. }) && extent.min_element() < 4. {
                return Projection::Tiny;
            }
            let corners = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)];
            for (i, &corner) in corners.iter().enumerate() {
                for j in [1, 3] {
                    let neighbor = corners[(i + j) % 4];
                    let delta = neighbor - corner;
                    let fraction = 0.3f32.min(14. / (delta * projector.size).length());
                    self.edges
                        .push([corner.to_array(), (corner + delta * fraction).to_array()]);
                }
            }
        }
        let edge_count = self.edges.len() - first_edge;
        if edge_count != 0 {
            self.marks.push(Mark {
                location,
                class,
                screen_bounds: [min.to_array(), max.to_array()],
                first_edge,
                edge_count,
            });
            Projection::Mapped
        } else {
            Projection::NoVisibleEdges
        }
    }
}

fn distance_to_edge(point: Vec2, [from, to]: [Vec2; 2]) -> f32 {
    let edge = to - from;
    let t = ((point - from).dot(edge) / edge.length_squared()).clamp(0., 1.);
    point.distance(from + edge * t)
}

/// Endpoints use display coordinates so dashes have a consistent physical size.
pub(super) fn strokes([from, to]: [Vec2; 2], dashed: bool) -> impl Iterator<Item = [Vec2; 2]> {
    let length = from.distance(to);
    let mut start = 0.;
    std::iter::from_fn(move || {
        if start >= length {
            return None;
        }
        let end = if dashed {
            (start + 5.0_f32).min(length)
        } else {
            length
        };
        let line = [from.lerp(to, start / length), from.lerp(to, end / length)];
        start = if dashed { start + 9. } else { end };
        Some(line)
    })
}

pub(super) struct Projector {
    clip_from_world: Mat4,
    size: Vec2,
}

impl Projector {
    pub(super) fn new(camera: &CameraAtFrame) -> Self {
        Self {
            clip_from_world: Mat4::from_cols_array_2d(&camera.clip_from_view)
                * Mat4::from_cols_array_2d(&camera.world_from_view).inverse(),
            size: UVec2::from_array(camera.viewport_size).as_vec2(),
        }
    }

    pub(super) fn from_clip(clip_from_world: [[f32; 4]; 4], size: [u32; 2]) -> Self {
        Self {
            clip_from_world: Mat4::from_cols_array_2d(&clip_from_world),
            size: UVec2::from_array(size).as_vec2(),
        }
    }

    fn edges(&self, bounds: [[f32; 3]; 2]) -> impl Iterator<Item = [Vec2; 2]> {
        // Transform each corner once. The bits name the high x/y/z planes.
        let corners: [Vec4; 8] = std::array::from_fn(|i| {
            let position =
                Vec3::from_array(std::array::from_fn(|axis| bounds[(i >> axis) & 1][axis]));
            self.clip_from_world * position.extend(1.)
        });
        (0..8).flat_map(move |i| {
            [1, 2, 4].into_iter().filter_map(move |axis| {
                (i & axis == 0)
                    .then(|| clip_edge(corners[i], corners[i | axis]))
                    .flatten()
            })
        })
    }
}

/// Clip against the six homogeneous WebGPU frustum planes before dividing by w.
fn clip_edge(a: Vec4, b: Vec4) -> Option<[Vec2; 2]> {
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    let sides = |p: Vec4| [p.w + p.x, p.w - p.x, p.w + p.y, p.w - p.y, p.z, p.w - p.z];
    let (mut start, mut end) = (0.0_f32, 1.0_f32);
    for (a, b) in sides(a).into_iter().zip(sides(b)) {
        if a < 0. {
            if b < 0. {
                return None;
            }
            start = start.max(a / (a - b));
        } else if b < 0. {
            end = end.min(a / (a - b));
        }
    }
    if end < start {
        return None;
    }
    let clip = [a.lerp(b, start), a.lerp(b, end)];
    if clip.iter().any(|point| point.w <= 0.) {
        return None;
    }
    Some(clip.map(|p| {
        let ndc = p.truncate().truncate() / p.w;
        (ndc * Vec2::new(0.5, -0.5) + Vec2::splat(0.5)).clamp(Vec2::ZERO, Vec2::ONE)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tiny_exact_comparison_has_bounds_even_when_ordinary_labels_are_suppressed() {
        let projector = Projector::from_clip(Mat4::IDENTITY.to_cols_array_2d(), [200, 200]);
        let bounds = [[0.10, 0.10, 0.4], [0.12, 0.12, 0.6]];
        let mut map = Map::default();
        map.add(&projector, Location::Group { pass: 0, draw: 0 }, Class::Lod0, bounds);
        assert!(map.marks.is_empty());
        map.add(&projector, Location::ShadowWitness, Class::CasterComparison, bounds);
        let mark = map.marks.first().expect("tiny comparison retains an exact anchor");
        assert!(map.edges(*mark).count() > 0);
        let [lo, hi] = mark.screen_bounds.map(Vec2::from_array);
        assert!(((hi - lo) * 200.).abs_diff_eq(Vec2::splat(2.), 1e-4));
    }

    #[test]
    fn ordinary_group_projection_distinguishes_visible_small_outside_and_invalid() {
        let projector = Projector::from_clip(Mat4::IDENTITY.to_cols_array_2d(), [200, 200]);
        let mut map = Map::default();
        let outcomes = [
            ([[0.10, 0.10, 0.4], [0.20, 0.20, 0.6]], Projection::Mapped),
            ([[0.10, 0.10, 0.4], [0.12, 0.12, 0.6]], Projection::Tiny),
            ([[2.00, 0.10, 0.4], [3.00, 0.30, 0.6]], Projection::NoVisibleEdges),
            ([[f32::NAN, 0.10, 0.4], [0.20, 0.30, 0.6]], Projection::InvalidBounds),
        ];
        for (draw, (bounds, expected)) in outcomes.into_iter().enumerate() {
            assert_eq!(map.add(&projector, Location::Group { pass: 0, draw }, Class::Unknown, bounds), expected);
        }
        assert_eq!(map.marks.len(), 1);
    }

    #[test]
    fn clips_behind_near_plane_and_at_viewport_before_projection() {
        let a = Vec4::new(0., 0., 2., -1.);
        let b = Vec4::new(2., 0., 0., 1.);
        assert!(clip_edge(a, b).is_none());
        let b = Vec4::new(0., 0., 0., 1.);
        assert_eq!(clip_edge(a, b), Some([Vec2::splat(0.5); 2]));
        let a = Vec4::new(-8., 0., 1., 2.);
        let b = Vec4::new(2., 0., 1., 2.);
        let [left, right] = clip_edge(a, b).expect("edge crosses the complete viewport width");
        assert!(left.abs_diff_eq(Vec2::new(0., 0.5), 1e-6));
        assert!(right.abs_diff_eq(Vec2::new(1., 0.5), 1e-6));
    }
}
