//! Host-time admission and outstanding staging capacity for cooked GPU copies.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) struct WriteBudget {
    pub max_write_bytes: usize,
    pub max_write_cpu: Duration,
    pub in_flight_bytes: usize,
    pub deadline: Option<Instant>,
}

impl WriteBudget {
    pub fn next_write(&self, outstanding: usize, now: Instant) -> Option<usize> {
        if let Some(deadline) = self.deadline
            && now.checked_add(self.max_write_cpu)? > deadline
        {
            return None;
        }
        let bytes = self
            .in_flight_bytes
            .saturating_sub(outstanding)
            .min(self.max_write_bytes);
        (bytes >= 4).then_some(bytes - bytes % 4)
    }
}

#[derive(Default)]
pub(super) struct UploadQueue {
    unsubmitted: usize,
    in_flight: usize,
    submissions: VecDeque<Submission>,
}

struct Submission {
    bytes: usize,
    done: Arc<AtomicBool>,
}

impl UploadQueue {
    pub fn bytes(&self) -> usize {
        self.in_flight
    }

    pub fn charge(&mut self, bytes: usize) {
        self.unsubmitted += bytes;
        self.in_flight += bytes;
    }

    pub fn seal(&mut self) -> Option<Arc<AtomicBool>> {
        let bytes = std::mem::take(&mut self.unsubmitted);
        if bytes == 0 {
            return None;
        }
        let done = Arc::new(AtomicBool::new(false));
        self.submissions.push_back(Submission {
            bytes,
            done: done.clone(),
        });
        Some(done)
    }

    pub fn reclaim(&mut self) {
        while self
            .submissions
            .front()
            .is_some_and(|entry| entry.done.load(Ordering::Acquire))
        {
            self.in_flight -= self
                .submissions
                .pop_front()
                .expect("completed upload")
                .bytes;
        }
    }
}

pub(super) struct AlphaCopy {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub charge: usize,
}

pub(super) fn alpha_copy(
    width: u32,
    height: u32,
    pixel: u32,
    cap: usize,
    alignment: usize,
) -> Option<AlphaCopy> {
    let max = cap - cap % alignment;
    if max == 0 {
        return None;
    }
    let x = pixel % width;
    let y = pixel / width;
    let row = (width as usize * 4).next_multiple_of(alignment);
    let rows = if x == 0 {
        (max / row).min((height - y) as usize) as u32
    } else {
        0
    };
    let (width, height) = if rows != 0 {
        (width, rows)
    } else {
        (((max / 4).min((width - x) as usize)) as u32, 1)
    };
    let row = width as usize * 4;
    Some(AlphaCopy {
        x,
        y,
        width,
        height,
        bytes: row * height as usize,
        charge: row.next_multiple_of(alignment) * height as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_and_submission_latches_are_independent_limits() {
        let now = Instant::now();
        let budget = WriteBudget {
            max_write_bytes: 768,
            max_write_cpu: Duration::from_micros(25),
            in_flight_bytes: 1536,
            deadline: Some(now + Duration::from_micros(100)),
        };
        let mut queue = UploadQueue::default();
        assert_eq!(budget.next_write(queue.bytes(), now), Some(768));
        queue.charge(768);
        assert_eq!(
            budget.next_write(queue.bytes(), now + Duration::from_micros(25)),
            Some(768)
        );
        queue.charge(768);
        assert_eq!(budget.next_write(queue.bytes(), now), None);
        let signal = queue.seal().unwrap();
        queue.reclaim();
        assert_eq!(queue.bytes(), 1536);
        assert_eq!(budget.next_write(queue.bytes(), now), None);
        signal.store(true, Ordering::Release);
        queue.reclaim();
        assert_eq!(queue.bytes(), 0);
        assert_eq!(
            budget.next_write(queue.bytes(), now + Duration::from_micros(76)),
            None
        );
        assert_eq!(
            budget.next_write(queue.bytes(), now + Duration::from_micros(75)),
            Some(768)
        );
        let initial = WriteBudget {
            deadline: None,
            ..budget
        };
        assert_eq!(
            initial.next_write(0, now + Duration::from_secs(10)),
            Some(768)
        );
        assert_eq!(initial.next_write(initial.in_flight_bytes, now), None);
    }

    #[test]
    fn alpha_copy_stops_at_row_boundaries_and_accounts_for_upload_padding() {
        assert!(alpha_copy(200, 4, 0, 255, 256).is_none());
        let part = alpha_copy(200, 4, 0, 400, 256).unwrap();
        assert_eq!(
            (
                part.x,
                part.y,
                part.width,
                part.height,
                part.bytes,
                part.charge
            ),
            (0, 0, 64, 1, 256, 256)
        );
        let tail = alpha_copy(200, 4, 64, 1000, 256).unwrap();
        assert_eq!(
            (
                tail.x,
                tail.y,
                tail.width,
                tail.height,
                tail.bytes,
                tail.charge
            ),
            (64, 0, 136, 1, 544, 768)
        );
        let multi = alpha_copy(200, 4, 200, 3000, 256).unwrap();
        assert_eq!(
            (
                multi.x,
                multi.y,
                multi.width,
                multi.height,
                multi.bytes,
                multi.charge
            ),
            (0, 1, 200, 2, 1600, 2048)
        );
    }
}
