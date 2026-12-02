//! Opt-in acceptance route for the ordinary native streaming runtime.

use std::{
    collections::HashSet,
    env, fs,
    num::NonZeroU64,
    path::PathBuf,
    time::{Duration, Instant},
};

use bevy::{app::AppExit, prelude::*};
use serde::{Deserialize, Deserializer, Serialize};

use crate::route::{FlightEnd, FlightObservation, FlightProgress};

use super::ledger::{HostActivity, HostSnapshot, PoolSnapshot};

const SCRIPT_ENV: &str = "MUNDUS_MEMORY_PRESSURE_SCRIPT";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    ready_timeout_ms: NonZeroU64,
    stages: Vec<Stage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    name: String,
    phase: Phase,
    #[serde(deserialize_with = "deserialize_limit")]
    streaming_limit_bytes: Option<NonZeroU64>,
    host_limit_bytes: Option<NonZeroU64>,
    hold_frames: NonZeroU64,
    hold_ms: Option<NonZeroU64>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Baseline,
    Pressure,
    Recovery,
}

fn deserialize_limit<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NonZeroU64>, D::Error> {
    Option::deserialize(deserializer)
}

impl Script {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let script: Self = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        if script.stages.is_empty() {
            return Err("at least one pressure route stage is required".into());
        }
        let mut names = HashSet::new();
        for (index, stage) in script.stages.iter().enumerate() {
            if stage.name.trim().is_empty() || !names.insert(stage.name.as_str()) {
                return Err(format!("stage {index} must have a unique nonblank name"));
            }
            if matches!(stage.phase, Phase::Pressure)
                && stage.streaming_limit_bytes.is_none()
                && stage.host_limit_bytes.is_none()
            {
                return Err(format!(
                    "pressure stage {index} requires a GPU or host limit"
                ));
            }
        }
        Ok(script)
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Readiness<'a> {
    pub world_ready: bool,
    pub mode: &'static str,
    pub room: &'a str,
    pub translation: [f32; 3],
    pub rotation: [f32; 4],
    #[serde(skip)]
    pub flight: Option<FlightProgress>,
}

#[derive(Resource)]
pub(crate) struct PressureRoute {
    script: Script,
    started: Instant,
    frame: u64,
    stage: usize,
    ready_frames: u8,
    active: Option<ActiveStage>,
    last_flight_row: u64,
    finished: bool,
}

struct ActiveStage {
    started: Instant,
    held_frames: u64,
    snapshot: PoolSnapshot,
    host: HostSnapshot,
    host_window: HostWindow,
}

impl PressureRoute {
    pub(crate) fn ready_timeout(&self) -> Duration {
        Duration::from_millis(self.script.ready_timeout_ms.get())
    }

    pub(super) fn from_env() -> Result<Option<Self>, String> {
        let Some(path) = env::var_os(SCRIPT_ENV).map(PathBuf::from) else {
            return Ok(None);
        };
        let bytes =
            fs::read(&path).map_err(|error| format!("{SCRIPT_ENV} {}: {error}", path.display()))?;
        let script = Script::parse(&bytes)
            .map_err(|error| format!("{SCRIPT_ENV} {}: {error}", path.display()))?;
        Ok(Some(Self::new(script, Instant::now())))
    }

    fn new(script: Script, started: Instant) -> Self {
        Self {
            script,
            started,
            frame: 0,
            stage: 0,
            ready_frames: 0,
            active: None,
            last_flight_row: 0,
            finished: false,
        }
    }

    /// Observe after the streaming systems, then change the policy for the next Update.
    /// The callback returns snapshots with the newly applied limits.
    pub(super) fn step(
        &mut self,
        now: Instant,
        readiness: Readiness<'_>,
        snapshot: PoolSnapshot,
        host: HostSnapshot,
        apply_limits: impl FnOnce(
            Option<NonZeroU64>,
            Option<NonZeroU64>,
        ) -> (PoolSnapshot, HostSnapshot),
    ) -> Option<AppExit> {
        let flight_end = readiness.flight.and_then(|flight| flight.end);
        if self.finished || flight_end == Some(FlightEnd::Failed) {
            return None;
        }
        self.frame += 1;

        let eligible = readiness.flight.is_none_or(|flight| {
            flight.observation.is_some_and(|observation| {
                let fresh = observation.row > self.last_flight_row;
                self.last_flight_row = self.last_flight_row.max(observation.row);
                fresh && observation.counts_for_pressure()
            })
        });
        let stage_result =
            self.advance_stage(now, readiness, (snapshot, host), eligible, apply_limits);
        let script_complete = self.stage == self.script.stages.len();
        let error = stage_result.err().or_else(|| {
            (flight_end == Some(FlightEnd::Complete) && !script_complete)
                .then_some("terrain flight finished before memory pressure stages completed")
        });
        if let Some(error) = error {
            let mut marker = self.marker("error", now, readiness, snapshot, host);
            marker.error = Some(error);
            if readiness.flight.is_some() {
                marker.stage = self
                    .script
                    .stages
                    .get(self.stage)
                    .map(|stage| self.stage_marker(stage));
            }
            marker.emit();
            self.finished = true;
            return Some(AppExit::error());
        }
        if script_complete
            && (readiness.flight.is_none() || flight_end == Some(FlightEnd::Complete))
        {
            self.marker("complete", now, readiness, snapshot, host)
                .emit();
            self.finished = true;
            return Some(AppExit::Success);
        }
        None
    }

    fn advance_stage(
        &mut self,
        now: Instant,
        readiness: Readiness<'_>,
        (snapshot, host): (PoolSnapshot, HostSnapshot),
        eligible: bool,
        apply_limits: impl FnOnce(
            Option<NonZeroU64>,
            Option<NonZeroU64>,
        ) -> (PoolSnapshot, HostSnapshot),
    ) -> Result<(), &'static str> {
        let Some(stage) = self.script.stages.get(self.stage) else {
            return Ok(());
        };
        let flight_ended = readiness.flight.is_some_and(|flight| flight.end.is_some());
        if flight_ended && self.active.is_none() {
            return Ok(());
        }

        if self.stage == 0 && self.active.is_none() {
            let ready = readiness.world_ready
                && snapshot.texture > 0
                && snapshot.mesh > 0
                && snapshot.texture_confirmed > 0
                && snapshot.mesh_confirmed > 0
                && snapshot.reserved > snapshot.pending.saturating_add(snapshot.retiring);
            if now.duration_since(self.started) >= self.ready_timeout() {
                return Err("timed out waiting for the ordinary world and both streaming owners");
            }
            if !crate::spawn_capture::settled_for_capture(&mut self.ready_frames, ready)
                || !eligible
            {
                return Ok(());
            }
            self.marker("ready", now, readiness, snapshot, host).emit();
        }

        let Some(active) = &mut self.active else {
            if !eligible {
                return Ok(());
            }
            let (snapshot, host) =
                apply_limits(stage.streaming_limit_bytes, stage.host_limit_bytes);
            let mut marker = self.marker("start", now, readiness, snapshot, host);
            marker.stage = Some(self.stage_marker(stage));
            marker.emit();
            let mut host_window = HostWindow::default();
            host_window.observe(host, host.limit);
            self.active = Some(ActiveStage {
                started: now,
                held_frames: 0,
                snapshot,
                host,
                host_window,
            });
            return Ok(());
        };

        // Compare carried reservations to the limit actually applied at entry.
        active.host_window.observe(host, active.host.limit);
        active.held_frames += u64::from(eligible);
        let held_frames = active.held_frames;
        let held = now.duration_since(active.started);
        let hold_ms = stage.hold_ms.map_or(0, NonZeroU64::get);
        if !eligible
            || held_frames < stage.hold_frames.get()
            || held < Duration::from_millis(hold_ms)
        {
            return Ok(());
        }

        let delta = Delta::between(active.snapshot, snapshot);
        let host_window = active
            .host_window
            .finish(active.host.activity, host.activity);
        let mut marker = self.marker("end", now, readiness, snapshot, host);
        marker.stage = Some(self.stage_marker(stage));
        marker.held_frames = Some(held_frames);
        marker.held_ms = Some(held.as_millis());
        marker.delta = Some(delta);
        marker.host_window = Some(host_window);
        marker.emit();
        self.active = None;
        self.stage += 1;
        Ok(())
    }

    fn marker<'a>(
        &self,
        event: &'static str,
        now: Instant,
        readiness: Readiness<'a>,
        snapshot: PoolSnapshot,
        host: HostSnapshot,
    ) -> Marker<'a> {
        Marker {
            event,
            frame: self.frame,
            elapsed_ms: now.duration_since(self.started).as_millis(),
            snapshot,
            host,
            stage: None,
            readiness,
            flight: readiness.flight.and_then(|flight| flight.observation),
            held_frames: None,
            held_ms: None,
            delta: None,
            host_window: None,
            error: None,
        }
    }

    fn stage_marker<'a>(&self, stage: &'a Stage) -> StageMarker<'a> {
        StageMarker {
            stage: self.stage,
            name: &stage.name,
            phase: stage.phase,
            requested: stage.streaming_limit_bytes,
            requested_host: stage.host_limit_bytes,
        }
    }
}

#[derive(Serialize)]
struct Marker<'a> {
    event: &'static str,
    frame: u64,
    elapsed_ms: u128,
    #[serde(flatten)]
    snapshot: PoolSnapshot,
    host: HostSnapshot,
    #[serde(flatten)]
    stage: Option<StageMarker<'a>>,
    #[serde(flatten)]
    readiness: Readiness<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flight: Option<FlightObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    held_frames: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    held_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta: Option<Delta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host_window: Option<HostWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

impl Marker<'_> {
    fn emit(&self) {
        let json = serde_json::to_string(self).expect("pressure route marker is serializable");
        info!("memory pressure route {json}");
    }
}

#[derive(Serialize)]
struct StageMarker<'a> {
    stage: usize,
    name: &'a str,
    phase: Phase,
    requested: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_host: Option<NonZeroU64>,
}

#[derive(Serialize)]
struct Delta {
    released: u64,
    replacements: u64,
    confirmed: u64,
    texture_confirmed: u64,
    mesh_confirmed: u64,
}

impl Delta {
    fn between(start: PoolSnapshot, end: PoolSnapshot) -> Self {
        Self {
            released: end.released.saturating_sub(start.released),
            replacements: end.replacements.saturating_sub(start.replacements),
            confirmed: end.confirmed.saturating_sub(start.confirmed),
            texture_confirmed: end
                .texture_confirmed
                .saturating_sub(start.texture_confirmed),
            mesh_confirmed: end.mesh_confirmed.saturating_sub(start.mesh_confirmed),
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct HostWindow {
    #[serde(flatten)]
    activity: HostActivity,
    peak_reserved: u64,
    peak_pending: u64,
    peak_transient: u64,
    peak_post_carry_reserved: u64,
    #[serde(skip)]
    carry_cleared: bool,
}

impl HostWindow {
    fn observe(&mut self, host: HostSnapshot, opening_limit: u64) {
        self.peak_reserved = self.peak_reserved.max(host.reserved);
        self.peak_pending = self.peak_pending.max(host.pending);
        self.peak_transient = self.peak_transient.max(host.pending + host.uploading);
        self.carry_cleared |= host.reserved <= opening_limit;
        if self.carry_cleared {
            self.peak_post_carry_reserved = self.peak_post_carry_reserved.max(host.reserved);
        }
    }

    fn finish(mut self, start: HostActivity, end: HostActivity) -> Self {
        self.activity = HostActivity {
            admitted_bytes: end.admitted_bytes - start.admitted_bytes,
            denied_attempts: end.denied_attempts.saturating_sub(start.denied_attempts),
            upload_completed_bytes: end.upload_completed_bytes - start.upload_completed_bytes,
        };
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::FlightSegment;

    const SCRIPT: &str = r#"{
        "ready_timeout_ms":1000,
        "stages":[
            {"name":"control","phase":"baseline","streaming_limit_bytes":null,"hold_frames":2,"hold_ms":20},
            {"name":"shrink","phase":"pressure","streaming_limit_bytes":32,"hold_frames":1}
        ]
    }"#;

    const READY: Readiness<'static> = Readiness {
        world_ready: true,
        mode: "game",
        room: "room",
        translation: [0.0; 3],
        rotation: [0.0, 0.0, 0.0, 1.0],
        flight: None,
    };

    const SNAPSHOT: PoolSnapshot = PoolSnapshot {
        limit: 100,
        hard_limit: 100,
        reserved: 80,
        pinned: 0,
        pending: 0,
        retiring: 0,
        released: 0,
        replacements: 0,
        texture: 40,
        mesh: 40,
        texture_coverage_need: 0,
        mesh_coverage_need: 0,
        confirmed: 80,
        texture_confirmed: 40,
        mesh_confirmed: 40,
        owners: [
            owner(super::super::Consumer::Texture, 40),
            owner(super::super::Consumer::Mesh, 40),
            owner(super::super::Consumer::Reflection, 0),
            owner(super::super::Consumer::Terrain, 0),
            owner(super::super::Consumer::Shadow, 0),
            owner(super::super::Consumer::Vegetation, 0),
            owner(super::super::Consumer::StaticModel, 0),
            owner(super::super::Consumer::Records, 0),
        ],
    };

    const fn owner(
        consumer: super::super::Consumer,
        bytes: u64,
    ) -> super::super::ledger::OwnerSnapshot {
        super::super::ledger::OwnerSnapshot {
            consumer,
            reserved: bytes,
            coverage_need: 0,
            confirmed: bytes,
        }
    }

    const HOST: HostSnapshot = HostSnapshot {
        limit: 80,
        unified_limit: None,
        unified_hard_limit: None,
        reserved: 40,
        pending: 12,
        uploading: 4,
        retained: 24,
        retiring: 6,
        committed: 8,
        activity: HostActivity {
            admitted_bytes: 0,
            denied_attempts: 0,
            upload_completed_bytes: 0,
        },
    };

    fn flight_frame(
        row: u64,
        segment: FlightSegment,
        motion: &'static str,
        end: Option<FlightEnd>,
    ) -> Readiness<'static> {
        Readiness {
            flight: Some(FlightProgress {
                observation: Some(FlightObservation {
                    row,
                    elapsed_ms: row as f64 * 10.0,
                    segment,
                    direction: "east",
                    motion,
                    distance_meters: if motion == "accepted" { 1.0 } else { 0.0 },
                }),
                end,
            }),
            ..READY
        }
    }

    #[test]
    fn combined_flight_counts_new_accepted_rows_and_waits_for_both_parts() {
        let started = Instant::now();
        let at = |ms| started + Duration::from_millis(ms);
        let mut route = PressureRoute::new(Script::parse(SCRIPT.as_bytes()).unwrap(), started);
        let no_change = |_, _| panic!("unexpected stage start");
        for row in 1..=3 {
            let frame = flight_frame(row, FlightSegment::Startup, "startup", None);
            assert_eq!(route.step(at(row), frame, SNAPSHOT, HOST, no_change), None);
        }
        let moving = FlightSegment::Flight { lap: 1, leg: 1 };
        let accepted = |row| flight_frame(row, moving, "accepted", None);
        let started_control = route.step(at(4), accepted(4), SNAPSHOT, HOST, |gpu, host| {
            assert_eq!((gpu, host), (None, None));
            (SNAPSHOT, HOST)
        });
        assert_eq!(started_control, None);
        assert_eq!(
            route.step(at(12), accepted(4), SNAPSHOT, HOST, no_change),
            None
        );
        let held = flight_frame(5, moving, "held", None);
        assert_eq!(route.step(at(15), held, SNAPSHOT, HOST, no_change), None);
        let mut rotated = accepted(6);
        rotated
            .flight
            .as_mut()
            .unwrap()
            .observation
            .as_mut()
            .unwrap()
            .distance_meters = 0.0;
        assert_eq!(route.step(at(16), rotated, SNAPSHOT, HOST, no_change), None);
        assert_eq!(
            route.step(at(24), accepted(7), SNAPSHOT, HOST, no_change),
            None
        );
        assert_eq!(route.active.as_ref().unwrap().held_frames, 1);
        assert_eq!(
            route.step(at(25), accepted(8), SNAPSHOT, HOST, no_change),
            None
        );
        assert_eq!(route.stage, 1);
        let start_shrink = route.step(at(26), accepted(9), SNAPSHOT, HOST, |gpu, host| {
            assert_eq!((gpu, host), (NonZeroU64::new(32), None));
            (SNAPSHOT, HOST)
        });
        assert_eq!(start_shrink, None);
        assert_eq!(
            route.step(at(27), accepted(10), SNAPSHOT, HOST, no_change),
            None
        );
        assert_eq!(route.stage, route.script.stages.len());
        let finished = flight_frame(11, moving, "stationary", Some(FlightEnd::Complete));
        assert_eq!(
            route.step(at(28), finished, SNAPSHOT, HOST, no_change),
            Some(AppExit::Success)
        );
        assert_eq!(
            route.step(at(29), finished, SNAPSHOT, HOST, no_change),
            None
        );

        let marker =
            serde_json::to_value(route.marker("end", at(28), finished, SNAPSHOT, HOST)).unwrap();
        assert_eq!(marker["flight"]["row"], 11);
        assert_eq!(marker["flight"]["lap"], 1);
        assert_eq!(marker["flight"]["leg"], 1);
        assert_eq!(marker["flight"]["motion"], "stationary");
        assert_eq!(marker["flight"]["distance_meters"], 0.0);
        let ordinary =
            serde_json::to_value(route.marker("end", at(28), READY, SNAPSHOT, HOST)).unwrap();
        assert!(ordinary.get("flight").is_none());
    }

    #[test]
    fn standing_flight_must_finish_its_pressure_plan_before_success() {
        let started = Instant::now();
        let mut route = PressureRoute::new(Script::parse(SCRIPT.as_bytes()).unwrap(), started);
        let standing = FlightSegment::Standing { hold: 1 };
        let at = |row| started + Duration::from_millis(row);
        let apply = |_, _| (SNAPSHOT, HOST);
        for row in 1..=4 {
            let frame = flight_frame(row, standing, "stationary", None);
            assert_eq!(route.step(at(row), frame, SNAPSHOT, HOST, apply), None);
        }
        assert!(route.active.is_some());
        let finishing = flight_frame(5, standing, "stationary", Some(FlightEnd::Complete));
        assert_eq!(
            route.step(at(5), finishing, SNAPSHOT, HOST, apply),
            Some(AppExit::error())
        );
        assert_eq!(route.stage, 0);
    }

    #[test]
    fn final_standing_observation_can_complete_the_last_pressure_stage() {
        let started = Instant::now();
        let mut script = Script::parse(SCRIPT.as_bytes()).unwrap();
        script.stages.remove(0);
        let mut route = PressureRoute::new(script, started);
        let standing = FlightSegment::Standing { hold: 6 };
        let apply = |_, _| (SNAPSHOT, HOST);
        for row in 1..=4 {
            let frame = flight_frame(row, standing, "stationary", None);
            assert_eq!(route.step(started, frame, SNAPSHOT, HOST, apply), None);
        }
        let last = flight_frame(5, standing, "stationary", Some(FlightEnd::Complete));
        assert_eq!(
            route.step(started, last, SNAPSHOT, HOST, apply),
            Some(AppExit::Success)
        );
    }

    #[test]
    fn rejects_invalid_stage_plans() {
        for (old, new) in [
            (r#""name":"shrink""#, r#""name":"control""#),
            (r#""name":"shrink""#, r#""name":" ""#),
            (r#""hold_frames":1"#, r#""hold_frames":0"#),
            (
                r#""streaming_limit_bytes":32"#,
                r#""streaming_limit_bytes":null"#,
            ),
            (r#""streaming_limit_bytes":null,"#, ""),
            (r#""hold_frames":1"#, r#""hold_frames":1,"unknown":true"#),
            (
                r#""hold_frames":1"#,
                r#""hold_frames":1,"host_limit_bytes":0"#,
            ),
        ] {
            assert!(Script::parse(SCRIPT.replace(old, new).as_bytes()).is_err());
        }
        assert!(Script::parse(br#"{"ready_timeout_ms":1000,"stages":[]}"#).is_err());
    }

    #[test]
    fn applies_each_cap_after_readiness_and_observes_both_hold_minima() {
        let started = Instant::now();
        let mut route = PressureRoute::new(Script::parse(SCRIPT.as_bytes()).unwrap(), started);
        let at = |ms| started + Duration::from_millis(ms);
        let no_change = |_, _| panic!("unexpected cap application");

        for ms in 0..3 {
            assert_eq!(route.step(at(ms), READY, SNAPSHOT, HOST, no_change), None);
        }
        assert_eq!(
            route.step(at(3), READY, SNAPSHOT, HOST, |gpu_limit, host_limit| {
                assert_eq!((gpu_limit, host_limit), (None, None));
                (SNAPSHOT, HOST)
            }),
            None
        );
        assert_eq!(route.step(at(4), READY, SNAPSHOT, HOST, no_change), None);
        assert_eq!(route.step(at(5), READY, SNAPSHOT, HOST, no_change), None);
        assert_eq!(route.stage, 0);
        assert_eq!(route.step(at(23), READY, SNAPSHOT, HOST, no_change), None);
        assert_eq!(route.stage, 1);

        let capped = PoolSnapshot {
            limit: 32,
            hard_limit: 32,
            ..SNAPSHOT
        };
        assert_eq!(
            route.step(at(24), READY, SNAPSHOT, HOST, |gpu_limit, host_limit| {
                assert_eq!((gpu_limit, host_limit), (NonZeroU64::new(32), None));
                (capped, HOST)
            }),
            None
        );
        assert_eq!(
            route.step(at(25), READY, capped, HOST, no_change),
            Some(AppExit::Success)
        );
        assert_eq!(route.step(at(26), READY, capped, HOST, no_change), None);
    }

    #[test]
    fn applies_host_only_pressure_and_reports_it_separately_from_gpu_residency() {
        let script = Script::parse(
            br#"{
                "ready_timeout_ms":1000,
                "stages":[
                    {"name":"host","phase":"pressure","streaming_limit_bytes":null,"host_limit_bytes":32,"hold_frames":1},
                    {"name":"recover","phase":"recovery","streaming_limit_bytes":null,"host_limit_bytes":null,"hold_frames":1}
                ]
            }"#,
        )
        .unwrap();
        let started = Instant::now();
        let mut route = PressureRoute::new(script, started);
        let no_change = |_, _| panic!("unexpected cap application");
        let capped = HostSnapshot { limit: 32, ..HOST };

        for _ in 0..3 {
            assert_eq!(route.step(started, READY, SNAPSHOT, HOST, no_change), None);
        }
        assert_eq!(
            route.step(started, READY, SNAPSHOT, HOST, |gpu_limit, host_limit| {
                assert_eq!((gpu_limit, host_limit), (None, NonZeroU64::new(32)));
                (SNAPSHOT, capped)
            }),
            None
        );

        let mut marker = route.marker("start", started, READY, SNAPSHOT, capped);
        marker.stage = Some(route.stage_marker(&route.script.stages[0]));
        let json = serde_json::to_value(marker).unwrap();
        assert!(json["requested"].is_null());
        assert_eq!(json["limit"], 100);
        assert_eq!(json["reserved"], 80);
        assert_eq!(json["requested_host"], 32);
        assert_eq!(json["host"]["limit"], 32);
        assert_eq!(json["host"]["reserved"], 40);

        assert_eq!(
            route.step(started, READY, SNAPSHOT, capped, no_change),
            None
        );
        assert_eq!(
            route.step(started, READY, SNAPSHOT, capped, |gpu_limit, host_limit| {
                assert_eq!((gpu_limit, host_limit), (None, None));
                (SNAPSHOT, HOST)
            }),
            None
        );
        assert_eq!(
            route.step(started, READY, SNAPSHOT, HOST, no_change),
            Some(AppExit::Success)
        );
    }

    #[test]
    fn host_window_reports_admission_vetoes_carry_and_upload_completion() {
        use super::super::ledger::{BackingKind, Consumer, Pool};

        let pool = Pool::new(100);
        pool.observe_host_activity();
        let texture = pool.account(Consumer::Texture, BackingKind::Dedicated);
        let mut old = texture.reserve_staged(1, 40, 30).unwrap();
        let old_upload = old.confirm_upload(10, 10).unwrap();
        pool.set_memory_limits(100, 100, 32, None);
        let start = pool.host_snapshot();
        let mut window = HostWindow::default();
        window.observe(start, start.limit);
        assert_eq!(window.peak_post_carry_reserved, 0);

        assert_eq!(texture.host_headroom(1, false), 0);
        assert!(texture.reserve_staged(100, 4, 4).is_none());
        assert_eq!(pool.host_snapshot().activity.denied_attempts, 0);
        assert!(texture.reserve_staged(1, 4, 4).is_none());
        assert_eq!(pool.host_snapshot().activity.upload_completed_bytes, 0);

        drop(old_upload); // Model the queue consuming the mapped upload.
        window.observe(pool.host_snapshot(), start.limit);
        texture.note_host_candidate_denial(20); // A fitting candidate isn't denied.
        texture.note_host_candidate_denial(23);
        let mut next = texture.reserve_staged(1, 20, 14).unwrap();
        window.observe(pool.host_snapshot(), start.limit);
        let next_upload = next.confirm_upload(4, 4).unwrap();
        window.observe(pool.host_snapshot(), start.limit);
        drop(next_upload);
        let end = pool.host_snapshot();
        window.observe(end, start.limit);

        let now = Instant::now();
        let route = PressureRoute::new(Script::parse(SCRIPT.as_bytes()).unwrap(), now);
        let mut marker = route.marker("end", now, READY, SNAPSHOT, end);
        marker.host_window = Some(window.finish(start.activity, end.activity));
        let json = serde_json::to_value(marker).unwrap();
        assert_eq!(json["host"]["admitted_bytes"], 60);
        assert_eq!(json["host"]["denied_attempts"], 2);
        assert_eq!(json["host"]["upload_completed_bytes"], 44);
        assert_eq!(
            json["host_window"],
            serde_json::json!({
                "admitted_bytes": 20,
                "denied_attempts": 2,
                "upload_completed_bytes": 44,
                "peak_reserved": 40,
                "peak_pending": 20,
                "peak_transient": 30,
                "peak_post_carry_reserved": 30,
            })
        );
    }

    #[test]
    fn never_applies_a_cap_if_one_stream_has_only_pending_reservations() {
        let started = Instant::now();
        let mut route = PressureRoute::new(Script::parse(SCRIPT.as_bytes()).unwrap(), started);
        let pending = PoolSnapshot {
            pending: 40,
            confirmed: 40,
            mesh_confirmed: 0,
            ..SNAPSHOT
        };
        let no_change = |_, _| panic!("unexpected cap application");
        for _ in 0..4 {
            assert_eq!(route.step(started, READY, pending, HOST, no_change), None);
        }
        let deadline = started + Duration::from_millis(1000);
        assert_eq!(
            route.step(deadline, READY, pending, HOST, no_change),
            Some(AppExit::error())
        );
    }
}
