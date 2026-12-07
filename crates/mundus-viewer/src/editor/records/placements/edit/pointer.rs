//! One pointer gesture shared by the device and headless Editor.
use super::*;

const HIT_RADIUS: f32 = 14.;

#[derive(Clone, Copy, Debug)]
pub(in crate::editor) enum Event {
    Press(Vec2),
    Move(Vec2),
    Release(Vec2),
    Cancel,
}

pub(super) struct Drag {
    pub(super) current: Pose,
    start: Pose,
    origin: Vec3,
    normal: Vec3,
    hit: Vec3,
    view: GlobalTransform,
    rect: bevy::math::URect,
    scale: f32,
}

pub(in crate::editor) struct Viewport<'a> {
    pub camera: &'a Camera,
    pub view: &'a GlobalTransform,
}

impl Viewport<'_> {
    pub fn physical(&self, point: Vec3) -> Option<Vec2> {
        let scale = self.camera.target_scaling_factor()?;
        let point = self.camera.world_to_viewport(self.view, point).ok()? * scale;
        point.is_finite().then_some(point)
    }

    pub fn contains(&self, point: Vec2) -> bool {
        self.camera.physical_viewport_rect().is_some_and(|rect| {
            point.cmpge(rect.min.as_vec2()).all() && point.cmplt(rect.max.as_vec2()).all()
        })
    }

    fn ray(&self, physical: Vec2) -> Option<Ray3d> {
        self.camera
            .viewport_to_world(self.view, physical / self.camera.target_scaling_factor()?)
            .ok()
    }
}

impl Drag {
    fn new(view: &Viewport, sample: Vec2, start: Pose, scale: f32) -> Option<Self> {
        let rect = view.camera.physical_viewport_rect()?;
        let origin = Vec3::from_array(start.translation);
        let normal = view.view.forward().as_vec3();
        let anchor = view.physical(origin)?;
        if !view.contains(sample) || anchor.distance(sample) > HIT_RADIUS * scale {
            return None;
        }
        let hit = intersection(view.ray(sample)?, origin, normal)?;
        Some(Self {
            current: start,
            start,
            origin,
            normal,
            hit,
            view: *view.view,
            rect,
            scale,
        })
    }

    fn update(&mut self, view: &Viewport, sample: Vec2, scale: f32) -> Option<()> {
        if self.view != *view.view
            || Some(self.rect) != view.camera.physical_viewport_rect()
            || self.scale != scale
            || !view.contains(sample)
        {
            return None;
        }
        let point = intersection(view.ray(sample)?, self.origin, self.normal)?;
        self.current.translation = (self.origin + (point - self.hit)).to_array();
        self.current.is_valid().then_some(())
    }
}

fn intersection(ray: Ray3d, point: Vec3, normal: Vec3) -> Option<Vec3> {
    let n_dot_v = normal.dot(ray.direction.as_vec3());
    if n_dot_v.abs() <= f32::EPSILON {
        return None;
    }
    let distance = normal.dot(point - ray.origin) / n_dot_v;
    (distance >= 0.0 && distance.is_finite()).then(|| ray.get_point(distance))
}

impl Browser {
    pub(in crate::editor) fn cancel_pointer(&mut self) -> bool {
        self.edit.drag.take().is_some()
    }

    pub(in crate::editor) fn pointer(
        &mut self,
        view: &Viewport,
        event: Event,
        scale: f32,
        ready: bool,
    ) -> Result<bool, String> {
        match event {
            Event::Cancel => Ok(self.cancel_pointer()),
            Event::Press(point) => {
                if !ready || self.edit.save.is_some() {
                    return Ok(false);
                }
                let Some(edit) = self.edit.carry.view.as_ref() else {
                    return Ok(false);
                };
                let Some((_, put)) = self.current_put(edit) else {
                    return Ok(false);
                };
                self.edit.drag = Drag::new(view, point, put.pose, scale);
                Ok(self.edit.drag.is_some())
            }
            Event::Move(point) | Event::Release(point) => {
                let Some(mut drag) = self.edit.drag.take() else {
                    return Ok(false);
                };
                if !ready || drag.update(view, point, scale).is_none() {
                    return Ok(true);
                }
                if matches!(event, Event::Move(_)) {
                    self.edit.drag = Some(drag);
                } else if drag.current != drag.start
                    && let Some(view) = self.edit.carry.view.clone()
                    && let Some((space, put)) = self.current_put(&view)
                {
                    self.change(
                        &view.target,
                        Some(PlacementOperation::Put {
                            space: space.clone(),
                            put: PlacementPut {
                                pose: drag.current,
                                ..put.clone()
                            },
                        }),
                        Some(view.source),
                    )?;
                    debug!(from = ?drag.start, to = ?drag.current, "placement gizmo draft committed");
                    self.edit.number_pose = None;
                }
                Ok(true)
            }
        }
    }

    pub(in crate::editor) fn paint_handle(
        &self,
        context: &egui::Context,
        view: &Viewport,
        physical: Vec2,
    ) {
        let Some(rect) = view.camera.physical_viewport_rect() else {
            return;
        };
        if !view.contains(physical) {
            return;
        }
        let logical = |point: Vec2| {
            let point = point / context.pixels_per_point();
            egui::pos2(point.x, point.y)
        };
        let position = logical(physical);
        let clip =
            egui::Rect::from_min_max(logical(rect.min.as_vec2()), logical(rect.max.as_vec2()));
        // Draw below floating egui windows. The handle is owned by the world gesture.
        let painter = context
            .layer_painter(egui::LayerId::background())
            .with_clip_rect(clip);
        let color = if self.edit.drag.is_some() {
            egui::Color32::LIGHT_GREEN
        } else {
            egui::Color32::from_rgb(255, 202, 92)
        };
        painter.circle_filled(
            position,
            HIT_RADIUS - 1.,
            egui::Color32::from_black_alpha(230),
        );
        painter.circle_stroke(position, HIT_RADIUS - 1., egui::Stroke::new(1.6, color));
        for axis in [egui::vec2(8., 0.), egui::vec2(0., 8.)] {
            painter.line_segment(
                [position - axis, position + axis],
                egui::Stroke::new(1.8, color),
            );
        }
    }
}
