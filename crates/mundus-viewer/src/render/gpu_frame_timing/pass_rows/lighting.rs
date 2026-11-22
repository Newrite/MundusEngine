//! Per-recording union on one confirmed queue submission. Raw ticks are integers
//! until the consumer applies the captured nanosecond period.
use bevy::render::diagnostic::RawGpuSpans;

pub(super) fn environment_ticks(
    frame: &RawGpuSpans,
    submission_confirmed: bool,
) -> Result<u64, &'static str> {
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
    let mut intervals = Vec::new();
    for span in &frame.spans {
        if span.pending_owner != Some("environment_map_filter") {
            continue;
        }
        match (span.status, span.begin, span.end) {
            ("ok", Some(begin), Some(end)) if begin != 0 && end > begin => {
                intervals.push((begin, end))
            }
            _ => return Err("invalid_environment_timestamp"),
        }
    }
    Ok(union_ticks(&mut intervals))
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
            view: None,
            ordinal: 0,
            pending_owner: owner,
            path: "any path".into(),
            kind: "compute",
            begin: Some(begin),
            end: Some(end),
            status: "ok",
        }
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
