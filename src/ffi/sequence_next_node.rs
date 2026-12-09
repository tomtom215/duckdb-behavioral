// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI registration for the `sequence_next_node` aggregate function.
//!
//! Uses [`quack_rs::aggregate::AggregateFunctionSetBuilder`] for function set
//! registration, [`quack_rs::aggregate::FfiState`] for safe state management,
//! and the safe input and output views in [`super::view`] (including
//! `Varchars`, which reads the `duckdb_string_t` 16-byte inline/pointer
//! format).

use super::view::{
    Combine, ConditionCols, FastConditions, Finalize, States, Update, VarcharKind, Varchars,
};
use crate::common::config::{conflict_message, out_of_memory_static};
use crate::sequence_next_node::{Base, Direction, SequenceNextNodeState, StoreError};
use quack_rs::aggregate::AggregateFunctionSetBuilder;
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::types::TypeId;

/// Minimum number of event condition boolean parameters.
const MIN_EVENT_CONDITIONS: usize = 1;
/// Maximum number of event condition boolean parameters: one per bit of an
/// an event's condition mask.
const MAX_EVENT_CONDITIONS: usize = crate::common::event::MAX_EVENT_CONDITIONS;

/// Number of fixed parameters before the variable boolean event conditions.
///
/// Layout: VARCHAR (direction), VARCHAR (base), TIMESTAMP, VARCHAR (`event_column`),
/// BOOLEAN (`base_condition`), then BOOLEAN × N event conditions.
const FIXED_PARAMS: usize = 5;

impl quack_rs::aggregate::AggregateState for SequenceNextNodeState {}

/// Registers the `sequence_next_node` function with `DuckDB`.
///
/// Signature:
/// `sequence_next_node(VARCHAR, VARCHAR, ts, VARCHAR, BOOLEAN, BOOLEAN [, ...]) -> VARCHAR`
/// (where `ts` is `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, or `TIMESTAMPTZ_NS`).
///
/// Parameters:
/// - `direction`: `'forward'` or `'backward'`
/// - `base`: `'head'`, `'tail'`, `'first_match'`, or `'last_match'`
/// - `timestamp`: Event timestamp column
/// - `event_column`: Value column (returned as result)
/// - `base_condition`: Boolean condition for the base/anchor event
/// - `event1, event2, ...`: Sequential event conditions to match
///
/// # Errors
///
/// Returns an error if function registration fails.
pub fn register_sequence_next_node<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    let mut builder =
        AggregateFunctionSetBuilder::new("sequence_next_node").returns(TypeId::Varchar);
    // All supported timestamp types (TIMESTAMP, TIMESTAMPTZ, TIMESTAMP_NS,
    // and TIMESTAMPTZ_NS on DuckDB 2.0+) store signed i64 ticks; this function
    // only sorts events chronologically, so one callback serves all of them.
    for &ts in ts_types {
        builder = builder.overloads(
            MIN_EVENT_CONDITIONS..=MAX_EVENT_CONDITIONS,
            move |n, builder| {
                let mut b = builder
                    .param(TypeId::Varchar) // direction
                    .param(TypeId::Varchar) // base
                    .param(ts) // timestamp
                    .param(TypeId::Varchar) // event_column
                    .param(TypeId::Boolean); // base_condition
                for _ in 0..n {
                    b = b.param(TypeId::Boolean); // event conditions
                }
                b.ffi_state::<SequenceNextNodeState>()
                    .update(state_update)
                    .combine(state_combine)
                    .finalize(state_finalize)
            },
        );
    }
    // SAFETY: `con` is the connection the entry point registers on (this
    // function's contract), and every overload installs `FfiState<T>`'s size,
    // init and destroy callbacks together via `ffi_state::<T>()`, the pairing
    // `Registrar::register_*` requires.
    unsafe { con.register_aggregate_set(builder) }
}

// SAFETY (the callbacks below): DuckDB calls them with the handles
// `Update::from_raw`, `Combine::from_raw` and `Finalize::from_raw` require, for
// the aggregate registered in `register_sequence_next_node`:
// `FfiState<SequenceNextNodeState>` states, arguments (VARCHAR direction,
// VARCHAR base, TIMESTAMP | TIMESTAMPTZ, VARCHAR value, BOOLEAN base condition,
// BOOLEAN event conditions...), and a VARCHAR result.
quack_rs::aggregate_update_callback!(state_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceNextNodeState>::from_raw(info, input, states) };
    update(call);
});

/// `update`: parses and checks the group's direction and base, and collects
/// each row as an event of the state.
fn update(call: Update<SequenceNextNodeState>) {
    let Update {
        info,
        chunk,
        mut states,
    } = call;
    let num_event_conditions = chunk.cols().saturating_sub(FIXED_PARAMS);

    // SAFETY: column 0 is registered as VARCHAR (direction).
    let directions = unsafe { chunk.varchars(0) };
    // SAFETY: column 1 is registered as VARCHAR (base).
    let bases = unsafe { chunk.varchars(1) };
    // SAFETY: column 2 is registered as TIMESTAMP, TIMESTAMPTZ, TIMESTAMP_NS,
    // or TIMESTAMPTZ_NS.
    let timestamps = unsafe { chunk.timestamps(2) };
    // SAFETY: column 3 is registered as VARCHAR (the event value).
    let values = unsafe { chunk.varchars(3) };
    // SAFETY: column 4 is registered as BOOLEAN (the base condition).
    let base_conditions = unsafe { chunk.bools(4) };
    // SAFETY: columns 5.. are registered as BOOLEAN (the event conditions).
    let event_conditions = unsafe { chunk.bool_range(FIXED_PARAMS..chunk.cols()) };
    let ts_slice = timestamps.as_slice_if_all_valid();
    let base_slice = base_conditions.as_u8_slice_if_all_valid();
    let fast_conds = FastConditions::try_new(&event_conditions);
    let nullable_conds = (ts_slice.is_none() || base_slice.is_none() || fast_conds.is_none())
        .then(|| ConditionCols::new(&event_conditions, chunk.rows()));

    // Last direction and base strings parsed in this chunk, with parses.
    let mut cache = NextNodeConfigCache::default();

    let mut start = 0;
    while start < chunk.rows() {
        let end = states.run_end(start);
        let run = start..end;
        start = end;
        let Some(state) = states.get_mut(run.start) else {
            continue;
        };

        // 1. Configuration. Every distinct non-NULL direction and base slot in
        //    the run is parsed and checked against the state so invalid or
        //    conflicting values cannot slip past on any row (including NULL-ts).
        if let Err(message) = record_run_config(&directions, &bases, run.clone(), &mut cache, state)
        {
            info.set_error(&message);
            return;
        }

        // Set num_steps once per state.
        if state.num_steps == 0 {
            state.num_steps = num_event_conditions;
        }

        // 2. Events. Pre-reserve the whole run when timestamps are non-NULL.
        if ts_slice.is_some()
            && let Err(error) = state.try_reserve_events(run.len())
        {
            info.set_error(store_error_static(error));
            return;
        }

        if let (Some(ts_slice), Some(base_slice), Some(fast)) =
            (ts_slice, base_slice, fast_conds.as_ref())
        {
            for i in run {
                let Ok(value) = values.try_get(i) else {
                    info.set_error("sequence_next_node: event value is not valid UTF-8");
                    return;
                };
                if let Err(error) =
                    state.try_push(ts_slice[i], value, base_slice[i] != 0, fast.mask(i))
                {
                    info.set_error(store_error_static(error));
                    return;
                }
            }
        } else if let Some(conds) = nullable_conds.as_ref() {
            for i in run {
                let Some(timestamp_us) = timestamps.get(i) else {
                    continue;
                };
                let bitmask = conds.mask(i);
                let Ok(value) = values.try_get(i) else {
                    info.set_error("sequence_next_node: event value is not valid UTF-8");
                    return;
                };
                if let Err(error) =
                    state.try_push(timestamp_us, value, base_conditions.is_true(i), bitmask)
                {
                    info.set_error(store_error_static(error));
                    return;
                }
            }
        }
    }
}

/// Per-chunk cache of the last parsed direction and base values.
#[derive(Default)]
struct NextNodeConfigCache {
    last_direction: Option<([u8; 16], Direction)>,
    last_base: Option<([u8; 16], Base)>,
}

/// Validates and records every distinct non-`NULL` direction and base slot in `run`.
fn record_run_config(
    directions: &Varchars,
    bases: &Varchars,
    run: std::ops::Range<usize>,
    cache: &mut NextNodeConfigCache,
    state: &mut SequenceNextNodeState,
) -> Result<(), String> {
    let mut checked_dir_slot: Option<[u8; 16]> = None;
    let mut checked_base_slot: Option<[u8; 16]> = None;
    for i in run {
        if let Some(slot) = directions.slot(i)
            && checked_dir_slot != Some(slot)
        {
            checked_dir_slot = Some(slot);
            record_direction_slot(directions, i, slot, &mut cache.last_direction, state)?;
        }
        if let Some(slot) = bases.slot(i)
            && checked_base_slot != Some(slot)
        {
            checked_base_slot = Some(slot);
            record_base_slot(bases, i, slot, &mut cache.last_base, state)?;
        }
    }
    Ok(())
}

/// Static non-allocating SQL error for a state that could not store another event.
const fn store_error_static(error: StoreError) -> &'static str {
    match error {
        StoreError::OutOfMemory => out_of_memory_static("sequence_next_node"),
        StoreError::TooLarge => "sequence_next_node: the values of one group exceed 4 GiB",
    }
}

/// Records row `i`'s direction (already confirmed non-`NULL` with `raw` slot)
/// in the state, or returns the error message for an unknown direction or one
/// that differs from the group's earlier rows.
fn record_direction_slot(
    directions: &Varchars,
    i: usize,
    raw: [u8; 16],
    last: &mut Option<([u8; 16], Direction)>,
    state: &mut SequenceNextNodeState,
) -> Result<(), String> {
    let dir = match *last {
        Some((slot, dir)) if slot == raw => dir,
        _ => {
            let text = match directions.try_get(i) {
                Ok(Some(text)) => text,
                Ok(None) => return Ok(()),
                Err(_) => {
                    return Err(
                        "sequence_next_node: direction argument is not valid UTF-8".to_string()
                    );
                }
            };
            let dir = SequenceNextNodeState::parse_direction(text).ok_or_else(|| {
                format!(
                    "sequence_next_node: unknown direction '{text}'; \
                     expected 'forward' or 'backward'"
                )
            })?;
            *last = Some((raw, dir));
            dir
        }
    };
    match state.direction {
        Some(existing) if existing != dir => Err(conflict_message(
            "sequence_next_node",
            "direction",
            &format!("'{}'", direction_name(existing)),
            &format!("'{}'", direction_name(dir)),
        )),
        Some(_) => Ok(()),
        None => {
            state.set_direction(dir);
            Ok(())
        }
    }
}

/// Records row `i`'s base (already confirmed non-`NULL` with `raw` slot) in
/// the state; see [`record_direction_slot`].
fn record_base_slot(
    bases: &Varchars,
    i: usize,
    raw: [u8; 16],
    last: &mut Option<([u8; 16], Base)>,
    state: &mut SequenceNextNodeState,
) -> Result<(), String> {
    let base = match *last {
        Some((slot, base)) if slot == raw => base,
        _ => {
            let text = match bases.try_get(i) {
                Ok(Some(text)) => text,
                Ok(None) => return Ok(()),
                Err(_) => {
                    return Err("sequence_next_node: base argument is not valid UTF-8".to_string());
                }
            };
            let base = SequenceNextNodeState::parse_base(text).ok_or_else(|| {
                format!(
                    "sequence_next_node: unknown base '{text}'; expected \
                     'head', 'tail', 'first_match', or 'last_match'"
                )
            })?;
            *last = Some((raw, base));
            base
        }
    };
    match state.base {
        Some(existing) if existing != base => Err(conflict_message(
            "sequence_next_node",
            "base",
            &format!("'{}'", base_name(existing)),
            &format!("'{}'", base_name(base)),
        )),
        Some(_) => Ok(()),
        None => {
            state.set_base(base);
            Ok(())
        }
    }
}

quack_rs::aggregate_combine_callback!(state_combine, |info, source, target, count| {
    // SAFETY: see above.
    let Combine {
        info,
        source,
        mut target,
    } = unsafe { Combine::<SequenceNextNodeState>::from_raw(info, source, target, count) };
    for i in 0..source.count() {
        let Some((src, tgt)) = States::pair(&source, &mut target, i) else {
            continue;
        };
        if let (Some(a), Some(b)) = (tgt.direction, src.direction)
            && a != b
        {
            info.set_error(&conflict_message(
                "sequence_next_node",
                "direction",
                &format!("'{}'", direction_name(a)),
                &format!("'{}'", direction_name(b)),
            ));
            return;
        }
        if let (Some(a), Some(b)) = (tgt.base, src.base)
            && a != b
        {
            info.set_error(&conflict_message(
                "sequence_next_node",
                "base",
                &format!("'{}'", base_name(a)),
                &format!("'{}'", base_name(b)),
            ));
            return;
        }
        if let Err(error) = tgt.try_combine_in_place(src) {
            info.set_error(store_error_static(error));
            return;
        }
    }
});

/// The SQL spelling of a direction, for error messages.
const fn direction_name(direction: Direction) -> &'static str {
    match direction {
        Direction::Forward => "forward",
        Direction::Backward => "backward",
    }
}

/// The SQL spelling of a base, for error messages.
const fn base_name(base: Base) -> &'static str {
    match base {
        Base::Head => "head",
        Base::Tail => "tail",
        Base::FirstMatch => "first_match",
        Base::LastMatch => "last_match",
    }
}

// NULL is written when no match is found.
quack_rs::aggregate_finalize_callback!(state_finalize, |info, source, result, count, offset| {
    // SAFETY: see above.
    let Finalize {
        info,
        mut states,
        mut out,
    } = unsafe {
        Finalize::<SequenceNextNodeState, VarcharKind>::from_raw(
            info, source, result, count, offset,
        )
    };
    for i in 0..out.count() {
        let Some(state) = states.get_mut(i) else {
            out.set_null(i);
            continue;
        };

        // As in ClickHouse: a forward chain from the last event (or a
        // backward chain from the first) has no adjacent event to return.
        // Checked here, on the effective values (a NULL direction means
        // 'forward', a NULL base 'first_match'), so the outcome does not
        // depend on which row supplied which argument.
        match (
            state.direction.unwrap_or(Direction::Forward),
            state.base.unwrap_or(Base::FirstMatch),
        ) {
            (Direction::Forward, Base::Tail) => {
                info.set_error(
                    "sequence_next_node: base 'tail' cannot be combined with direction \
                     'forward' (the chain would start at the last event)",
                );
                return;
            }
            (Direction::Backward, Base::Head) => {
                info.set_error(
                    "sequence_next_node: base 'head' cannot be combined with direction \
                     'backward' (the chain would start at the first event)",
                );
                return;
            }
            _ => {}
        }

        match state.finalize_str() {
            // DuckDB writes inline strings (<= 12 B) without allocation and
            // copies longer strings into the vector's string heap.
            Some(value) => out.write(i, value),
            None => out.set_null(i),
        }
    }
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sequence_next_node::{Base, Direction, NextNodeEvent};
    use quack_rs_tools::testing::AggregateTestHarness;
    use std::sync::Arc;

    #[test]
    fn test_next_node_combine_config_propagation() {
        // Simulate DuckDB's zero-initialized target combine pattern (Session 10 bug).
        let mut source = AggregateTestHarness::<SequenceNextNodeState>::new();
        source.update(|s| {
            s.set_direction(Direction::Forward);
            s.set_base(Base::Head);
            s.num_steps = 1;
            s.update(NextNodeEvent {
                timestamp_us: 1_000_000,
                value: Some(Arc::from("A")),
                base_condition: true,
                conditions: 0b1,
            });
        });

        let mut target = AggregateTestHarness::<SequenceNextNodeState>::new();
        target.combine(&source, |src, tgt| tgt.combine_in_place(src));

        let state = target.finalize();
        assert_eq!(state.direction, Some(Direction::Forward));
        assert_eq!(state.base, Some(Base::Head));
    }

    #[test]
    fn test_next_node_combine_event_union() {
        let mut a = AggregateTestHarness::<SequenceNextNodeState>::new();
        a.update(|s| {
            s.set_direction(Direction::Forward);
            s.set_base(Base::Head);
            s.num_steps = 1;
            s.update(NextNodeEvent {
                timestamp_us: 1_000_000,
                value: Some(Arc::from("A")),
                base_condition: true,
                conditions: 0b1,
            });
        });

        let mut b = AggregateTestHarness::<SequenceNextNodeState>::new();
        b.update(|s| {
            s.set_direction(Direction::Forward);
            s.set_base(Base::Head);
            s.num_steps = 1;
            s.update(NextNodeEvent {
                timestamp_us: 2_000_000,
                value: Some(Arc::from("B")),
                base_condition: false,
                conditions: 0,
            });
        });

        b.combine(&a, |src, tgt| tgt.combine_in_place(src));

        let mut state = b.finalize();
        // After combining and finalizing, the result depends on matching logic.
        // With forward/head and base_condition on A, next node after match should be B.
        let result = state.finalize();
        assert_eq!(result.as_deref(), Some("B"));
    }

    #[test]
    fn test_next_node_aggregate_with_combine() {
        let mut state = AggregateTestHarness::<SequenceNextNodeState>::aggregate_with_combine(
            [
                NextNodeEvent::new(1, Some(Arc::from("home")), true, 0b01),
                NextNodeEvent::new(400, Some(Arc::from("product")), false, 0b10),
                NextNodeEvent::new(700, Some(Arc::from("checkout")), false, 0b00),
            ],
            |s, event| {
                s.set_direction(Direction::Forward);
                s.set_base(Base::FirstMatch);
                s.num_steps = 2;
                s.update(event);
            },
            |src, tgt| tgt.combine_in_place(src),
        );
        assert_eq!(state.finalize().as_deref(), Some("checkout"));
    }
}
