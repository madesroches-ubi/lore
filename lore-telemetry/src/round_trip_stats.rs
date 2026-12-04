// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Which way the bytes of a remote round trip went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferDirection {
    Download,
    Upload,
}

/// What the round trips of one direction cost since they were last taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoundTripSnapshot {
    pub count: u64,
    pub sum: Duration,
    /// Zero where `count` is.
    pub min: Duration,
    pub max: Duration,
}

/// The count, total, shortest and longest of the remote round trips of one direction, in
/// microseconds.
struct Direction {
    count: AtomicU64,
    sum_micros: AtomicU64,
    min_micros: AtomicU64,
    max_micros: AtomicU64,
}

impl Direction {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
            min_micros: AtomicU64::new(u64::MAX),
            max_micros: AtomicU64::new(0),
        }
    }

    fn record(&self, duration: Duration) {
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        self.min_micros.fetch_min(micros, Ordering::Relaxed);
        self.max_micros.fetch_max(micros, Ordering::Relaxed);
    }

    fn take(&self) -> RoundTripSnapshot {
        let count = self.count.swap(0, Ordering::Relaxed);
        let sum = self.sum_micros.swap(0, Ordering::Relaxed);
        let min = self.min_micros.swap(u64::MAX, Ordering::Relaxed);
        let max = self.max_micros.swap(0, Ordering::Relaxed);
        if count == 0 {
            return RoundTripSnapshot::default();
        }
        RoundTripSnapshot {
            count,
            sum: Duration::from_micros(sum),
            min: Duration::from_micros(min),
            max: Duration::from_micros(max),
        }
    }
}

/// The statistics of the remote round trips a call makes, one set per direction, kept in relaxed
/// atomics. A transfer span takes its direction's set when it ends, so it reports the round trips
/// since the previous span of that direction ended.
pub struct RoundTripStats {
    download: Direction,
    upload: Direction,
}

impl Default for RoundTripStats {
    fn default() -> Self {
        Self::new()
    }
}

impl RoundTripStats {
    pub const fn new() -> Self {
        Self {
            download: Direction::new(),
            upload: Direction::new(),
        }
    }

    fn direction(&self, direction: TransferDirection) -> &Direction {
        match direction {
            TransferDirection::Download => &self.download,
            TransferDirection::Upload => &self.upload,
        }
    }

    /// Adds one round trip that took `duration`.
    pub fn record(&self, direction: TransferDirection, duration: Duration) {
        self.direction(direction).record(duration);
    }

    /// Reads the statistics of `direction` and resets them.
    pub fn take(&self, direction: TransferDirection) -> RoundTripSnapshot {
        self.direction(direction).take()
    }
}
