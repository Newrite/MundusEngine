//! Advisory look-ahead for the cooked coarse mesh's existing acquisition lane.

use super::*;

const MAX_SAMPLE_AGE: Duration = Duration::from_millis(500);
const COARSE_WIDTH: f32 = HlodLevel::Cell1024.width_meters() as f32;
const MAX_LEAD_METERS: f32 = COARSE_WIDTH / 4.0;
const SEARCH_TRAVEL_METERS: f32 = COARSE_WIDTH / 64.0;

#[derive(Default)]
pub(super) struct Prediction {
    latency: Option<Duration>,
    last_sample: Option<(Vec3, Instant)>,
    direction: Option<Vec3>,
    search: Option<Search>,
    requests: BTreeMap<HlodNode, Request>,
}

struct Search {
    eye: Vec3,
    forward: Vec3,
    projection: Mat4,
}

struct Request {
    issued: Instant,
    demanded: Option<Instant>,
    ready: bool,
}

impl Prediction {
    pub(super) fn observe_latency(&mut self, latency: Duration) {
        let latency = latency.clamp(Duration::from_millis(16), Duration::from_secs(1));
        self.latency = Some(self.latency.map_or(latency, |previous| {
            previous.mul_f32(0.75) + latency.mul_f32(0.25)
        }));
    }

    pub(super) fn sample(&mut self, eye: Vec3, now: Instant) -> Option<Vec3> {
        let (old_eye, then) = self.last_sample.replace((eye, now))?;
        let elapsed = now.saturating_duration_since(then);
        let movement = eye - old_eye;
        let distance = movement.length();
        if elapsed.is_zero()
            || elapsed > MAX_SAMPLE_AGE
            || !(0.001..=MAX_LEAD_METERS).contains(&distance)
        {
            self.direction = None;
            self.search = None;
            return None;
        }
        let direction = movement / distance;
        let previous = self.direction.replace(direction)?;
        if direction.dot(previous) <= 0.0 {
            self.search = None;
            return None;
        }
        let lead = self.latency?;
        let meters = (distance * lead.as_secs_f32() / elapsed.as_secs_f32()).min(MAX_LEAD_METERS);
        (meters >= 0.5).then_some(direction * meters)
    }

    pub(super) fn should_search(&mut self, eye: Vec3, forward: Vec3, projection: Mat4) -> bool {
        if self.search.as_ref().is_some_and(|old| {
            old.eye.distance_squared(eye) < SEARCH_TRAVEL_METERS.powi(2)
                && old.forward.dot(forward) >= 0.99
                && old.projection == projection
        }) {
            return false;
        }
        self.search = Some(Search {
            eye,
            forward,
            projection,
        });
        true
    }

    pub(super) fn issue(&mut self, node: HlodNode, now: Instant, meters: f32) {
        self.requests.insert(
            node,
            Request {
                issued: now,
                demanded: None,
                ready: false,
            },
        );
        debug!(target: "mundus_viewer::forest_visual_prediction",
            ?node, meters, lead_us = self.latency.map(|latency| latency.as_micros()),
            "predicted coarse product admitted");
    }

    pub(super) fn ready(&mut self, node: HlodNode, now: Instant) {
        let Some(request) = self.requests.get_mut(&node) else {
            return;
        };
        if request.ready {
            return;
        }
        request.ready = true;
        let latency = now.saturating_duration_since(request.issued);
        let late = request
            .demanded
            .map(|demanded| now.saturating_duration_since(demanded).as_micros());
        if late.is_some() {
            self.requests.remove(&node);
        }
        self.observe_latency(latency);
        debug!(target: "mundus_viewer::forest_visual_prediction",
            ?node, latency_us = latency.as_micros(), ?late,
            "predicted coarse product ready");
    }

    pub(super) fn demand(&mut self, node: HlodNode, now: Instant) {
        let Some(request) = self.requests.get_mut(&node) else {
            return;
        };
        if request.demanded.is_some() {
            return;
        }
        let ready = request.ready;
        let lead_us = now.saturating_duration_since(request.issued).as_micros();
        if ready {
            self.requests.remove(&node);
        } else {
            request.demanded = Some(now);
        }
        debug!(target: "mundus_viewer::forest_visual_prediction",
            ?node, ready, lead_us, "predicted coarse product first demanded");
    }

    pub(super) fn discard(&mut self, node: HlodNode, reason: &'static str) {
        if let Some(request) = self.requests.remove(&node) {
            debug!(target: "mundus_viewer::forest_visual_prediction",
                ?node, unused_ready = request.ready && request.demanded.is_none(), reason,
                "predicted coarse product discarded");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reversal_and_teleport_discard_the_old_forecast() {
        let mut prediction = Prediction::default();
        prediction.observe_latency(Duration::from_millis(200));
        let start = Instant::now();
        let mut sample = |step: u64, x| {
            prediction.sample(Vec3::X * x, start + Duration::from_millis(step * 100))
        };
        assert_eq!(sample(0, 0.0), None);
        assert_eq!(sample(1, 10.0), None);
        assert_eq!(sample(2, 20.0), Some(Vec3::X * 20.0));
        assert_eq!(sample(3, 10.0), None);
        assert_eq!(sample(4, 0.0), Some(Vec3::NEG_X * 20.0));
        assert_eq!(sample(5, 10_000.0), None);
        assert_eq!(sample(6, 10_010.0), None);
        assert_eq!(sample(7, 10_020.0), Some(Vec3::X * 20.0));
        assert_eq!(sample(8, 10_020.0), None);
    }
}
