//! Optional copy of the recorder timestamp readback, including opt-in producer intervals.
use std::sync::atomic::{AtomicU8, Ordering};

/// Main-world camera identity captured while its actual schedule was running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RawGpuView {
    pub role: &'static str,
    pub camera: u64,
    pub eye: Option<u64>,
    pub generation: Option<u64>,
}

/// One closed recorder span. Ordinals are closure order, not GPU execution order.
#[derive(Debug)]
pub struct RawGpuSpan {
    pub view: Option<RawGpuView>,
    pub ordinal: usize,
    /// Subsystem explicitly recorded on a pending command encoder by its producer.
    pub pending_owner: Option<&'static str>,
    /// Producer-supplied generation of the job that encoded this interval.
    pub job_id: Option<u64>,
    pub path: String,
    pub kind: &'static str,
    pub begin: Option<u64>,
    pub end: Option<u64>,
    pub status: &'static str,
}

/// Exact values for the recorder frame to which the caller attached its callback.
#[derive(Debug)]
pub struct RawGpuSpans {
    pub status: &'static str,
    pub period_ns: f32,
    pub omitted: usize,
    pub spans: Vec<RawGpuSpan>,
}

pub(super) type RawCallback = Box<dyn FnOnce(RawGpuSpans) + Send + Sync>;

#[derive(Debug, PartialEq)]
pub(super) enum MapPoll {
    Pending,
    Mapped,
    Failed,
}

pub(super) fn map_poll(state: &AtomicU8, raw: &mut Option<RawCallback>, period: f32) -> MapPoll {
    match state.load(Ordering::Acquire) {
        0 => MapPoll::Pending,
        1 => MapPoll::Mapped,
        _ => {
            state.store(0, Ordering::Release);
            if let Some(raw) = raw.take() {
                raw(RawGpuSpans::empty("map_error", period));
            }
            MapPoll::Failed
        }
    }
}

pub(super) fn tick_status(
    begin: Option<u64>,
    end: Option<u64>,
    period: f32,
    missing_reason: &'static str,
) -> &'static str {
    match (begin, end) {
        (Some(b), Some(e)) if b > 0 && e > b && period.is_finite() && period > 0.0 => "ok",
        (Some(_), Some(_)) => "invalid_ticks",
        _ => missing_reason,
    }
}

impl RawGpuSpans {
    pub(super) fn empty(status: &'static str, period_ns: f32) -> Self {
        Self {
            status,
            period_ns,
            omitted: 0,
            spans: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn failed_maps_retire_once_with_or_without_a_tag_and_the_frame_can_be_reused() {
        for tagged in [false, true] {
            let (tx, rx) = channel();
            let mut raw: Option<RawCallback> = tagged.then(|| {
                Box::new(move |s: RawGpuSpans| tx.send((s.status, s.period_ns)).unwrap())
                    as RawCallback
            });
            let state = AtomicU8::new(0);
            assert_eq!(map_poll(&state, &mut raw, 0.5), MapPoll::Pending);
            state.store(2, Ordering::Release);
            assert_eq!(map_poll(&state, &mut raw, 0.5), MapPoll::Failed);
            assert!(raw.is_none());
            assert_eq!(rx.try_recv().ok(), tagged.then_some(("map_error", 0.5)));
            assert_eq!(map_poll(&state, &mut raw, 0.5), MapPoll::Pending);
            state.store(1, Ordering::Release);
            assert_eq!(map_poll(&state, &mut raw, 0.5), MapPoll::Mapped);
        }
    }

    #[test]
    fn partially_available_and_invalid_timestamps_keep_distinct_statuses() {
        for missing in [
            "unsupported_timestamps",
            "unsupported_encoder_timestamps",
            "unsupported_pass_timestamps",
            "timestamp_query_capacity",
        ] {
            assert_eq!(tick_status(Some(5), None, 1.0, missing), missing);
            assert_eq!(tick_status(None, None, 1.0, missing), missing);
        }
        assert_eq!(
            tick_status(Some(0), Some(9), 1.0, "missing"),
            "invalid_ticks"
        );
        assert_eq!(
            tick_status(Some(11), Some(9), 1.0, "missing"),
            "invalid_ticks"
        );
        assert_eq!(
            tick_status(Some(9), Some(11), f32::NAN, "missing"),
            "invalid_ticks"
        );
        assert_eq!(
            tick_status(Some(1 << 61), Some((1 << 61) + 1), 0.5, "missing"),
            "ok"
        );
    }
}
