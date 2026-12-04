// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use lore_telemetry::RoundTripSnapshot;
use lore_telemetry::RoundTripStats;
use lore_telemetry::TransferDirection::Download;
use lore_telemetry::TransferDirection::Upload;

fn milliseconds(count: u64) -> Duration {
    Duration::from_millis(count)
}

/// A take reports the count, sum, shortest and longest, and resets them, so the next take
/// reports only what came after.
#[test]
fn taking_reports_the_round_trips_since_the_last_take() {
    let stats = RoundTripStats::new();
    for duration in [20, 10, 30] {
        stats.record(Download, milliseconds(duration));
    }

    assert_eq!(
        stats.take(Download),
        RoundTripSnapshot {
            count: 3,
            sum: milliseconds(60),
            min: milliseconds(10),
            max: milliseconds(30),
        }
    );
    assert_eq!(stats.take(Download), RoundTripSnapshot::default());

    stats.record(Download, milliseconds(5));
    assert_eq!(
        stats.take(Download),
        RoundTripSnapshot {
            count: 1,
            sum: milliseconds(5),
            min: milliseconds(5),
            max: milliseconds(5),
        }
    );
}

/// The two directions are counted apart.
#[test]
fn each_direction_has_its_own_set() {
    let stats = RoundTripStats::new();
    stats.record(Download, milliseconds(7));
    stats.record(Upload, milliseconds(9));
    stats.record(Upload, milliseconds(11));

    assert_eq!(stats.take(Download).count, 1);
    let upload = stats.take(Upload);
    assert_eq!(upload.count, 2);
    assert_eq!(upload.sum, milliseconds(20));
    assert_eq!(upload.min, milliseconds(9));
    assert_eq!(upload.max, milliseconds(11));
    assert_eq!(stats.take(Upload), RoundTripSnapshot::default());
}
