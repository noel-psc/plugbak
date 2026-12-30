//! Path-free progress for a single backup attempt.
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Checking,
    Kopia,
    Scanning,
    Retaining,
    Copying,
    Verifying,
    Publishing,
    Syncing,
    Drill,
    Scrub,
    Releasing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    /// Regular files for scans and verification, logical bytes for copying.
    pub completed: u64,
    pub total: Option<u64>,
    /// Average logical bytes processed per second, including verified clones.
    pub bytes_per_second: Option<u64>,
}

impl Progress {
    pub fn stage(phase: Phase) -> Self {
        Self {
            phase,
            completed: 0,
            total: None,
            bytes_per_second: None,
        }
    }
}

const INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct Meter<'a> {
    report: &'a mut dyn FnMut(Progress),
    last: Progress,
    started: Instant,
    updated: Instant,
    completed: u64,
}

impl<'a> Meter<'a> {
    pub(crate) fn start(
        report: &'a mut dyn FnMut(Progress),
        phase: Phase,
        total: Option<u64>,
    ) -> Self {
        let last = Progress {
            total,
            ..Progress::stage(phase)
        };
        report(last.clone());
        let started = Instant::now();
        Self {
            report,
            last,
            started,
            updated: started,
            completed: 0,
        }
    }

    pub(crate) fn advance(&mut self, amount: u64) {
        self.completed += amount;
        self.partial(0);
    }

    // rsync's offset is cumulative within one batch. Keep it separate from
    // completed batches and clones, and reserve the endpoint for success.
    pub(crate) fn partial(&mut self, offset: u64) {
        let completed = self.completed.saturating_add(offset);
        if completed > self.last.completed
            && self.last.total.is_none_or(|n| completed < n)
            && self.updated.elapsed() >= INTERVAL
        {
            self.send(completed);
        }
    }

    // Only called after the complete batch or exact tree check succeeded.
    pub(crate) fn finish(mut self) {
        let completed = self.last.total.unwrap_or(self.completed);
        if completed > self.last.completed {
            self.send(completed);
        }
    }

    fn send(&mut self, completed: u64) {
        self.updated = Instant::now();
        self.last.completed = completed;
        let elapsed = self.updated.duration_since(self.started);
        if self.last.phase == Phase::Copying && elapsed >= INTERVAL {
            let per_second = u128::from(completed) * 1_000_000_000 / elapsed.as_nanos();
            self.last.bytes_per_second = u64::try_from(per_second).ok();
        }
        (self.report)(self.last.clone());
    }
}
