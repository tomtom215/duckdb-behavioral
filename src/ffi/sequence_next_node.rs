// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI registration for the `sequence_next_node` aggregate function.
//!
//! Uses [`quack_rs::aggregate::AggregateFunctionSetBuilder`] for function set
//! registration, [`quack_rs::aggregate::FfiState`] for safe state management,
//! and the safe input and output views in [`super::view`] (including
//! `Varchars`, which reads the `duckdb_string_t` 16-byte inline/pointer
//! format).

use super::TimestampInputKind;
use super::view::{
    Bools, Combine, ConditionCols, FastConditions, Finalize, States, TimestampColumn, Update,
    ValidVarchars, VarcharKind, Varchars,
};
use crate::common::config::{
    conflict_message, out_of_memory_static, quote_truncated, timestamp_overflow_message,
};
use crate::sequence_next_node::{Base, Direction, SequenceNextNodeState, StoreError};
use quack_rs::aggregate::AggregateFunctionSetBuilder;
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::types::TypeId;
use std::borrow::Cow;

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
/// (where `ts` is `TIMESTAMP`, `TIMESTAMPTZ`, `TIMESTAMP_NS`, `DATE`,
/// `TIMESTAMP_S`, `TIMESTAMP_MS`, or `TIMESTAMPTZ_NS` on `DuckDB` 2.0+).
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
    // Register overloads for all supported timestamp types. `TIMESTAMP`,
    // `TIMESTAMPTZ`, `TIMESTAMP_NS`, and `TIMESTAMPTZ_NS` all store flat `i64`
    // ticks sorted chronologically, so they share `state_update`; `DATE`,
    // `TIMESTAMP_S`, and `TIMESTAMP_MS` convert checked values to `i64` micros.
    for &ts in ts_types {
        let update_fn: quack_rs::aggregate::UpdateFn = match super::timestamp_input_kind_for(ts) {
            TimestampInputKind::Micros | TimestampInputKind::Nanos => state_update,
            TimestampInputKind::Date => state_update_date,
            TimestampInputKind::Seconds => state_update_s,
            TimestampInputKind::Millis => state_update_ms,
        };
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
                    .update(update_fn)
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
// VARCHAR base, registered timestamp type, VARCHAR value, BOOLEAN base
// condition, BOOLEAN event conditions...), and a VARCHAR result.
quack_rs::aggregate_update_callback!(state_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceNextNodeState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Micros);
});

quack_rs::aggregate_update_callback!(state_update_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceNextNodeState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Date);
});

quack_rs::aggregate_update_callback!(state_update_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceNextNodeState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Seconds);
});

quack_rs::aggregate_update_callback!(state_update_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceNextNodeState>::from_raw(info, input, states) };
    update(call, TimestampInputKind::Millis);
});

/// Rejects end-anchored combinations (`('forward', 'tail')` and
/// `('backward', 'head')`) that can never have an adjacent next node.
#[inline]
const fn check_direction_base_pair(direction: Direction, base: Base) -> Result<(), &'static str> {
    match (direction, base) {
        (Direction::Forward, Base::Tail) => Err(
            "sequence_next_node: base 'tail' cannot be combined with direction \
             'forward' (the chain would start at the last event)",
        ),
        (Direction::Backward, Base::Head) => Err(
            "sequence_next_node: base 'head' cannot be combined with direction \
             'backward' (the chain would start at the first event)",
        ),
        _ => Ok(()),
    }
}

/// Applies an already-parsed direction to `state`, rejecting conflicts.
#[inline]
fn apply_direction(state: &mut SequenceNextNodeState, dir: Direction) -> Result<(), String> {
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

/// Applies an already-parsed base to `state`, rejecting conflicts.
#[inline]
fn apply_base(state: &mut SequenceNextNodeState, base: Base) -> Result<(), String> {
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

/// Parses a direction string, returning a truncated SQL error on unknown input.
fn parse_direction_or_err(text: &str) -> Result<Direction, String> {
    SequenceNextNodeState::parse_direction(text).ok_or_else(|| {
        format!(
            "sequence_next_node: unknown direction {}; expected 'forward' or 'backward'",
            quote_truncated(text),
        )
    })
}

/// Parses a base string, returning a truncated SQL error on unknown input.
fn parse_base_or_err(text: &str) -> Result<Base, String> {
    SequenceNextNodeState::parse_base(text).ok_or_else(|| {
        format!(
            "sequence_next_node: unknown base {}; expected \
             'head', 'tail', 'first_match', or 'last_match'",
            quote_truncated(text),
        )
    })
}

/// Parses chunk-uniform `direction` and `base` columns once per chunk and
/// immediately rejects forbidden explicit pairs (`('forward', 'tail')` /
/// `('backward', 'head')`).
fn parse_uniform_config(
    directions: &Varchars,
    bases: &Varchars,
) -> Result<(Option<Direction>, Option<Base>), String> {
    let uniform_dir = if directions.uniform_slot().is_some() {
        match directions.try_get(0) {
            Ok(Some(text)) => Some(parse_direction_or_err(text)?),
            Ok(None) => None,
            Err(_) => {
                return Err("sequence_next_node: direction argument is not valid UTF-8".to_string());
            }
        }
    } else {
        None
    };
    let uniform_base = if bases.uniform_slot().is_some() {
        match bases.try_get(0) {
            Ok(Some(text)) => Some(parse_base_or_err(text)?),
            Ok(None) => None,
            Err(_) => {
                return Err("sequence_next_node: base argument is not valid UTF-8".to_string());
            }
        }
    } else {
        None
    };
    if let (Some(dir), Some(base)) = (uniform_dir, uniform_base) {
        check_direction_base_pair(dir, base).map_err(str::to_owned)?;
    }
    Ok((uniform_dir, uniform_base))
}

/// Pushes one run's events into `state` using either the all-valid fast path
/// or the nullable/converted fallback.
#[allow(
    clippy::too_many_arguments,
    reason = "internal run-level event push helper factored out of update"
)]
#[inline]
fn push_run_events(
    state: &mut SequenceNextNodeState,
    run: std::ops::Range<usize>,
    timestamps: &TimestampColumn,
    ts_slice: Option<&[i64]>,
    values: &Varchars,
    valid_values: Option<&ValidVarchars<'_>>,
    base_conditions: &Bools,
    base_slice: Option<&[u8]>,
    fast_conds: Option<&FastConditions<'_>>,
    nullable_conds: Option<&ConditionCols<'_>>,
) -> Result<(), Cow<'static, str>> {
    // Pre-reserve multi-row runs in one shot when timestamps are non-NULL;
    // single-row runs (the common case for unordered GROUP BY) rely directly on
    // `try_push`'s single capacity check instead of checking twice per row.
    if ts_slice.is_some()
        && run.len() > 1
        && let Err(error) = state.try_reserve_events(run.len())
    {
        return Err(Cow::Borrowed(store_error_static(error)));
    }

    if let (Some(ts_slice), Some(base_slice), Some(fast)) = (ts_slice, base_slice, fast_conds) {
        if let Some(valid_values) = valid_values {
            for i in run {
                let Ok(value) = valid_values.try_get(i) else {
                    return Err(Cow::Borrowed(
                        "sequence_next_node: event value is not valid UTF-8",
                    ));
                };
                if let Err(error) =
                    state.try_push(ts_slice[i], Some(value), base_slice[i] != 0, fast.mask(i))
                {
                    return Err(Cow::Borrowed(store_error_static(error)));
                }
            }
        } else {
            for i in run {
                let Ok(value) = values.try_get(i) else {
                    return Err(Cow::Borrowed(
                        "sequence_next_node: event value is not valid UTF-8",
                    ));
                };
                if let Err(error) =
                    state.try_push(ts_slice[i], value, base_slice[i] != 0, fast.mask(i))
                {
                    return Err(Cow::Borrowed(store_error_static(error)));
                }
            }
        }
    } else if let Some(conds) = nullable_conds {
        for i in run {
            let timestamp_us = match timestamps.try_get(i) {
                Ok(Some(ts)) => ts,
                Ok(None) => continue,
                Err(type_name) => {
                    return Err(Cow::Owned(timestamp_overflow_message(
                        "sequence_next_node",
                        type_name,
                    )));
                }
            };
            let bitmask = conds.mask(i);
            let Ok(value) = values.try_get(i) else {
                return Err(Cow::Borrowed(
                    "sequence_next_node: event value is not valid UTF-8",
                ));
            };
            if let Err(error) =
                state.try_push(timestamp_us, value, base_conditions.is_true(i), bitmask)
            {
                return Err(Cow::Borrowed(store_error_static(error)));
            }
        }
    }
    Ok(())
}

/// `update`: parses and checks the group's direction and base, and collects
/// each row as an event of the state.
#[inline]
fn update(call: Update<SequenceNextNodeState>, kind: TimestampInputKind) {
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
    // SAFETY: column 2 is registered with the timestamp type matching `kind`.
    let timestamps = unsafe { chunk.timestamp_column(2, kind) };
    // SAFETY: column 3 is registered as VARCHAR (the event value).
    let values = unsafe { chunk.varchars(3) };
    // SAFETY: column 4 is registered as BOOLEAN (the base condition).
    let base_conditions = unsafe { chunk.bools(4) };
    // SAFETY: columns 5.. are registered as BOOLEAN (the event conditions).
    let event_conditions = unsafe { chunk.bool_range(FIXED_PARAMS..chunk.cols()) };

    let (uniform_dir, uniform_base) = match parse_uniform_config(&directions, &bases) {
        Ok(pair) => pair,
        Err(msg) => {
            info.set_error(&msg);
            return;
        }
    };

    let ts_slice = timestamps.as_raw_slice_if_all_valid();
    let base_slice = base_conditions.as_u8_slice_if_all_valid();
    let fast_conds = FastConditions::try_new(&event_conditions);
    let valid_values = values.as_all_valid();
    let nullable_conds = (ts_slice.is_none() || base_slice.is_none() || fast_conds.is_none())
        .then(|| ConditionCols::new(&event_conditions, chunk.rows()));

    // Last direction and base strings parsed in this chunk (used only when
    // direction or base is not uniform across the chunk).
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
        if let Some(dir) = uniform_dir
            && let Err(message) = apply_direction(state, dir)
        {
            info.set_error(&message);
            return;
        }
        if let Some(base) = uniform_base
            && let Err(message) = apply_base(state, base)
        {
            info.set_error(&message);
            return;
        }
        if (uniform_dir.is_none() || uniform_base.is_none())
            && let Err(message) = record_run_config(
                uniform_dir.is_none().then_some(&directions),
                uniform_base.is_none().then_some(&bases),
                run.clone(),
                &mut cache,
                state,
            )
        {
            info.set_error(&message);
            return;
        }
        // Fast-fail explicit forbidden pairs (`('forward', 'tail')` /
        // `('backward', 'head')`) as soon as both are known on the state.
        if let (Some(dir), Some(base)) = (state.direction, state.base)
            && let Err(msg) = check_direction_base_pair(dir, base)
        {
            info.set_error(msg);
            return;
        }

        // Set num_steps once per state.
        if state.num_steps == 0 {
            state.num_steps = num_event_conditions;
        }

        // 2. Events.
        if let Err(msg) = push_run_events(
            state,
            run,
            &timestamps,
            ts_slice,
            &values,
            valid_values.as_ref(),
            &base_conditions,
            base_slice,
            fast_conds.as_ref(),
            nullable_conds.as_ref(),
        ) {
            info.set_error(&msg);
            return;
        }
    }
}

/// Per-chunk cache of the last parsed direction and base values.
#[derive(Default)]
struct NextNodeConfigCache {
    last_direction: Option<([u8; 16], Direction)>,
    last_base: Option<([u8; 16], Base)>,
}

/// Validates and records every distinct non-`NULL` direction and/or base slot
/// in `run` for whichever columns were not uniform across the chunk.
fn record_run_config(
    directions: Option<&Varchars>,
    bases: Option<&Varchars>,
    run: std::ops::Range<usize>,
    cache: &mut NextNodeConfigCache,
    state: &mut SequenceNextNodeState,
) -> Result<(), String> {
    let mut checked_dir_slot: Option<[u8; 16]> = None;
    let mut checked_base_slot: Option<[u8; 16]> = None;
    for i in run {
        if let Some(directions) = directions
            && let Some(slot) = directions.slot(i)
            && checked_dir_slot != Some(slot)
        {
            checked_dir_slot = Some(slot);
            record_direction_slot(directions, i, slot, &mut cache.last_direction, state)?;
        }
        if let Some(bases) = bases
            && let Some(slot) = bases.slot(i)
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
            let dir = parse_direction_or_err(text)?;
            *last = Some((raw, dir));
            dir
        }
    };
    apply_direction(state, dir)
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
            let base = parse_base_or_err(text)?;
            *last = Some((raw, base));
            base
        }
    };
    apply_base(state, base)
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
        if let (Some(dir), Some(base)) = (tgt.direction.or(src.direction), tgt.base.or(src.base))
            && let Err(msg) = check_direction_base_pair(dir, base)
        {
            info.set_error(msg);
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
        // Checked here too on the effective values (a NULL direction means
        // 'forward', a NULL base 'first_match'), so NULL-defaulted pairs like
        // `(NULL, 'tail')` are caught deterministically.
        if let Err(msg) = check_direction_base_pair(
            state.direction.unwrap_or(Direction::Forward),
            state.base.unwrap_or(Base::FirstMatch),
        ) {
            info.set_error(msg);
            out.set_null(i);
            return;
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
