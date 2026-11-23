//! Admission feedback for tile encoder intervals on the confirmed render submission.

use super::micros;
use bevy::{
    log::info,
    prelude::Resource,
    render::{diagnostic::RawGpuSpans, renderer::QueueSubmitSnapshot},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) const TILE_OWNER: &str = "shadow_atlas_chunk";
// Bound metadata even if the global raw recorder stalls, omits spans, or exits.
const MAX_PENDING: usize = 256;

#[derive(Clone, Copy, Debug)]
pub(crate) enum TilePass {
    Clear,
    Load,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TileEnvelopeFloors([Duration; 2]);

impl TileEnvelopeFloors {
    pub(crate) fn charge(self, pass: TilePass, body: Duration) -> Duration {
        body.max(self.0[pass as usize])
    }
}

#[derive(Clone, Default, Resource)]
pub(crate) struct TileEnvelopeCalibration(Arc<Mutex<Calibration>>);

struct Issue {
    app_frame: u32,
    job: u64,
    pass: TilePass,
    charge: Duration,
}

#[derive(Default)]
struct Calibration {
    pending: VecDeque<Issue>,
    floors: TileEnvelopeFloors,
    covered: u64,
    overruns: u64,
    missing: u64,
}

impl TileEnvelopeCalibration {
    pub(crate) fn floors(&self) -> TileEnvelopeFloors {
        self.0.lock().expect("tile encoder calibration").floors
    }

    pub(crate) fn issued(&self, app_frame: u32, job: u64, pass: TilePass, charge: Duration) {
        let mut state = self.0.lock().expect("tile encoder calibration");
        if state.pending.len() == MAX_PENDING {
            let lost = state.pending.pop_front().expect("full receipt window");
            state.missing += 1;
            info!(
                app_frame = lost.app_frame,
                job = lost.job,
                pass = ?lost.pass,
                "lighting tile encoder receipt expired"
            );
        }
        state.pending.push_back(Issue {
            app_frame,
            job,
            pass,
            charge,
        });
    }

    pub(crate) fn observe(
        &self,
        app_frame: u32,
        submission: Result<QueueSubmitSnapshot, &'static str>,
        raw: Option<&RawGpuSpans>,
    ) {
        let mut state = self.0.lock().expect("tile encoder calibration");
        let mut i = 0;
        while i < state.pending.len() {
            if state.pending[i].app_frame != app_frame {
                i += 1;
                continue;
            }
            let issue = state.pending.remove(i).expect("matching receipt frame");
            let measured = raw.and_then(|frame| owner_cost(frame, issue.job));
            if let (Ok(submit), Some(actual)) = (submission, measured) {
                let overrun = actual > issue.charge;
                state.covered += 1;
                state.overruns += u64::from(overrun);
                let class = issue.pass as usize;
                let floor = state.floors.0[class].max(actual);
                state.floors.0[class] = floor;
                info!(
                    app_frame, job = issue.job, pass = ?issue.pass, queue = submit.queue_id,
                    submission = submit.submitted, charged_us = micros(issue.charge),
                    actual_us = micros(actual), floor_us = micros(floor), overrun,
                    within_charge = state.covered - state.overruns,
                    overruns = state.overruns, missing = state.missing,
                    "lighting tile encoder receipt"
                );
            } else {
                state.missing += 1;
                info!(
                    app_frame, job = issue.job, pass = ?issue.pass,
                    submission = ?submission, raw_status = raw.map(|frame| frame.status),
                    missing = state.missing,
                    "lighting tile encoder receipt unavailable"
                );
            }
        }
    }
}

fn owner_cost(raw: &RawGpuSpans, job: u64) -> Option<Duration> {
    let period = f64::from(raw.period_ns);
    if !period.is_finite() || period <= 0.0 {
        return None;
    }
    let mut matches = raw.spans.iter().filter(|span| {
        span.pending_owner == Some(TILE_OWNER) && span.job_id == Some(job) && span.kind == "encoder"
    });
    let span = matches.next()?;
    if matches.next().is_some() || span.status != "ok" {
        return None;
    }
    let (begin, end) = span.begin.zip(span.end)?;
    let ns = (end.checked_sub(begin)? as f64 * period).ceil();
    (begin > 0 && ns > 0.0 && ns < u64::MAX as f64).then(|| Duration::from_nanos(ns as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::LightingUpdateMode, render::shared_updates::Allowance};
    use bevy::render::diagnostic::RawGpuSpan;

    fn mapped(job: u64, nanos: u64) -> RawGpuSpans {
        RawGpuSpans {
            status: "mapped",
            period_ns: 1.0,
            omitted: 0,
            spans: vec![RawGpuSpan {
                view: None,
                ordinal: 0,
                pending_owner: Some(TILE_OWNER),
                job_id: Some(job),
                path: TILE_OWNER.into(),
                kind: "encoder",
                begin: Some(1_000),
                end: Some(1_000 + nanos),
                status: "ok",
            }],
        }
    }

    fn submitted(submitted: u64) -> QueueSubmitSnapshot {
        QueueSubmitSnapshot {
            queue_id: 1,
            submitted,
        }
    }

    #[test]
    fn exact_receipts_count_misses_and_keep_clear_and_load_independent() {
        let us = Duration::from_micros;
        let calibration = TileEnvelopeCalibration::default();
        calibration.issued(338, 12, TilePass::Clear, us(153));
        calibration.issued(339, 13, TilePass::Load, us(130));
        calibration.observe(339, Ok(submitted(676)), Some(&mapped(13, 23_040)));
        calibration.observe(337, Ok(submitted(674)), Some(&mapped(12, 999_000)));
        calibration.observe(338, Ok(submitted(675)), Some(&mapped(12, 258_048)));
        calibration.issued(340, 14, TilePass::Clear, us(260));
        calibration.observe(340, Ok(submitted(677)), Some(&mapped(14, 20_000)));

        let floors = calibration.floors();
        assert_eq!(
            floors.charge(TilePass::Clear, us(100)),
            Duration::from_nanos(258_048)
        );
        assert_eq!(floors.charge(TilePass::Load, us(100)), us(100));
        assert_eq!(
            floors.charge(TilePass::Load, Duration::ZERO),
            Duration::from_nanos(23_040)
        );
        let state = calibration.0.lock().unwrap();
        assert_eq!((state.covered, state.overruns, state.missing), (3, 1, 0));
        assert!(state.pending.is_empty());
    }

    #[test]
    fn invalid_owner_or_submission_cannot_learn_a_cost() {
        let calibration = TileEnvelopeCalibration::default();
        let mut other_owner = mapped(12, 320_000);
        other_owner.spans[0].pending_owner = Some("unrelated");
        calibration.issued(338, 12, TilePass::Clear, Duration::from_micros(153));
        calibration.observe(338, Ok(submitted(675)), Some(&other_owner));
        calibration.issued(339, 13, TilePass::Clear, Duration::from_micros(153));
        calibration.observe(339, Err("multiple_submits"), Some(&mapped(13, 350_000)));
        let state = calibration.0.lock().unwrap();
        assert_eq!((state.covered, state.overruns, state.missing), (0, 0, 2));
        assert_eq!(
            state.floors.charge(TilePass::Clear, Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn learned_floor_holds_no_unserviceable_share_and_receipt_refunds_nothing() {
        let us = Duration::from_micros;
        let calibration = TileEnvelopeCalibration::default();
        calibration.issued(338, 12, TilePass::Clear, us(153));
        calibration.observe(338, Ok(submitted(675)), Some(&mapped(12, 258_048)));
        let pooled = LightingUpdateMode::Pooled;
        let minimum = calibration.floors().charge(TilePass::Clear, us(110));
        let mut small = Allowance {
            available: us(170),
            tile_min: minimum,
            ..Default::default()
        };
        assert_eq!(small.trace_grant(pooled, us(150)), us(170));

        let mut both = Allowance {
            available: us(500),
            tile_min: minimum,
            ..Default::default()
        };
        assert_eq!(both.trace_grant(pooled, us(300)), us(500));
        both.trace_encoded = us(300);
        assert!(both.next_prefers_tile());
        let mut next = Allowance {
            available: us(500),
            tile_min: minimum,
            prefer_tile: both.next_prefers_tile(),
            ..Default::default()
        };
        assert!(next.trace_grant(pooled, us(300)) < us(300));
        next.tile_encoded = minimum;
        let remainder = next.tile_grant(pooled);
        assert!(minimum > remainder);
        calibration.issued(340, 14, TilePass::Clear, minimum);
        calibration.observe(340, Ok(submitted(677)), Some(&mapped(14, 20_000)));
        assert_eq!(next.tile_grant(pooled), remainder);
        assert!(!next.next_prefers_tile());
    }
}
