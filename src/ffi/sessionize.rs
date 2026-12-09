// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI registration for the `sessionize` aggregate/window function.
//!
//! `sessionize` is registered as a plain aggregate function set via
//! [`quack_rs::aggregate::AggregateFunctionSetBuilder`]: one overload per
//! supported timestamp type (`TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`,
//! `DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`, and dynamically `TIMESTAMPTZ_NS` on
//! `DuckDB` 2.0+), all taking `(ts, INTERVAL)`
//! (the other modules add one overload per condition count). `DuckDB`'s
//! windowing machinery drives any aggregate through the same
//! update/combine/finalize callbacks when it appears in an `OVER` clause —
//! there is no window-specific registration. The segment-tree evaluation is
//! why [`SessionizeBoundaryState::combine`] must be O(1) and why the
//! `current_row_null` flag propagates from the right-hand segment.
//!
//! Historical note: this module was hand-rolled on raw `libduckdb-sys` until
//! quack-rs grew its aggregate builders, whose registration performs the
//! identical C-API call sequence (including default NULL handling, i.e. no
//! `duckdb_aggregate_function_set_special_handling`). See `LESSONS.md` for
//! context on the original decision.

use super::TimestampInputKind;
use super::view::{Combine, Finalize, I64Kind, States, Update};
use crate::common::config::{
    invalid_interval_message, negative_interval_message, timestamp_overflow_message,
};
use crate::common::timestamp::interval_to_micros;
use crate::sessionize::SessionizeBoundaryState;
use quack_rs::aggregate::{AggregateFunctionSetBuilder, AggregateOverloadBuilder};
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::interval::DuckInterval;
use quack_rs::types::TypeId;

/// Error when rows arrive out of ascending timestamp order inside one state
/// (e.g. `ORDER BY ts DESC` or ordering by another column).
const SESSIONIZE_UPDATE_ORDER_ERROR: &str = "sessionize: rows must arrive in ascending timestamp order (got a timestamp \
     earlier than the previous row); use OVER ([PARTITION BY ...] ORDER BY <timestamp_col> ASC)";

/// Error when two partial states are combined out of ascending timestamp order
/// (typical of calling `sessionize` as a plain `GROUP BY` aggregate without `OVER`).
const SESSIONIZE_COMBINE_ORDER_ERROR: &str = "sessionize: segments must be combined in ascending timestamp order; \
     sessionize is a window function and cannot be used as a plain GROUP BY \
     aggregate — use OVER ([PARTITION BY ...] ORDER BY <timestamp_col> ASC)";

impl quack_rs::aggregate::AggregateState for SessionizeBoundaryState {}

/// Registers the `sessionize` function with `DuckDB`.
///
/// Signature:
/// `sessionize(TIMESTAMP | TIMESTAMPTZ | TIMESTAMP_NS | TIMESTAMPTZ_NS | DATE | TIMESTAMP_S | TIMESTAMP_MS, INTERVAL) → BIGINT`
///
/// Used as a window function:
/// ```sql
/// SELECT sessionize(event_time, INTERVAL '30 minutes')
///   OVER (PARTITION BY user_id ORDER BY event_time)
/// FROM events
/// ```
///
/// # Errors
///
/// Returns an error if function registration fails.
pub fn register_sessionize<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    // One overload per supported timestamp type: TIMESTAMP / TIMESTAMPTZ use
    // microsecond ticks, TIMESTAMP_NS / TIMESTAMPTZ_NS use nanosecond ticks,
    // and DATE / TIMESTAMP_S / TIMESTAMP_MS convert checked values to micros.
    let builder = ts_types.iter().copied().fold(
        AggregateFunctionSetBuilder::new("sessionize").returns(TypeId::BigInt),
        |set, ts| {
            let update_fn: quack_rs::aggregate::UpdateFn = match super::timestamp_input_kind_for(ts)
            {
                TimestampInputKind::Micros => state_update,
                TimestampInputKind::Nanos => state_update_ns,
                TimestampInputKind::Date => state_update_date,
                TimestampInputKind::Seconds => state_update_s,
                TimestampInputKind::Millis => state_update_ms,
            };
            set.overload(
                AggregateOverloadBuilder::new()
                    .param(ts)
                    .param(TypeId::Interval)
                    .ffi_state::<SessionizeBoundaryState>()
                    .update(update_fn)
                    .combine(state_combine)
                    .finalize(state_finalize),
            )
        },
    );
    // SAFETY: `con` is the connection the entry point registers on (this
    // function's contract), and every overload installs `FfiState<T>`'s size,
    // init and destroy callbacks together via `ffi_state::<T>()`, the pairing
    // `Registrar::register_*` requires.
    unsafe { con.register_aggregate_set(builder) }
}

// SAFETY (the callbacks below): DuckDB calls each with the handles the
// `Update`, `Combine` and `Finalize` constructors require, for the aggregate
// registered in `register_sessionize`: `FfiState<SessionizeBoundaryState>`
// states, arguments (registered timestamp type, INTERVAL), a BIGINT result.
quack_rs::aggregate_update_callback!(state_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SessionizeBoundaryState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Micros);
});

quack_rs::aggregate_update_callback!(state_update_ns, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SessionizeBoundaryState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Nanos);
});

quack_rs::aggregate_update_callback!(state_update_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SessionizeBoundaryState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Date);
});

quack_rs::aggregate_update_callback!(state_update_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SessionizeBoundaryState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Seconds);
});

quack_rs::aggregate_update_callback!(state_update_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SessionizeBoundaryState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Millis);
});

/// Validates a `sessionize` gap `INTERVAL` into non-negative microseconds.
#[inline]
fn validate_gap_interval(gap: DuckInterval) -> Result<i64, String> {
    match interval_to_micros(gap.months, gap.days, gap.micros) {
        Some(us) if us >= 0 => Ok(us),
        Some(us) => Err(negative_interval_message("sessionize", "gap", us)),
        None => Err(invalid_interval_message("sessionize", "gap", gap.months)),
    }
}

/// `update`: adds each row's timestamp to its state.
#[inline]
fn update(call: Update<SessionizeBoundaryState>, kind: TimestampInputKind) {
    let Update {
        info,
        chunk,
        mut states,
    } = call;
    let unit = kind.unit();
    // SAFETY: column 0 is registered with the timestamp type matching `kind`.
    let timestamps = unsafe { chunk.timestamp_column(0, kind) };
    // SAFETY: column 1 is registered as INTERVAL.
    let gaps = unsafe { chunk.intervals(1) };

    // Fast path: when every row in the chunk carries the exact same non-NULL
    // interval (the common SQL `INTERVAL '...'` literal), validate it once
    // instead of 2,048 times per chunk.
    let uniform_threshold = match gaps.uniform_interval() {
        Some(gap) => match validate_gap_interval(gap) {
            Ok(us) => Some(us),
            Err(msg) => {
                info.set_error(&msg);
                return;
            }
        },
        None => None,
    };

    // Hot path: uniform valid gap + flat all-valid microsecond/nanosecond
    // timestamps. Iterates per run of equal state pointers (`states.run_end`).
    if let (Some(threshold_us), Some(ts_slice)) =
        (uniform_threshold, timestamps.as_raw_slice_if_all_valid())
    {
        let mut start = 0;
        while start < chunk.rows() {
            let end = states.run_end(start);
            let run = start..end;
            start = end;
            let Some(state) = states.get_mut(run.start) else {
                continue;
            };
            state.timestamp_unit = unit;
            state.threshold_us = threshold_us;
            for &timestamp_us in &ts_slice[run] {
                if state.last_ts().is_some_and(|prev| timestamp_us < prev) {
                    info.set_error(SESSIONIZE_UPDATE_ORDER_ERROR);
                    return;
                }
                state.update(timestamp_us);
            }
        }
        return;
    }

    update_fallback(
        &info,
        chunk.rows(),
        &mut states,
        &timestamps,
        &gaps,
        uniform_threshold,
        unit,
    );
}

/// Fallback per-row update path for nullable/varying gaps or converted
/// (`DATE`, `TIMESTAMP_S`, `TIMESTAMP_MS`) / nullable timestamps.
fn update_fallback(
    info: &quack_rs::aggregate::AggregateFunctionInfo,
    rows: usize,
    states: &mut States<SessionizeBoundaryState>,
    timestamps: &super::view::TimestampColumn,
    gaps: &super::view::Intervals,
    uniform_threshold: Option<i64>,
    unit: crate::common::timestamp::TimestampUnit,
) {
    let gap_slice = if uniform_threshold.is_none() {
        gaps.as_slice_if_all_valid()
    } else {
        None
    };
    for i in 0..rows {
        let Some(state) = states.get_mut(i) else {
            continue;
        };
        state.timestamp_unit = unit;

        // Validate any non-NULL gap even on NULL-timestamp rows (CORR-3), so
        // month-based, overflowing, or negative intervals cannot slip past
        // silently.
        let threshold_us = match uniform_threshold {
            Some(us) => Some(us),
            None => match gap_slice.map_or_else(|| gaps.get(i), |s| Some(s[i])) {
                None => None,
                Some(gap) => match validate_gap_interval(gap) {
                    Ok(us) => Some(us),
                    Err(msg) => {
                        info.set_error(&msg);
                        return;
                    }
                },
            },
        };

        let timestamp_us = match timestamps.try_get(i) {
            Ok(ts) => ts,
            Err(type_name) => {
                info.set_error(&timestamp_overflow_message("sessionize", type_name));
                return;
            }
        };

        // NULL timestamp or NULL gap: mark row NULL so finalize emits NULL
        // consistently and WindowSegmentTree combines stay associative (CORR-1).
        let (Some(timestamp_us), Some(threshold_us)) = (timestamp_us, threshold_us) else {
            state.mark_null_row();
            continue;
        };

        state.threshold_us = threshold_us;

        // Rows of one state arrive in window order. A timestamp below the
        // previous one means the window is not ordered by ascending
        // timestamp (`ORDER BY ts DESC`, or another column); the gap check
        // would read every such step as a huge gap and open a session per
        // row, silently. Ties are fine.
        if state.last_ts().is_some_and(|prev| timestamp_us < prev) {
            info.set_error(SESSIONIZE_UPDATE_ORDER_ERROR);
            return;
        }

        state.update(timestamp_us);
    }
}

// `target` is the LEFT (earlier) segment in DuckDB's segment tree, `source`
// the RIGHT (later) one; `SessionizeBoundaryState::combine_in_place` preserves
// that orientation (cross-boundary check, right-hand `current_row_null` wins).
quack_rs::aggregate_combine_callback!(state_combine, |info, source, target, count| {
    // SAFETY: see above.
    let Combine {
        info,
        source,
        mut target,
    } = unsafe { Combine::<SessionizeBoundaryState>::from_raw(info, source, target, count) };
    for i in 0..source.count() {
        if let Some((src, tgt)) = States::pair(&source, &mut target, i) {
            // The target is the earlier segment. A source that starts before the
            // target ends was combined out of order (a plain GROUP BY, whose
            // thread-local states DuckDB merges in any order): an error, not a
            // silently different session count.
            if let (Some(left_last), Some(right_first)) = (tgt.last_ts(), src.first_ts())
                && right_first < left_last
            {
                info.set_error(SESSIONIZE_COMBINE_ORDER_ERROR);
                return;
            }
            tgt.combine_in_place(src);
        }
    }
});

// Empty states and NULL-timestamp rows produce NULL output.
quack_rs::aggregate_finalize_callback!(state_finalize, |info, source, result, count, offset| {
    // SAFETY: see above.
    let Finalize {
        states, mut out, ..
    } = unsafe {
        Finalize::<SessionizeBoundaryState, I64Kind>::from_raw(info, source, result, count, offset)
    };
    for i in 0..out.count() {
        match states.get(i) {
            Some(state) if state.first_ts().is_some() && !state.current_row_null => {
                out.write(i, state.finalize());
            }
            _ => out.set_null(i),
        }
    }
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::timestamp::TimestampUnit;
    use quack_rs_tools::testing::AggregateTestHarness;

    /// Mirrors the FFI combine: `target` is the left segment, `source` the right.
    fn ffi_combine(src: &SessionizeBoundaryState, tgt: &mut SessionizeBoundaryState) {
        tgt.combine_in_place(src);
    }

    #[test]
    fn test_sessionize_combine_threshold_propagation() {
        // DuckDB's segment tree combines sources into zero-initialized targets;
        // the gap threshold must survive that.
        let mut source = AggregateTestHarness::<SessionizeBoundaryState>::new();
        source.update(|s| {
            s.threshold_us = 1_800_000_000; // 30 minutes
            s.update(1_000_000);
        });

        let mut target = AggregateTestHarness::<SessionizeBoundaryState>::new();
        target.combine(&source, ffi_combine);

        let state = target.finalize();
        assert_eq!(state.threshold_us, 1_800_000_000);
        assert_eq!(state.finalize(), 1);
    }

    #[test]
    fn test_sessionize_combine_cross_segment_boundary() {
        // Left segment ends at t=1s, right segment starts at t=10s with a 5s
        // threshold: the cross-segment gap is a session boundary.
        let mut left = AggregateTestHarness::<SessionizeBoundaryState>::new();
        left.update(|s| {
            s.threshold_us = 5_000_000;
            s.update(0);
            s.update(1_000_000);
        });

        let mut right = AggregateTestHarness::<SessionizeBoundaryState>::new();
        right.update(|s| {
            s.threshold_us = 5_000_000;
            s.update(10_000_000);
        });

        left.combine(&right, ffi_combine);

        let state = left.finalize();
        assert_eq!(state.finalize(), 2, "cross-segment gap must open a session");
    }

    #[test]
    fn test_sessionize_combine_null_flag_from_right_segment() {
        // The rightmost leaf in the frame is the current row; its NULL flag
        // must win the combine so finalize emits NULL.
        let mut left = AggregateTestHarness::<SessionizeBoundaryState>::new();
        left.update(|s| {
            s.threshold_us = 5_000_000;
            s.update(0);
        });

        let mut right = AggregateTestHarness::<SessionizeBoundaryState>::new();
        right.update(SessionizeBoundaryState::mark_null_row);

        left.combine(&right, ffi_combine);

        let state = left.finalize();
        assert!(state.current_row_null, "right segment's NULL flag must win");
    }

    #[test]
    fn test_sessionize_combine_three_way_associativity() {
        let make = |timestamps: &[i64]| {
            let mut h = AggregateTestHarness::<SessionizeBoundaryState>::new();
            h.update(|s| {
                s.threshold_us = 2_000_000;
                for &ts in timestamps {
                    s.update(ts);
                }
            });
            h
        };

        // Path 1: (A ⊕ B) ⊕ C
        let mut ab = make(&[0, 1_000_000]);
        ab.combine(&make(&[5_000_000]), ffi_combine);
        ab.combine(&make(&[6_000_000, 20_000_000]), ffi_combine);
        let r1 = ab.finalize().finalize();

        // Path 2: A ⊕ (B ⊕ C)
        let mut bc = make(&[5_000_000]);
        bc.combine(&make(&[6_000_000, 20_000_000]), ffi_combine);
        let mut a = make(&[0, 1_000_000]);
        a.combine(&bc, ffi_combine);
        let r2 = a.finalize().finalize();

        assert_eq!(r1, r2, "combine must be associative");
        assert_eq!(r1, 3, "gaps at 1s→5s and 6s→20s open two boundaries");
    }

    #[test]
    fn test_sessionize_aggregate_with_combine_nanos() {
        // Two ordered elements: index 0 goes to left segment, index 1 to right;
        // both combine into a fresh default target (exercising Pitfall L1 for
        // threshold_us and TimestampUnit::Nanos).
        let state = AggregateTestHarness::<SessionizeBoundaryState>::aggregate_with_combine(
            [1_i64, 1_002_i64], // 1_001 ns gap > 1 µs (1_000 ns)
            |s, ts_ns| {
                s.timestamp_unit = TimestampUnit::Nanos;
                s.threshold_us = 1;
                s.update(ts_ns);
            },
            ffi_combine,
        );
        assert_eq!(state.timestamp_unit, TimestampUnit::Nanos);
        assert_eq!(state.finalize(), 2);
    }
}
