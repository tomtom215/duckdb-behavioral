// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI registration for the `sequence_match_events` aggregate function.
//!
//! Uses [`quack_rs::aggregate::AggregateFunctionSetBuilder`] with
//! [`returns_logical`][quack_rs::aggregate::AggregateFunctionSetBuilder::returns_logical]
//! for `LIST(TIMESTAMP)` return type registration.
//! Uses [`quack_rs::aggregate::FfiState`] for safe state management,
//! [`quack_rs::vector::VectorReader`] for input, and
//! [`quack_rs::vector::complex::ListVector`] + [`quack_rs::vector::VectorWriter`]
//! for LIST output.

use super::TimestampInputKind;
use super::sequence::{combine_impl, update_impl};
use super::view::{Combine, FinalizeList, TimestampListKind, Update};
use crate::common::config::out_of_memory_static;
use crate::pattern::parser::PatternError;
use crate::sequence::SequenceState;
use quack_rs::aggregate::AggregateFunctionSetBuilder;
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::types::{LogicalType, TypeId};

/// Minimum number of boolean condition parameters for sequence functions.
const MIN_CONDITIONS: usize = 2;
/// Maximum number of boolean condition parameters: one per bit of an
/// an event's condition mask.
const MAX_CONDITIONS: usize = crate::common::event::MAX_EVENT_CONDITIONS;

// Note: AggregateState for SequenceState is implemented in ffi/sequence.rs.

/// Registers the `sequence_match_events` function with `DuckDB`.
///
/// Signature: `sequence_match_events(VARCHAR, ts, BOOLEAN, BOOLEAN [, ...]) -> LIST(out_ts)`
/// (where `ts` is `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`,
/// `TIMESTAMP_S`, `TIMESTAMP_MS`, or `TIMESTAMPTZ_NS` on `DuckDB` 2.0+, and
/// `out_ts` is `TIMESTAMP` for `DATE`/`TIMESTAMP_S`/`TIMESTAMP_MS` and `ts`
/// otherwise).
///
/// Returns an array of timestamps corresponding to each matched `(?N)` step in
/// the pattern. When the full pattern never matches, the timestamps of the
/// LONGEST partial chain are returned (`ClickHouse` `sequenceMatchEvents`
/// semantics); empty array when no condition ever fired.
///
/// # Errors
///
/// Returns an error if function registration fails.
pub fn register_sequence_match_events<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    let mut builder = AggregateFunctionSetBuilder::new("sequence_match_events");
    // Register overloads for every supported timestamp type (TIMESTAMP,
    // TIMESTAMPTZ, TIMESTAMP_NS, DATE, TIMESTAMP_S, TIMESTAMP_MS, and
    // TIMESTAMPTZ_NS on DuckDB 2.0+). `DATE`, `TIMESTAMP_S`, and `TIMESTAMP_MS`
    // return `LIST(TIMESTAMP)` (preserving `v0.11.0` return types); all other
    // types return `LIST(ts)`.
    for &ts in ts_types {
        let return_ts = super::output_ts_type(ts);
        let update_fn: quack_rs::aggregate::UpdateFn = match super::timestamp_input_kind_for(ts) {
            TimestampInputKind::Micros => state_update,
            TimestampInputKind::Nanos => state_update_ns,
            TimestampInputKind::Date => state_update_date,
            TimestampInputKind::Seconds => state_update_s,
            TimestampInputKind::Millis => state_update_ms,
        };
        builder = builder.overloads(MIN_CONDITIONS..=MAX_CONDITIONS, move |n, builder| {
            let mut b = builder.param(TypeId::Varchar).param(ts);
            for _ in 0..n {
                b = b.param(TypeId::Boolean);
            }
            b.returns_logical(LogicalType::list(return_ts))
                .ffi_state::<SequenceState>()
                .update(update_fn)
                .combine(state_combine)
                .finalize(state_finalize)
        });
    }
    // SAFETY: `con` is the connection the entry point registers on (this
    // function's contract), and every overload installs `FfiState<T>`'s size,
    // init and destroy callbacks together via `ffi_state::<T>()`, the pairing
    // `Registrar::register_*` requires.
    unsafe { con.register_aggregate_set(builder) }
}

// SAFETY (the callbacks below): DuckDB calls them with the handles
// `Update::from_raw`, `Combine::from_raw` and `Finalize::from_raw` require, for
// the aggregate registered in `register_sequence_match_events`:
// `FfiState<SequenceState>` states, arguments (VARCHAR pattern, registered
// timestamp type, BOOLEAN...), and a `LIST(TIMESTAMP | TIMESTAMPTZ |
// TIMESTAMP_NS | TIMESTAMPTZ_NS)` result.
quack_rs::aggregate_update_callback!(state_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Micros, "sequence_match_events");
});

quack_rs::aggregate_update_callback!(state_update_ns, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Nanos, "sequence_match_events");
});

quack_rs::aggregate_update_callback!(state_update_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Date, "sequence_match_events");
});

quack_rs::aggregate_update_callback!(state_update_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Seconds, "sequence_match_events");
});

quack_rs::aggregate_update_callback!(state_update_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Millis, "sequence_match_events");
});

quack_rs::aggregate_combine_callback!(state_combine, |info, source, target, count| {
    // SAFETY: see above.
    let call = unsafe { Combine::<SequenceState>::from_raw(info, source, target, count) };
    combine_impl(call, "sequence_match_events");
});

// Each list entry holds the matched condition timestamps: the longest partial
// chain when the pattern does not match (empty when no step matched, and for
// a group without usable rows or a NULL pattern); any other error (an invalid
// pattern) aborts the query.
quack_rs::aggregate_finalize_callback!(state_finalize, |info, source, result, count, offset| {
    // SAFETY: see above.
    let FinalizeList {
        info,
        mut states,
        mut out,
    } = unsafe {
        FinalizeList::<SequenceState, TimestampListKind>::from_raw(
            info, source, result, count, offset,
        )
    };
    let mut buf = Vec::new();
    for i in 0..out.count() {
        let Some(state) = states.get_mut(i) else {
            out.set_null(i);
            continue;
        };
        // Short-circuit NULL patterns before `finalize_events_into()` so we never
        // waste an O(n log n) event sort only to return an empty list.
        if state.pattern_str.is_none() {
            out.push(i, &[]);
            continue;
        }
        match state.finalize_events_into(&mut buf) {
            Ok(()) => out.push(i, &buf),
            Err(e) => {
                if e.position == PatternError::NO_POSITION {
                    info.set_error(out_of_memory_static("sequence_match_events"));
                } else {
                    info.set_error(&format!("sequence_match_events: {e}"));
                }
                out.set_null(i);
                return;
            }
        }
    }
    out.finish(&info);
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::event::Event;
    use crate::common::timestamp::TimestampUnit;
    use quack_rs_tools::testing::AggregateTestHarness;

    #[test]
    fn test_sequence_events_empty_pattern() {
        let mut state = AggregateTestHarness::<SequenceState>::aggregate(
            vec![Event::new(1_000_000, 0b01), Event::new(2_000_000, 0b10)],
            |s, event| {
                if s.pattern_str.is_none() {
                    s.set_pattern("(?3)"); // condition 3 never fires
                }
                s.update(event);
            },
        );
        let events = state.finalize_events().unwrap();
        assert_eq!(events, Vec::<i64>::new());
    }

    #[test]
    fn test_sequence_events_combine_timestamp_union() {
        let mut a = AggregateTestHarness::<SequenceState>::new();
        a.update(|s| {
            s.set_pattern("(?1).*(?2)");
            s.update(Event::new(1_000_000, 0b01));
        });

        let mut b = AggregateTestHarness::<SequenceState>::new();
        b.update(|s| {
            s.set_pattern("(?1).*(?2)");
            s.update(Event::new(2_000_000, 0b10));
        });

        b.combine(&a, |src, tgt| tgt.combine_in_place(src));

        let mut state = b.finalize();
        let events = state.finalize_events().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], 1_000_000);
        assert_eq!(events[1], 2_000_000);
    }

    #[test]
    fn test_sequence_events_config_propagation() {
        // Zero-initialized target combine pattern (Session 10 bug).
        let mut source = AggregateTestHarness::<SequenceState>::new();
        source.update(|s| {
            s.set_pattern("(?1).*(?2)");
            s.update(Event::new(1_000_000, 0b01));
            s.update(Event::new(2_000_000, 0b10));
        });

        let mut target = AggregateTestHarness::<SequenceState>::new();
        target.combine(&source, |src, tgt| tgt.combine_in_place(src));

        let mut state = target.finalize();
        assert!(state.pattern_str.is_some());
        let events = state.finalize_events().unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn test_sequence_events_aggregate_with_combine_nanos() {
        let mut state = AggregateTestHarness::<SequenceState>::aggregate_with_combine(
            [Event::new(1, 0b01), Event::new(1_000_000_001, 0b10)],
            |s, event| {
                s.timestamp_unit = TimestampUnit::Nanos;
                s.set_pattern("(?1)(?t>=1)(?2)");
                s.update(event);
            },
            |src, tgt| tgt.combine_in_place(src),
        );
        assert_eq!(state.timestamp_unit, TimestampUnit::Nanos);
        assert_eq!(state.finalize_events().unwrap(), vec![1, 1_000_000_001]);
    }
}
