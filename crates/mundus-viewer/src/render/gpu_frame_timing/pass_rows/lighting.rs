//! Per-recording union on one confirmed queue submission. Raw ticks are integers
//! until the consumer applies the captured nanosecond period.
use crate::rtgi::timing::{Frame, Stage};
use bevy::render::diagnostic::{RawGpuSpan, RawGpuSpans};

fn complete(frame: &RawGpuSpans, submission_confirmed: bool) -> Result<(), &'static str> {
    if frame.status != "mapped" || frame.spans.is_empty() {
        return Err("unobserved");
    }
    if frame.omitted != 0 {
        return Err("omitted_spans");
    }
    if !submission_confirmed {
        return Err("unconfirmed_submission");
    }
    if !frame.period_ns.is_finite() || frame.period_ns <= 0.0 {
        return Err("invalid_period");
    }
    Ok(())
}

fn interval(span: &RawGpuSpan, invalid: &'static str) -> Result<(u64, u64), &'static str> {
    match (span.status, span.begin, span.end) {
        ("ok", Some(begin), Some(end)) if begin != 0 && end > begin => Ok((begin, end)),
        _ => Err(invalid),
    }
}

pub(super) fn environment_ticks(
    frame: &RawGpuSpans,
    submission: bool,
) -> Result<u64, &'static str> {
    complete(frame, submission)?;
    let mut values = frame
        .spans
        .iter()
        .filter(|span| span.pending_owner == Some("environment_map_filter"))
        .map(|span| interval(span, "invalid_environment_timestamp"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(union_ticks(&mut values))
}

/// The pair contains RTGI command intervals and their union with the tagged environment filters.
/// A zero needs a producer visit even when the callback contains unrelated valid intervals.
pub(super) fn rtgi_ticks(
    frame: &RawGpuSpans,
    submission: bool,
    producer: Frame,
    environment_action: &str,
) -> Result<(u64, Result<u64, &'static str>), &'static str> {
    complete(frame, submission)?;
    if !producer.enabled {
        return Err("rtgi_disabled");
    }
    if !producer.update_seen {
        return Err("rtgi_update_unobserved");
    }
    if !frame
        .spans
        .iter()
        .any(|s| s.status == "ok" && matches!((s.begin, s.end), (Some(b),Some(e)) if b>0 && e>b))
    {
        return Err("no_valid_timestamps");
    }
    if producer.retire_required && !producer.retire_seen {
        return Err("rtgi_retire_unobserved");
    }
    let mut seen = [0u32; Stage::ALL.len()];
    let mut intervals = Vec::new();
    for span in &frame.spans {
        let Some(stage) = Stage::ALL
            .into_iter()
            .find(|s| span.pending_owner == Some(s.label()))
        else {
            continue;
        };
        if span.job_id.is_none() {
            return Err("rtgi_job_unobserved");
        }
        seen[stage as usize] += 1;
        intervals.push(interval(span, "invalid_rtgi_timestamp")?);
    }
    if seen != producer.expected {
        return Err("rtgi_span_count_mismatch");
    }
    let rtgi = union_ticks(&mut intervals);
    let combined = (|| {
        let mut has_environment = false;
        for span in &frame.spans {
            if span.pending_owner == Some("environment_map_filter") {
                has_environment = true;
                intervals.push(interval(span, "invalid_environment_timestamp")?);
            }
        }
        if !has_environment && environment_action != "reused" {
            return Err("environment_filter_unobserved");
        }
        Ok(union_ticks(&mut intervals))
    })();
    Ok((rtgi, combined))
}

fn union_ticks(intervals: &mut [(u64, u64)]) -> u64 {
    intervals.sort_unstable();
    let mut frontier = 0;
    let mut ticks = 0;
    for &(begin, end) in intervals.iter() {
        ticks += end.saturating_sub(frontier.max(begin));
        frontier = frontier.max(end);
    }
    ticks
}
#[cfg(test)]
mod tests {
    use super::*;
    use bevy::render::diagnostic::RawGpuSpan;

    fn span(owner: Option<&'static str>, begin: u64, end: u64) -> RawGpuSpan {
        RawGpuSpan {
            ordinal: 0,
            pending_owner: owner,
            job_id: None,
            path: "any path".into(),
            kind: "compute",
            begin: Some(begin),
            end: Some(end),
            status: "ok",
        }
    }

    #[test]
    fn producer_visits_and_job_scopes_gate_zero_and_combined_coverage() {
        let mut f = RawGpuSpans {
            status: "mapped",
            period_ns: 1.0,
            omitted: 0,
            spans: vec![
                span(None, 1, 100),
                span(Some("environment_map_filter"), 10, 30),
            ],
        };
        let mut owner = Frame::default();
        assert_eq!(
            rtgi_ticks(&f, true, owner, "baseline"),
            Err("rtgi_disabled")
        );
        owner.enabled = true;
        assert_eq!(
            rtgi_ticks(&f, true, owner, "baseline"),
            Err("rtgi_update_unobserved")
        );
        owner.update_seen = true;
        owner.retire_required = true;
        assert_eq!(
            rtgi_ticks(&f, true, owner, "baseline"),
            Err("rtgi_retire_unobserved")
        );
        owner.retire_seen = true;
        assert_eq!(rtgi_ticks(&f, true, owner, "baseline"), Ok((0, Ok(20))));
        owner.expected[Stage::Trace as usize] = 1;
        assert_eq!(
            rtgi_ticks(&f, true, owner, "baseline"),
            Err("rtgi_span_count_mismatch")
        );
        let dispatch = span(Some(Stage::Trace.label()), 20, 50);
        f.spans.push(dispatch);
        assert_eq!(
            rtgi_ticks(&f, true, owner, "baseline"),
            Err("rtgi_job_unobserved")
        );
        f.spans.last_mut().unwrap().job_id = Some(89);
        assert_eq!(rtgi_ticks(&f, true, owner, "baseline"), Ok((30, Ok(40))));
        f.spans
            .retain(|s| s.pending_owner != Some("environment_map_filter"));
        assert_eq!(
            rtgi_ticks(&f, true, owner, "unready"),
            Ok((30, Err("environment_filter_unobserved")))
        );
        assert_eq!(rtgi_ticks(&f, true, owner, "reused"), Ok((30, Ok(30))));
        f.spans.last_mut().unwrap().end = None;
        assert_eq!(
            rtgi_ticks(&f, true, owner, "reused"),
            Err("invalid_rtgi_timestamp")
        );
    }

    #[test]
    fn union_preserves_large_ticks_and_counts_nested_duplicate_and_touching_spans_once() {
        let t = (1 << 61) + 3;
        let owner = Some("environment_map_filter");
        let mut frame = RawGpuSpans {
            status: "mapped",
            period_ns: 0.5,
            omitted: 0,
            spans: vec![
                span(owner, t + 20, t + 23),
                span(owner, t + 5, t + 11),
                span(owner, t, t + 9),
                span(owner, t, t + 9),
                span(owner, t + 11, t + 15),
                span(None, t, t + 100),
            ],
        };
        assert_eq!(environment_ticks(&frame, true), Ok(18));
        assert_eq!(
            environment_ticks(&frame, false),
            Err("unconfirmed_submission")
        );
        frame.omitted = 1;
        assert_eq!(environment_ticks(&frame, true), Err("omitted_spans"));
        frame.omitted = 0;
        frame.spans[0].status = "timestamp_query_capacity";
        assert_eq!(
            environment_ticks(&frame, true),
            Err("invalid_environment_timestamp")
        );
        frame.spans.retain(|s| s.pending_owner.is_none());
        assert_eq!(environment_ticks(&frame, true), Ok(0));
        frame.spans.clear();
        assert_eq!(environment_ticks(&frame, true), Err("unobserved"));
    }
}
