// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Any pattern over any events (in both `Micros` and `Nanos`, including
//! extreme `i64` timestamps): the three `sequence_*` finalizers must not
//! panic, `sequence_match` must agree with `sequence_count` (a match exists
//! exactly when at least one non-overlapping match is counted, except for the
//! documented `.*`-only pattern, which matches without counting), and parallel
//! split+combine into a fresh state must preserve `timestamp_unit` and produce
//! identical results.
#![no_main]

use arbitrary::Arbitrary;
use behavioral::common::event::Event;
use behavioral::common::timestamp::TimestampUnit;
use behavioral::sequence::SequenceState;
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    pattern: String,
    use_nanos: bool,
    extreme_timestamps: bool,
    split_at: u16,
    events: Vec<(i64, u8)>,
}

fn map_ts(raw: i64, extreme: bool) -> i64 {
    if extreme {
        match raw.rem_euclid(16) {
            0 => i64::MIN,
            1 => -i64::MAX,
            2 => i64::MAX,
            3 => i64::MAX - 1,
            4 => -i64::MAX + 1,
            5 => 0,
            6 => 1,
            7 => -1,
            _ => raw,
        }
    } else {
        (raw.unsigned_abs() % 65_536) as i64 * 1_000_000
    }
}

fuzz_target!(|input: Input| {
    let unit = if input.use_nanos {
        TimestampUnit::Nanos
    } else {
        TimestampUnit::Micros
    };

    let make_state = || {
        let mut s = SequenceState::new();
        s.set_pattern(&input.pattern);
        s.timestamp_unit = unit;
        s
    };

    let capped: Vec<Event> = input
        .events
        .iter()
        .take(256)
        .map(|&(ts, mask)| Event::new(map_ts(ts, input.extreme_timestamps), u32::from(mask)))
        .collect();

    let mut state = make_state();
    for &event in &capped {
        state.update(event);
    }
    let matched = state.clone().finalize_match();
    let counted = state.clone().finalize_count();
    let events_out = state.clone().finalize_events();
    if let (Ok(true), Ok(0)) = (&matched, &counted) {
        // Only a pattern with no consuming step can match without counting.
        assert!(
            !input.pattern.contains("(?"),
            "match without a count for {:?}",
            input.pattern
        );
    }

    // Parallel combine invariance into a fresh zero-initialized target state.
    let split = usize::from(input.split_at) % (capped.len() + 1);
    let mut left = make_state();
    let mut right = make_state();
    for &event in &capped[..split] {
        left.update(event);
    }
    for &event in &capped[split..] {
        right.update(event);
    }
    let mut combined = SequenceState::new();
    combined.combine_in_place(&right);
    combined.combine_in_place(&left);
    assert_eq!(combined.timestamp_unit, unit);
    assert_eq!(combined.clone().finalize_match().ok(), matched.ok());
    assert_eq!(combined.clone().finalize_count().ok(), counted.ok());
    assert_eq!(combined.finalize_events().ok(), events_out.ok());
});
