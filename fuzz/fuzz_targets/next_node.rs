// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Any direction, base, step count, extreme timestamps, and optional UTF-8
//! values: `sequence_next_node` must never panic, `finalize_str()` and
//! `finalize()` must agree, and split+reverse `try_combine_in_place` into a
//! fresh state must match sequential evaluation.
#![no_main]

use arbitrary::Arbitrary;
use behavioral::sequence_next_node::{Base, Direction, SequenceNextNodeState};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct RawEvent {
    timestamp: i64,
    value: Option<String>,
    base_condition: bool,
    conditions: u32,
}

#[derive(Arbitrary, Debug)]
struct Input {
    direction: u8,
    base: u8,
    num_steps: u8,
    extreme_timestamps: bool,
    split_at: u16,
    events: Vec<RawEvent>,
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
        raw % 32
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fuzz_target!(|input: Input| {
    let direction = match input.direction % 3 {
        0 => None,
        1 => Some(Direction::Forward),
        _ => Some(Direction::Backward),
    };
    let base = match input.base % 5 {
        0 => None,
        1 => Some(Base::Head),
        2 => Some(Base::Tail),
        3 => Some(Base::FirstMatch),
        _ => Some(Base::LastMatch),
    };
    // Exercise 0, 1..=32, and > 32 (capped internally).
    let num_steps = usize::from(input.num_steps % 36);

    let make_state = || {
        let mut s = SequenceNextNodeState::new();
        if let Some(d) = direction {
            s.set_direction(d);
        }
        if let Some(b) = base {
            s.set_base(b);
        }
        s.num_steps = num_steps;
        s
    };

    let events: Vec<(i64, Option<&str>, bool, u32)> = input
        .events
        .iter()
        .take(256)
        .map(|e| {
            (
                map_ts(e.timestamp, input.extreme_timestamps),
                e.value.as_deref().map(|s| truncate_utf8(s, 128)),
                e.base_condition,
                e.conditions,
            )
        })
        .collect();

    let mut seq = make_state();
    for &(ts, val, base_cond, conds) in &events {
        seq.try_push(ts, val, base_cond, conds)
            .expect("small fuzz input must fit in memory");
    }

    let mut seq_for_str = seq.clone();
    let via_owned = seq.finalize();
    let via_str = seq_for_str.finalize_str().map(str::to_owned);
    assert_eq!(via_str, via_owned);

    // Parallel combine invariance: split and combine in reverse order into a
    // fresh state; total tie-breaking guarantees identical results.
    let split = usize::from(input.split_at) % (events.len() + 1);
    let mut left = make_state();
    let mut right = make_state();
    for &(ts, val, base_cond, conds) in &events[..split] {
        left.try_push(ts, val, base_cond, conds)
            .expect("small fuzz input must fit in memory");
    }
    for &(ts, val, base_cond, conds) in &events[split..] {
        right
            .try_push(ts, val, base_cond, conds)
            .expect("small fuzz input must fit in memory");
    }
    let mut combined = SequenceNextNodeState::new();
    combined
        .try_combine_in_place(&right)
        .expect("small fuzz combine must fit in memory");
    combined
        .try_combine_in_place(&left)
        .expect("small fuzz combine must fit in memory");
    assert_eq!(combined.finalize(), via_owned);
});
