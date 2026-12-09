// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)

//! FFI registration for `sequence_match` and `sequence_count` aggregate functions.
//!
//! Uses [`quack_rs::aggregate::AggregateFunctionSetBuilder`] for function set
//! registration, [`quack_rs::aggregate::FfiState`] for safe state management,
//! and [`quack_rs::vector::VectorReader`] for safe vector reading.

use super::TimestampInputKind;
use super::view::{
    BoolKind, Combine, ConditionCols, FastConditions, Finalize, I64Kind, States, TimestampColumn,
    Update, Varchars,
};
use crate::common::config::{
    conflict_message, out_of_memory_static, quote_truncated, timestamp_overflow_message,
};
use crate::common::event::Event;
use crate::pattern::executor::{InternedPattern, PreparedPattern, intern_pattern};
use crate::pattern::parser::{CompiledPattern, PatternError, parse_pattern};
use crate::sequence::SequenceState;
use quack_rs::aggregate::AggregateFunctionSetBuilder;
use quack_rs::connection::Registrar;
use quack_rs::error::ExtensionError;
use quack_rs::types::TypeId;
use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;

/// Minimum number of boolean condition parameters for sequence functions.
const MIN_CONDITIONS: usize = 2;
/// Maximum number of boolean condition parameters: one per bit of an
/// an event's condition mask.
const MAX_CONDITIONS: usize = crate::common::event::MAX_EVENT_CONDITIONS;

impl quack_rs::aggregate::AggregateState for SequenceState {}

/// Registers the `sequence_match` function with `DuckDB`.
///
/// Signature: `sequence_match(VARCHAR, TIMESTAMP, BOOLEAN, BOOLEAN [, ...]) -> BOOLEAN`
///
/// # Errors
///
/// Returns an error if function registration fails.
pub fn register_sequence_match<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    let mut builder = AggregateFunctionSetBuilder::new("sequence_match").returns(TypeId::Boolean);
    // Register overloads for every supported timestamp type (TIMESTAMP,
    // TIMESTAMPTZ, TIMESTAMP_NS, DATE, TIMESTAMP_S, TIMESTAMP_MS, and
    // TIMESTAMPTZ_NS on DuckDB 2.0+).
    for &ts in ts_types {
        let update_fn: quack_rs::aggregate::UpdateFn = match super::timestamp_input_kind_for(ts) {
            TimestampInputKind::Micros => sequence_match_update,
            TimestampInputKind::Nanos => sequence_match_update_ns,
            TimestampInputKind::Date => sequence_match_update_date,
            TimestampInputKind::Seconds => sequence_match_update_s,
            TimestampInputKind::Millis => sequence_match_update_ms,
        };
        builder = builder.overloads(MIN_CONDITIONS..=MAX_CONDITIONS, move |n, builder| {
            let mut b = builder.param(TypeId::Varchar).param(ts);
            for _ in 0..n {
                b = b.param(TypeId::Boolean);
            }
            b.ffi_state::<SequenceState>()
                .update(update_fn)
                .combine(sequence_match_combine)
                .finalize(match_state_finalize)
        });
    }
    // SAFETY: `con` is the connection the entry point registers on (this
    // function's contract), and every overload installs `FfiState<T>`'s size,
    // init and destroy callbacks together via `ffi_state::<T>()`, the pairing
    // `Registrar::register_*` requires.
    unsafe { con.register_aggregate_set(builder) }
}

/// Registers the `sequence_count` function with `DuckDB`.
///
/// Signature: `sequence_count(VARCHAR, TIMESTAMP, BOOLEAN, BOOLEAN [, ...]) -> BIGINT`
///
/// # Errors
///
/// Returns an error if function registration fails.
pub fn register_sequence_count<R: Registrar>(
    con: &R,
    ts_types: &[TypeId],
) -> Result<(), ExtensionError> {
    let mut builder = AggregateFunctionSetBuilder::new("sequence_count").returns(TypeId::BigInt);
    // Register overloads for every supported timestamp type (TIMESTAMP,
    // TIMESTAMPTZ, TIMESTAMP_NS, DATE, TIMESTAMP_S, TIMESTAMP_MS, and
    // TIMESTAMPTZ_NS on DuckDB 2.0+).
    for &ts in ts_types {
        let update_fn: quack_rs::aggregate::UpdateFn = match super::timestamp_input_kind_for(ts) {
            TimestampInputKind::Micros => sequence_count_update,
            TimestampInputKind::Nanos => sequence_count_update_ns,
            TimestampInputKind::Date => sequence_count_update_date,
            TimestampInputKind::Seconds => sequence_count_update_s,
            TimestampInputKind::Millis => sequence_count_update_ms,
        };
        builder = builder.overloads(MIN_CONDITIONS..=MAX_CONDITIONS, move |n, builder| {
            let mut b = builder.param(TypeId::Varchar).param(ts);
            for _ in 0..n {
                b = b.param(TypeId::Boolean);
            }
            b.ffi_state::<SequenceState>()
                .update(update_fn)
                .combine(sequence_count_combine)
                .finalize(count_state_finalize)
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
// the aggregates registered in `register_sequence_match` and
// `register_sequence_count`: `FfiState<SequenceState>` states, arguments
// (VARCHAR pattern, registered timestamp type, BOOLEAN...), and a BOOLEAN or
// BIGINT result.

// -- sequence_match finalize --

// A NULL pattern finalizes as NULL; any other error aborts the query.
quack_rs::aggregate_finalize_callback!(
    match_state_finalize,
    |info, source, result, count, offset| {
        // SAFETY: see above.
        let Finalize {
            info,
            mut states,
            mut out,
        } = unsafe {
            Finalize::<SequenceState, BoolKind>::from_raw(info, source, result, count, offset)
        };
        for i in 0..out.count() {
            let Some(state) = states.get_mut(i) else {
                out.set_null(i);
                continue;
            };
            // An empty or all-NULL-timestamp group, or one with no non-NULL
            // pattern, finalizes as NULL (Decision #4 / CORR-3).
            if !state.has_valid_row || !state.has_pattern() {
                out.set_null(i);
                continue;
            }
            match state.finalize_match_ffi() {
                Ok(matched) => out.write(i, matched),
                Err(e) => {
                    if e.position == PatternError::NO_POSITION {
                        info.set_error(out_of_memory_static("sequence_match"));
                    } else {
                        info.set_error(&format!("sequence_match: {e}"));
                    }
                    out.set_null(i);
                    return;
                }
            }
        }
    }
);

// -- sequence_count finalize --

quack_rs::aggregate_finalize_callback!(
    count_state_finalize,
    |info, source, result, count, offset| {
        // SAFETY: see above.
        let Finalize {
            info,
            mut states,
            mut out,
        } = unsafe {
            Finalize::<SequenceState, I64Kind>::from_raw(info, source, result, count, offset)
        };
        for i in 0..out.count() {
            let Some(state) = states.get_mut(i) else {
                out.set_null(i);
                continue;
            };
            if !state.has_valid_row || !state.has_pattern() {
                out.set_null(i);
                continue;
            }
            match state.finalize_count_ffi() {
                Ok(n) => out.write(i, n),
                Err(e) => {
                    if e.position == PatternError::NO_POSITION {
                        info.set_error(out_of_memory_static("sequence_count"));
                    } else {
                        info.set_error(&format!("sequence_count: {e}"));
                    }
                    out.set_null(i);
                    return;
                }
            }
        }
    }
);

// -- Shared update/combine callbacks --

quack_rs::aggregate_update_callback!(sequence_match_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Micros, "sequence_match");
});

quack_rs::aggregate_update_callback!(sequence_match_update_ns, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Nanos, "sequence_match");
});

quack_rs::aggregate_update_callback!(sequence_match_update_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Date, "sequence_match");
});

quack_rs::aggregate_update_callback!(sequence_match_update_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Seconds, "sequence_match");
});

quack_rs::aggregate_update_callback!(sequence_match_update_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Millis, "sequence_match");
});

quack_rs::aggregate_update_callback!(sequence_count_update, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Micros, "sequence_count");
});

quack_rs::aggregate_update_callback!(sequence_count_update_ns, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Nanos, "sequence_count");
});

quack_rs::aggregate_update_callback!(sequence_count_update_date, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Date, "sequence_count");
});

quack_rs::aggregate_update_callback!(sequence_count_update_s, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Seconds, "sequence_count");
});

quack_rs::aggregate_update_callback!(sequence_count_update_ms, |info, input, states| {
    // SAFETY: see above.
    let call = unsafe { Update::<SequenceState>::from_raw(info, input, states) };
    update_impl(call, TimestampInputKind::Millis, "sequence_count");
});

quack_rs::aggregate_combine_callback!(sequence_match_combine, |info, source, target, count| {
    // SAFETY: see above.
    let call = unsafe { Combine::<SequenceState>::from_raw(info, source, target, count) };
    combine_impl(call, "sequence_match");
});

quack_rs::aggregate_combine_callback!(sequence_count_combine, |info, source, target, count| {
    // SAFETY: see above.
    let call = unsafe { Combine::<SequenceState>::from_raw(info, source, target, count) };
    combine_impl(call, "sequence_count");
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
/// on non-matching rows.
#[inline]
fn try_push_event(events: &mut smallvec::SmallVec<[Event; 2]>, event: Event) -> Result<(), ()> {
    if events.len() == events.capacity() {
        grow_events(events)?;
    }
    events.push(event);
    Ok(())
}

/// Maximum byte length of a pattern string retained in the thread-local cache,
/// preventing one-off huge patterns (up to 64 KiB) from lingering in TLS memory.
const MAX_CACHED_PATTERN_BYTES: usize = 1024;

/// Maximum number of distinct patterns kept per worker thread (handles queries
/// with multiple `sequence_*` calls in the same `SELECT` without thrashing).
const THREAD_PATTERN_CACHE_CAP: usize = 8;

/// Pattern resolved once per chunk (or distinct row) and applied across all
/// groups in a run.
///
/// Short patterns (`<= 128 B`, up to 256 distinct per process) use
/// [`Interned`](Self::Interned) — storing only a `u16` slot ID on each
/// [`SequenceState`] with zero atomic refcount RMWs across worker threads.
/// Longer patterns or overflow past 256 slots fall back to thread-local
/// [`Owned`](Self::Owned) `Arc`s.
#[derive(Debug, Clone)]
enum ResolvedPattern {
    Interned(u16, &'static InternedPattern),
    Owned(Arc<str>, Arc<PreparedPattern>),
}

impl ResolvedPattern {
    #[inline]
    fn text(&self) -> &str {
        match self {
            Self::Interned(_, entry) => &entry.text,
            Self::Owned(text, _) => text,
        }
    }
}

/// One entry in a worker thread's compiled-pattern cache.
struct ThreadPatternEntry {
    resolved: ResolvedPattern,
    max_condition: usize,
}

thread_local! {
    /// Per-thread MRU cache of parsed & pre-normalized patterns.
    ///
    /// Keeping the lookup table thread-local avoids global synchronization on
    /// every chunk while returning either a copyable `u16` interned slot ID
    /// (zero atomic RMWs across worker threads) or a pointer-identical
    /// thread-local `Arc` fallback for long/overflow patterns.
    static THREAD_PATTERNS: RefCell<Vec<ThreadPatternEntry>> = const { RefCell::new(Vec::new()) };
}

/// Formats the out-of-range condition error consistently for both cache hits
/// and cache misses.
fn condition_out_of_range_error(
    pattern: &str,
    max_cond: usize,
    num_conditions: usize,
    func: &str,
) -> String {
    format!(
        "{func}: invalid sequence pattern {}: condition (?{max_cond}) is out of range; \
         {num_conditions} conditions were passed (valid range: (?1)..=(?{num_conditions}))",
        quote_truncated(pattern),
    )
}

/// Parses and range-checks `pattern` against `num_conditions`, producing a
/// `{func}: invalid sequence pattern ...` error message on failure.
fn compile_and_validate_pattern(
    pattern: &str,
    num_conditions: usize,
    func: &str,
) -> Result<CompiledPattern, String> {
    match parse_pattern(pattern) {
        Err(e) => Err(format!(
            "{func}: invalid sequence pattern {}: {e}",
            quote_truncated(pattern),
        )),
        // As in ClickHouse, a condition number beyond those passed is an
        // error, not a step that never matches.
        Ok(p) if p.max_condition().is_some_and(|n| n > num_conditions) => {
            Err(condition_out_of_range_error(
                pattern,
                p.max_condition().unwrap_or(0),
                num_conditions,
                func,
            ))
        }
        Ok(p) => Ok(p),
    }
}

/// Looks up `pattern` in this thread's MRU cache or parses, normalizes, and
/// interns/caches it. Always enforces `max_condition <= num_conditions`.
fn get_or_prepare_pattern(
    pattern: &str,
    num_conditions: usize,
    func: &str,
) -> Result<ResolvedPattern, String> {
    if pattern.len() <= MAX_CACHED_PATTERN_BYTES
        && let Some(hit) = THREAD_PATTERNS.with(|cell| {
            let mut entries = cell.borrow_mut();
            let pos = entries.iter().position(|e| e.resolved.text() == pattern)?;
            if pos > 0 {
                let entry = entries.remove(pos);
                entries.insert(0, entry);
            }
            let entry = &entries[0];
            if entry.max_condition > num_conditions {
                Some(Err(condition_out_of_range_error(
                    pattern,
                    entry.max_condition,
                    num_conditions,
                    func,
                )))
            } else {
                Some(Ok(entry.resolved.clone()))
            }
        })
    {
        return hit;
    }

    let compiled = compile_and_validate_pattern(pattern, num_conditions, func)?;
    let max_condition = compiled.max_condition().unwrap_or(0);
    let resolved = if let Some((slot, entry)) = intern_pattern(pattern, &compiled) {
        ResolvedPattern::Interned(slot, entry)
    } else {
        let text: Arc<str> = Arc::from(pattern);
        let prepared = Arc::new(PreparedPattern::new(&compiled));
        ResolvedPattern::Owned(text, prepared)
    };

    if pattern.len() <= MAX_CACHED_PATTERN_BYTES {
        THREAD_PATTERNS.with(|cell| {
            let mut entries = cell.borrow_mut();
            if entries.len() >= THREAD_PATTERN_CACHE_CAP {
                entries.pop();
            }
            entries.insert(
                0,
                ThreadPatternEntry {
                    resolved: resolved.clone(),
                    max_condition,
                },
            );
        });
    }

    Ok(resolved)
}

/// Records an already-validated prepared pattern on `state` and rejects
/// conflicts. On already-initialized states this is strictly read-only (zero
/// cache-line dirtying and zero atomic RMWs).
#[inline]
fn apply_prepared_pattern(
    state: &mut SequenceState,
    pattern: &ResolvedPattern,
    func: &str,
) -> Result<(), String> {
    match pattern {
        ResolvedPattern::Interned(slot, entry) => {
            if state.pattern_slot == *slot {
                return Ok(());
            }
            if !state.has_pattern() {
                state.pattern_slot = *slot;
                return Ok(());
            }
            let existing = state.pattern_text().unwrap_or("");
            if existing == &*entry.text {
                state.pattern_slot = *slot;
                Ok(())
            } else {
                Err(conflict_message(
                    func,
                    "pattern",
                    &quote_truncated(existing),
                    &quote_truncated(&entry.text),
                ))
            }
        }
        ResolvedPattern::Owned(text, prepared) => {
            if !state.has_pattern() {
                state.set_prepared_pattern(text, prepared);
                return Ok(());
            }
            if let Some(existing) = state.pattern_str.as_ref()
                && Arc::ptr_eq(existing, text)
            {
                return Ok(());
            }
            let existing = state.pattern_text().unwrap_or("");
            if existing == &**text {
                state.ensure_prepared_pattern(prepared);
                Ok(())
            } else {
                Err(conflict_message(
                    func,
                    "pattern",
                    &quote_truncated(existing),
                    &quote_truncated(text),
                ))
            }
        }
    }
}

/// Resolves and validates a chunk-uniform SQL literal pattern once per chunk.
fn parse_uniform_pattern(
    patterns: &Varchars,
    num_conditions: usize,
    func: &str,
) -> Result<Option<ResolvedPattern>, String> {
    if patterns.uniform_slot().is_none() {
        return Ok(None);
    }
    match patterns.try_get(0) {
        Ok(Some(s)) => get_or_prepare_pattern(s, num_conditions, func).map(Some),
        Ok(None) => Ok(None),
        Err(_) => Err(format!("{func}: pattern argument is not valid UTF-8")),
    }
}

/// Pushes one run's matching events into `state` lazily so non-matching rows
/// neither spill `SmallVec<[Event; 2]>` nor dirty the state's cache line.
#[inline]
fn push_run_events(
    state: &mut SequenceState,
    run: std::ops::Range<usize>,
    timestamps: &TimestampColumn,
    ts_slice: Option<&[i64]>,
    fast_conds: Option<&FastConditions<'_>>,
    nullable_conds: Option<&ConditionCols<'_>>,
    func: &str,
) -> Result<(), Cow<'static, str>> {
    if let (Some(ts_slice), Some(fast)) = (ts_slice, fast_conds) {
        if !run.is_empty() && !state.has_valid_row {
            state.has_valid_row = true;
        }
        let run_start = run.start;
        let mut seen_run = 0u32;
        for (offset, &timestamp_us) in ts_slice[run].iter().enumerate() {
            let bitmask = fast.mask(run_start + offset);
            // Only events with a true condition can match a `(?N)` step
            // (as in `SequenceState::update`).
            if bitmask != 0 {
                if try_push_event(&mut state.events, Event::new(timestamp_us, bitmask)).is_err() {
                    return Err(Cow::Borrowed(out_of_memory_static(func)));
                }
                seen_run |= bitmask;
            }
        }
        if seen_run & !state.seen_conditions != 0 {
            state.seen_conditions |= seen_run;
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
            if !state.has_valid_row {
                state.has_valid_row = true;
            }
            let bitmask = conds.mask(i);
            if bitmask != 0 {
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

/// Update shared by `sequence_match`, `sequence_count` and
/// `sequence_match_events`: columns (VARCHAR pattern, timestamp, BOOLEAN...).
///
/// A row with a `NULL` timestamp still validates and records any non-`NULL`
/// pattern argument (so malformed or conflicting patterns never slip past and
/// a valid pattern on a `NULL`-timestamp row is preserved for the group),
/// without recording an event or setting `has_valid_row` (so a group whose
/// timestamps are all `NULL` still finalizes to `NULL`). A row with a `NULL`
/// pattern still contributes its event: the pattern is configuration for the
/// whole group, and `NULL` means "not given on this row", so one non-`NULL`
/// pattern in the group applies to every row (a group with no pattern at all
/// finalizes to `NULL`). The first pattern a state sees is parsed and
/// validated (a malformed pattern aborts the query with the parser's
/// position-annotated message); a different pattern later in the group is an
/// error. `func` names the SQL function in error messages.
#[inline]
pub(super) fn update_impl(call: Update<SequenceState>, kind: TimestampInputKind, func: &str) {
    let Update {
        info,
        chunk,
        mut states,
    } = call;
    let unit = kind.unit();
    // SAFETY: column 0 is registered as VARCHAR (the pattern).
    let patterns = unsafe { chunk.varchars(0) };
    // SAFETY: column 1 is registered with the timestamp type matching `kind`.
    let timestamps = unsafe { chunk.timestamp_column(1, kind) };
    // SAFETY: every column after the timestamp is registered as BOOLEAN.
    let conditions = unsafe { chunk.bool_range(2..chunk.cols()) };

    let uniform_pattern = match parse_uniform_pattern(&patterns, conditions.len(), func) {
        Ok(p) => p,
        Err(msg) => {
            info.set_error(&msg);
            return;
        }
    };

    let ts_slice = timestamps.as_raw_slice_if_all_valid();
    let fast_conds = FastConditions::try_new(&conditions);
    let nullable_conds = (ts_slice.is_none() || fast_conds.is_none())
        .then(|| ConditionCols::new(&conditions, chunk.rows()));
    // The last distinct pattern in this chunk (used only when patterns vary).
    let mut last_pattern: Option<([u8; 16], ResolvedPattern)> = None;

    // DuckDB hands consecutive rows of one group the same state, so work per
    // run of equal state pointers: with one large group the whole chunk is
    // one run, and the per-row cost is just building the event.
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

        // 1. Patterns. Validate and record every non-NULL pattern across ALL
        //    rows of the run — including NULL-timestamp rows (CORR-3) — so
        //    malformed or conflicting patterns never slip past silently and a
        //    valid pattern on a NULL-timestamp row is preserved for the group.
        if let Some(pattern) = uniform_pattern.as_ref() {
            if let Err(message) = apply_prepared_pattern(state, pattern, func) {
                info.set_error(&message);
                return;
            }
        } else if let Err(message) = record_run_patterns(
            &patterns,
            run.clone(),
            conditions.len(),
            func,
            &mut last_pattern,
            state,
        ) {
            info.set_error(&message);
            return;
        }

        // 2. Events. Push matching events lazily so non-matching rows never
        //    spill `SmallVec<[Event; 2]>` onto the heap; allocation failure
        //    becomes a SQL error instead of aborting the host process.
        if let Err(msg) = push_run_events(
            state,
            run,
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

/// Validates and records every non-`NULL` pattern in `run` onto `state`.
fn record_run_patterns(
    patterns: &Varchars,
    run: std::ops::Range<usize>,
    num_conditions: usize,
    func: &str,
    last_pattern: &mut Option<([u8; 16], ResolvedPattern)>,
    state: &mut SequenceState,
) -> Result<(), String> {
    let mut checked_slot: Option<[u8; 16]> = None;
    for i in run {
        let Some(slot) = patterns.slot(i) else {
            continue;
        };
        if checked_slot == Some(slot) {
            continue;
        }
        checked_slot = Some(slot);
        // Resolve each distinct value through the thread-local cache so a
        // state reuses interned slot IDs (or thread-local `Arc`s) without reallocating.
        if !matches!(last_pattern, Some((cached, _)) if *cached == slot) {
            let s = match patterns.try_get(i) {
                Ok(Some(s)) => s,
                Ok(None) => continue,
                Err(_) => return Err(format!("{func}: pattern argument is not valid UTF-8")),
            };
            match last_pattern {
                Some((cached, resolved)) if resolved.text() == s => *cached = slot,
                _ => {
                    let resolved = get_or_prepare_pattern(s, num_conditions, func)?;
                    *last_pattern = Some((slot, resolved));
                }
            }
        }
        let Some((_, resolved)) = last_pattern.as_ref() else {
            continue;
        };
        apply_prepared_pattern(state, resolved, func)?;
    }
    Ok(())
}

/// Combine shared by the `sequence_*` functions: appends the source's events
/// and rejects a target and source holding different patterns.
pub(super) fn combine_impl(call: Combine<SequenceState>, func: &str) {
    let Combine {
        info,
        source,
        mut target,
    } = call;
    for i in 0..source.count() {
        let Some((src, tgt)) = States::pair(&source, &mut target, i) else {
            continue;
        };
        if src.has_pattern() && tgt.has_pattern() {
            let same_slot = tgt.pattern_slot != 0 && tgt.pattern_slot == src.pattern_slot;
            if !same_slot {
                let same_arc = matches!(
                    (tgt.pattern_str.as_ref(), src.pattern_str.as_ref()),
                    (Some(a), Some(b)) if Arc::ptr_eq(a, b)
                );
                if !same_arc {
                    let a = tgt.pattern_text().unwrap_or("");
                    let b = src.pattern_text().unwrap_or("");
                    if a != b {
                        info.set_error(&conflict_message(
                            func,
                            "pattern",
                            &quote_truncated(a),
                            &quote_truncated(b),
                        ));
                        return;
                    }
                }
            }
        }
        if !src.events.is_empty() && tgt.events.try_reserve(src.events.len()).is_err() {
            info.set_error(out_of_memory_static(func));
            return;
        }
        tgt.combine_in_place(src);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::timestamp::TimestampUnit;
    use quack_rs_tools::testing::AggregateTestHarness;

    #[test]
    fn long_patterns_are_shortened_in_errors() {
        assert_eq!(quote_truncated("(?1)(?2)"), "'(?1)(?2)'");
        let long = "é".repeat(100);
        let quoted = quote_truncated(&long);
        assert!(
            quoted.starts_with(&format!("'{}...'", "é".repeat(60))),
            "{quoted}"
        );
        assert!(quoted.ends_with("(200 bytes)"), "{quoted}");
    }

    #[test]
    fn compile_and_validate_pattern_prefixes_func_and_states_valid_range() {
        let syntax = compile_and_validate_pattern("(?1)(?", 3, "sequence_match").unwrap_err();
        assert!(
            syntax.starts_with("sequence_match: invalid sequence pattern '(?1)(?'"),
            "{syntax}"
        );
        let oob = compile_and_validate_pattern("(?1)(?4)", 3, "sequence_count").unwrap_err();
        assert!(
            oob.starts_with("sequence_count: invalid sequence pattern"),
            "{oob}"
        );
        assert!(oob.contains("valid range: (?1)..=(?3)"), "{oob}");
    }

    #[test]
    fn test_sequence_combine_preserves_events() {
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
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_sequence_combine_config_from_zero() {
        // Simulate DuckDB's zero-initialized target combine pattern (Session 10 bug).
        let mut source = AggregateTestHarness::<SequenceState>::new();
        source.update(|s| {
            s.set_pattern("(?1).*(?2)");
            s.update(Event::new(1_000_000, 0b01));
            s.update(Event::new(2_000_000, 0b10));
        });

        let mut target = AggregateTestHarness::<SequenceState>::new();
        // Target is default — no pattern, no events.

        target.combine(&source, |src, tgt| tgt.combine_in_place(src));

        let mut state = target.finalize();
        // Pattern propagates through combine, events are merged.
        assert!(state.pattern_str.is_some());
        assert!(state.finalize_match().unwrap());
    }

    #[test]
    fn test_sequence_match_and_count_consistency() {
        // Same events, same pattern → match iff count > 0.
        let mut state = AggregateTestHarness::<SequenceState>::aggregate(
            vec![
                Event::new(1_000_000, 0b01),
                Event::new(2_000_000, 0b10),
                Event::new(3_000_000, 0b01),
                Event::new(4_000_000, 0b10),
            ],
            |s, event| {
                if s.pattern_str.is_none() {
                    s.set_pattern("(?1).*(?2)");
                }
                s.update(event);
            },
        );

        let matched = state.finalize_match().unwrap();
        let count = state.finalize_count().unwrap();

        assert_eq!(matched, count > 0);
        assert_eq!(count, 2);
    }

    #[test]
    fn test_sequence_aggregate_with_combine_micros_and_nanos() {
        let mut micros = AggregateTestHarness::<SequenceState>::aggregate_with_combine(
            [
                Event::new(0, 0b01),
                Event::new(2_000_000, 0b10),
                Event::new(5_000_000, 0b01),
                Event::new(6_000_000, 0b10),
            ],
            |s, event| {
                s.set_pattern("(?1)(?t>=1)(?2)");
                s.update(event);
            },
            |src, tgt| tgt.combine_in_place(src),
        );
        assert!(micros.finalize_match().unwrap());
        assert_eq!(micros.finalize_count().unwrap(), 2);

        let mut nanos = AggregateTestHarness::<SequenceState>::aggregate_with_combine(
            [
                Event::new(1, 0b01),
                Event::new(1_000_000_000, 0b10), // 999_999_999 ns = 0 s -> does not satisfy >=1
                Event::new(1_000_000_001, 0b10), // 1_000_000_000 ns = 1 s -> matches
            ],
            |s, event| {
                s.timestamp_unit = TimestampUnit::Nanos;
                s.set_pattern("(?1)(?t>=1)(?2)");
                s.update(event);
            },
            |src, tgt| tgt.combine_in_place(src),
        );
        assert_eq!(nanos.timestamp_unit, TimestampUnit::Nanos);
        assert!(nanos.finalize_match().unwrap());
        assert_eq!(nanos.finalize_count().unwrap(), 1);
    }

    #[test]
    fn thread_local_pattern_cache_interns_checks_bounds_evicts_and_falls_back() {
        // Repeated lookups of a short pattern return the same interned slot ID
        // (zero Arc refcount RMWs).
        let r1 = get_or_prepare_pattern("(?1).*(?2).*(?3)", 3, "sequence_count").unwrap();
        let r2 = get_or_prepare_pattern("(?1).*(?2).*(?3)", 3, "sequence_count").unwrap();
        match (&r1, &r2) {
            (ResolvedPattern::Interned(s1, _), ResolvedPattern::Interned(s2, _)) => {
                assert_ne!(*s1, 0);
                assert_eq!(s1, s2);
            }
            _ => panic!("expected short pattern to be interned"),
        }

        // Cache hit still enforces `num_conditions` range validation.
        let err = get_or_prepare_pattern("(?1).*(?2).*(?3)", 2, "sequence_match").unwrap_err();
        assert!(err.contains("condition (?3) is out of range"), "{err}");
        assert!(err.contains("valid range: (?1)..=(?2)"), "{err}");

        // Medium patterns (> MAX_INTERNED_PATTERN_BYTES, <= MAX_CACHED_PATTERN_BYTES)
        // stay in the TLS cache and return pointer-equal Arcs.
        let med = format!("{}(?1)(?2)", " ".repeat(200));
        let m1 = get_or_prepare_pattern(&med, 2, "sequence_match").unwrap();
        let m2 = get_or_prepare_pattern(&med, 2, "sequence_match").unwrap();
        match (&m1, &m2) {
            (ResolvedPattern::Owned(t1, p1), ResolvedPattern::Owned(t2, p2)) => {
                assert!(Arc::ptr_eq(t1, t2));
                assert!(Arc::ptr_eq(p1, p2));
            }
            _ => panic!("expected >128B pattern to use Owned TLS cache"),
        }

        // Eviction past THREAD_PATTERN_CACHE_CAP works cleanly.
        for i in 0..=(THREAD_PATTERN_CACHE_CAP + 2) {
            let distinct = format!("{}(?1).*(?2)", " ".repeat(140 + i));
            let _ = get_or_prepare_pattern(&distinct, 2, "sequence_count").unwrap();
        }

        // Oversized patterns (> MAX_CACHED_PATTERN_BYTES) bypass TLS cache cleanly.
        let huge = format!("{}(?1)(?2)", " ".repeat(MAX_CACHED_PATTERN_BYTES + 16));
        let h1 = get_or_prepare_pattern(&huge, 2, "sequence_match").unwrap();
        let h2 = get_or_prepare_pattern(&huge, 2, "sequence_match").unwrap();
        match (&h1, &h2) {
            (ResolvedPattern::Owned(t1, _), ResolvedPattern::Owned(t2, _)) => {
                assert!(!Arc::ptr_eq(t1, t2));
            }
            _ => panic!("expected oversized pattern to use Owned fallback"),
        }

        // `apply_prepared_pattern` sets the interned slot cleanly (no Arc alloc)
        // and rejects conflicting patterns.
        let mut st = SequenceState::new();
        apply_prepared_pattern(&mut st, &r1, "sequence_count").unwrap();
        assert_ne!(st.pattern_slot, 0);
        assert!(st.pattern_str.is_none());
        assert_eq!(st.pattern_text(), Some("(?1).*(?2).*(?3)"));

        // Re-applying an Owned copy of the exact same text succeeds without conflict.
        let compiled = parse_pattern("(?1).*(?2).*(?3)").unwrap();
        let same_owned = ResolvedPattern::Owned(
            Arc::from("(?1).*(?2).*(?3)"),
            Arc::new(PreparedPattern::new(&compiled)),
        );
        apply_prepared_pattern(&mut st, &same_owned, "sequence_count").unwrap();

        let other = get_or_prepare_pattern("(?1)(?2)", 2, "sequence_count").unwrap();
        let conflict = apply_prepared_pattern(&mut st, &other, "sequence_count").unwrap_err();
        assert!(
            conflict.contains("the pattern argument must be the same"),
            "{conflict}"
        );
    }
}
