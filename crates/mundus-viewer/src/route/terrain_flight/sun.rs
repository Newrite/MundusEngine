use std::{
    error::Error,
    fs::File,
    io::{self, BufWriter, Write},
    time::Duration,
};

use bevy::{
    math::{DQuat, DVec3},
    prelude::*,
    time::Real,
};

use super::{Phase, TerrainFlightRoute, ms};
use crate::{Pilot, stream::Stream};

pub(super) struct FlightSunMotion {
    degrees_per_second: f32,
    started: Option<Duration>,
    request: Option<(Dir3, bool)>,
    trace: BufWriter<File>,
}

fn direction_at(authored: [f32; 3], speed: f32, elapsed: Duration) -> Option<Dir3> {
    let base = DVec3::from_array(authored.map(f64::from)).try_normalize()?;
    if base.x == 0. && base.z == 0. {
        return None;
    }
    let degrees = f64::from(speed) * elapsed.as_secs_f64();
    let rotation = DQuat::from_rotation_y(degrees.rem_euclid(360.).to_radians());
    Dir3::new((rotation * base).as_vec3()).ok()
}

impl TerrainFlightRoute {
    pub(crate) fn with_sun_motion(mut self, speed: Option<f32>) -> Result<Self, Box<dyn Error>> {
        if let Some(degrees_per_second) = speed {
            if degrees_per_second != 0. && self.receiver_fixture.is_some() {
                return Err(
                    "flight sun motion cannot run the fixed-sun C3 receiver fixture".into(),
                );
            }
            let mut trace = BufWriter::new(File::create(self.directory.join("flight_sun.csv"))?);
            writeln!(
                trace,
                "row,elapsed_ms,degrees_per_second,request_accepted,sun_revision,authored_x,authored_y,authored_z,requested_x,requested_y,requested_z,applied_x,applied_y,applied_z,light_x,light_y,light_z,pending_x,pending_y,pending_z"
            )?;
            self.sun_motion = Some(FlightSunMotion {
                degrees_per_second,
                started: None,
                request: None,
                trace,
            });
        }
        Ok(self)
    }

    pub(super) fn record_sun(
        &mut self,
        stream: &Stream,
        light: Option<&Transform>,
    ) -> io::Result<()> {
        let Some(motion) = &mut self.sun_motion else {
            return Ok(());
        };
        let request = motion.request.take();
        if motion.degrees_per_second != 0. && request.is_none() {
            return Ok(());
        }
        let (Some(sun), Some(light)) = (stream.sun_motion_state(&self.space), light) else {
            return Err(io::Error::other(
                "flight sun unavailable at the sampled row",
            ));
        };
        write!(
            motion.trace,
            "{},{:.6},{},{},{}",
            self.recorded_rows,
            ms(self.started.elapsed()),
            motion.degrees_per_second,
            request.map_or("", |(_, accepted)| if accepted { "true" } else { "false" }),
            sun.revision
        )?;
        for direction in [
            Some(sun.authored_direction),
            request.map(|(direction, _)| direction.to_array()),
            Some(sun.applied_direction),
            Some(light.forward().to_array()),
            sun.proposed_direction,
        ] {
            if let Some([x, y, z]) = direction {
                write!(motion.trace, ",{x},{y},{z}")?;
            } else {
                write!(motion.trace, ",,,")?;
            }
        }
        writeln!(motion.trace)?;
        if self.recorded_rows.is_multiple_of(60) {
            motion.trace.flush()?;
        }
        Ok(())
    }

    pub(super) fn flush_sun(&mut self) -> io::Result<()> {
        if let Some(motion) = &mut self.sun_motion {
            motion.trace.flush()?;
        }
        Ok(())
    }
}

pub(crate) fn drive_sun(
    mut route: ResMut<TerrainFlightRoute>,
    time: Res<Time<Real>>,
    pilot: Res<Pilot>,
    mut stream: ResMut<Stream>,
) {
    if route.end.is_some()
        || route.space != pilot.space
        || !matches!(route.phase, Phase::Flying { .. } | Phase::Standing(_))
    {
        return;
    }
    let Some(motion) = &mut route.sun_motion else {
        return;
    };
    let now = time.elapsed();
    let started = *motion.started.get_or_insert(now);
    if now == started {
        return;
    }
    let target = stream.sun_motion_state(&pilot.space).and_then(|state| {
        direction_at(
            state.authored_direction,
            motion.degrees_per_second,
            now - started,
        )
    });
    let Some(direction) = target else {
        route.failure = Some("flight sun motion requires an authored sun with an azimuth".into());
        return;
    };
    let accepted = stream.request_sun_direction(&pilot.space, direction);
    motion.request = Some((direction, accepted));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_flight_sun_keeps_authored_elevation_and_uses_absolute_elapsed_time() {
        let authored = [2., -2., 0.];
        let start = direction_at(authored, 30., Duration::ZERO).unwrap();
        let quarter = direction_at(authored, 30., Duration::from_secs(3)).unwrap();
        let reverse = direction_at(authored, -30., Duration::from_secs(3)).unwrap();
        let cycle = direction_at(authored, 30., Duration::from_secs(12)).unwrap();
        assert_eq!(start, cycle);
        assert!((quarter.y - start.y).abs() < 1e-6 && quarter.x.abs() < 1e-6);
        assert!((quarter.z + start.x).abs() < 1e-6);
        assert!((reverse.z - start.x).abs() < 1e-6);
        assert!(direction_at([0., -1., 0.], 30., Duration::ZERO).is_none());
    }
}
