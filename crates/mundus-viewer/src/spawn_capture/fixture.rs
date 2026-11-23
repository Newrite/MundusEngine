use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::Path,
    time::{Duration, Instant},
};

use bevy::{camera::Camera, diagnostic::FrameCount, prelude::*};
use serde::Deserialize;

use crate::{Pilot, portal::Motion, render::viewport_depth::ViewportDepth};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fixture {
    version: u32,
    settle_ms: NonZeroU32,
    #[serde(default)]
    motion: Vec<Leg>,
    #[serde(default)]
    hdr_pairs: Vec<[[f32; 3]; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Leg {
    duration_ms: NonZeroU32,
    translation: [f32; 3],
    rotation: [f32; 4],
}

impl Leg {
    fn pose(&self) -> Transform {
        Transform::from_translation(Vec3::from_array(self.translation))
            .with_rotation(Quat::from_array(self.rotation).normalize())
    }

    fn duration(&self) -> Duration {
        Duration::from_millis(u64::from(self.duration_ms.get()))
    }
}

impl Fixture {
    pub(crate) fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let fixture: Self = serde_json::from_slice(&fs::read(path)?)?;
        if fixture.version != 1 {
            return Err("capture fixture requires version 1".into());
        }
        if fixture.motion.iter().any(|leg| {
            !Vec3::from_array(leg.translation).is_finite()
                || (Quat::from_array(leg.rotation).length_squared() - 1.0).abs() > 1e-4
                || !Quat::from_array(leg.rotation).is_finite()
        }) || fixture.hdr_pairs.iter().any(|pair| {
            pair[0] == pair[1] || pair.iter().any(|v| !Vec3::from_array(*v).is_finite())
        }) {
            return Err("capture fixture contains an invalid pose or HDR pair".into());
        }
        let motion_time = fixture.motion.iter().map(Leg::duration).sum::<Duration>();
        let settle = fixture.settle() * if fixture.motion.is_empty() { 1 } else { 2 };
        if motion_time.saturating_add(settle) >= super::TIMEOUT {
            return Err("capture fixture motion and settling exceed the capture deadline".into());
        }
        Ok(fixture)
    }

    fn settle(&self) -> Duration {
        Duration::from_millis(u64::from(self.settle_ms.get()))
    }

    pub(super) fn needs_hdr(&self) -> bool {
        !self.hdr_pairs.is_empty()
    }
}

#[derive(Resource)]
pub(super) struct Run {
    fixture: Fixture,
    settled_since: Option<Instant>,
    motion: Option<(Instant, Transform)>,
    leg: Option<usize>,
    arrived: bool,
    pair: usize,
    readback: Option<u64>,
}

impl Run {
    pub(super) fn new(fixture: Fixture) -> Self {
        Self {
            fixture,
            settled_since: None,
            motion: None,
            leg: None,
            arrived: false,
            pair: 0,
            readback: None,
        }
    }

    pub(super) fn reset_settling(&mut self) {
        self.settled_since = None;
    }

    pub(super) fn settled(&mut self, pilot: &Pilot) -> Option<Duration> {
        let now = Instant::now();
        let duration = now.saturating_duration_since(*self.settled_since.get_or_insert(now));
        if duration < self.fixture.settle() {
            return None;
        }
        if self.fixture.motion.is_empty() {
            return Some(duration);
        }
        if self.arrived
            && let Some(last) = self.fixture.motion.last()
        {
            let observed = crate::transform(pilot.pose);
            let wanted = last.pose();
            return (observed.translation.distance(wanted.translation) <= 0.001
                && observed.rotation.dot(wanted.rotation).abs() >= 0.99999)
                .then_some(duration);
        }
        self.motion
            .get_or_insert((now, crate::transform(pilot.pose)));
        None
    }

    pub(super) fn hdr_ready(
        &mut self,
        entity: Entity,
        camera: &Camera,
        pose: &GlobalTransform,
        viewport: Option<&mut ViewportDepth>,
    ) -> Result<bool, &'static str> {
        let Some(points) = self.fixture.hdr_pairs.get(self.pair) else {
            return Ok(true);
        };
        let viewport = viewport.ok_or("no HDR viewport reader")?;
        if let Some(id) = self.readback {
            let Some(result) = viewport.take_result() else {
                return Ok(false);
            };
            let frame = result
                .submitted_render_frame
                .filter(|_| result.id == id && result.world.is_some())
                .ok_or("missing submitted HDR receiver/depth proof")?;
            info!(id, frame, pair = self.pair, "spawn fixture HDR pair");
            self.readback = None;
            self.pair += 1;
            return Ok(false);
        }
        let rect = camera
            .physical_viewport_rect()
            .ok_or("no physical viewport")?;
        let project = |world| {
            let ndc: Vec3 = camera.world_to_ndc(pose, Vec3::from_array(world))?;
            let uv = Vec2::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
            (uv.cmpge(Vec2::ZERO).all()
                && uv.cmplt(Vec2::ONE).all()
                && (0.0..=1.0).contains(&ndc.z))
            .then_some(uv)
        };
        let receiver = project(points[0]).ok_or("HDR receiver outside the viewport")?;
        let control = project(points[1]).ok_or("HDR control outside the viewport")?;
        let control = rect.min + (control * rect.size().as_vec2()).as_uvec2();
        self.readback = Some(viewport.submit_viewport(entity, receiver, Some(control), None));
        Ok(false)
    }
}

pub(super) fn drive_motion(
    mut route: ResMut<Run>,
    mut motion: ResMut<Motion>,
    frame: Res<FrameCount>,
) {
    let Some((start, mut from)) = route.motion else {
        return;
    };
    if route.arrived {
        return;
    }
    let mut elapsed = start.elapsed();
    for (i, segment) in route.fixture.motion.iter().enumerate() {
        let duration = segment.duration();
        let target = segment.pose();
        if elapsed < duration {
            let portion = elapsed.as_secs_f32() / duration.as_secs_f32();
            motion.0 = Some(
                Transform::from_translation(from.translation.lerp(target.translation, portion))
                    .with_rotation(from.rotation.slerp(target.rotation, portion)),
            );
            if route.leg != Some(i) {
                route.leg = Some(i);
                info!(
                    frame = frame.0.wrapping_add(1), leg = i,
                    target = ?target.translation, "spawn fixture motion leg"
                );
            }
            return;
        }
        from = target;
        elapsed -= duration;
    }
    motion.0 = Some(from);
    route.arrived = true;
    route.reset_settling();
}
