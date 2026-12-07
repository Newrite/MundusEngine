//! One active pointer gesture and queued completed gestures, in native input order.
use std::collections::VecDeque;

use super::*;

#[derive(Default)]
pub(super) struct Strokes {
    active: Option<Stroke>,
    released: VecDeque<Stroke>,
}

pub(super) struct Stroke {
    view: View,
    pub(super) intent: BrushIntent,
    pixels: Pixels,
    pending: Option<u64>,
    pub(super) points: Vec<[f32; 2]>,
}

impl Stroke {
    fn new(view: View, intent: BrushIntent, pixel: UVec2) -> Self {
        let mut pixels = Pixels::default();
        pixels.push(pixel);
        Self {
            view,
            intent,
            pixels,
            pending: None,
            points: Vec::new(),
        }
    }

    fn cancel(self, depth: &mut TerrainStrokeDepth) {
        if let Some(id) = self.pending {
            depth.discard(id);
        }
    }

    fn poll(
        &mut self,
        depth: &mut TerrainStrokeDepth,
        view: Option<View>,
        released: bool,
        in_aperture: impl Fn(Vec3, Vec3) -> bool,
    ) -> Result<bool, &'static str> {
        if let Some(id) = self.pending
            && let Some(result) = depth.take(id)
        {
            self.pending = None;
            let points = result.map_err(|error| match error {
                TerrainStrokeReadbackError::Unavailable => {
                    "The viewport could not sample terrain. Try again once the scene is visible."
                }
                TerrainStrokeReadbackError::OutsideTerrain => {
                    "Stroke crossed something other than visible terrain."
                }
            })?;
            let eye = Vec3::from_array(self.view.eye.translation);
            if points.iter().any(|&point| in_aperture(eye, point)) {
                return Err(
                    "Stroke crossed a portal. Keep the gesture on the terrain in this space.",
                );
            }
            for point in points {
                let point = [point.x, point.z];
                if self.points.last() != Some(&point) {
                    self.points.push(point);
                }
            }
        }
        if self.pending.is_some() {
            return Ok(false);
        }
        let next = self.pixels.batch(BATCH);
        if next.is_empty() {
            return Ok(released);
        }
        if view != Some(self.view) {
            return Err("The viewport changed before the terrain stroke could finish.");
        }
        self.pending = Some(depth.submit(
            self.view.camera,
            transform(self.view.eye).to_matrix(),
            self.view.rect,
            next,
        ));
        Ok(false)
    }
}

impl Strokes {
    pub(super) fn has_work(&self) -> bool {
        self.active.is_some() || !self.released.is_empty()
    }

    pub(super) fn applying(&self) -> bool {
        !self.released.is_empty()
    }

    pub(super) fn input(
        &mut self,
        depth: &mut TerrainStrokeDepth,
        view: View,
        intent: Option<&BrushIntent>,
        events: Vec<BrushGesture>,
    ) {
        for event in events {
            match event {
                BrushGesture::Press(pixel) => {
                    self.cancel_active(depth);
                    if let Some(intent) = intent {
                        self.active = Some(Stroke::new(view, intent.clone(), pixel));
                    }
                }
                BrushGesture::Move(pixel) => {
                    if let Some(stroke) = &mut self.active {
                        stroke.pixels.push(pixel);
                    }
                }
                BrushGesture::Release(pixel) => {
                    if let Some(mut stroke) = self.active.take() {
                        stroke.pixels.push(pixel);
                        self.released.push_back(stroke);
                    }
                }
                BrushGesture::Cancel => self.cancel_active(depth),
            }
        }
    }

    pub(super) fn cancel_active(&mut self, depth: &mut TerrainStrokeDepth) {
        if let Some(stroke) = self.active.take() {
            stroke.cancel(depth);
        }
    }

    pub(super) fn poll(
        &mut self,
        depth: &mut TerrainStrokeDepth,
        view: Option<View>,
        in_aperture: impl Fn(Vec3, Vec3) -> bool,
    ) -> Option<Result<Stroke, &'static str>> {
        if let Some(stroke) = self.released.front_mut() {
            match stroke.poll(depth, view, true, in_aperture) {
                Ok(true) => self.released.pop_front().map(Ok),
                Ok(false) => None,
                Err(error) => {
                    self.released.pop_front()?.cancel(depth);
                    Some(Err(error))
                }
            }
        } else {
            match self.active.as_mut()?.poll(depth, view, false, in_aperture) {
                Ok(_) => None,
                Err(error) => {
                    self.cancel_active(depth);
                    Some(Err(error))
                }
            }
        }
    }
}

/// Rasterize each adjacent pair lazily, so sparse Windows events still test the
/// pixels between their endpoints. Endpoints are shared across adjacent segments.
#[derive(Default)]
struct Pixels {
    newest: Option<UVec2>,
    previous: Option<UVec2>,
    targets: VecDeque<UVec2>,
    step: u32,
}

impl Pixels {
    fn push(&mut self, pixel: UVec2) {
        if self.newest != Some(pixel) {
            self.newest = Some(pixel);
            self.targets.push_back(pixel);
        }
    }

    fn batch(&mut self, limit: usize) -> Vec<UVec2> {
        std::iter::from_fn(|| self.next()).take(limit).collect()
    }

    fn next(&mut self) -> Option<UVec2> {
        let target = *self.targets.front()?;
        let Some(previous) = self.previous else {
            self.previous = self.targets.pop_front();
            return Some(target);
        };
        let largest_axis = previous
            .x
            .abs_diff(target.x)
            .max(previous.y.abs_diff(target.y));
        self.step += 1;
        if self.step >= largest_axis {
            self.step = 0;
            self.previous = self.targets.pop_front();
            return Some(target);
        }
        let position = previous.as_dvec2().lerp(
            target.as_dvec2(),
            f64::from(self.step) / f64::from(largest_axis),
        );
        Some(position.round().as_uvec2())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::mod_target::BrushEdit;

    #[test]
    fn one_input_batch_preserves_a_closed_loop_and_all_corners_across_readbacks() {
        let a = UVec2::new(1, 1);
        let b = UVec2::new(3, 1);
        let c = UVec2::new(3, 3);
        let d = UVec2::new(1, 3);
        let mut strokes = Strokes::default();
        strokes.input(
            &mut TerrainStrokeDepth::default(),
            view(),
            Some(&intent()),
            vec![
                BrushGesture::Press(a),
                BrushGesture::Move(b),
                BrushGesture::Move(c),
                BrushGesture::Move(d),
                BrushGesture::Release(a),
            ],
        );
        let pixels = &mut strokes.released.front_mut().unwrap().pixels;
        assert_eq!(pixels.batch(3), [a, UVec2::new(2, 1), b]);
        assert_eq!(pixels.batch(3), [UVec2::new(3, 2), c, UVec2::new(2, 3)]);
        assert_eq!(pixels.batch(3), [d, UVec2::new(1, 2), a]);
        assert!(pixels.batch(3).is_empty());
    }

    #[test]
    fn next_press_and_its_cancellation_leave_the_released_readback_owned() {
        let mut depth = TerrainStrokeDepth::default();
        let mut strokes = Strokes::default();
        let pixel = UVec2::splat(1);
        strokes.input(
            &mut depth,
            view(),
            Some(&intent()),
            vec![BrushGesture::Press(pixel), BrushGesture::Release(pixel)],
        );
        assert!(
            strokes
                .poll(&mut depth, Some(view()), |_, _| false)
                .is_none()
        );
        let id = strokes.released.front().unwrap().pending.unwrap();
        strokes.input(
            &mut depth,
            view(),
            Some(&intent()),
            vec![BrushGesture::Press(UVec2::splat(2)), BrushGesture::Cancel],
        );
        assert_eq!(strokes.released.front().unwrap().pending, Some(id));
        assert!(strokes.active.is_none());
        depth.finish_for_test(id, Ok(vec![Vec3::new(1., 0., 1.)]));
        let applied = strokes
            .poll(&mut depth, Some(view()), |_, _| false)
            .unwrap()
            .unwrap();
        assert_eq!(applied.points, [[1., 1.]]);
        assert!(
            strokes
                .poll(&mut depth, Some(view()), |_, _| false)
                .is_none()
        );
    }

    fn intent() -> BrushIntent {
        BrushIntent {
            room: "courtyard".into(),
            radius: 2.,
            edit: BrushEdit::Height(1.),
        }
    }

    fn view() -> View {
        View {
            camera: Entity::PLACEHOLDER,
            rect: URect::from_corners(UVec2::ZERO, UVec2::splat(16)),
            clip_from_view: Mat4::IDENTITY,
            eye: crate::pose(Transform::IDENTITY),
            crossings: 0,
            portal_open: false,
        }
    }
}
