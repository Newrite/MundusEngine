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
        if sample.cmplt(rect.min.as_vec2()).any()
            || sample.cmpge(rect.max.as_vec2()).any()
            || anchor.distance(sample) > HIT_RADIUS * scale
        {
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
    pub(in crate::editor) fn pointer(
        &mut self,
        view: &Viewport,
        event: Event,
        scale: f32,
        ready: bool,
    ) -> Result<bool, String> {
        match event {
            Event::Cancel => Ok(self.edit.drag.take().is_some()),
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
                    self.edit.number_pose = None;
                }
                Ok(true)
            }
        }
    }

    pub(in crate::editor) fn paint_handle(
        &self,
        context: &egui::Context,
        physical: Vec2,
        preview: &Preview,
        ready: bool,
    ) {
        let position = (physical / context.pixels_per_point()).to_array();
        let position = egui::pos2(position[0], position[1]);
        let painter = context.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("placement move handle"),
        ));
        let color = if self.edit.drag.is_some() {
            egui::Color32::LIGHT_GREEN
        } else {
            egui::Color32::from_rgb(255, 202, 92)
        };
        if ready && context.viewport_rect().contains(position) {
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
        let text = if preview.target == preview.source {
            format!(
                "Editing {} · {} · {} ({})",
                preview.target, preview.key, preview.room, preview.space
            )
        } else {
            format!(
                "First override in {} · {} · {} ({}) · from {}",
                preview.target, preview.key, preview.room, preview.space, preview.source
            )
        };
        let text = if ready {
            text
        } else {
            format!("{text} · preparing preview…")
        };
        let label = painter.layout_no_wrap(text, egui::FontId::proportional(14.), color);
        let viewport = context.viewport_rect();
        let left = viewport.left() + 16.;
        let top = viewport.top() + 29.;
        let origin = egui::pos2(left + 8., top + 5.);
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(left, top), label.size() + egui::vec2(16., 10.)),
            4.,
            egui::Color32::from_black_alpha(220),
        );
        painter.galley(origin, label, color);
    }
}
