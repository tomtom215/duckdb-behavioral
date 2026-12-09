// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! Any events, window, timestamp unit and mode: `window_funnel` and
//! `window_funnel_events` must not panic, the step count must stay within
//! 0..=steps, the chain `window_funnel_events` returns must have exactly that
//! many timestamps, and parallel split+combine into a fresh state must agree
//! with sequential evaluation (including under `TimestampUnit::Nanos` and
//! extreme `i64` timestamps).
#![no_main]

use arbitrary::Arbitrary;
use behavioral::common::event::Event;
use behavioral::common::timestamp::TimestampUnit;
use behavioral::window_funnel::{FunnelMode, WindowFunnelState};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    window_raw: i64,
    mode_bits: u8,
    steps: u8,
    use_nanos: bool,
    extreme_timestamps: bool,
    split_at: u16,
    events: Vec<(i64, u32)>,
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
        (raw % 10_000) * 1_000_000
    }
}

fuzz_target!(|input: Input| {
    let steps = usize::from(input.steps % 32) + 1;
    let step_mask = u32::try_from((1u64 << steps) - 1).unwrap_or(u32::MAX);
    let mut mode = FunnelMode::from_bits(input.mode_bits & 0x3f);
    // The SQL layer rejects allow_reentry without strict_order.
    if mode.has(FunnelMode::ALLOW_REENTRY) {
        mode = mode.with(FunnelMode::STRICT_ORDER);
    }
    let unit = if input.use_nanos {
        TimestampUnit::Nanos
    } else {
        TimestampUnit::Micros
    };
    let window_size_us = if input.extreme_timestamps {
        input.window_raw
    } else {
        (input.window_raw.unsigned_abs() % 65_536) as i64 * 1_000_000
    };

    let make_state = || {
        let mut s = WindowFunnelState::new();
        s.window_size_us = window_size_us;
        s.window_set = true;
        s.mode = mode;
        s.mode_set = true;
        s.num_conditions = steps;
        s.timestamp_unit = unit;
        s
    };

    let capped: Vec<Event> = input
        .events
        .iter()
        .take(512)
        .map(|&(ts, conds)| Event::new(map_ts(ts, input.extreme_timestamps), conds & step_mask))
        .collect();

    let mut state = make_state();
    for &event in &capped {
        state.update(event, steps);
    }
    let reached = state.clone().finalize();
    let chain = state.clone().finalize_events();
    assert!((0..=steps as i64).contains(&reached), "reached {reached}");
    assert_eq!(chain.len() as i64, reached, "mode {mode}");

    // Parallel combine invariance: split, combine in reverse order into a fresh
    // zero-initialized state, and assert identical results + unit propagation.
    let split = usize::from(input.split_at) % (capped.len() + 1);
    let mut left = make_state();
    let mut right = make_state();
    for &event in &capped[..split] {
        left.update(event, steps);
    }
    for &event in &capped[split..] {
        right.update(event, steps);
    }
    let mut combined = WindowFunnelState::new();
    combined.combine_in_place(&right);
    combined.combine_in_place(&left);
    assert_eq!(combined.timestamp_unit, unit);
    assert_eq!(combined.clone().finalize(), reached);
    assert_eq!(combined.finalize_events(), chain);
});
