// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI registration for the `window_funnel` aggregate function.
//!
//! Uses [`quack_rs::aggregate::AggregateFunctionSetBuilder`] for function set
//! registration, [`quack_rs::aggregate::FfiState`] for safe state management,
//! and the safe input and output views in [`super::view`].

use super::TimestampInputKind;
use super::view::{
    Combine, ConditionCols, FastConditions, Finalize, I32Kind, Intervals, States, TimestampColumn,
    Update, Varchars,
};
use crate::common::config::{
    conflict_message, describe_micros, invalid_interval_message, negative_interval_message,
    out_of_memory_static, quote_truncated, timestamp_overflow_message,
};
use crate::common::event::Event;
use crate::common::timestamp::interval_to_micros;
use crate::window_funnel::{FunnelMode, WindowFunnelState};
use quack_rs::aggregate::AggregateFunctionSetBuilder;
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::types::TypeId;
use std::borrow::Cow;

/// Error text listing every SQL mode string `window_funnel` accepts.
const VALID_MODES: &str = "'strict', 'strict_deduplication', 'strict_order', \
     'strict_increase', 'strict_once', 'allow_reentry', 'timestamp_dedup' \
     (comma-separated for combinations)";

/// Minimum number of boolean condition parameters for `window_funnel`.
const MIN_CONDITIONS: usize = 1;
/// Maximum number of boolean condition parameters: one per bit of an
/// an event's condition mask.
const MAX_CONDITIONS: usize = crate::common::event::MAX_EVENT_CONDITIONS;

impl quack_rs::aggregate::AggregateState for WindowFunnelState {}

/// Registers the `window_funnel` function with `DuckDB` as a function set
/// with overloads for two signatures:
///
/// 1. Without mode: `window_funnel(INTERVAL, TIMESTAMP, BOOLEAN, BOOLEAN [, ...]) -> INTEGER`
/// 2. With mode: `window_funnel(INTERVAL, VARCHAR, TIMESTAMP, BOOLEAN, BOOLEAN [, ...]) -> INTEGER`
///
/// The VARCHAR parameter accepts a comma-separated list of mode names
/// (e.g., `'strict_increase, strict_once'`).
///
/// # Errors
///
/// Returns an error if function registration fails.
pub fn register_window_funnel<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    // Register both overload groups under the same function set name.
    // DuckDB distinguishes them by parameter types.
    let mut builder = AggregateFunctionSetBuilder::new("window_funnel").returns(TypeId::Integer);
    // Register overloads for every supported timestamp type (TIMESTAMP,
    // TIMESTAMPTZ, TIMESTAMP_NS, DATE, TIMESTAMP_S, TIMESTAMP_MS, and
    // TIMESTAMPTZ_NS on DuckDB 2.0+).
    for &ts in ts_types {
        let (update_fn, update_with_mode_fn): (
            quack_rs::aggregate::UpdateFn,
            quack_rs::aggregate::UpdateFn,
        ) = match super::timestamp_input_kind_for(ts) {
            TimestampInputKind::Micros => (state_update, state_update_with_mode),
            TimestampInputKind::Nanos => (state_update_ns, state_update_with_mode_ns),
            TimestampInputKind::Date => (state_update_date, state_update_with_mode_date),
            TimestampInputKind::Seconds => (state_update_s, state_update_with_mode_s),
            TimestampInputKind::Millis => (state_update_ms, state_update_with_mode_ms),
        };
        builder = builder
            // Group 1: WITHOUT mode parameter: (INTERVAL, ts, BOOL×N)
            .overloads(MIN_CONDITIONS..=MAX_CONDITIONS, move |n, builder| {
                let mut b = builder.param(TypeId::Interval).param(ts);
                for _ in 0..n {
                    b = b.param(TypeId::Boolean);
                }
                b.ffi_state::<WindowFunnelState>()
                    .update(update_fn)
                    .combine(state_combine)
                    .finalize(state_finalize)
            })
            // Group 2: WITH mode parameter: (INTERVAL, VARCHAR, ts, BOOL×N)
            .overloads(MIN_CONDITIONS..=MAX_CONDITIONS, move |n, builder| {
                let mut b = builder
                    .param(TypeId::Interval)
                    .param(TypeId::Varchar)
                    .param(ts);
                for _ in 0..n {
                    b = b.param(TypeId::Boolean);
                }
                b.ffi_state::<WindowFunnelState>()
                    .update(update_with_mode_fn)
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

// SAFETY (the update callbacks below): DuckDB calls them with the handles
// `Update::from_raw` requires, for the aggregate registered in
// `register_window_funnel`: `FfiState<WindowFunnelState>` states and the
// columns that overload declares. Shared with `window_funnel_events`, which
// differs only in finalize.
quack_rs::aggregate_update_callback!(state_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, false, TimestampInputKind::Micros, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_with_mode, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, true, TimestampInputKind::Micros, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_ns, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, false, TimestampInputKind::Nanos, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_with_mode_ns, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, true, TimestampInputKind::Nanos, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, false, TimestampInputKind::Date, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_with_mode_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, true, TimestampInputKind::Date, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, false, TimestampInputKind::Seconds, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_with_mode_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, true, TimestampInputKind::Seconds, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, false, TimestampInputKind::Millis, "window_funnel");
});

quack_rs::aggregate_update_callback!(state_update_with_mode_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<WindowFunnelState>::from_raw(info, input, states) };
    update_impl(call, true, TimestampInputKind::Millis, "window_funnel");
});

/// Cold allocation path for growing `events` on spill/capacity exhaustion.
///
/// Jumps straight to 8 slots (128 B) on the first heap spill from inline
/// storage to eliminate `2 -> 4 -> 8` realloc churn across parallel partial
/// states without over-allocating sparse filtered groups, falling back to `+1`
/// under extreme memory pressure.
#[cold]
#[inline(never)]
fn grow_events(events: &mut smallvec::SmallVec<[Event; 2]>) -> Result<(), ()> {
    let want = if events.spilled() {
        1
    } else {
        8usize.saturating_sub(events.len()).max(1)
    };
    if events.try_reserve(want).is_err() && (want == 1 || events.try_reserve(1).is_err()) {
        return Err(());
    }
    Ok(())
}

/// Pushes one event fallibly without prematurely spilling `SmallVec<[Event; 2]>`
/// on non-matching rows (`len == capacity` grows only when a 3rd matching event
/// is actually stored).
#[inline]
fn try_push_event(events: &mut smallvec::SmallVec<[Event; 2]>, event: Event) -> Result<(), ()> {
    if events.len() == events.capacity() {
        grow_events(events)?;
    }
    events.push(event);
    Ok(())
}

/// Validates chunk-uniform `window` and `mode` columns once per chunk.
fn parse_uniform_config(
    windows: &Intervals,
    modes: Option<&Varchars>,
    func: &str,
) -> Result<(Option<i64>, Option<FunnelMode>), String> {
    let uniform_window = match windows.uniform_interval() {
        Some(iv) => match interval_to_micros(iv.months, iv.days, iv.micros) {
            Some(us) if us >= 0 => Some(us),
            Some(us) => return Err(negative_interval_message(func, "window", us)),
            None => return Err(invalid_interval_message(func, "window", iv.months)),
        },
        None => None,
    };
    let uniform_mode = match modes {
        Some(modes_col) if modes_col.uniform_slot().is_some() => match modes_col.try_get(0) {
            Ok(Some(text)) => Some(parse_mode(text, func)?),
            Ok(None) => None,
            Err(_) => return Err(format!("{func}: mode argument is not valid UTF-8")),
        },
        _ => None,
    };
    Ok((uniform_window, uniform_mode))
}

/// Pushes one run's events into `state` using either the all-valid fast path
/// or the nullable/converted fallback.
#[allow(
    clippy::too_many_arguments,
    reason = "internal run-level event push helper factored out of update_impl"
)]
#[inline]
fn push_run_events(
    state: &mut WindowFunnelState,
    run: std::ops::Range<usize>,
    num_conditions: usize,
    keep_empty: bool,
    windows_all_valid: bool,
    windows: &Intervals,
    timestamps: &TimestampColumn,
    ts_slice: Option<&[i64]>,
    fast_conds: Option<&FastConditions<'_>>,
    nullable_conds: Option<&ConditionCols<'_>>,
    func: &str,
) -> Result<(), Cow<'static, str>> {
    if windows_all_valid && let (Some(ts_slice), Some(fast)) = (ts_slice, fast_conds) {
        if state.num_conditions != num_conditions {
            state.num_conditions = num_conditions;
        }
        let run_start = run.start;
        if keep_empty {
            // Every row in `run` will be pushed unconditionally, so
            // `run.len()` is the exact needed capacity.
            let needed = run.len();
            if state.events.capacity() - state.events.len() < needed
                && state.events.try_reserve(needed).is_err()
            {
                return Err(Cow::Borrowed(out_of_memory_static(func)));
            }
            let mut seen_run = 0u32;
            state.events.extend(
                ts_slice[run]
                    .iter()
                    .enumerate()
                    .map(|(offset, &timestamp_us)| {
                        let bitmask = fast.mask(run_start + offset);
                        seen_run |= bitmask;
                        Event::new(timestamp_us, bitmask)
                    }),
            );
            if seen_run & !state.seen_conditions != 0 {
                state.seen_conditions |= seen_run;
            }
        } else {
            // Push matching events lazily so non-matching rows neither spill
            // `SmallVec<[Event; 2]>` onto the heap nor dirty the state cache line.
            let mut seen_run = 0u32;
            for (offset, &timestamp_us) in ts_slice[run].iter().enumerate() {
                let bitmask = fast.mask(run_start + offset);
                if bitmask != 0 {
                    if try_push_event(&mut state.events, Event::new(timestamp_us, bitmask)).is_err()
                    {
                        return Err(Cow::Borrowed(out_of_memory_static(func)));
                    }
                    seen_run |= bitmask;
                }
            }
            if seen_run & !state.seen_conditions != 0 {
                state.seen_conditions |= seen_run;
            }
        }
    } else if let Some(conds) = nullable_conds {
        let mut seen_run = 0u32;
        for i in run {
            let timestamp_us = match timestamps.try_get(i) {
                Ok(Some(ts)) => ts,
                Ok(None) => continue,
                Err(type_name) => {
                    return Err(Cow::Owned(timestamp_overflow_message(func, type_name)));
                }
            };
            if !windows_all_valid && !windows.is_valid(i) {
                continue;
            }
            if state.num_conditions != num_conditions {
                state.num_conditions = num_conditions;
            }
            let bitmask = conds.mask(i);
            if bitmask != 0 || keep_empty {
                if try_push_event(&mut state.events, Event::new(timestamp_us, bitmask)).is_err() {
                    return Err(Cow::Borrowed(out_of_memory_static(func)));
                }
                seen_run |= bitmask;
            }
        }
        if seen_run & !state.seen_conditions != 0 {
            state.seen_conditions |= seen_run;
        }
    }
    Ok(())
}

/// Shared update implementation for all `window_funnel` / `window_funnel_events`
/// signatures (all 7 timestamp types, with and without mode).
///
/// When `has_mode` is true, column layout is:
///   \[0\] INTERVAL, \[1\] VARCHAR (mode), \[2\] timestamp, \[3..N\] BOOLEAN
/// When `has_mode` is false, column layout is:
///   \[0\] INTERVAL, \[1\] timestamp, \[2..N\] BOOLEAN
///
/// Invalid configuration (month-based or negative window, unknown mode string)
/// aborts the query via `AggregateFunctionInfo::set_error` instead of
/// silently producing wrong results.
///
/// `func` names the SQL function in error messages (`window_funnel` or
/// `window_funnel_events`).
#[inline]
pub(super) fn update_impl(
    call: Update<WindowFunnelState>,
    has_mode: bool,
    kind: TimestampInputKind,
    func: &str,
) {
    let Update {
        info,
        chunk,
        mut states,
    } = call;
    let unit = kind.unit();

    // Column indices depend on whether mode parameter is present
    let ts_col: usize = if has_mode { 2 } else { 1 };
    let bool_start: usize = ts_col + 1;
    let num_conditions = chunk.cols().saturating_sub(bool_start);

    // SAFETY: column 0 is registered as INTERVAL (the window).
    let windows = unsafe { chunk.intervals(0) };
    // SAFETY: with a mode, column 1 is registered as VARCHAR.
    let modes = has_mode.then(|| unsafe { chunk.varchars(1) });
    // SAFETY: the timestamp column is registered with the type matching `kind`.
    let timestamps = unsafe { chunk.timestamp_column(ts_col, kind) };
    // SAFETY: every column after the timestamp is registered as BOOLEAN.
    let conditions = unsafe { chunk.bool_range(bool_start..chunk.cols()) };

    let (uniform_window, uniform_mode) = match parse_uniform_config(&windows, modes.as_ref(), func)
    {
        Ok(pair) => pair,
        Err(msg) => {
            info.set_error(&msg);
            return;
        }
    };

    let ts_slice = timestamps.as_raw_slice_if_all_valid();
    let fast_conds = FastConditions::try_new(&conditions);
    let windows_all_valid = uniform_window.is_some() || windows.all_valid();
    let nullable_conds = (!windows_all_valid || ts_slice.is_none() || fast_conds.is_none())
        .then(|| ConditionCols::new(&conditions, chunk.rows()));

    // The mode and window are normally the same on every row: remember the
    // last raw value of each and its parse when the chunk is not uniform.
    let mut cache = FunnelConfigCache::default();
    // DuckDB hands consecutive rows of one group the same state, so work per
    // run of equal state pointers: with one large group the whole chunk is
    // one run.
    let mut start = 0;
    while start < chunk.rows() {
        let end = states.run_end(start);
        let run = start..end;
        start = end;
        let Some(state) = states.get_mut(run.start) else {
            continue;
        };
        if state.timestamp_unit != unit {
            state.timestamp_unit = unit;
        }

        // 1. Configuration. Validate and record every non-NULL window and mode
        //    across all rows of the run — including rows with a NULL timestamp
        //    or NULL window (CORR-3) — so invalid/conflicting configs cannot
        //    slip past and valid modes on NULL-timestamp rows are preserved.
        if let Some(window_us) = uniform_window
            && let Err(message) = record_window_us(state, window_us, func)
        {
            info.set_error(&message);
            return;
        }
        if let Some(mode) = uniform_mode
            && let Err(message) = record_mode(state, mode, func)
        {
            info.set_error(&message);
            return;
        }
        if (uniform_window.is_none() || (has_mode && uniform_mode.is_none()))
            && let Err(message) = record_run_config(
                uniform_window.is_none().then_some(&windows),
                if has_mode && uniform_mode.is_none() {
                    modes.as_ref()
                } else {
                    None
                },
                run.clone(),
                func,
                &mut cache,
                state,
            )
        {
            info.set_error(&message);
            return;
        }

        // 2. Events. The same rule as `WindowFunnelState::update`, plus: a
        //    mode-taking state that has not seen its mode yet (its rows so far
        //    had a NULL mode) keeps condition-less events too.
        let keep_empty = state.keeps_conditionless_events(has_mode && !state.mode_set);
        if let Err(msg) = push_run_events(
            state,
            run,
            num_conditions,
            keep_empty,
            windows_all_valid,
            &windows,
            &timestamps,
            ts_slice,
            fast_conds.as_ref(),
            nullable_conds.as_ref(),
            func,
        ) {
            info.set_error(&msg);
            return;
        }
    }
}

/// Per-chunk cache of the last parsed window and mode values.
#[derive(Default)]
struct FunnelConfigCache {
    last_mode: Option<([u8; 16], FunnelMode)>,
    last_window: Option<((i32, i32, i64), i64)>,
}

/// Records an already-validated non-negative window (`window_us >= 0`) on
/// `state`, rejecting conflicts with a different previously recorded window.
#[inline]
fn record_window_us(
    state: &mut WindowFunnelState,
    window_us: i64,
    func: &str,
) -> Result<(), String> {
    if state.window_set {
        if window_us != state.window_size_us {
            return Err(conflict_message(
                func,
                "window",
                &describe_micros(state.window_size_us),
                &describe_micros(window_us),
            ));
        }
        return Ok(());
    }
    state.window_size_us = window_us;
    state.window_set = true;
    Ok(())
}

/// Validates and records every non-`NULL` window and/or mode across `run` for
/// whichever columns were not uniform across the chunk.
fn record_run_config(
    windows: Option<&Intervals>,
    modes: Option<&Varchars>,
    run: std::ops::Range<usize>,
    func: &str,
    cache: &mut FunnelConfigCache,
    state: &mut WindowFunnelState,
) -> Result<(), String> {
    for i in run {
        if let Some(windows) = windows
            && let Some(iv) = windows.get(i)
        {
            let raw_window = (iv.months, iv.days, iv.micros);
            match cache.last_window {
                Some((last, window_us))
                    if last == raw_window
                        && state.window_set
                        && state.window_size_us == window_us => {}
                _ => {
                    apply_window(state, iv.months, iv.days, iv.micros, func)?;
                    cache.last_window = Some((raw_window, state.window_size_us));
                }
            }
        }
        // Every non-NULL mode is parsed: an invalid or different mode
        // anywhere in the group is an error, whatever the row order.
        if let Some(modes) = modes
            && let Some(mode) = row_mode(modes, i, &mut cache.last_mode, func)?
        {
            record_mode(state, mode, func)?;
        }
    }
    Ok(())
}

// SAFETY: DuckDB calls it with the handles `Combine::from_raw` requires.
// Shared with `window_funnel_events`, which differs only in finalize.
quack_rs::aggregate_combine_callback!(state_combine, |info, source, target, count| {
    // SAFETY: see above.
    let call = unsafe { Combine::<WindowFunnelState>::from_raw(info, source, target, count) };
    combine_impl(call, "window_funnel");
});

/// Validates a row's window and records it in the state, or returns the
/// error message: month-based or negative windows, and a window that differs
/// from one the state already holds.
fn apply_window(
    state: &mut WindowFunnelState,
    months: i32,
    days: i32,
    micros: i64,
    func: &str,
) -> Result<(), String> {
    match interval_to_micros(months, days, micros) {
        Some(window_us) if window_us >= 0 => record_window_us(state, window_us, func),
        Some(window_us) => Err(negative_interval_message(func, "window", window_us)),
        None => Err(invalid_interval_message(func, "window", months)),
    }
}

/// The mode of row `i`, parsing it only when its raw string slot differs
/// from the last one parsed in this chunk (the mode is normally the same
/// string on every row). `Ok(None)` for a `NULL` mode.
fn row_mode(
    modes: &Varchars,
    i: usize,
    last_mode: &mut Option<([u8; 16], FunnelMode)>,
    func: &str,
) -> Result<Option<FunnelMode>, String> {
    let Some(slot) = modes.slot(i) else {
        return Ok(None);
    };
    if let Some((last, mode)) = *last_mode
        && last == slot
    {
        return Ok(Some(mode));
    }
    let text = match modes.try_get(i) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(_) => return Err(format!("{func}: mode argument is not valid UTF-8")),
    };
    let mode = parse_mode(text, func)?;
    *last_mode = Some((slot, mode));
    Ok(Some(mode))
}

/// Parses a mode string, or returns the error message: unknown modes and
/// `allow_reentry` without `strict_order`.
fn parse_mode(text: &str, func: &str) -> Result<FunnelMode, String> {
    match FunnelMode::parse_modes(text) {
        Ok(mode) if mode.has(FunnelMode::ALLOW_REENTRY) && !mode.has(FunnelMode::STRICT_ORDER) => {
            Err(format!(
                "{func}: mode 'allow_reentry' requires 'strict_order' \
                 (e.g. 'strict_order, allow_reentry')"
            ))
        }
        Ok(mode) => Ok(mode),
        Err(unknown) => Err(format!(
            "{func}: unknown mode {}; valid modes are {VALID_MODES}",
            quote_truncated(&unknown),
        )),
    }
}

/// Records a row's mode in the state, or returns the error for a mode that
/// differs from one the state already holds.
fn record_mode(state: &mut WindowFunnelState, mode: FunnelMode, func: &str) -> Result<(), String> {
    if state.mode_set {
        if mode != state.mode {
            return Err(conflict_message(
                func,
                "mode",
                &format!("'{}'", state.mode),
                &format!("'{mode}'"),
            ));
        }
        return Ok(());
    }
    state.mode = mode;
    state.mode_set = true;
    Ok(())
}

/// Combine shared by `window_funnel` and `window_funnel_events`: appends the
/// source's events, propagates the window and mode into fresh targets, and
/// rejects a target and source holding different windows or modes.
pub(super) fn combine_impl(call: Combine<WindowFunnelState>, func: &str) {
    let Combine {
        info,
        source,
        mut target,
    } = call;
    for i in 0..source.count() {
        let Some((src, tgt)) = States::pair(&source, &mut target, i) else {
            continue;
        };
        if tgt.window_set && src.window_set && tgt.window_size_us != src.window_size_us {
            info.set_error(&conflict_message(
                func,
                "window",
                &describe_micros(tgt.window_size_us),
                &describe_micros(src.window_size_us),
            ));
            return;
        }
        if tgt.mode_set && src.mode_set && tgt.mode != src.mode {
            info.set_error(&conflict_message(
                func,
                "mode",
                &format!("'{}'", tgt.mode),
                &format!("'{}'", src.mode),
            ));
            return;
        }
        if !src.events.is_empty() && tgt.events.try_reserve(src.events.len()).is_err() {
            info.set_error(out_of_memory_static(func));
            return;
        }
        tgt.combine_in_place(src);
    }
}

// SAFETY: DuckDB calls it with the handles `Finalize::from_raw` requires; the
// INTEGER result vector matches the registered return type.
quack_rs::aggregate_finalize_callback!(state_finalize, |info, source, result, count, offset| {
    // SAFETY: see above.
    let Finalize {
        mut states,
        mut out,
        ..
    } = unsafe {
        Finalize::<WindowFunnelState, I32Kind>::from_raw(info, source, result, count, offset)
    };
    for i in 0..out.count() {
        match states.get_mut(i) {
            Some(state) => out.write(i, i32::try_from(state.finalize_ffi()).unwrap_or(i32::MAX)),
            None => out.set_null(i),
        }
    }
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::timestamp::TimestampUnit;

    #[test]
    fn apply_window_rejects_a_different_window_including_after_zero() {
        let mut state = WindowFunnelState::new();
        // A zero window is a real value, not "unset".
        apply_window(&mut state, 0, 0, 0, "f").unwrap();
        assert!(state.window_set);
        apply_window(&mut state, 0, 0, 0, "f").unwrap();
        let err = apply_window(&mut state, 0, 0, 3_600_000_000, "f").unwrap_err();
        assert!(
            err.contains("the window argument must be the same"),
            "{err}"
        );
        assert!(
            err.contains("INTERVAL 0 seconds and INTERVAL 3600 seconds"),
            "{err}"
        );
        // Equal totals spelled differently are the same window.
        let mut state = WindowFunnelState::new();
        apply_window(&mut state, 0, 1, 0, "f").unwrap();
        apply_window(&mut state, 0, 0, 86_400_000_000, "f").unwrap();
        assert!(apply_window(&mut state, 1, 0, 0, "f").is_err());
    }

    #[test]
    fn apply_mode_rejects_a_different_mode() {
        let mut state = WindowFunnelState::new();
        let apply_mode = |state: &mut WindowFunnelState, text: &str, func: &str| {
            record_mode(state, parse_mode(text, func)?, func)
        };
        apply_mode(&mut state, "strict_order", "f").unwrap();
        apply_mode(&mut state, " STRICT_ORDER ", "f").unwrap();
        let err = apply_mode(&mut state, "strict_once", "f").unwrap_err();
        assert!(err.contains("the mode argument must be the same"), "{err}");
        assert!(
            apply_mode(&mut state, "bogus", "f")
                .unwrap_err()
                .contains("unknown mode")
        );
        let mut fresh = WindowFunnelState::new();
        assert!(apply_mode(&mut fresh, "allow_reentry", "f").is_err());
        // An empty mode string is a set (default) mode, distinct from a NULL.
        let mut empty = WindowFunnelState::new();
        apply_mode(&mut empty, "", "f").unwrap();
        assert!(empty.mode_set);
        assert!(apply_mode(&mut empty, "strict_order", "f").is_err());
    }

    #[test]
    fn combine_carries_a_zero_window_into_a_fresh_target() {
        let mut source = WindowFunnelState::new();
        source.window_size_us = 0;
        source.window_set = true;
        let mut target = WindowFunnelState::new();
        target.combine_in_place(&source);
        assert!(target.window_set);
        assert_eq!(target.window_size_us, 0);
    }
    use quack_rs_tools::testing::AggregateTestHarness;

    #[test]
    fn test_funnel_combine_window_size_propagation() {
        // This is the EXACT bug from Session 10: source has window_size_us=3_600_000_000,
        // target has window_size_us=0 (default). After combine, target must have the
        // source's window_size_us.
        let mut source = AggregateTestHarness::<WindowFunnelState>::new();
        source.update(|s| {
            s.window_size_us = 3_600_000_000; // 1 hour
            s.update(Event::new(1_000_000, 0b01), 2);
        });

        let mut target = AggregateTestHarness::<WindowFunnelState>::new();
        // Target is default — window_size_us = 0.

        target.combine(&source, |src, tgt| tgt.combine_in_place(src));

        let state = target.finalize();
        assert_eq!(state.window_size_us, 3_600_000_000);
    }

    #[test]
    fn test_funnel_combine_mode_propagation() {
        let mut source = AggregateTestHarness::<WindowFunnelState>::new();
        source.update(|s| {
            s.mode = FunnelMode::STRICT_ORDER;
            s.window_size_us = 1_000_000;
            s.update(Event::new(1_000_000, 0b01), 2);
        });

        let mut target = AggregateTestHarness::<WindowFunnelState>::new();
        target.combine(&source, |src, tgt| tgt.combine_in_place(src));

        let state = target.finalize();
        assert_eq!(state.mode, FunnelMode::STRICT_ORDER);
    }

    #[test]
    fn test_funnel_combine_events_merged() {
        let mut a = AggregateTestHarness::<WindowFunnelState>::new();
        a.update(|s| {
            s.window_size_us = 10_000_000; // 10 seconds
            s.update(Event::new(1_000_000, 0b01), 2); // step 1
        });

        let mut b = AggregateTestHarness::<WindowFunnelState>::new();
        b.update(|s| {
            s.window_size_us = 10_000_000;
            s.update(Event::new(2_000_000, 0b10), 2); // step 2
        });

        b.combine(&a, |src, tgt| tgt.combine_in_place(src));

        let mut state = b.finalize();
        // Events from both states merged, should reach step 2.
        let result = state.finalize();
        assert_eq!(result, 2);
    }

    #[test]
    fn test_funnel_combine_three_way_associativity() {
        // (A combine B) combine C should equal A combine (B combine C).
        let events_a = vec![Event::new(1_000_000, 0b001)];
        let events_b = vec![Event::new(2_000_000, 0b010)];
        let events_c = vec![Event::new(3_000_000, 0b100)];

        // Path 1: (A combine B) combine C
        let mut a1 = AggregateTestHarness::<WindowFunnelState>::new();
        a1.update(|s| {
            s.window_size_us = 10_000_000;
            for &e in &events_a {
                s.update(e, 3);
            }
        });
        let mut b1 = AggregateTestHarness::<WindowFunnelState>::new();
        b1.update(|s| {
            s.window_size_us = 10_000_000;
            for &e in &events_b {
                s.update(e, 3);
            }
        });
        b1.combine(&a1, |src, tgt| tgt.combine_in_place(src));
        let mut c1 = AggregateTestHarness::<WindowFunnelState>::new();
        c1.update(|s| {
            s.window_size_us = 10_000_000;
            for &e in &events_c {
                s.update(e, 3);
            }
        });
        c1.combine(&b1, |src, tgt| tgt.combine_in_place(src));
        let mut result1 = c1.finalize();
        let r1 = result1.finalize();

        // Path 2: A combine (B combine C)
        let mut b2 = AggregateTestHarness::<WindowFunnelState>::new();
        b2.update(|s| {
            s.window_size_us = 10_000_000;
            for &e in &events_b {
                s.update(e, 3);
            }
        });
        let mut c2 = AggregateTestHarness::<WindowFunnelState>::new();
        c2.update(|s| {
            s.window_size_us = 10_000_000;
            for &e in &events_c {
                s.update(e, 3);
            }
        });
        c2.combine(&b2, |src, tgt| tgt.combine_in_place(src));
        let mut a2 = AggregateTestHarness::<WindowFunnelState>::new();
        a2.update(|s| {
            s.window_size_us = 10_000_000;
            for &e in &events_a {
                s.update(e, 3);
            }
        });
        c2.combine(&a2, |src, tgt| tgt.combine_in_place(src));
        let mut result2 = c2.finalize();
        let r2 = result2.finalize();

        assert_eq!(r1, r2, "combine must be associative");
    }

    #[test]
    fn test_funnel_aggregate_with_combine_micros_and_nanos() {
        let mut micros = AggregateTestHarness::<WindowFunnelState>::aggregate_with_combine(
            [
                Event::new(1_000_000, 0b001),
                Event::new(2_000_000, 0b010),
                Event::new(3_000_000, 0b100),
            ],
            |s, e| {
                s.window_size_us = 5_000_000;
                s.window_set = true;
                s.mode = FunnelMode::STRICT_INCREASE;
                s.mode_set = true;
                s.update(e, 3);
            },
            |src, tgt| tgt.combine_in_place(src),
        );
        assert_eq!(micros.finalize(), 3);

        let mut nanos = AggregateTestHarness::<WindowFunnelState>::aggregate_with_combine(
            [Event::new(1, 0b01), Event::new(400, 0b10)],
            |s, e| {
                s.timestamp_unit = TimestampUnit::Nanos;
                s.window_size_us = 1; // 1_000 ns
                s.window_set = true;
                s.mode = FunnelMode::STRICT_INCREASE;
                s.mode_set = true;
                s.update(e, 2);
            },
            |src, tgt| tgt.combine_in_place(src),
        );
        assert_eq!(nanos.timestamp_unit, TimestampUnit::Nanos);
        assert_eq!(nanos.finalize(), 2);
    }
}
